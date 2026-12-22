//! Persistent inputs for newly captured work. This module never unwraps archive
//! row keys and never changes CredentialManagerState's archive authorization.
use crate::task_error::{TaskError, TaskResult};
use crate::{
    background_scheduler::{AutomaticSliceContext, EnvironmentPolicy, ScheduledSliceResult},
    ml_protocol::{MlImageInput, MlSemanticModel},
    semantic_runtime::SemanticRuntimeState,
    storage::StorageState,
};
use carbonpaper_app_bound::{
    crypto, journal,
    protocol::{self, BrokerError, BrokerStatus, Consumer, Limits, Request, Response, TaskBinding},
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{AppHandle, Manager};
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const STAGING_FILE: &str = "processing-staging.db";
const CLIP_SIZE: u32 = 224;
const MAX_ATTEMPTS: i64 = 5;
const ABANDON_PROTECTION_PENDING: &str = "abandon_protection_pending";

mod payload;
pub(crate) mod recap;
mod store;

pub(crate) trait Broker: Send + Sync {
    fn call(&self, request: Request) -> protocol::Result<Response>;
    fn installed(&self) -> protocol::Result<bool>;
    fn supported(&self) -> bool;
    fn persist_revocation(
        &self,
        intent: carbonpaper_app_bound::revocation::Revocation,
    ) -> protocol::Result<bool> {
        persist_revocation_through_pipe(self, intent)
    }
}

fn persist_revocation_through_pipe<B: Broker + ?Sized>(
    broker: &B,
    intent: carbonpaper_app_bound::revocation::Revocation,
) -> protocol::Result<bool> {
    use carbonpaper_app_bound::revocation::Revocation;
    if !broker.supported() || !broker.installed()? {
        return Ok(false);
    }
    intent.validate()?;
    match intent {
        Revocation::RetireOwner => {
            let Response::Status(status) = broker.call(Request::Status {})? else {
                return Err(BrokerError::Integrity);
            };
            if let Some(dataset_id) = status.dataset_id {
                broker.call(Request::RetireDataset { dataset_id })?;
            }
        }
        Revocation::Screenshots {
            dataset_id,
            screenshot_ids,
        } => {
            broker.call(Request::RevokeScreenshots {
                dataset_id,
                screenshot_ids,
            })?;
        }
    }
    Ok(true)
}
struct NativeBroker;
impl Broker for NativeBroker {
    fn persist_revocation(
        &self,
        intent: carbonpaper_app_bound::revocation::Revocation,
    ) -> protocol::Result<bool> {
        if !self.supported() {
            return Ok(false);
        }
        if carbonpaper_app_bound::windows::revocation::append(
            &carbonpaper_app_bound::windows::identity::current_sid()?,
            &intent,
        )?
        .is_some()
        {
            return Ok(true);
        }
        persist_revocation_through_pipe(self, intent)
    }
    fn installed(&self) -> protocol::Result<bool> {
        carbonpaper_app_bound::windows::identity::active_runtime().map(|runtime| runtime.is_some())
    }
    fn supported(&self) -> bool {
        crate::app_bound::supported_build()
    }
    fn call(&self, request: Request) -> protocol::Result<Response> {
        // Production trust never has a developer directory or environment-key
        // override. Unit tests inject an in-process broker explicitly.
        if !crate::app_bound::supported_build() {
            return Err(BrokerError::VersionMismatch);
        }
        if !crate::app_bound::protected_environment_ready() {
            return Err(BrokerError::AccessDenied);
        }
        carbonpaper_app_bound::windows::call(request)
    }
}

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub(crate) struct ClipInput {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub model_revision: String,
}

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub(crate) struct ProcessingInput {
    pub image_hash: String,
    pub window_title: String,
    pub process_name: String,
    pub timestamp_ms: i64,
    pub ocr_text: String,
    pub source_revision: i64,
    pub clip: Option<ClipInput>,
    #[serde(default)]
    pub recap: Option<recap::CaptureEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskReceipt {
    pub task_id: String,
    pub dataset_id: String,
    pub screenshot_id: i64,
    pub consumer: Consumer,
    pub lease_id: String,
    pub db_generation: u64,
    pub source_revision: i64,
}

pub(crate) struct StagedWork {
    pub input: ProcessingInput,
    pub receipt: TaskReceipt,
}

struct Store {
    connection: Connection,
    checkpoint: journal::MaintenanceCheckpoint,
    dataset_id: String,
    generation: u64,
}

struct IssuedReceipt {
    receipt: TaskReceipt,
    deadline: i64,
    max_deadline: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessingStatus {
    pub installed: bool,
    pub supported: bool,
    pub enabled: bool,
    pub available: bool,
    pub reason: Option<String>,
    pub limits: Limits,
    pub active_tasks: u64,
    pub active_bytes: u64,
    pub waiting_for_unlock: u64,
}

impl Default for ProcessingStatus {
    fn default() -> Self {
        Self {
            installed: false,
            supported: crate::app_bound::supported_build(),
            enabled: false,
            available: false,
            reason: None,
            limits: Limits::default(),
            active_tasks: 0,
            active_bytes: 0,
            waiting_for_unlock: 0,
        }
    }
}

pub(crate) struct ProcessingStaging {
    store: Mutex<Option<Store>>,
    status: Mutex<ProcessingStatus>,
    available: AtomicBool,
    // A status probe alone does not establish that keys were revoked.
    disable_confirmed: AtomicBool,
    supported_consumers: AtomicU8,
    supported_storage_keys: AtomicBool,
    supported_task_revisions: AtomicBool,
    fatal_broker_error: Mutex<Option<BrokerError>>,
    broker: Arc<dyn Broker>,
    // Only receipts issued by this process can authorize a new archive write.
    // Python and user-writable SQLite rows cannot change their screenshot scope.
    issued: Mutex<HashMap<String, IssuedReceipt>>,
    scan_cursor: Mutex<String>,
    capture_lock: Mutex<()>,
    recap_ingest_lock: Mutex<()>,
}

impl ProcessingStaging {
    pub fn new() -> Self {
        Self {
            store: Mutex::new(None),
            status: Mutex::new(ProcessingStatus::default()),
            available: AtomicBool::new(false),
            disable_confirmed: AtomicBool::new(false),
            supported_consumers: AtomicU8::new(Consumer::LEGACY_MASK),
            supported_storage_keys: AtomicBool::new(false),
            supported_task_revisions: AtomicBool::new(false),
            fatal_broker_error: Mutex::new(None),
            broker: Arc::new(NativeBroker),
            issued: Mutex::new(HashMap::new()),
            scan_cursor: Mutex::new(String::new()),
            capture_lock: Mutex::new(()),
            recap_ingest_lock: Mutex::new(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_broker(broker: Arc<dyn Broker>) -> Self {
        Self {
            broker,
            ..Self::new()
        }
    }

    pub fn initialize(
        &self,
        directory: &Path,
        dataset_id: String,
        generation: u64,
    ) -> Result<(), String> {
        self.available.store(false, Ordering::Release);
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .clear();
        self.scan_cursor
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .clear();
        self.disable_confirmed.store(false, Ordering::Release);
        let connection =
            Connection::open(directory.join(STAGING_FILE)).map_err(|e| e.to_string())?;
        connection
            .busy_timeout(Duration::from_secs(3))
            .map_err(|e| e.to_string())?;
        connection
            .execute_batch("PRAGMA trusted_schema=OFF;")
            .map_err(|e| e.to_string())?;
        journal::configure(
            &connection,
            crate::storage::database_mode_policy_from_environment().prefers_wal(),
        )
        .map_err(|e| e.to_string())?;
        store::initialize(&connection, &dataset_id)?;
        *self.store.lock().map_err(|_| "staging lock poisoned")? = Some(Store {
            connection,
            checkpoint: Default::default(),
            dataset_id,
            generation,
        });
        Ok(())
    }

    pub fn shutdown(&self) {
        self.available.store(false, Ordering::Release);
        if let Ok(mut issued) = self.issued.lock() {
            issued.clear();
        }
        if let Ok(mut store) = self.store.lock() {
            *store = None;
        }
    }

    pub fn initialized(&self) -> bool {
        self.store.lock().map(|s| s.is_some()).unwrap_or(false)
    }

    fn with_store<T>(&self, read: impl FnOnce(&Store) -> Result<T, String>) -> Result<T, String> {
        let guard = self.store.lock().map_err(|_| "staging lock poisoned")?;
        read(guard.as_ref().ok_or("staging is not initialized")?)
    }

    fn call_broker_logged(
        &self,
        request: Request,
        consumer: Option<Consumer>,
    ) -> protocol::Result<Response> {
        let operation = request.operation();
        let result = self.broker.call(request);
        if let Err(error) = &result {
            if operation != "status" || *error != BrokerError::Unavailable {
                tracing::warn!(
                    "[APP_BOUND] broker operation={} consumer={} result=error code={}",
                    operation,
                    consumer.map_or("none", Consumer::name),
                    error.code(),
                );
            }
        }
        result
    }

    pub fn status(&self) -> ProcessingStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    pub(crate) fn storage_keys_available(&self) -> bool {
        self.available() && self.supported_storage_keys.load(Ordering::Acquire)
    }

    pub(crate) fn supports(&self, consumer: Consumer) -> bool {
        self.available() && self.supported_consumers.load(Ordering::Acquire) & consumer.bit() != 0
    }

    pub(crate) fn storage_key_request(&self, request: Request) -> protocol::Result<Response> {
        if !matches!(
            request,
            Request::RegisterStorageKey { .. } | Request::AcquireStorageKey { .. }
        ) {
            return Err(BrokerError::InvalidRequest);
        }
        if let Some(error) = *self
            .fatal_broker_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Err(error);
        }
        if !self.available() {
            return Err(BrokerError::Disabled);
        }
        if !self.supported_storage_keys.load(Ordering::Acquire) {
            return Err(BrokerError::VersionMismatch);
        }
        self.call_broker_logged(request, None)
    }

    pub(crate) fn quarantine_broker(&self, error: BrokerError) {
        *self
            .fatal_broker_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(error);
        self.available.store(false, Ordering::Release);
        self.supported_storage_keys.store(false, Ordering::Release);
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.installed = true;
        status.available = false;
        status.reason = Some(error.to_string());
    }

    pub(crate) fn broker_quarantined(&self) -> bool {
        self.fatal_broker_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn refresh(&self) -> Result<(), String> {
        if let Some(error) = *self
            .fatal_broker_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Err(error.to_string());
        }
        let supported = self.broker.supported();
        let installed = match self.broker.installed() {
            Ok(value) => value,
            Err(error) => {
                self.available.store(false, Ordering::Release);
                let mut status = self.status.lock().map_err(|_| "staging lock poisoned")?;
                status.installed = true;
                status.available = false;
                status.reason = Some(error.to_string());
                return Err(error.to_string());
            }
        };
        if !installed || !supported {
            self.available.store(false, Ordering::Release);
            let mut status = self.status.lock().map_err(|_| "staging lock poisoned")?;
            status.installed = installed;
            status.supported = supported;
            status.enabled = false;
            status.available = false;
            status.active_tasks = 0;
            status.active_bytes = 0;
            status.reason = Some(
                if supported {
                    "not_installed"
                } else {
                    "development_build"
                }
                .into(),
            );
            return Ok(());
        }
        let result = (|| -> protocol::Result<BrokerStatus> {
            let Response::Status(status) = self.call_broker_logged(Request::Status {}, None)?
            else {
                return Err(BrokerError::Integrity);
            };
            let dataset = self
                .with_store(|s| Ok(s.dataset_id.clone()))
                .map_err(|_| BrokerError::Storage)?;
            if status.dataset_id.as_deref() != Some(&dataset) {
                self.call_broker_logged(
                    Request::AttachDataset {
                        dataset_id: dataset,
                    },
                    None,
                )?;
            }
            Ok(status)
        })();
        match result {
            Ok(broker) => {
                let fault = self
                    .fatal_broker_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(error) = *fault {
                    return Err(error.to_string());
                }
                self.supported_storage_keys
                    .store(broker.supported_storage_keys, Ordering::Release);
                self.supported_task_revisions
                    .store(broker.supported_task_revisions, Ordering::Release);
                self.supported_consumers.store(
                    broker.supported_consumers & Consumer::ALL_MASK,
                    Ordering::Release,
                );
                if broker.enabled {
                    self.disable_confirmed.store(false, Ordering::Release);
                }
                self.available.store(broker.enabled, Ordering::Release);
                let waiting = self
                    .with_store(|s| {
                        s.connection
                            .query_row(
                                "SELECT COUNT(*) FROM staged_work INDEXED BY staged_work_waiting_retry WHERE state='waiting_for_auth'",
                                [],
                                |r| r.get::<_, i64>(0),
                            )
                            .map(|v| v as u64)
                            .map_err(|e| e.to_string())
                    })
                    .unwrap_or(0);
                *self.status.lock().map_err(|_| "staging lock poisoned")? = ProcessingStatus {
                    installed: true,
                    supported,
                    enabled: broker.enabled,
                    available: broker.enabled,
                    reason: if broker.enabled {
                        None
                    } else {
                        Some("disabled".into())
                    },
                    limits: broker.limits,
                    active_tasks: broker.active_tasks,
                    active_bytes: broker.active_bytes,
                    waiting_for_unlock: waiting,
                };
                Ok(())
            }
            Err(error) => {
                self.available.store(false, Ordering::Release);
                let mut status = self.status.lock().map_err(|_| "staging lock poisoned")?;
                status.installed = true;
                status.available = false;
                status.reason = Some(error.to_string());
                Err(error.to_string())
            }
        }
    }

    pub fn set_policy(&self, enabled: bool, limits: Limits) -> Result<(), String> {
        limits.validate().map_err(|e| e.to_string())?;
        if !enabled {
            self.available.store(false, Ordering::Release);
        }
        self.disable_confirmed.store(false, Ordering::Release);
        self.call_broker_logged(Request::SetPolicy { enabled, limits }, None)
            .map_err(|e| e.to_string())?;
        if !enabled {
            self.issued
                .lock()
                .map_err(|_| "staging lock poisoned")?
                .clear();
            self.with_store(|s| {
                let tx = s.connection.unchecked_transaction().map_err(|e| e.to_string())?;
                tx.execute_batch("UPDATE staged_work SET state='waiting_for_auth',lease_id=NULL
                        WHERE state!='completed' AND (state!='waiting_for_auth' OR lease_id IS NOT NULL);
                    UPDATE staged_inputs SET payload=NULL,state='retired' WHERE state!='retired' OR payload IS NOT NULL;
                    DELETE FROM recap_objects;").map_err(|e|e.to_string())?;
                tx.commit().map_err(|e| e.to_string())?;
                journal::trim_after_revocation(&s.connection);
                Ok(())
            })?;
        }
        self.refresh()?;
        if enabled {
            self.make_local_room(0)?;
        } else if !self.available() {
            self.disable_confirmed.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn disable_if_installed(&self) -> Result<(), String> {
        self.available.store(false, Ordering::Release);
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .clear();
        if self.broker.supported() && self.broker.installed().map_err(|e| e.to_string())? {
            let Response::Status(status) = self
                .call_broker_logged(Request::Status {}, None)
                .map_err(|e| e.to_string())?
            else {
                return Err(BrokerError::Integrity.to_string());
            };
            // The first disable clears even interrupted local prepares. Once
            // both sides are empty a periodic check must not revisit tombstones.
            if self.disable_confirmed.load(Ordering::Acquire)
                && !status.enabled
                && status.active_tasks == 0
                && status.active_bytes == 0
                && self.with_store(Store::drained).unwrap_or(false)
            {
                let mut cached = self.status.lock().map_err(|_| "staging lock poisoned")?;
                if cached.installed && cached.reason.as_deref() == Some("disabled") {
                    cached.limits = status.limits;
                    return Ok(());
                }
            }
            self.set_policy(false, status.limits)?;
        }
        Ok(())
    }

    pub fn retire_dataset(&self) -> Result<(), String> {
        self.available.store(false, Ordering::Release);
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .clear();
        // The protected inbox survives archive replacement, directory switches
        // and lost local staging. The service drains it before any new grant.
        self.broker
            .persist_revocation(carbonpaper_app_bound::revocation::Revocation::RetireOwner)
            .map_err(|e| e.to_string())?;
        self.discard_revoked_inputs()
    }

    pub(crate) fn persist_screenshot_revocations(
        &self,
        dataset_id: &str,
        ids: &[i64],
    ) -> Result<(), String> {
        for screenshot_ids in ids.chunks(128) {
            self.broker
                .persist_revocation(carbonpaper_app_bound::revocation::Revocation::Screenshots {
                    dataset_id: dataset_id.into(),
                    screenshot_ids: screenshot_ids.to_vec(),
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn invalidate_screenshot_receipts(&self, ids: &[i64]) {
        self.issued
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, receipt| !ids.contains(&receipt.receipt.screenshot_id));
    }

    pub fn stage(
        &self,
        screenshot_id: i64,
        input: ProcessingInput,
        consumers: u8,
    ) -> Result<bool, String> {
        let _capture = self
            .capture_lock
            .lock()
            .map_err(|_| "staging lock poisoned")?;
        if consumers & !Consumer::ALL_MASK != 0 {
            return Err(BrokerError::InvalidRequest.to_string());
        }
        let consumers = consumers & self.supported_consumers.load(Ordering::Acquire);
        if !self.available() || consumers == 0 {
            return Ok(false);
        }
        let (dataset, generation) =
            self.with_store(|s| Ok((s.dataset_id.clone(), s.generation)))?;
        let source_revision = if self.supported_task_revisions.load(Ordering::Acquire) {
            input.source_revision
        } else {
            0
        };
        let bytes = payload::encode_input(input)?;
        self.make_local_room(bytes.len() as u64 + 28)?;
        let Response::Prepared(prepared) = self
            .call_broker_logged(
                Request::PrepareTask {
                    dataset_id: dataset.clone(),
                    screenshot_id,
                    source_revision,
                    consumers,
                    payload_bytes: bytes.len() as u64 + 28,
                },
                None,
            )
            .map_err(|e| e.to_string())?
        else {
            return Err(BrokerError::Integrity.to_string());
        };
        if prepared.task.dataset_id != dataset
            || prepared.task.screenshot_id != screenshot_id
            || prepared.task.source_revision != source_revision
        {
            return Err(BrokerError::Integrity.to_string());
        }
        let encrypted = crypto::encrypt_input(&prepared.key, &prepared.task, &bytes)
            .map_err(|e| e.to_string())?;
        let digest = crypto::digest(&encrypted);
        let binding = serde_json::to_string(&prepared.task).map_err(|e| e.to_string())?;
        let stored=self.with_store(|s| {
            if s.generation!=generation || s.dataset_id!=dataset { return Err("staging dataset changed".into()); }
            let tx=s.connection.unchecked_transaction().map_err(|e|e.to_string())?;
            tx.execute("DELETE FROM staged_inputs WHERE dataset_id=?1 AND screenshot_id=?2",params![dataset,screenshot_id]).map_err(|e|e.to_string())?;
            tx.execute("INSERT INTO staged_inputs(task_id,dataset_id,screenshot_id,binding,payload,digest,expires,state,created)
                VALUES(?1,?2,?3,?4,?5,?6,?7,'staged',?8)",params![prepared.task.task_id,dataset,screenshot_id,binding,encrypted,digest,prepared.task.expires_at,protocol::now_secs()]).map_err(|e|e.to_string())?;
            for consumer in Consumer::ALL { if consumers&consumer.bit()!=0 {
                tx.execute("INSERT INTO staged_work(task_id,consumer) VALUES(?1,?2)",params![prepared.task.task_id,consumer.bit()]).map_err(|e|e.to_string())?;
            }}
            tx.commit().map_err(|e|e.to_string())
        });
        if let Err(error) = stored {
            let _ = self.call_broker_logged(
                Request::RevokeTask {
                    task_id: prepared.task.task_id,
                },
                None,
            );
            return Err(error);
        }
        // A durable prepare can be activated again after an interrupted reply.
        // Keep it owned by staging so the legacy queue does not duplicate work.
        self.invalidate_screenshot_receipts(&[screenshot_id]);
        let _ = self.activate(&prepared.task.task_id, &digest);
        Ok(true)
    }

    fn make_local_room(&self, incoming: u64) -> Result<(), String> {
        let capacity = self.status().limits.capacity_bytes;
        loop {
            let usage = self.with_store(Store::payload_bytes)?;
            if usage.saturating_add(incoming) <= capacity {
                return Ok(());
            }
            let _ = self.make_recap_room(incoming)?;
            let after = self.with_store(Store::payload_bytes)?;
            if after.saturating_add(incoming) <= capacity {
                return Ok(());
            }
            let tasks = self.with_store(|s| {
                let mut stmt = s
                    .connection
                    .prepare(store::PAYLOAD_TASKS_SQL)
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                    })
                    .map_err(|e| e.to_string())?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| e.to_string())
            })?;
            if tasks.is_empty() {
                return Err(BrokerError::LimitExceeded.to_string());
            }
            let mut remaining = after.saturating_add(incoming);
            let mut revoke = Vec::new();
            for (id, bytes) in tasks {
                if remaining <= capacity {
                    break;
                }
                remaining = remaining.saturating_sub(bytes);
                revoke.push(id);
            }
            self.retire_tasks(&revoke)?;
        }
    }

    fn activate(&self, id: &str, digest: &str) -> Result<(), String> {
        self.call_broker_logged(
            Request::ActivateTask {
                task_id: id.into(),
                ciphertext_digest: digest.into(),
            },
            None,
        )
        .map_err(|e| e.to_string())?;
        self.with_store(|s| {
            s.connection
                .execute(
                    "UPDATE staged_inputs SET state='active' WHERE task_id=?1 AND state IN ('staged','preparing')",
                    [id],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    pub fn has_ready(&self, consumer: Consumer) -> bool {
        self.supports(consumer)
            && self
                .with_store(|s| {
                    s.connection
                        .query_row(
                            store::HAS_READY_SQL,
                            params![consumer.bit(), protocol::now_secs()],
                            |r| r.get(0),
                        )
                        .map_err(|e| e.to_string())
                })
                .unwrap_or(false)
    }

    pub fn owns_screenshot(&self, id: i64, consumer: Consumer) -> bool {
        self.supports(consumer) && self.with_store(|s|s.connection.query_row("SELECT EXISTS(SELECT 1 FROM staged_inputs i JOIN staged_work w USING(task_id)
            WHERE i.dataset_id=?3 AND i.screenshot_id=?1 AND w.consumer=?2 AND w.state IN ('pending','processing') AND i.state IN ('active','staged','preparing'))",
            params![id,consumer.bit(),s.dataset_id],|r|r.get(0)).map_err(|e|e.to_string())).unwrap_or(false)
    }

    /// Metadata only. Selected rows still require AcquireTask and binding checks.
    pub(crate) fn ready_screenshot_page(
        &self,
        consumer: Consumer,
        after: i64,
        limit: i64,
    ) -> Result<Vec<i64>, String> {
        if !self.supports(consumer) {
            return Ok(Vec::new());
        }
        self.with_store(|s| {
            let now = protocol::now_secs();
            // Avoid walking other consumers' entire screenshot-ordered queue
            // when this consumer has no due work.
            if after == 0
                && !s
                    .connection
                    .query_row(store::HAS_READY_SQL, params![consumer.bit(), now], |r| {
                        r.get::<_, bool>(0)
                    })
                    .map_err(|e| e.to_string())?
            {
                return Ok(Vec::new());
            }
            let mut stmt = s
                .connection
                .prepare(store::READY_SCREENSHOT_PAGE_SQL)
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![consumer.bit(), now, after, limit], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())
        })
    }

    pub(crate) fn has_owned_screenshot(&self, consumer: Consumer) -> Result<bool, String> {
        if !self.supports(consumer) {
            return Ok(false);
        }
        self.with_store(|s| {
            s.connection
                .query_row(
                    &format!("SELECT EXISTS({})", store::OWNED_SCREENSHOTS_SQL),
                    [consumer.bit()],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())
        })
    }

    pub(crate) fn owned_screenshot_ids(
        &self,
        consumer: Consumer,
    ) -> Result<std::collections::HashSet<i64>, String> {
        if !self.supports(consumer) {
            return Ok(Default::default());
        }
        self.with_store(|s| {
            let mut stmt = s
                .connection
                .prepare(store::OWNED_SCREENSHOTS_SQL)
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([consumer.bit()], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<_>>()
                .map_err(|e| e.to_string())
        })
    }

    pub(crate) fn classification_in_flight(&self) -> bool {
        self.with_store(|s|s.connection.query_row("SELECT EXISTS(SELECT 1 FROM staged_work WHERE consumer=1 AND state='processing' AND deadline>?1)",
            [protocol::now_secs()],|r|r.get(0)).map_err(|e|e.to_string())).unwrap_or(true)
    }

    pub fn claim(
        &self,
        storage: &StorageState,
        consumer: Consumer,
    ) -> Result<Option<StagedWork>, String> {
        self.claim_selected(storage, consumer, None)
    }

    pub(crate) fn claim_screenshot(
        &self,
        storage: &StorageState,
        consumer: Consumer,
        screenshot_id: i64,
    ) -> Result<Option<StagedWork>, String> {
        self.claim_selected(storage, consumer, Some(screenshot_id))
    }

    fn claim_selected(
        &self,
        storage: &StorageState,
        consumer: Consumer,
        screenshot_id: Option<i64>,
    ) -> Result<Option<StagedWork>, String> {
        if !self.supports(consumer) {
            return Ok(None);
        }
        // Drain deletion intent before any key request, including after a crash.
        storage.finish_staged_deletions()?;
        for _ in 0..8 {
            let (row, dataset, generation) = self.with_store(|s| {
                let now = protocol::now_secs();
                let limit = protocol::MAX_INPUT_BYTES as i64 + 28;
                let bit = consumer.bit();
                let args = params![bit, now, limit, screenshot_id, s.dataset_id];
                let (sql, args) = if screenshot_id.is_some() {
                    (store::CLAIM_SCREENSHOT_SQL, args)
                } else {
                    (store::CLAIM_INPUT_SQL, &args[..3])
                };
                let row = s
                    .connection
                    .query_row(sql, args, |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<Vec<u8>>>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })
                    .optional()
                    .map_err(|e| e.to_string())?;
                Ok((row, s.dataset_id.clone(), s.generation))
            })?;
            let Some((id, binding, encrypted, digest, screenshot_id)) = row else {
                return Ok(None);
            };
            let local = serde_json::from_str::<TaskBinding>(&binding).ok();
            let valid = local.as_ref().is_some_and(|binding| {
                binding.task_id == id
                    && protocol::valid_id(&id)
                    && binding.dataset_id == dataset
                    && binding.screenshot_id == screenshot_id
                    && binding.input_version == protocol::INPUT_VERSION
                    && binding.consumers & consumer.bit() != 0
                    && encrypted
                        .as_ref()
                        .is_some_and(|bytes| bytes.len() as u64 == binding.payload_bytes)
                    && protocol::valid_id(&digest)
            });
            if !valid
                || generation != storage.db_generation()
                || !storage.staged_screenshot_active(screenshot_id)?
            {
                self.retire_task(&id)?;
                continue;
            }
            let local = local.unwrap();
            let encrypted = encrypted.unwrap();
            if crypto::digest(&encrypted) != digest {
                self.retire_task(&id)?;
                continue;
            }
            let lease = match self.call_broker_logged(
                Request::AcquireTask {
                    task_id: id.clone(),
                    consumer,
                    ciphertext_digest: digest,
                },
                Some(consumer),
            ) {
                Ok(Response::Lease(lease)) => lease,
                Err(error) => {
                    self.defer_broker_error(&id, consumer, error)?;
                    continue;
                }
                _ => return Err(BrokerError::Integrity.to_string()),
            };
            let decoded = (|| {
                if local != lease.task
                    || consumer != lease.consumer
                    || !protocol::valid_id(&lease.lease_id)
                    || lease.deadline <= protocol::now_secs()
                {
                    return Err(BrokerError::Integrity);
                }
                let bytes = crypto::decrypt_input(&lease.key, &lease.task, &encrypted)?;
                let input = payload::decode_input(&bytes)?;
                if lease.task.source_revision != 0
                    && lease.task.source_revision != input.source_revision
                {
                    return Err(BrokerError::Integrity);
                }
                Ok(input)
            })();
            let input = match decoded {
                Ok(input) => input,
                Err(_) => {
                    let _ = self.broker.call(Request::ReleaseLease {
                        task_id: id.clone(),
                        consumer,
                        lease_id: lease.lease_id.clone(),
                    });
                    self.retire_task(&id)?;
                    continue;
                }
            };
            let receipt = TaskReceipt {
                task_id: id.clone(),
                dataset_id: lease.task.dataset_id.clone(),
                screenshot_id: lease.task.screenshot_id,
                consumer,
                lease_id: lease.lease_id.clone(),
                db_generation: generation,
                source_revision: input.source_revision,
            };
            let claimed = (|| {
                if !storage.staged_source_is_current(&receipt)? {
                    return Err("staged source changed".into());
                }
                self.with_store(|s| {
            if s.generation!=generation || s.dataset_id!=receipt.dataset_id { return Err("staging dataset changed".into()); }
            let changed=s.connection.execute("UPDATE staged_work SET state='processing',lease_id=?3,deadline=?4 WHERE task_id=?1 AND consumer=?2 AND state='pending'
                AND EXISTS(SELECT 1 FROM staged_inputs INDEXED BY staged_inputs_live_ready
                           WHERE task_id=?1 AND state!='retired' AND state='active')",
                params![id,consumer.bit(),lease.lease_id,lease.deadline]).map_err(|e|e.to_string())?;
            if changed!=1 { return Err("staging claim lost".into()); } Ok(())
        })?;
                let mut issued = self.issued.lock().map_err(|_| "staging lock poisoned")?;
                issued.retain(|_, value| value.deadline > protocol::now_secs());
                if issued.len() >= 128 {
                    return Err("too many staged leases".into());
                }
                issued.insert(
                    receipt.lease_id.clone(),
                    IssuedReceipt {
                        receipt: receipt.clone(),
                        deadline: lease.deadline,
                        max_deadline: protocol::now_secs() + 15 * 60,
                    },
                );
                Ok::<(), String>(())
            })();
            if claimed.is_err() {
                let _ = self.broker.call(Request::ReleaseLease {
                    task_id: id.clone(),
                    consumer,
                    lease_id: lease.lease_id.clone(),
                });
                self.retire_task(&id)?;
                continue;
            }
            // TaskKey is erased here; only this one task's input reaches inference.
            return Ok(Some(StagedWork { input, receipt }));
        }
        Ok(None)
    }

    fn defer_broker_error(
        &self,
        id: &str,
        consumer: Consumer,
        error: BrokerError,
    ) -> Result<(), String> {
        if error == BrokerError::Protection {
            let exhausted = self.with_store(|s| {
                let attempts: i64 = s.connection.query_row(
                    "SELECT attempts FROM staged_work WHERE task_id=?1 AND consumer=?2",
                    params![id, consumer.bit()], |row| row.get(0)).map_err(|e| e.to_string())?;
                let attempts = attempts.saturating_add(1).min(MAX_ATTEMPTS);
                let exhausted = attempts >= MAX_ATTEMPTS;
                // Relinquish local ownership before trying the broker cleanup.
                // An outage during abandonment cannot keep archive work blocked.
                s.connection.execute("UPDATE staged_work SET state=?3,attempts=?4,lease_id=NULL,deadline=0,next_attempt=?5,error_code=?6
                    WHERE task_id=?1 AND consumer=?2 AND state!='completed'",
                    params![id, consumer.bit(), if exhausted { "waiting_for_auth" } else { "pending" }, attempts,
                        protocol::now_secs() + 30 * (1i64 << attempts.min(5)),
                        if exhausted { ABANDON_PROTECTION_PENDING } else { "app_bound_protection_failure" }])
                    .map_err(|e| e.to_string())?;
                Ok(exhausted)
            })?;
            if exhausted {
                let _ = self.abandon_protection_failure(id, consumer)?;
            }
            return Ok(());
        }
        if error == BrokerError::Retired {
            if let Ok(Response::TaskState(state)) =
                self.call_broker_logged(Request::InspectTask { task_id: id.into() }, Some(consumer))
            {
                let terminal = state.retired
                    || (state.finished_consumers | state.abandoned_consumers) & consumer.bit() != 0;
                self.apply_task_state(id, &state)?;
                if terminal {
                    return Ok(());
                }
            }
        }
        let terminal = matches!(
            error,
            BrokerError::Retired
                | BrokerError::DatasetMismatch
                | BrokerError::Integrity
                | BrokerError::Disabled
        );
        self.with_store(|s| {
            s.connection.execute("UPDATE staged_work SET state=?3,next_attempt=?4,error_code=?5 WHERE task_id=?1 AND consumer=?2",
                params![id,consumer.bit(),if terminal { "waiting_for_auth" } else { "pending" },protocol::now_secs()+30,error.to_string()]).map_err(|e|e.to_string())?;
            Ok(())
        })?;
        if terminal {
            self.retire_task(id)?;
        }
        Ok(())
    }

    fn abandon_protection_failure(&self, id: &str, consumer: Consumer) -> Result<bool, String> {
        let result = self.call_broker_logged(
            Request::AbandonConsumer {
                task_id: id.into(),
                consumer,
            },
            Some(consumer),
        );
        let acknowledged = matches!(
            result,
            Ok(Response::Ok) | Err(BrokerError::Retired | BrokerError::DatasetMismatch)
        );
        self.with_store(|s| {
            s.connection
                .execute(
                    "UPDATE staged_work SET next_attempt=?3,error_code=?4
                WHERE task_id=?1 AND consumer=?2 AND state='waiting_for_auth' AND error_code=?5",
                    params![
                        id,
                        consumer.bit(),
                        protocol::now_secs() + 30,
                        if acknowledged {
                            "app_bound_protection_failure"
                        } else {
                            ABANDON_PROTECTION_PENDING
                        },
                        ABANDON_PROTECTION_PENDING
                    ],
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        })?;
        Ok(acknowledged)
    }

    fn reconcile_protection_failures(&self) -> Result<(), String> {
        let pending = self.with_store(|s| {
            let mut statement = s
                .connection
                .prepare(
                    "SELECT task_id,consumer FROM staged_work
                WHERE state='waiting_for_auth' AND error_code=?1 AND next_attempt<=?2
                ORDER BY next_attempt,task_id LIMIT 32",
                )
                .map_err(|e| e.to_string())?;
            let rows = statement
                .query_map(
                    params![ABANDON_PROTECTION_PENDING, protocol::now_secs()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, u8>(1)?)),
                )
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())
        })?;
        for (id, bit) in pending {
            let Some(consumer) = Consumer::ALL
                .into_iter()
                .find(|consumer| consumer.bit() == bit)
            else {
                continue;
            };
            if !self.abandon_protection_failure(&id, consumer)? {
                break;
            }
        }
        Ok(())
    }

    pub fn release(&self, receipt: &TaskReceipt, failed: bool) -> Result<(), String> {
        self.release_after(receipt, failed, 5)
    }

    pub(crate) fn release_after(
        &self,
        receipt: &TaskReceipt,
        failed: bool,
        delay_secs: i64,
    ) -> Result<(), String> {
        self.check_receipt(receipt)?;
        let exhausted=self.with_store(|s|s.connection.query_row("SELECT attempts FROM staged_work WHERE task_id=?1 AND consumer=?2 AND lease_id=?3",
            params![receipt.task_id,receipt.consumer.bit(),receipt.lease_id],|r|r.get::<_,i64>(0)).map(|attempts|attempts+i64::from(failed)>=MAX_ATTEMPTS).map_err(|e|e.to_string()))?;
        if exhausted {
            self.call_broker_logged(
                Request::AbandonConsumer {
                    task_id: receipt.task_id.clone(),
                    consumer: receipt.consumer,
                },
                Some(receipt.consumer),
            )
            .map_err(|e| e.to_string())?;
        }
        let _ = self.broker.call(Request::ReleaseLease {
            task_id: receipt.task_id.clone(),
            consumer: receipt.consumer,
            lease_id: receipt.lease_id.clone(),
        });
        self.with_store(|s| {
            let attempts:i64=s.connection.query_row("SELECT attempts FROM staged_work WHERE task_id=?1 AND consumer=?2",
                params![receipt.task_id,receipt.consumer.bit()],|r|r.get(0)).map_err(|e|e.to_string())?;
            let attempts=attempts+i64::from(failed);
            s.connection.execute("UPDATE staged_work SET state=?4,lease_id=NULL,attempts=?5,next_attempt=?6,error_code=?7
                WHERE task_id=?1 AND consumer=?2 AND lease_id=?3",params![receipt.task_id,receipt.consumer.bit(),receipt.lease_id,
                if attempts>=MAX_ATTEMPTS { "waiting_for_auth" } else { "pending" },attempts,
                protocol::now_secs()+if failed { 60*(1i64<<attempts.min(6)) } else { delay_secs },if failed { "processing_failed" } else { "deferred" }]).map_err(|e|e.to_string())?;
            Ok(())
        })?;
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .remove(&receipt.lease_id);
        Ok(())
    }

    pub fn check_receipt(&self, receipt: &TaskReceipt) -> TaskResult<()> {
        if !self.available() {
            return Err(BrokerError::Disabled.into());
        }
        {
            let issued = self.issued.lock().map_err(|_| "staging lock poisoned")?;
            let Some(original) = issued.get(&receipt.lease_id) else {
                return Err(BrokerError::LeaseExpired.into());
            };
            if original.receipt != *receipt {
                return Err(BrokerError::AccessDenied.into());
            }
            if original.deadline <= protocol::now_secs() {
                return Err(BrokerError::LeaseExpired.into());
            }
        }
        let (same_generation, valid) = self.with_store(|s| {
            let same_generation =
                s.generation == receipt.db_generation && s.dataset_id == receipt.dataset_id;
            let valid = s
                .connection
                .query_row(
                    store::VALID_RECEIPT_SQL,
                    params![
                        receipt.task_id,
                        receipt.consumer.bit(),
                        receipt.lease_id,
                        protocol::now_secs()
                    ],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|e| e.to_string())?;
            Ok((same_generation, valid))
        })?;
        if !same_generation {
            return Err(TaskError::Paused("staging_generation_changed"));
        }
        if !valid {
            return Err(BrokerError::LeaseExpired.into());
        }
        Ok(())
    }

    fn renew_live_leases(&self) -> Result<(), String> {
        let now = protocol::now_secs();
        let renew = self
            .issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .values()
            .filter(|v| v.deadline > now && v.deadline <= now + 60 && now < v.max_deadline)
            .map(|v| (v.receipt.clone(), v.max_deadline))
            .collect::<Vec<_>>();
        for (receipt, maximum) in renew {
            match self.broker.call(Request::RenewLease {
                task_id: receipt.task_id.clone(),
                consumer: receipt.consumer,
                lease_id: receipt.lease_id.clone(),
            }) {
                Ok(Response::Deadline(deadline)) => {
                    let deadline = deadline.min(maximum);
                    self.with_store(|s|s.connection.execute("UPDATE staged_work SET deadline=?4 WHERE task_id=?1 AND consumer=?2 AND lease_id=?3 AND state='processing' AND deadline!=?4",
                        params![receipt.task_id,receipt.consumer.bit(),receipt.lease_id,deadline]).map(|_|()).map_err(|e|e.to_string()))?;
                    if let Some(issued) = self
                        .issued
                        .lock()
                        .map_err(|_| "staging lock poisoned")?
                        .get_mut(&receipt.lease_id)
                    {
                        issued.deadline = deadline;
                    }
                }
                Err(
                    BrokerError::LeaseExpired | BrokerError::Retired | BrokerError::DatasetMismatch,
                ) => {
                    self.issued
                        .lock()
                        .map_err(|_| "staging lock poisoned")?
                        .remove(&receipt.lease_id);
                }
                Err(error) => return Err(error.to_string()),
                _ => return Err(BrokerError::Integrity.to_string()),
            }
        }
        Ok(())
    }

    pub fn discard_revoked_inputs(&self) -> Result<(), String> {
        self.available.store(false, Ordering::Release);
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .clear();
        if self.initialized() {
            self.with_store(|s| {
                s.connection
                    .execute_batch("DELETE FROM staged_inputs; DELETE FROM recap_objects; PRAGMA auto_vacuum=INCREMENTAL; VACUUM;")
                    .map_err(|e| e.to_string())?;
                journal::trim_after_revocation(&s.connection);
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn finish(&self, storage: &StorageState, receipt: &TaskReceipt) -> Result<(), String> {
        // The archive receipt is already durable. It is authoritative for retry
        // intent, but only the broker decides whether a key remains available.
        self.call_broker_logged(
            Request::FinishConsumer {
                task_id: receipt.task_id.clone(),
                consumer: receipt.consumer,
                lease_id: receipt.lease_id.clone(),
            },
            Some(receipt.consumer),
        )
        .map_err(|e| e.to_string())?;
        self.with_store(|s| {
            let tx = s.connection.unchecked_transaction().map_err(|e| e.to_string())?;
            tx.execute("UPDATE staged_work SET state='completed',lease_id=NULL WHERE task_id=?1 AND consumer=?2
                AND (state!='completed' OR lease_id IS NOT NULL)",
                params![receipt.task_id,receipt.consumer.bit()]).map_err(|e|e.to_string())?;
            // Most acknowledgements still have another consumer. Inspect
            // only the work rows before touching the encrypted input.
            let done: bool = tx.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM staged_work WHERE task_id=?1
                 AND state NOT IN ('completed','waiting_for_auth'))",
                [&receipt.task_id],
                |r| r.get(0),
            ).map_err(|e| e.to_string())?;
            if done {
                store::retire_input(&tx, &receipt.task_id).map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())
        })?;
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .remove(&receipt.lease_id);
        storage.clear_staged_receipt(receipt)
    }

    pub fn retire_task(&self, id: &str) -> Result<(), String> {
        self.retire_tasks(&[id.into()])
    }

    fn retire_tasks(&self, ids: &[String]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .retain(|_, value| !ids.contains(&value.receipt.task_id));
        self.with_store(|s| {
            let tx = s.connection.unchecked_transaction().map_err(|e| e.to_string())?;
            for id in ids {
                tx.execute(
                        "UPDATE staged_inputs SET state='revoke_pending' WHERE task_id=?1 AND state!='revoke_pending'",
                        [id],
                    )
                    .map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())
        })?;
        for chunk in ids.chunks(128) {
            let valid = chunk
                .iter()
                .filter(|id| protocol::valid_id(id))
                .cloned()
                .collect::<Vec<_>>();
            if !valid.is_empty() {
                self.call_broker_logged(Request::RevokeTasks { task_ids: valid }, None)
                    .map_err(|e| e.to_string())?;
            }
            self.with_store(|s| {
                let tx=s.connection.unchecked_transaction().map_err(|e|e.to_string())?;
                for id in chunk {
                    tx.execute("UPDATE staged_inputs SET state='retired',payload=NULL WHERE task_id=?1",[id]).map_err(|e|e.to_string())?;
                    tx.execute("UPDATE staged_work SET state='waiting_for_auth',lease_id=NULL WHERE task_id=?1 AND state!='completed'",[id]).map_err(|e|e.to_string())?;
                }
                tx.commit().map_err(|e|e.to_string())
            })?;
        }
        Ok(())
    }

    fn apply_task_state(&self, id: &str, state: &protocol::TaskState) -> Result<(), String> {
        self.with_store(|s| {
            let tx=s.connection.unchecked_transaction().map_err(|e|e.to_string())?;
            for consumer in Consumer::ALL {
                let next=if state.finished_consumers&consumer.bit()!=0 { Some("completed") }
                    else if state.retired || state.abandoned_consumers&consumer.bit()!=0 { Some("waiting_for_auth") } else { None };
                if let Some(next)=next {
                    tx.execute("UPDATE staged_work SET state=?3,lease_id=NULL WHERE task_id=?1 AND consumer=?2 AND state!='completed'
                        AND (state!=?3 OR lease_id IS NOT NULL)",
                        params![id,consumer.bit(),next]).map_err(|e|e.to_string())?;
                }
            }
            tx.execute(store::SHORTEN_EXPIRY_SQL, params![id,state.expires_at]).map_err(|e|e.to_string())?;
            if state.retired {
                store::retire_input(&tx, id).map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e|e.to_string())
        })?;
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .retain(|_, value| {
                value.receipt.task_id != id
                    || (!state.retired
                        && (state.finished_consumers | state.abandoned_consumers)
                            & value.receipt.consumer.bit()
                            == 0)
            });
        Ok(())
    }

    pub fn revoke_screenshots(&self, ids: &[i64]) -> Result<(), String> {
        if !self.initialized() || ids.is_empty() {
            return Ok(());
        }
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .retain(|_, value| !ids.contains(&value.receipt.screenshot_id));
        if self.broker.supported() && self.broker.installed().map_err(|e| e.to_string())? {
            let dataset = self.with_store(|s| Ok(s.dataset_id.clone()))?;
            for chunk in ids.chunks(128) {
                self.call_broker_logged(
                    Request::RevokeScreenshots {
                        dataset_id: dataset.clone(),
                        screenshot_ids: chunk.to_vec(),
                    },
                    None,
                )
                .map_err(|e| e.to_string())?;
            }
        }
        let tasks=self.with_store(|s| {
            let placeholders=ids.iter().map(|_|"?").collect::<Vec<_>>().join(",");
            let mut stmt=s.connection.prepare(&format!("SELECT task_id FROM staged_inputs WHERE dataset_id=? AND state!='retired' AND screenshot_id IN ({placeholders})")).map_err(|e|e.to_string())?;
            let args=std::iter::once(&s.dataset_id as &dyn rusqlite::ToSql).chain(ids.iter().map(|id|id as &dyn rusqlite::ToSql));
            let rows=stmt.query_map(rusqlite::params_from_iter(args),|r|r.get::<_,String>(0)).map_err(|e|e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e|e.to_string())
        })?;
        // Service revocation above already covered tasks absent from this DB.
        self.with_store(|s| {
            if tasks.is_empty() {
                return Ok(());
            }
            let tx=s.connection.unchecked_transaction().map_err(|e|e.to_string())?;
            for id in tasks {
                tx.execute("UPDATE staged_inputs SET state='retired',payload=NULL WHERE task_id=?1",[&id]).map_err(|e|e.to_string())?;
                tx.execute("UPDATE staged_work SET state='waiting_for_auth',lease_id=NULL WHERE task_id=?1 AND state!='completed'",[&id]).map_err(|e|e.to_string())?;
            }
            tx.commit().map_err(|e|e.to_string())?;
            journal::trim_after_revocation(&s.connection);
            Ok(())
        })
    }

    pub fn reconcile(&self, storage: &StorageState) -> Result<u64, String> {
        if !self.available() {
            self.reclaim_local_pages()?;
            return Ok(0);
        }
        let mut processed = 0u64;
        storage.finish_staged_deletions()?;
        self.reconcile_protection_failures()?;
        self.reconcile_recap()?;
        self.renew_live_leases()?;
        let preparing = self.with_store(|s| {
            let mut stmt = s
                .connection
                .prepare(store::PREPARING_INPUTS_SQL)
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())
        })?;
        for (id, digest) in preparing {
            // Temporary transport failure must not discard an intact prepare.
            if let Err(error) = self.activate(&id, &digest) {
                if error == BrokerError::Unavailable.to_string() {
                    return Err(error);
                }
                if error != BrokerError::Busy.to_string() {
                    self.retire_task(&id)?;
                }
            }
        }
        for receipt in storage.pending_staged_receipts()? {
            if self.finish(storage, &receipt).is_ok() {
                if receipt.consumer == Consumer::Classification {
                    crate::background_activity::classification_acknowledged(1);
                }
                processed = processed.saturating_add(1);
                continue;
            }
            match self.broker.call(Request::InspectTask {
                task_id: receipt.task_id.clone(),
            }) {
                Ok(Response::TaskState(state)) => {
                    self.apply_task_state(&receipt.task_id, &state)?;
                    if state.retired
                        || (state.finished_consumers | state.abandoned_consumers)
                            & receipt.consumer.bit()
                            != 0
                    {
                        storage.clear_staged_receipt(&receipt)?;
                        if receipt.consumer == Consumer::Classification {
                            crate::background_activity::classification_acknowledged(1);
                        }
                        processed = processed.saturating_add(1);
                        continue;
                    }
                    if state.task.dataset_id != receipt.dataset_id
                        || state.task.screenshot_id != receipt.screenshot_id
                    {
                        storage.clear_staged_receipt(&receipt)?;
                        if receipt.consumer == Consumer::Classification {
                            crate::background_activity::classification_acknowledged(1);
                        }
                        processed = processed.saturating_add(1);
                        continue;
                    }
                }
                Err(BrokerError::Retired | BrokerError::DatasetMismatch) => {
                    storage.clear_staged_receipt(&receipt)?;
                    if receipt.consumer == Consumer::Classification {
                        crate::background_activity::classification_acknowledged(1);
                    }
                    processed = processed.saturating_add(1);
                    continue;
                }
                Err(BrokerError::Unavailable) => return Err(BrokerError::Unavailable.to_string()),
                _ => continue,
            }
            // A crash may leave a committed result behind an expired process
            // lease. Acquire a new lease only to resend its completion.
            let digest = self.with_store(|s| {
                s.connection
                    .query_row(
                        "SELECT digest FROM staged_inputs WHERE task_id=?1",
                        [&receipt.task_id],
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(|e| e.to_string())
            });
            if let Ok(digest) = digest {
                match self.broker.call(Request::AcquireTask {
                    task_id: receipt.task_id.clone(),
                    consumer: receipt.consumer,
                    ciphertext_digest: digest,
                }) {
                    Ok(Response::Lease(lease)) => {
                        let mut recovered = receipt.clone();
                        recovered.lease_id = lease.lease_id;
                        if self.finish(storage, &recovered).is_ok() {
                            if receipt.consumer == Consumer::Classification {
                                crate::background_activity::classification_acknowledged(1);
                            }
                            processed = processed.saturating_add(1);
                        }
                    }
                    Err(BrokerError::Retired) => {
                        // Another consumer can still have a live grant.
                        self.defer_broker_error(
                            &receipt.task_id,
                            receipt.consumer,
                            BrokerError::Retired,
                        )?;
                        storage.clear_staged_receipt(&receipt)?;
                        if receipt.consumer == Consumer::Classification {
                            crate::background_activity::classification_acknowledged(1);
                        }
                        processed = processed.saturating_add(1);
                    }
                    _ => {}
                }
            }
        }
        let expired = self.with_store(|s| {
            let mut stmt = s
                .connection
                .prepare(store::EXPIRED_INPUTS_SQL)
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([protocol::now_secs()], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())
        })?;
        self.retire_tasks(&expired)?;
        let cursor = self
            .scan_cursor
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .clone();
        let entries = self.with_store(|s| {
            let mut stmt = s
                .connection
                .prepare(store::LIVE_INPUTS_SQL)
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([cursor], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())
        })?;
        *self
            .scan_cursor
            .lock()
            .map_err(|_| "staging lock poisoned")? = if entries.len() == 64 {
            entries.last().unwrap().0.clone()
        } else {
            String::new()
        };
        for (id, screenshot) in entries {
            if !storage.staged_screenshot_active(screenshot)? {
                self.retire_task(&id)?;
            } else {
                match self.broker.call(Request::InspectTask {
                    task_id: id.clone(),
                }) {
                    Ok(Response::TaskState(state)) => self.apply_task_state(&id, &state)?,
                    Err(BrokerError::Retired | BrokerError::DatasetMismatch) => {
                        self.retire_task(&id)?
                    }
                    Err(error) => return Err(error.to_string()),
                    _ => return Err(BrokerError::Integrity.to_string()),
                }
            }
        }
        self.make_local_room(0)?;
        self.issued
            .lock()
            .map_err(|_| "staging lock poisoned")?
            .retain(|_, value| value.deadline > protocol::now_secs());
        self.with_store(|s| {
            s.connection.execute("UPDATE staged_work SET state='pending',lease_id=NULL WHERE state='processing' AND deadline<=?1",[protocol::now_secs()]).map_err(|e|e.to_string())?;
            s.connection.execute("DELETE FROM staged_inputs WHERE state='retired' AND expires<?1",[protocol::now_secs()-60*protocol::DAY_SECS]).map_err(|e|e.to_string())?;
            Ok(())
        })?;
        self.reclaim_local_pages()?;
        Ok(processed)
    }

    fn reclaim_local_pages(&self) -> Result<(), String> {
        if !self.initialized() {
            return Ok(());
        }
        self.with_store(|store| {
            // Also drain pre-existing free space while the service is offline.
            let reclaimed = store::reclaim_pages(&store.connection).map_err(|e| e.to_string())?;
            store
                .checkpoint
                .run(&store.connection, reclaimed)
                .map_err(|e| e.to_string())
        })
    }
}

pub(crate) fn ready_for_kind(
    storage: &StorageState,
    kind: crate::background_scheduler::BackgroundTaskKind,
) -> bool {
    use crate::background_scheduler::BackgroundTaskKind;
    match kind {
        BackgroundTaskKind::SemanticIndex => storage.processing_stage.has_ready(Consumer::MiniLm),
        BackgroundTaskKind::ClipIndex => storage.processing_stage.has_ready(Consumer::Clip),
        BackgroundTaskKind::SmartCluster => storage
            .staged_smart_cluster_pending_ids(1)
            .is_ok_and(|ids| !ids.is_empty()),
        _ => false,
    }
}

pub(crate) async fn dispatch_classification(app: &AppHandle) -> Result<(), String> {
    let storage = app.state::<Arc<StorageState>>().inner().clone();
    if !storage.background_processing_enabled() {
        crate::background_activity::clear_blocked("classification");
        return Ok(());
    }
    // Classification finishes a captured screenshot and should follow OCR within
    // the dispatch cadence, even while the user is active. Durable staging must
    // not give it the idle-only policy used by bulk indexing and clustering.
    if let Some(reason) = crate::background_scheduler::environment_gate_reason(
        app,
        EnvironmentPolicy::CapturePostprocess,
    ) {
        if storage.processing_stage.has_ready(Consumer::Classification) {
            crate::background_activity::blocked("classification", reason);
        }
        return Ok(());
    }
    if !storage.processing_stage.has_ready(Consumer::Classification)
        || storage.processing_stage.classification_in_flight()
    {
        crate::background_activity::clear_classification_blocked_if_idle();
        return Ok(());
    }
    crate::background_activity::clear_blocked("classification");
    let claim_storage = storage.clone();
    let Some(work) = tokio::task::spawn_blocking(move || {
        claim_storage
            .processing_stage
            .claim(&claim_storage, Consumer::Classification)
    })
    .await
    .map_err(|e| e.to_string())??
    else {
        return Ok(());
    };
    let receipt = work.receipt.clone();
    crate::background_activity::classification_started();
    tracing::debug!("[BACKGROUND] event=classification_dispatched source=staged");
    let accepted = crate::classification::enqueue_staged(app, work).unwrap_or_else(|error| {
        tracing::debug!("[CLASSIFICATION] staged dispatch deferred: {error}");
        false
    });
    if !accepted {
        crate::background_activity::classification_dispatch_rejected();
        tokio::task::spawn_blocking(move || storage.processing_stage.release(&receipt, false))
            .await
            .map_err(|e| e.to_string())??;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Constructs the protocol capture binding from screenshot metadata and pixels."
)]
pub(crate) fn captured_input(
    screenshot_id: i64,
    storage: &StorageState,
    image_hash: &str,
    title: &str,
    process: &str,
    timestamp_ms: i64,
    ocr_text: String,
    image: &image::RgbImage,
) -> Result<(ProcessingInput, u8), String> {
    let smart_enabled = crate::registry_config::get_bool("smart_cluster_enabled").unwrap_or(false);
    let semantic_enabled = smart_enabled;
    let classification = crate::registry_config::get_bool("classification_enabled").unwrap_or(true);
    let has_ocr = !ocr_text.trim().is_empty();
    let semantic_text = crate::minilm_contract::build_minilm_task_text(process, title, &ocr_text);
    let clip = if has_ocr {
        let resized =
            crate::clip_preprocess::pillow_bicubic_resize_rgb(image, CLIP_SIZE, CLIP_SIZE);
        Some(ClipInput {
            width: CLIP_SIZE,
            height: CLIP_SIZE,
            rgb: resized.into_raw(),
            model_revision: crate::semantic_models::descriptor(MlSemanticModel::ChineseClip)
                .revision
                .into(),
        })
    } else {
        None
    };
    let mask = if classification {
        Consumer::Classification.bit()
    } else {
        0
    } | if semantic_enabled && !semantic_text.trim().is_empty() {
        Consumer::MiniLm.bit()
    } else {
        0
    } | if has_ocr { Consumer::Clip.bit() } else { 0 }
        | if smart_enabled && !semantic_text.trim().is_empty() {
            Consumer::SmartCluster.bit()
        } else {
            0
        };
    Ok((
        ProcessingInput {
            image_hash: image_hash.into(),
            window_title: title.into(),
            process_name: process.into(),
            timestamp_ms,
            ocr_text,
            source_revision: storage.staged_source_revision(screenshot_id)?,
            clip,
            recap: None,
        },
        mask,
    ))
}

/// A bounded single-model slice. It participates in the existing scheduler's
/// affinity quantum but only ever receives service-authorized staged inputs.
pub(crate) async fn run_model_slice(
    app: &AppHandle,
    consumer: Consumer,
    quantum: Option<&AutomaticSliceContext>,
) -> Result<ScheduledSliceResult, TaskError> {
    let storage = app.state::<Arc<StorageState>>().inner().clone();
    let semantic = app.state::<Arc<SemanticRuntimeState>>().inner().clone();
    let mut processed = 0u64;
    for _ in 0..if crate::background_policy::is_background() {
        1
    } else {
        16
    } {
        if crate::background_scheduler::environment_gate_reason(app, EnvironmentPolicy::Automatic)
            .is_some()
            || !storage.background_processing_enabled()
        {
            break;
        }
        if quantum.is_some_and(|q| q.stop_reason(&semantic, processed > 0).is_some()) {
            break;
        }
        let claim_storage = storage.clone();
        let Some(work) = tokio::task::spawn_blocking(move || {
            claim_storage
                .processing_stage
                .claim(&claim_storage, consumer)
        })
        .await
        .map_err(|e| e.to_string())??
        else {
            break;
        };
        let result = encode_staged(app, &storage, &semantic, &work).await;
        match result {
            Ok(()) => {
                processed = processed.saturating_add(1);
                crate::background_activity::index_progress(1);
                let finish_storage = storage.clone();
                let receipt = work.receipt.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    finish_storage
                        .processing_stage
                        .finish(&finish_storage, &receipt)
                })
                .await;
            }
            Err(error) => {
                let deferred = error.is_pause();
                let delay = crate::semantic_runtime::model_retry_delay(error.message())
                    .map_or(5, |d| d.as_secs() as i64);
                let release_storage = storage.clone();
                let receipt = work.receipt.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    release_storage
                        .processing_stage
                        .release_after(&receipt, !deferred, delay)
                })
                .await;
                if !deferred {
                    return Err(error);
                }
                let reason = match error {
                    TaskError::Paused(reason) => reason,
                    _ => "background_paused",
                };
                return Ok(ScheduledSliceResult::skipped(reason).with_processed(processed));
            }
        }
    }
    let has_more = storage.processing_stage.has_ready(consumer);
    Ok(if has_more && processed == 0 {
        ScheduledSliceResult::skipped("index_no_progress")
    } else {
        ScheduledSliceResult::complete(has_more).with_processed(processed)
    })
}

async fn encode_staged(
    app: &AppHandle,
    storage: &Arc<StorageState>,
    semantic: &Arc<SemanticRuntimeState>,
    work: &StagedWork,
) -> Result<(), TaskError> {
    crate::background_policy::check_current()?;
    let input = &work.input;
    let (spec, text) = match work.receipt.consumer {
        Consumer::MiniLm => {
            let text = crate::minilm_contract::build_minilm_task_text(
                &input.process_name,
                &input.window_title,
                &input.ocr_text,
            );
            (
                crate::minilm_contract::minilm_job_spec(work.receipt.screenshot_id, &text),
                Some(text),
            )
        }
        Consumer::Clip => (crate::clip_contract::clip_job_spec(&input.image_hash), None),
        Consumer::Classification | Consumer::SmartCluster | Consumer::Recap => {
            return Err("invalid model consumer".into())
        }
    };
    if !storage.staged_source_is_current(&work.receipt)? {
        return Err(TaskError::Paused("staged_source_changed"));
    }
    if let Some(existing) =
        storage.get_query_visible_embedding(spec.index_kind, &spec.subject_key)?
    {
        if existing.job == spec {
            return storage.record_staged_embedding_receipt(&work.receipt, &spec);
        }
    }
    storage.ensure_derived_index_job(&spec)?;
    let lease_token = storage.mark_derived_index_job_processing(&spec)?;
    let result = async {
        let _worker = crate::semantic_runtime::BACKGROUND_PASS_GUARD
            .try_lock()
            .map_err(|_| TaskError::Paused("semantic_worker_busy"))?;
        if crate::background_scheduler::environment_gate_reason(app, EnvironmentPolicy::Automatic)
            .is_some()
        {
            return Err(TaskError::Paused("user_active"));
        }
        let embedded = if let Some(text) = &text {
            semantic
                .embed_text(
                    app.clone(),
                    MlSemanticModel::MinilmL12,
                    vec![text.clone()],
                    Duration::from_secs(120),
                    false,
                )
                .await?
        } else {
            let clip = input.clip.as_ref().ok_or("staged CLIP input is missing")?;
            if clip.model_revision
                != crate::semantic_models::descriptor(MlSemanticModel::ChineseClip).revision
                || clip.width != CLIP_SIZE
                || clip.height != CLIP_SIZE
                || clip.rgb.len() != (CLIP_SIZE * CLIP_SIZE * 3) as usize
            {
                return Err("staged CLIP contract changed".into());
            }
            semantic
                .embed_image(
                    app.clone(),
                    MlSemanticModel::ChineseClip,
                    vec![MlImageInput {
                        width: clip.width,
                        height: clip.height,
                        stride: clip.width as usize * 3,
                        offset: 0,
                        body_len: clip.rgb.len(),
                    }],
                    clip.rgb.clone(),
                    Duration::from_secs(120),
                    false,
                )
                .await?
        };
        let vector = embedded
            .vectors
            .into_iter()
            .next()
            .ok_or("model returned no vector")?;
        match work.receipt.consumer {
            Consumer::MiniLm => crate::minilm_contract::validate_minilm_vector(&vector)?,
            Consumer::Clip => crate::clip_contract::validate_clip_vector(&vector)?,
            _ => unreachable!(),
        }
        storage.processing_stage.check_receipt(&work.receipt)?;
        crate::background_policy::check_current()?;
        storage.commit_staged_embedding(
            &crate::storage::DerivedEmbeddingWrite {
                job: spec.clone(),
                lease_token: lease_token.clone(),
                vector,
            },
            &work.receipt,
        )?;
        Ok::<_, TaskError>(())
    }
    .await;
    match result {
        Ok(()) => {
            if work.receipt.consumer == Consumer::Clip {
                let _ = crate::clip_ann::maybe_rebuild(app, false).await;
            }
            Ok(())
        }
        Err(error) => {
            let _ = storage.requeue_derived_index_job(
                &spec,
                &lease_token,
                "staged_retry",
                "Waiting for staged processing retry",
            );
            Err(error)
        }
    }
}
