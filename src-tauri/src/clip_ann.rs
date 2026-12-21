//! Persistent HNSW acceleration for CLIP image search.
//!
//! SQLite remains authoritative. Queries search an immutable base and at most
//! one smaller replacement graph for changes, then merge the exact live tail.

use crate::ann_format::{
    validate_ann_recovered_probe, validate_ann_search_result, AnnReadError, FlatFileWriter, Header,
    MappedFlatIndex, ANN_ALGORITHM, ANN_CONNECTIVITY, ANN_EXPANSION_ADD,
    ANN_IMPLEMENTATION_VERSION, ANN_METRIC, ANN_QUANTIZATION, FORMAT_VERSION,
};
use crate::clip_contract::{
    CLIP_DIMENSIONS, CLIP_EMBEDDING_VERSION, CLIP_MODEL_ID, CLIP_VECTOR_SPACE_REVISION,
};
use crate::registry_config;
use crate::resource_utils::find_existing_file_in_resources;
use crate::storage::{
    next_generation_id, DerivedAnnBuildState, DerivedAnnGeneration, DerivedAnnSnapshotRow,
    DerivedAnnTailRow, DerivedIndexKind, ScoredSubject, StorageState,
};
use carbonpaper_app_bound::payload::CipherKey;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDateTime, Utc};
use sha2::{Digest, Sha256};
use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::watch;
use usearch::{Index, MetricKind, ScalarKind};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
};
use zeroize::Zeroizing;

mod progress;
mod query_snapshot;
mod resumable;
pub(crate) use progress::AnnBuildProgress;
pub(crate) use query_snapshot::ClipAnnSnapshot;
pub(crate) use resumable::run_scheduled_slice;

const ANN_FILE_FORMAT_VERSION: u32 = 2;
const MAX_TAIL_ROWS: u64 = 20_000;
const REBUILD_TAIL_ROWS: u64 = 5_000;
const REBUILD_TAIL_PERCENT: u64 = 5;
const MIN_REBUILD_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
pub(crate) const ANN_MAX_CANDIDATES: usize = 4096;
const ANN_MODES: &[&str] = &["off", "on"];
const DEFAULT_ANN_MODE: &str = "on";
const CREATE_NO_WINDOW: u32 = 0x08000000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x00004000;
const ANN_BUILDER_MEMORY_LIMIT_BYTES: usize = 1024 * 1024 * 1024;
const ANN_FAILURE_NOTIFY_THRESHOLD: u32 = 3;
const ANN_PERMANENT_FAILURE_BACKOFF: Duration = Duration::from_secs(24 * 60 * 60);
const ANN_TRANSIENT_BACKOFF: &[Duration] = &[
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
    Duration::from_secs(6 * 60 * 60),
    Duration::from_secs(24 * 60 * 60),
];
const ANN_ERROR_MAX_CHARS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AnnFailurePolicy {
    code: &'static str,
    delay: Duration,
    circuit_open: bool,
    notify: bool,
}

fn parse_ann_timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&Utc))
        .or_else(|_| {
            NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").map(|value| value.and_utc())
        })
        .ok()
}

fn ann_retry_due(state: Option<&DerivedAnnBuildState>, now: DateTime<Utc>, force: bool) -> bool {
    if force {
        return true;
    }
    match state {
        None => true,
        Some(state) => parse_ann_timestamp(&state.next_retry_at)
            .map(|next_retry| next_retry <= now)
            // Corrupt persisted state must fail closed. The authenticated
            // manual retry remains available to repair the cycle.
            .unwrap_or(false),
    }
}

fn classify_ann_failure(error: &str, consecutive_failures: u32) -> AnnFailurePolicy {
    let lower = error.to_ascii_lowercase();
    let permanent = if lower.contains("carbonpaper-ml.exe was not found") {
        Some("builder_missing")
    } else if lower.contains("ann builder job") {
        Some("job_object_failed")
    } else if lower.contains("out of memory")
        || lower.contains("not enough memory")
        || lower.contains("cannot allocate memory")
        || lower.contains("memory allocation")
        || lower.contains("std::bad_alloc")
        || lower.contains("os error 8")
        || lower.contains("os error 1455")
        || lower.contains("-1073741801")
        || lower.contains("-1073741523")
        || lower.contains("3221225495")
        || lower.contains("3221225773")
    {
        Some("out_of_memory")
    } else if lower.contains("disk full")
        || lower.contains("no space left")
        || lower.contains("not enough space")
        || lower.contains("os error 112")
    {
        Some("disk_full")
    } else if lower.contains("access is denied")
        || lower.contains("permission denied")
        || lower.contains("os error 5")
    {
        Some("permission_denied")
    } else if lower.contains("model contract does not match")
        || lower.contains("format contract mismatch")
    {
        Some("contract_mismatch")
    } else {
        None
    };

    if let Some(code) = permanent {
        return AnnFailurePolicy {
            code,
            delay: ANN_PERMANENT_FAILURE_BACKOFF,
            circuit_open: true,
            notify: true,
        };
    }

    let delay = ANN_TRANSIENT_BACKOFF
        .get(consecutive_failures.saturating_sub(1) as usize)
        .copied()
        .unwrap_or(ANN_PERMANENT_FAILURE_BACKOFF);
    AnnFailurePolicy {
        code: if lower.contains("ann builder failed") {
            "builder_failed"
        } else if lower.contains("snapshot changed") {
            "snapshot_changed"
        } else {
            "build_failed"
        },
        delay,
        circuit_open: consecutive_failures >= ANN_FAILURE_NOTIFY_THRESHOLD,
        notify: consecutive_failures >= ANN_FAILURE_NOTIFY_THRESHOLD,
    }
}

fn truncate_ann_error(error: &str) -> String {
    error.chars().take(ANN_ERROR_MAX_CHARS).collect()
}

fn record_ann_build_failure(
    app: &AppHandle,
    storage: &StorageState,
    state: &ClipAnnState,
    lifecycle_token: u64,
    error: &str,
) -> Result<DerivedAnnBuildState, String> {
    state.record_error_if_current(lifecycle_token, error.to_string());
    let previous = storage.get_derived_ann_build_state(DerivedIndexKind::ClipImage)?;
    let consecutive_failures = previous
        .as_ref()
        .map(|state| state.consecutive_failures.saturating_add(1))
        .unwrap_or(1);
    let policy = classify_ann_failure(error, consecutive_failures);
    let failed_at = Utc::now();
    let next_retry_at = failed_at
        + ChronoDuration::from_std(policy.delay).unwrap_or_else(|_| ChronoDuration::hours(24));
    let error = truncate_ann_error(error);
    let update = storage.record_derived_ann_build_failure(
        DerivedIndexKind::ClipImage,
        consecutive_failures,
        &failed_at.to_rfc3339(),
        &next_retry_at.to_rfc3339(),
        policy.code,
        &error,
        policy.circuit_open,
        policy.notify,
    )?;
    tracing::warn!(
        "[CLIP:ANN] build failure code={} count={} next_retry_at={} circuit_open={}",
        policy.code,
        consecutive_failures,
        update.state.next_retry_at,
        policy.circuit_open
    );
    if update.should_notify {
        let _ = app.emit(
            "app-toast",
            serde_json::json!({
                "id": format!("clip-ann-build-{}", failed_at.to_rfc3339()),
                "type": "error",
                "titleKey": "notifications.ann_build.title",
                "messageKey": "notifications.ann_build.body",
                "details": policy.code,
                "ackCommand": "clip_ann_ack_failure_notification",
                "timestamp": failed_at.timestamp_millis(),
            }),
        );
    }
    Ok(update.state)
}

pub fn enabled() -> bool {
    let configured =
        registry_config::get_string("clip_ann").map(|value| value.trim().to_ascii_lowercase());
    match configured.as_deref() {
        Some(value) if ANN_MODES.contains(&value) => value == "on",
        _ => DEFAULT_ANN_MODE == "on",
    }
}

pub struct ClipAnnState {
    resumable_worker: tokio::sync::Mutex<Option<resumable::BuildWorker>>,
    generation: RwLock<Option<Arc<GenerationReader>>>,
    build_lock: tokio::sync::Mutex<()>,
    last_error: RwLock<Option<String>>,
    arm: Mutex<ArmCoordinator>,
    arm_tx: watch::Sender<ArmStatus>,
    progress_state: Mutex<progress::AnnProgressState>,
}

impl Default for ClipAnnState {
    fn default() -> Self {
        let (arm_tx, _) = watch::channel(ArmStatus::Idle);
        Self {
            resumable_worker: tokio::sync::Mutex::new(None),
            generation: RwLock::new(None),
            build_lock: tokio::sync::Mutex::const_new(()),
            last_error: RwLock::new(None),
            arm: Mutex::new(ArmCoordinator::default()),
            arm_tx,
            progress_state: Mutex::new(progress::AnnProgressState::default()),
        }
    }
}

#[derive(Default)]
struct ArmCoordinator {
    token: u64,
    status: ArmStatus,
    rebuild_required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ArmStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Missing,
    Failed,
}

struct GenerationReader {
    manifest: DerivedAnnGeneration,
    base: Option<MaskedBase>,
    flat: MappedFlatIndex,
    data_dir: PathBuf,
    tail_cache: query_snapshot::TailCache,
    // Drop the USearch view before the anonymous decrypted memory it aliases.
    index: Index,
    _ann_bytes: Zeroizing<Vec<u8>>,
    _ann_file: fs::File,
    last_used: Mutex<Instant>,
}

struct MaskedBase {
    reader: Arc<GenerationReader>,
    changed: HashSet<String>,
}

struct PreparedGeneration {
    reader: Option<GenerationReader>,
}

impl PreparedGeneration {
    fn new(reader: GenerationReader) -> Self {
        Self {
            reader: Some(reader),
        }
    }

    fn reader(&self) -> &GenerationReader {
        self.reader
            .as_ref()
            .expect("prepared generation reader is present")
    }

    fn into_reader(mut self) -> GenerationReader {
        self.reader
            .take()
            .expect("prepared generation reader is present")
    }
}

impl Drop for PreparedGeneration {
    fn drop(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        let directory = reader.data_dir.join("derived-indexes");
        let flat_path = directory.join(&reader.manifest.flat_file_name);
        let ann_path = directory.join(&reader.manifest.ann_file_name);
        drop(reader);
        let _ = fs::remove_file(flat_path);
        let _ = fs::remove_file(ann_path);
    }
}

struct TopCandidate {
    score: f32,
    subject_key: String,
}

impl PartialEq for TopCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.score.to_bits() == other.score.to_bits() && self.subject_key == other.subject_key
    }
}

impl Eq for TopCandidate {}

impl PartialOrd for TopCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopCandidate {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.subject_key.cmp(&self.subject_key))
    }
}

struct BoundedTopK {
    want: usize,
    heap: BinaryHeap<Reverse<TopCandidate>>,
}

impl BoundedTopK {
    fn new(want: usize) -> Self {
        Self {
            want,
            heap: BinaryHeap::with_capacity(want),
        }
    }

    fn push(&mut self, score: f32, subject_key: &str) {
        if self.want == 0 {
            return;
        }
        if self.heap.len() < self.want {
            self.heap.push(Reverse(TopCandidate {
                score,
                subject_key: subject_key.to_string(),
            }));
            return;
        }
        if let Some(mut worst) = self.heap.peek_mut() {
            if score
                .total_cmp(&worst.0.score)
                .then_with(|| worst.0.subject_key.as_str().cmp(subject_key))
                .is_gt()
            {
                // Reuse the evicted key's allocation and repair the heap once.
                worst.0.score = score;
                worst.0.subject_key.clear();
                worst.0.subject_key.push_str(subject_key);
            }
        }
    }

    fn into_sorted(mut self) -> Vec<ScoredSubject> {
        let mut entries: Vec<TopCandidate> = self
            .heap
            .drain()
            .map(|Reverse(candidate)| candidate)
            .collect();
        entries.sort_unstable_by(|a, b| b.cmp(a));
        entries
            .into_iter()
            .map(|candidate| ScoredSubject {
                subject_key: candidate.subject_key,
                score: candidate.score,
            })
            .collect()
    }
}

impl GenerationReader {
    fn attach_base(
        &mut self,
        storage: &StorageState,
        reader: Arc<GenerationReader>,
    ) -> Result<(), String> {
        if reader.base.is_some()
            || reader.data_dir != self.data_dir
            || reader.manifest.generation == self.manifest.generation
            || reader.manifest.covered_epoch >= self.manifest.covered_epoch
            || reader.manifest.dimensions != self.manifest.dimensions
            || self.manifest.row_count > crate::background_policy::SMALL_ANN_ROWS
        {
            return Err("ANN delta does not match its base".into());
        }
        let changed =
            storage.ann_delta_keys(reader.manifest.covered_epoch, self.manifest.covered_epoch)?;
        self.base = Some(MaskedBase { reader, changed });
        Ok(())
    }

    fn segments(&self) -> impl Iterator<Item = (&Self, Option<&HashSet<String>>)> {
        std::iter::once((self, None)).chain(
            self.base
                .iter()
                .map(|base| (base.reader.as_ref(), Some(&base.changed))),
        )
    }

    fn total_rows(&self) -> usize {
        self.segments().map(|(reader, _)| reader.flat.rows()).sum()
    }

    fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
    fn matches_storage(&self, storage: &StorageState) -> bool {
        let data_dir = storage
            .data_dir
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.data_dir == *data_dir
    }
}

#[derive(Debug, Clone)]
pub struct ClipAnnQuery {
    pub candidates: Vec<ScoredSubject>,
    pub mode: &'static str,
    pub tail_rows: usize,
}

/// In-memory retrieval readiness; reading this never opens the database or index files.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ClipSearchStatus {
    pub ready: bool,
    pub ann_state: &'static str,
    pub ann_generation: Option<u64>,
    pub fallback_reason: Option<&'static str>,
}

/// Public, read-only readiness for the visual search notice. Contains no user content.
#[tauri::command]
pub async fn get_clip_search_status(
    state: tauri::State<'_, Arc<ClipAnnState>>,
) -> Result<ClipSearchStatus, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.search_status())
        .await
        .map_err(|error| format!("Failed to read CLIP search readiness: {error}"))
}

impl ClipAnnState {
    pub(crate) fn search_status(&self) -> ClipSearchStatus {
        self.search_status_enabled(enabled())
    }

    fn search_status_enabled(&self, enabled: bool) -> ClipSearchStatus {
        let generation = self.generation.read().unwrap_or_else(|e| e.into_inner());
        let (ann_state, fallback_reason) = if !enabled {
            ("disabled", Some("ann_disabled"))
        } else if generation.is_some() {
            ("armed", None)
        } else {
            match *self.arm_tx.borrow() {
                ArmStatus::Loading => ("arming", Some("generation_loading")),
                ArmStatus::Missing => ("exact_fallback", Some("generation_missing")),
                ArmStatus::Failed => ("failed", Some("generation_load_failed")),
                ArmStatus::Idle | ArmStatus::Ready => ("exact_fallback", Some("reader_unloaded")),
            }
        };
        ClipSearchStatus {
            ready: enabled && generation.is_some(),
            ann_state,
            ann_generation: generation.as_ref().map(|reader| reader.manifest.generation),
            fallback_reason,
        }
    }

    fn generation_snapshot_with_tail<F, T>(
        &self,
        storage: &StorageState,
        load_tail: F,
    ) -> Result<Option<(Arc<GenerationReader>, T)>, String>
    where
        F: FnOnce(&GenerationReader) -> Result<T, String>,
    {
        let slot = self
            .generation
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let Some(generation) = slot.as_ref() else {
            return Ok(None);
        };
        if !generation.matches_storage(storage) || generation.manifest.row_count == 0 {
            return Ok(None);
        }
        // Keep the reader slot pinned until its epoch-dependent tail has been
        // materialized. Publication takes the write side of this same lock
        // across manifest pruning and reader replacement.
        let tail = load_tail(generation)?;
        generation.touch();
        Ok(Some((Arc::clone(generation), tail)))
    }

    pub(crate) fn prepare_query_with_reason(
        &self,
        storage: &StorageState,
        query: &[f32],
        deadline: Option<Instant>,
    ) -> Result<(Option<ClipAnnSnapshot>, &'static str), String> {
        if !enabled() {
            return Ok((None, "ann_disabled"));
        }
        if query.len() != CLIP_DIMENSIONS {
            return Ok((None, "dimension_mismatch"));
        }
        check_ann_deadline(deadline)?;
        let authorization = storage.protected_query_session()?;
        let (generation, tail) = match self.generation_snapshot_with_tail(storage, |generation| {
            generation
                .tail_cache
                .load(storage, generation.manifest.covered_epoch, deadline)
        }) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                return Ok((
                    None,
                    self.search_status()
                        .fallback_reason
                        .unwrap_or("generation_unusable"),
                ))
            }
            Err(error) if error.starts_with("ann_tail_too_large:") => {
                return Ok((None, "tail_limit_exceeded"))
            }
            Err(error) => return Err(error),
        };
        ClipAnnSnapshot::new(generation, tail, query, deadline, authorization)
            .map(|snapshot| (Some(snapshot), "none"))
    }

    pub fn has_generation(&self) -> bool {
        self.generation
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    fn pin_generation(&self) -> Option<Arc<GenerationReader>> {
        self.generation
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn disarm(&self) {
        if let Ok(mut worker) = self.resumable_worker.try_lock() {
            worker.take();
        }
        let mut generation = self
            .generation
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        *generation = None;
        arm.token = arm.token.wrapping_add(1);
        arm.status = ArmStatus::Idle;
        arm.rebuild_required = false;
        self.arm_tx.send_replace(ArmStatus::Idle);
        self.progress_state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    pub(crate) fn evict_reader_if_idle(&self, ttl: Duration) -> bool {
        let mut generation = self.generation.write().unwrap_or_else(|e| e.into_inner());
        if generation.as_ref().is_none_or(|reader| {
            reader
                .last_used
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .elapsed()
                < ttl
        }) {
            return false;
        }
        *generation = None;
        let mut arm = self.arm.lock().unwrap_or_else(|e| e.into_inner());
        arm.token = arm.token.wrapping_add(1);
        arm.status = ArmStatus::Idle;
        self.arm_tx.send_replace(ArmStatus::Idle);
        true
    }

    pub(crate) fn reclaim_builder(&self, memory_pressure: bool) {
        if memory_pressure {
            if let Ok(generation) = self.generation.try_read() {
                if let Some(generation) = generation.as_ref() {
                    for (segment, _) in generation.segments() {
                        segment.tail_cache.evict();
                        segment.flat.clear_vector_cache();
                    }
                }
            }
        }
        if let Ok(mut slot) = self.resumable_worker.try_lock() {
            if slot
                .as_ref()
                .is_some_and(|worker| memory_pressure || worker.expired())
            {
                slot.take();
            }
        }
    }

    fn begin_arm(&self) -> Option<u64> {
        let generation = self
            .generation
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        if generation.is_some() {
            arm.status = ArmStatus::Ready;
            self.arm_tx.send_replace(ArmStatus::Ready);
            return None;
        }
        if arm.status == ArmStatus::Loading {
            return None;
        }
        arm.token = arm.token.wrapping_add(1);
        let token = arm.token;
        arm.status = ArmStatus::Loading;
        self.arm_tx.send_replace(ArmStatus::Loading);
        Some(token)
    }

    fn begin_reader_reload(&self) -> Option<u64> {
        let _operation = self.build_lock.try_lock().ok()?;
        if self.rebuild_required() {
            return None;
        }
        self.begin_arm()
    }

    fn arm_is_current(&self, token: u64) -> bool {
        let arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        arm.token == token && arm.status == ArmStatus::Loading
    }

    fn lifecycle_token(&self) -> u64 {
        self.arm
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .token
    }

    fn rebuild_required(&self) -> bool {
        self.arm
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .rebuild_required
    }

    fn require_rebuild(&self, token: u64) -> bool {
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        if arm.token != token {
            return false;
        }
        arm.rebuild_required = true;
        true
    }

    fn finish_arm(&self, token: u64, status: ArmStatus) -> bool {
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        if arm.token != token || arm.status != ArmStatus::Loading {
            return false;
        }
        arm.status = status;
        if status == ArmStatus::Missing {
            arm.rebuild_required = true;
        }
        self.arm_tx.send_replace(status);
        true
    }

    fn install_from_arm(
        &self,
        token: u64,
        storage: &StorageState,
        generation: GenerationReader,
    ) -> bool {
        if !generation.matches_storage(storage) {
            return false;
        }
        // `generation -> arm` is the lifecycle lock order used by `disarm`.
        // Keeping both locks through token validation and publication closes
        // the window where a data-directory migration could invalidate the
        // token and then have this old reader written back afterwards.
        let mut slot = self
            .generation
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        if arm.token != token || arm.status != ArmStatus::Loading {
            return false;
        }
        *slot = Some(Arc::new(generation));
        *self
            .last_error
            .write()
            .unwrap_or_else(|error| error.into_inner()) = None;
        arm.status = ArmStatus::Ready;
        arm.rebuild_required = false;
        self.progress_state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.arm_tx.send_replace(ArmStatus::Ready);
        true
    }

    fn publish_from_lifecycle(
        &self,
        token: u64,
        storage: &StorageState,
        generation: PreparedGeneration,
    ) -> Result<bool, String> {
        if !generation.reader().matches_storage(storage) {
            return Ok(false);
        }
        let mut slot = self
            .generation
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        if arm.token != token {
            return Ok(false);
        }
        // Queries hold the read side through tail materialization, so this DB
        // transaction and the in-memory reader switch are one publication
        // boundary from their perspective.
        let reader = generation.reader();
        if let Some(base) = &reader.base {
            storage
                .publish_ann_generation(&reader.manifest, Some(base.reader.manifest.generation))?;
            // Pinned queries own their tail snapshots. The reused base only
            // supplies the immutable graph and vectors to future queries.
            base.reader.tail_cache.evict();
        } else {
            storage.record_derived_ann_generation(&reader.manifest)?;
        }
        *slot = Some(Arc::new(generation.into_reader()));
        *self
            .last_error
            .write()
            .unwrap_or_else(|error| error.into_inner()) = None;
        arm.status = ArmStatus::Ready;
        arm.rebuild_required = false;
        self.arm_tx.send_replace(ArmStatus::Ready);
        Ok(true)
    }

    fn fail_arm(&self, token: u64, error: String, rebuild_required: bool) -> bool {
        let mut generation = self
            .generation
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        if arm.token != token || arm.status != ArmStatus::Loading {
            return false;
        }
        *generation = None;
        *self
            .last_error
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(error);
        arm.status = ArmStatus::Failed;
        arm.rebuild_required = rebuild_required;
        self.arm_tx.send_replace(ArmStatus::Failed);
        true
    }

    fn record_error_if_current(&self, token: u64, error: String) -> bool {
        let generation = self
            .generation
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        if arm.token != token {
            return false;
        }
        *self
            .last_error
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(error);
        if generation.is_none() {
            arm.status = ArmStatus::Failed;
            self.arm_tx.send_replace(ArmStatus::Failed);
        }
        true
    }

    #[cfg(test)]
    fn install_for_test(&self, generation: GenerationReader) {
        let mut slot = self
            .generation
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut arm = self.arm.lock().unwrap_or_else(|error| error.into_inner());
        *slot = Some(Arc::new(generation));
        arm.status = ArmStatus::Ready;
        arm.rebuild_required = false;
        self.arm_tx.send_replace(ArmStatus::Ready);
    }

    pub async fn wait_for_startup_arm(&self, timeout: Duration) -> bool {
        if !enabled() || self.has_generation() {
            return self.has_generation();
        }
        let mut receiver = self.arm_tx.subscribe();
        let wait = async {
            loop {
                match *receiver.borrow_and_update() {
                    ArmStatus::Ready => return true,
                    ArmStatus::Idle | ArmStatus::Missing | ArmStatus::Failed => return false,
                    ArmStatus::Loading => {}
                }
                if receiver.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.unwrap_or(false)
    }

    pub fn status(&self) -> (&'static str, Option<u64>, Option<String>) {
        if !enabled() {
            return ("disabled", None, None);
        }
        let generation = self
            .generation
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let error = self
            .last_error
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        match generation.as_ref() {
            Some(reader) => ("armed", Some(reader.manifest.generation), error),
            None => {
                let status = match *self.arm_tx.borrow() {
                    ArmStatus::Loading => "arming",
                    ArmStatus::Failed => "failed",
                    ArmStatus::Idle | ArmStatus::Missing | ArmStatus::Ready => "exact_fallback",
                };
                (status, None, error)
            }
        }
    }
}

fn check_ann_deadline(deadline: Option<Instant>) -> Result<(), String> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err("query_deadline_exceeded_during_ann".to_string());
    }
    Ok(())
}

#[cfg(test)]
fn ann_candidates(
    generation: &GenerationReader,
    tail: &[DerivedAnnTailRow],
    query: &[f32],
    k: usize,
    deadline: Option<Instant>,
) -> Result<Vec<ScoredSubject>, String> {
    let changed: HashSet<&str> = tail.iter().map(|row| row.subject_key.as_str()).collect();
    ann_candidates_with_tail(
        generation,
        query,
        k,
        deadline,
        |key| changed.contains(key),
        tail.iter().filter_map(|row| {
            row.vector
                .as_ref()
                .filter(|v| v.len() == query.len())
                .map(|v| (row.subject_key.as_str(), dot_product(query, v)))
        }),
    )
}

fn search_graphs(
    generation: &GenerationReader,
    query: &[f32],
    k: usize,
    deadline: Option<Instant>,
) -> Result<(usearch::ffi::Matches, Option<usearch::ffi::Matches>), String> {
    let search = |segment: &GenerationReader| {
        check_ann_deadline(deadline)?;
        segment
            .index
            .search(query, ann_candidate_count(segment.flat.rows(), k))
            .map_err(|error| format!("ann_search_failed:{error}"))
    };
    let Some(base) = &generation.base else {
        return Ok((search(generation)?, None));
    };
    // Overlap the two independent CPU searches. At most one extra thread
    // across all foreground queries; concurrent callers never queue for it.
    static EXTRA_SEARCH: Mutex<()> = Mutex::new(());
    if let Ok(_permit) = EXTRA_SEARCH.try_lock() {
        if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
            return std::thread::scope(|scope| {
                let delta = std::thread::Builder::new().spawn_scoped(scope, || search(generation));
                let older = search(&base.reader);
                let newer = match delta {
                    Ok(handle) => handle.join().map_err(|_| "ANN search thread failed")?,
                    Err(_) => search(generation),
                };
                Ok((newer?, Some(older?)))
            });
        }
    }
    Ok((search(generation)?, Some(search(&base.reader)?)))
}

fn ann_candidates_with_tail<'a>(
    generation: &GenerationReader,
    query: &[f32],
    k: usize,
    deadline: Option<Instant>,
    changed: impl Fn(&str) -> bool,
    tail_scores: impl Iterator<Item = (&'a str, f32)>,
) -> Result<Vec<ScoredSubject>, String> {
    // Both graphs use the same CLIP space and I8 inner-product metric.
    // Merge their nearest neighbors before opening any full-size vectors,
    // retaining the single-graph bound on decryptions and cache churn.
    let mut top = BoundedTopK::new(k);
    let budget = ann_candidate_count(generation.total_rows(), k);
    let mut neighbors = Vec::new();
    let (head, base) = search_graphs(generation, query, k, deadline)?;
    for ((segment, mask), matches) in generation.segments().zip(std::iter::once(head).chain(base)) {
        check_ann_deadline(deadline)?;

        for (index, key) in matches.keys.into_iter().enumerate() {
            if index % 64 == 0 {
                check_ann_deadline(deadline)?;
            }
            let Some(ordinal) = key
                .checked_sub(1)
                .and_then(|value| usize::try_from(value).ok())
            else {
                return Err("ann_search_returned_invalid_key".to_string());
            };
            let subject_key = segment.flat.key(ordinal)?;
            if changed(subject_key) || mask.is_some_and(|keys| keys.contains(subject_key)) {
                continue;
            }
            if generation.base.is_some() {
                let distance = *matches
                    .distances
                    .get(index)
                    .filter(|d| d.is_finite())
                    .ok_or("ann_search_returned_invalid_distance")?;
                neighbors.push((distance, subject_key, segment, ordinal));
            } else {
                top.push(
                    dot_product(query, &segment.flat.vector(ordinal)?),
                    subject_key,
                );
            }
        }
    }
    if neighbors.len() > budget {
        neighbors.select_nth_unstable_by(budget, |a, b| {
            a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1))
        });
        neighbors.truncate(budget);
    }
    for (index, (_, key, segment, ordinal)) in neighbors.into_iter().enumerate() {
        if index % 64 == 0 {
            check_ann_deadline(deadline)?;
        }
        top.push(dot_product(query, &segment.flat.vector(ordinal)?), key);
    }
    for (index, (key, score)) in tail_scores.enumerate() {
        if index % 64 == 0 {
            check_ann_deadline(deadline)?;
        }
        top.push(score, key);
    }
    Ok(top.into_sorted())
}

#[cfg(test)]
fn exact_candidates(
    generation: &GenerationReader,
    tail: &[DerivedAnnTailRow],
    query: &[f32],
    k: usize,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<ScoredSubject>, String> {
    let changed: HashSet<&str> = tail.iter().map(|row| row.subject_key.as_str()).collect();
    exact_candidates_with_tail(
        generation,
        query,
        k,
        deadline,
        |key| changed.contains(key),
        tail.iter().filter_map(|row| {
            row.vector
                .as_ref()
                .filter(|v| v.len() == query.len())
                .map(|v| (row.subject_key.as_str(), dot_product(query, v)))
        }),
        None,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Exact scans keep generation, tail visibility, and interruption controls explicit"
)]
fn exact_candidates_with_tail<'a>(
    generation: &GenerationReader,
    query: &[f32],
    k: usize,
    deadline: Option<Instant>,
    changed: impl Fn(&str) -> bool,
    tail_scores: impl Iterator<Item = (&'a str, f32)>,
    metrics: Option<&crate::storage::VectorQueryMetrics>,
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<ScoredSubject>, String> {
    let started = Instant::now();
    if let Some(metrics) = metrics {
        metrics.update(|progress| {
            progress.mode = "flat_exact";
            progress.phase = "vector_scan";
            progress.total_rows = Some(generation.total_rows());
        });
    }
    let mut top = BoundedTopK::new(k);
    let mut scanned = 0;
    for (segment, mask) in generation.segments() {
        for ordinal in 0..segment.flat.rows() {
            if ordinal % 64 == 0 && cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err("query_cancelled".into());
            }
            if ordinal % 256 == 0 {
                if let Some(metrics) = metrics {
                    metrics.update(|progress| {
                        progress.rows_scanned = scanned + ordinal;
                        progress.scan_ms = started.elapsed().as_secs_f64() * 1000.0;
                    });
                }
            }
            if ordinal % 4096 == 0
                && deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return Err("query_deadline_exceeded_during_flat_exact".to_string());
            }
            let key = segment.flat.key(ordinal)?;
            if !changed(key) && !mask.is_some_and(|keys| keys.contains(key)) {
                top.push(dot_product(query, &segment.flat.vector(ordinal)?), key);
            }
        }
        scanned += segment.flat.rows();
    }
    if let Some(metrics) = metrics {
        metrics.update(|progress| {
            progress.rows_scanned = scanned;
            progress.phase = "tail_merge";
            progress.scan_ms = started.elapsed().as_secs_f64() * 1000.0;
        });
    }
    for (index, (key, score)) in tail_scores.enumerate() {
        if index % 64 == 0 && cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("query_cancelled".into());
        }
        if index % 1024 == 0
            && deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err("query_deadline_exceeded_during_flat_exact".to_string());
        }
        top.push(score, key);
    }
    if let Some(metrics) = metrics {
        metrics.update(|progress| {
            progress.phase = "complete";
            progress.scan_ms = started.elapsed().as_secs_f64() * 1000.0;
        });
    }
    Ok(top.into_sorted())
}

pub fn spawn_startup_arm(app: AppHandle) {
    if !enabled() {
        tracing::info!("[CLIP:ANN] disabled by registry switch");
        return;
    }
    let state = app.state::<Arc<ClipAnnState>>().inner().clone();
    let Some(arm_token) = state.begin_arm() else {
        return;
    };
    spawn_arm(app, state, arm_token);
}

/// Reload an evicted reader without mistaking its absence in memory for a
/// missing or damaged persistent generation. Concurrent queries join one arm.
pub(crate) fn ensure_reader_loaded(app: &AppHandle) {
    if !enabled() {
        return;
    }
    let state = app.state::<Arc<ClipAnnState>>().inner().clone();
    if let Some(token) = state.begin_reader_reload() {
        spawn_arm(app.clone(), state.clone(), token);
    }
}

fn spawn_arm(app: AppHandle, state: Arc<ClipAnnState>, arm_token: u64) {
    #[derive(Debug)]
    enum StartupArmOutcome {
        Installed {
            generation: u64,
            rows: u64,
            expansion_search: u32,
        },
        Missing,
        Discarded,
    }
    tauri::async_runtime::spawn(async move {
        let _operation_guard = state.build_lock.lock().await;
        if !state.arm_is_current(arm_token) {
            return;
        }
        let storage = app.state::<Arc<StorageState>>().inner().clone();
        let load_storage = storage.clone();
        let load_state = state.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _publish_guard = load_storage.derived_generation_publish_guard();
            if load_storage.is_migration_in_progress() {
                return Err(GenerationLoadError::Deferred(
                    "ANN arm deferred during data migration".to_string(),
                ));
            }
            if !load_state.arm_is_current(arm_token) {
                return Ok(StartupArmOutcome::Discarded);
            }
            match load_current_generation(&load_storage)? {
                Some(reader) => {
                    let outcome = StartupArmOutcome::Installed {
                        generation: reader.manifest.generation,
                        rows: reader.total_rows() as u64,
                        expansion_search: reader.manifest.expansion_search,
                    };
                    if load_state.install_from_arm(arm_token, &load_storage, reader) {
                        Ok(outcome)
                    } else {
                        Ok(StartupArmOutcome::Discarded)
                    }
                }
                None => Ok(StartupArmOutcome::Missing),
            }
        })
        .await;
        match result {
            Ok(Ok(StartupArmOutcome::Installed {
                generation,
                rows,
                expansion_search,
            })) => {
                tracing::info!(
                    "[CLIP:ANN] armed generation={} rows={} ef_search={}",
                    generation,
                    rows,
                    expansion_search
                );
                state.emit_build_progress(&app);
            }
            Ok(Ok(StartupArmOutcome::Missing)) => {
                tracing::info!("[CLIP:ANN] no persistent generation; exact fallback active");
                if !state.finish_arm(arm_token, ArmStatus::Missing) {
                    return;
                }
                restore_recovery_progress(&app, &state, arm_token).await;
                drop(_operation_guard);
                spawn_missing_generation_bootstrap(app, state, arm_token);
            }
            Ok(Ok(StartupArmOutcome::Discarded)) => {}
            Ok(Err(error)) => {
                let (message, rebuild_required) = error.into_parts();
                tracing::warn!(rebuild_required, "[CLIP:ANN] reader arm failed: {message}");
                if state.fail_arm(arm_token, message, rebuild_required) && rebuild_required {
                    restore_recovery_progress(&app, &state, arm_token).await;
                    drop(_operation_guard);
                    spawn_missing_generation_bootstrap(app, state, arm_token);
                }
            }
            Err(error) => {
                state.fail_arm(
                    arm_token,
                    format!("ANN startup task failed: {error}"),
                    false,
                );
            }
        }
    });
}

/// Arrange a one-time bootstrap for an installation whose index is settled but
/// has no persisted generation yet.
async fn restore_recovery_progress(app: &AppHandle, state: &Arc<ClipAnnState>, token: u64) {
    let storage = app.state::<Arc<StorageState>>().inner().clone();
    let read_app = app.clone();
    let read_state = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _publish = storage.derived_generation_publish_guard();
        if storage.is_migration_in_progress() {
            return Ok(());
        }
        read_state.restore_recovery_progress(&read_app, &storage, token)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!("[CLIP:ANN] failed to restore construction progress: {error}")
        }
        Err(error) => tracing::warn!("[CLIP:ANN] construction progress task failed: {error}"),
    }
}

fn spawn_missing_generation_bootstrap(app: AppHandle, state: Arc<ClipAnnState>, token: u64) {
    tauri::async_runtime::spawn(async move {
        // Wait for the index sentinel (settled at startup by the legacy
        // discard task) and for any other maintenance task to finish, rather
        // than being postponed to the next launch.
        loop {
            if state.has_generation()
                || state.lifecycle_token() != token
                || !state.rebuild_required()
            {
                return;
            }
            let storage = app.state::<Arc<StorageState>>().inner().clone();
            let clip_done = storage
                .is_auto_migration_done(DerivedIndexKind::ClipImage, CLIP_VECTOR_SPACE_REVISION)
                .unwrap_or(false);
            if startup_bootstrap_ready(clip_done, crate::maintenance::is_active()) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        if state.has_generation() || state.lifecycle_token() != token || !state.rebuild_required() {
            return;
        }
        let result = maybe_rebuild(&app, false).await;
        match result {
            Ok(true) => tracing::info!("[CLIP:ANN] bootstrap queued the initial generation"),
            Ok(false) => tracing::info!("[CLIP:ANN] bootstrap found no query-visible vectors"),
            Err(error) => tracing::warn!("[CLIP:ANN] bootstrap failed: {error}"),
        }
    });
}

fn startup_bootstrap_ready(clip_done: bool, maintenance_active: bool) -> bool {
    clip_done && !maintenance_active
}

pub async fn maybe_rebuild(app: &AppHandle, force: bool) -> Result<bool, String> {
    if !enabled() {
        return Ok(false);
    }
    if !force && !app.state::<Arc<ClipAnnState>>().rebuild_required() {
        // Capture can finish many CLIP inputs without crossing a rebuild
        // threshold. Avoid an enqueue/start/complete WAL cycle per image.
        let storage = app.state::<Arc<StorageState>>().inner().clone();
        let needed = tokio::task::spawn_blocking(move || automatic_build_needed(&storage)).await;
        // Let the durable scheduler handle transient database errors.
        if matches!(needed, Ok(Ok(false))) {
            return Ok(false);
        }
    }
    app.state::<Arc<crate::background_scheduler::BackgroundSchedulerState>>()
        .enqueue(
            app,
            crate::background_scheduler::BackgroundTaskKind::AnnBuild,
            force,
        )?;
    Ok(true)
}

fn automatic_build_needed(storage: &StorageState) -> Result<bool, String> {
    match storage.ann_build_checkpoint() {
        Ok(None) => {}
        Ok(Some(state)) if state.phase == "complete" => {}
        _ => return Ok(true),
    }
    rebuild_needed(storage, false)
}

fn rebuild_needed(storage: &StorageState, force: bool) -> Result<bool, String> {
    let manifests = storage.ann_manifests(DerivedIndexKind::ClipImage)?;
    if force || manifests.is_none() {
        return storage.has_query_visible_embeddings(DerivedIndexKind::ClipImage);
    }
    let manifests = manifests.unwrap();
    let existing = manifests.current();
    // Each distinct tail row needs at least one epoch advance. A single
    // metadata read rules out a rebuild until even the minimum is possible.
    if !storage.ann_epoch_can_reach(existing.covered_epoch, REBUILD_TAIL_ROWS)? {
        return Ok(false);
    }
    let tail =
        storage.derived_ann_tail_count(DerivedIndexKind::ClipImage, existing.covered_epoch)?;
    let created = chrono::DateTime::parse_from_rfc3339(&existing.created_at)
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(&existing.created_at, "%Y-%m-%d %H:%M:%S")
                .map(|value| value.and_utc().fixed_offset())
        })
        .ok();
    let age = created.and_then(|value| {
        chrono::Utc::now()
            .signed_duration_since(value.with_timezone(&chrono::Utc))
            .to_std()
            .ok()
    });
    Ok(tail_rebuild_due(manifests.base.row_count, tail, age))
}

fn tail_rebuild_due(base_rows: u64, tail_rows: u64, age: Option<Duration>) -> bool {
    // A proportional threshold alone exceeds the query overlay cap above
    // 400k base rows. Leave half the cap for writes landing during a rebuild.
    let threshold = REBUILD_TAIL_ROWS
        .max(base_rows.saturating_mul(REBUILD_TAIL_PERCENT) / 100)
        .min(MAX_TAIL_ROWS / 2);
    tail_rows >= threshold
        && (tail_rows >= MAX_TAIL_ROWS * 3 / 4 || age.is_none_or(|age| age >= MIN_REBUILD_INTERVAL))
}

fn write_ann_snapshot_page(
    writer: &mut FlatFileWriter,
    dimensions: u32,
    written_rows: &mut u64,
    page: &[DerivedAnnSnapshotRow],
) -> Result<(), String> {
    for row in page {
        if row.dimensions != dimensions {
            return Err("ANN snapshot contains mixed dimensions".to_string());
        }
    }
    let keys: Vec<&str> = page.iter().map(|row| row.subject_key.as_str()).collect();
    let vectors: Vec<&[u8]> = page.iter().map(|row| row.vector_f32.as_slice()).collect();
    writer.push_keys(&keys)?;
    writer.push_vector_bytes(&vectors)?;
    *written_rows = written_rows.saturating_add(page.len() as u64);
    Ok(())
}

#[derive(Debug)]
enum GenerationLoadError {
    RebuildRequired(String),
    Deferred(String),
}

impl From<String> for GenerationLoadError {
    fn from(message: String) -> Self {
        Self::Deferred(message)
    }
}

impl From<std::io::Error> for GenerationLoadError {
    fn from(error: std::io::Error) -> Self {
        if matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
        ) {
            Self::RebuildRequired(format!(
                "ANN generation file is missing or truncated: {error}"
            ))
        } else {
            Self::Deferred(format!(
                "ANN generation file is temporarily unavailable: {error}"
            ))
        }
    }
}

impl From<AnnReadError> for GenerationLoadError {
    fn from(error: AnnReadError) -> Self {
        match error {
            AnnReadError::Io(error) => error.into(),
            AnnReadError::Invalid(message) => Self::RebuildRequired(message),
        }
    }
}

impl GenerationLoadError {
    fn into_parts(self) -> (String, bool) {
        match self {
            Self::RebuildRequired(message) => (message, true),
            Self::Deferred(message) => (message, false),
        }
    }
}

fn validate_generation_files(
    data_dir: &Path,
    manifest: &DerivedAnnGeneration,
) -> Result<(), GenerationLoadError> {
    validate_manifest(manifest).map_err(GenerationLoadError::RebuildRequired)?;
    let directory = data_dir.join("derived-indexes");
    for (name, expected) in [
        (&manifest.flat_file_name, &manifest.flat_checksum_sha256),
        (&manifest.ann_file_name, &manifest.ann_checksum_sha256),
    ] {
        let path = directory.join(name);
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(GenerationLoadError::RebuildRequired(
                    "ANN generation path is not a file".into(),
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(GenerationLoadError::RebuildRequired(format!(
                    "ANN generation file is missing: {name}"
                )))
            }
            Err(error) => {
                return Err(GenerationLoadError::Deferred(format!(
                    "ANN generation file is unavailable: {error}"
                )))
            }
        }
        if sha256_file(&path)? != *expected {
            return Err(GenerationLoadError::RebuildRequired(
                "ANN generation checksum mismatch".into(),
            ));
        }
    }
    Ok(())
}

fn load_current_generation(
    storage: &StorageState,
) -> Result<Option<GenerationReader>, GenerationLoadError> {
    let Some(manifests) = storage.ann_manifests(DerivedIndexKind::ClipImage)? else {
        return Ok(None);
    };
    let base = load_segment(storage, manifests.base)?;
    let Some(delta) = manifests.delta else {
        return Ok(Some(base));
    };
    let mut reader = load_segment(storage, delta)?;
    reader.attach_base(storage, Arc::new(base))?;
    Ok(Some(reader))
}

fn load_segment(
    storage: &StorageState,
    manifest: DerivedAnnGeneration,
) -> Result<GenerationReader, GenerationLoadError> {
    let data_dir = storage
        .data_dir
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    validate_generation_files(&data_dir, &manifest)?;
    let key_id = MappedFlatIndex::encryption_key_id(
        &data_dir
            .join("derived-indexes")
            .join(&manifest.flat_file_name),
    )?;
    let encryption = storage.protected_ann_read_key(&key_id)?;
    open_generation_validated(&data_dir, manifest, encryption)
}

fn open_generation_validated(
    data_dir: &Path,
    manifest: DerivedAnnGeneration,
    encryption: Arc<CipherKey>,
) -> Result<GenerationReader, GenerationLoadError> {
    validate_manifest(&manifest).map_err(GenerationLoadError::RebuildRequired)?;
    let directory = data_dir.join("derived-indexes");
    let flat_path = directory.join(&manifest.flat_file_name);
    let ann_path = directory.join(&manifest.ann_file_name);
    let flat = MappedFlatIndex::open_checked(&flat_path, encryption.clone())?;
    if flat.header.generation != manifest.generation
        || flat.header.covered_epoch != manifest.covered_epoch
        || flat.header.row_count != manifest.row_count
        || flat.header.dimensions != manifest.dimensions
        || flat.header.expansion_search != manifest.expansion_search
    {
        return Err(GenerationLoadError::RebuildRequired(
            "ANN flat header does not match manifest".into(),
        ));
    }
    let mut ann_file = fs::File::open(&ann_path)?;
    let size = ann_file.metadata()?.len();
    if size > 512 * 1024 * 1024 {
        return Err(GenerationLoadError::Deferred(
            "ANN graph exceeds the read memory budget".into(),
        ));
    }
    let mut encrypted = Vec::new();
    encrypted
        .try_reserve_exact(size as usize)
        .map_err(|error| {
            GenerationLoadError::Deferred(format!("ANN graph read allocation failed: {error}"))
        })?;
    encrypted.resize(size as usize, 0);
    ann_file.read_exact(&mut encrypted)?;
    let mut extra = [0u8; 1];
    if ann_file.read(&mut extra)? != 0 {
        return Err(GenerationLoadError::Deferred(
            "ANN graph changed while reading".into(),
        ));
    }
    let identity = flat
        .header
        .graph_identity(manifest.row_count)
        .map_err(GenerationLoadError::RebuildRequired)?;
    let ann_bytes = encryption
        .open(&identity, &encrypted)
        .map_err(GenerationLoadError::RebuildRequired)?;
    drop(encrypted);
    let metadata = Index::metadata_from_buffer(&ann_bytes).map_err(|error| {
        GenerationLoadError::RebuildRequired(format!("ANN metadata read failed: {error}"))
    })?;
    let options: usearch::IndexOptions = metadata.into();
    let index = Index::new(&options)
        .map_err(|error| GenerationLoadError::Deferred(format!("ANN view init failed: {error}")))?;
    // SAFETY: the authenticated graph bytes stay immutable in GenerationReader.
    // Its index is dropped before the backing bytes, including on load failure.
    unsafe { index.view_from_buffer(&ann_bytes) }.map_err(|error| {
        GenerationLoadError::RebuildRequired(format!("ANN buffer view failed: {error}"))
    })?;
    apply_expansion_search(&index, manifest.expansion_search as usize)
        .map_err(GenerationLoadError::Deferred)?;
    if index.expansion_search() != manifest.expansion_search as usize
        || index.dimensions() != manifest.dimensions as usize
        || index.size() != manifest.row_count as usize
        || index.connectivity() != manifest.connectivity as usize
        || index.metric_kind() != MetricKind::IP
        || index.scalar_kind() != ScalarKind::I8
    {
        return Err(GenerationLoadError::RebuildRequired(
            "ANN graph contract does not match manifest".into(),
        ));
    }
    if manifest.row_count > 0 {
        let probe = flat
            .vector(0)
            .map_err(GenerationLoadError::RebuildRequired)?;
        if !index.contains(1) {
            return Err(GenerationLoadError::RebuildRequired(
                "ANN self-test is missing the probe ordinal".into(),
            ));
        }
        let mut recovered = vec![0.0f32; manifest.dimensions as usize];
        let vectors_found = index.get(1, &mut recovered).map_err(|error| {
            GenerationLoadError::RebuildRequired(format!("ANN probe recovery failed: {error}"))
        })?;
        let recovered_cosine = validate_ann_recovered_probe(&probe, &recovered, vectors_found)
            .map_err(GenerationLoadError::RebuildRequired)?;
        let result = index.search(&probe, 1).map_err(|error| {
            GenerationLoadError::Deferred(format!("ANN self-test failed: {error}"))
        })?;
        validate_ann_search_result(&result.keys, &result.distances, manifest.row_count)
            .map_err(GenerationLoadError::RebuildRequired)?;
        tracing::info!(
            "[CLIP:ANN] self-test probe_key=1 returned_key={} distance={:.6} recovered_cosine={:.6}",
            result.keys[0],
            result.distances[0],
            recovered_cosine
        );
    }
    Ok(GenerationReader {
        manifest,
        base: None,
        flat,
        data_dir: data_dir.to_path_buf(),
        tail_cache: query_snapshot::TailCache::default(),
        index,
        _ann_bytes: ann_bytes,
        _ann_file: ann_file,
        last_used: Mutex::new(Instant::now()),
    })
}

fn apply_expansion_search(index: &Index, expansion_search: usize) -> Result<(), String> {
    index.change_expansion_search(expansion_search);
    if index.expansion_search() != expansion_search {
        return Err("ANN expansion_search was not restored".to_string());
    }
    Ok(())
}

fn validate_manifest(manifest: &DerivedAnnGeneration) -> Result<(), String> {
    if manifest.index_kind != DerivedIndexKind::ClipImage
        || manifest.model_id != CLIP_MODEL_ID
        || manifest.model_revision != CLIP_VECTOR_SPACE_REVISION
        || manifest.embedding_version != CLIP_EMBEDDING_VERSION
        || manifest.dimensions as usize != CLIP_DIMENSIONS
        || manifest.sidecar_format_version != FORMAT_VERSION
        || manifest.ann_format_version != ANN_FILE_FORMAT_VERSION
        || manifest.algorithm != ANN_ALGORITHM
        || manifest.implementation_version != ANN_IMPLEMENTATION_VERSION
        || manifest.metric != ANN_METRIC
        || manifest.quantization != ANN_QUANTIZATION
        || manifest.connectivity != ANN_CONNECTIVITY
        || manifest.expansion_add != ANN_EXPANSION_ADD
    {
        return Err("ANN generation model or format contract mismatch".to_string());
    }
    if manifest.flat_file_name != format!("clip_image-{}.cpdvec", manifest.generation)
        || manifest.ann_file_name != format!("clip_image-{}.cpdann", manifest.generation)
    {
        return Err("ANN generation file names do not match the generation".to_string());
    }
    Ok(())
}

struct PendingBuilder(Option<Child>);

impl PendingBuilder {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn child(&self) -> &Child {
        self.0.as_ref().expect("pending ANN builder is available")
    }

    fn child_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("pending ANN builder is available")
    }

    fn take(&mut self) -> Child {
        self.0.take().expect("pending ANN builder is available")
    }
}

impl Drop for PendingBuilder {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct BuilderJob(HANDLE);
// SAFETY: a Job Object is a kernel reference. The owned wrapper can move
// between scheduler threads; Drop remains its only CloseHandle owner.
unsafe impl Send for BuilderJob {}

impl Drop for BuilderJob {
    fn drop(&mut self) {
        // SAFETY: this wrapper uniquely owns the successful CreateJobObjectW
        // handle; Drop closes it once after its last use.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn create_builder_job() -> Result<BuilderJob, String> {
    // SAFETY: the new job handle is either returned to its owner or closed on
    // failure. The initialized limits buffer is sized and live through the call.
    unsafe {
        let handle = CreateJobObjectW(None, None)
            .map_err(|error| format!("Failed to create ANN builder job: {error:?}"))?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        limits.ProcessMemoryLimit = ANN_BUILDER_MEMORY_LIMIT_BYTES;
        if let Err(error) = SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            let _ = CloseHandle(handle);
            return Err(format!("Failed to constrain ANN builder job: {error:?}"));
        }
        Ok(BuilderJob(handle))
    }
}

fn assign_builder_job(job: &BuilderJob, child: &Child) -> Result<(), String> {
    // SAFETY: both owners retain their valid kernel handles during this call.
    // The API assigns the process without taking either handle's ownership.
    unsafe {
        let process_handle = HANDLE(child.as_raw_handle() as *mut _);
        AssignProcessToJobObject(job.0, process_handle)
            .map_err(|error| format!("Failed to assign ANN builder job: {error:?}"))
    }
}

#[tauri::command]
pub async fn clip_ann_retry_now(
    app: AppHandle,
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<crate::credential_manager::CredentialManagerState>>,
) -> Result<bool, String> {
    crate::settings_window::check_settings_ui(&window)?;
    crate::commands::check_auth_required(&credential_state)?;
    maybe_rebuild(&app, true).await
}

fn ann_failure_toast(state: &DerivedAnnBuildState) -> serde_json::Value {
    serde_json::json!({
        "id": format!("clip-ann-build-{}", state.last_failure_at),
        "type": "error",
        "titleKey": "notifications.ann_build.title",
        "messageKey": "notifications.ann_build.body",
        "details": state.last_error_code,
        "timestamp": parse_ann_timestamp(&state.last_failure_at)
            .map(|value| value.timestamp_millis())
            .unwrap_or_else(|| Utc::now().timestamp_millis()),
    })
}

#[tauri::command]
pub fn clip_ann_take_failure_notification(
    window: tauri::Window,
    storage: tauri::State<'_, Arc<StorageState>>,
) -> Result<Option<serde_json::Value>, String> {
    crate::commands::check_main_window(&window)?;
    storage
        .take_derived_ann_build_notification(DerivedIndexKind::ClipImage)
        .map(|state| state.as_ref().map(ann_failure_toast))
}

#[tauri::command]
pub fn clip_ann_ack_failure_notification(
    window: tauri::Window,
    storage: tauri::State<'_, Arc<StorageState>>,
) -> Result<(), String> {
    crate::commands::check_main_window(&window)?;
    storage.mark_derived_ann_build_notification_sent(DerivedIndexKind::ClipImage)
}

fn resolve_ml_executable(app: &AppHandle) -> Result<PathBuf, String> {
    if let Some(path) = find_existing_file_in_resources(app, "carbonpaper-ml.exe") {
        return Ok(path);
    }
    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            let sibling = dir.join("carbonpaper-ml.exe");
            if sibling.exists() {
                return Ok(sibling);
            }
        }
    }
    let development = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("debug")
        .join("carbonpaper-ml.exe");
    development
        .exists()
        .then_some(development)
        .ok_or_else(|| "carbonpaper-ml.exe was not found for ANN construction".to_string())
}

fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn ann_candidate_count(rows: usize, requested: usize) -> usize {
    requested
        .saturating_mul(4)
        .max(requested.saturating_add(64))
        .min(rows)
        .min(ANN_MAX_CANDIDATES)
}

pub(crate) fn expansion_search(rows: usize) -> usize {
    (rows / 600).max(3 * 800).clamp(96, ANN_MAX_CANDIDATES)
}

fn dot_product(query: &[f32], row: &[f32]) -> f32 {
    query.iter().zip(row).map(|(a, b)| a * b).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_manager::CredentialManagerState;

    fn test_storage(data_dir: &Path) -> StorageState {
        let credential = Arc::new(CredentialManagerState::new(data_dir.to_path_buf()));
        StorageState::new(data_dir.to_path_buf(), credential)
    }

    pub(super) fn test_manifest(
        generation: u64,
        rows: u64,
        dimensions: u32,
    ) -> DerivedAnnGeneration {
        DerivedAnnGeneration {
            index_kind: DerivedIndexKind::ClipImage,
            generation,
            covered_epoch: 1,
            flat_file_name: format!("clip_image-{generation}.cpdvec"),
            flat_checksum_sha256: String::new(),
            ann_file_name: format!("clip_image-{generation}.cpdann"),
            ann_checksum_sha256: String::new(),
            row_count: rows,
            dimensions,
            model_id: CLIP_MODEL_ID.to_string(),
            model_revision: CLIP_VECTOR_SPACE_REVISION.to_string(),
            embedding_version: CLIP_EMBEDDING_VERSION,
            sidecar_format_version: FORMAT_VERSION,
            ann_format_version: ANN_FILE_FORMAT_VERSION,
            algorithm: ANN_ALGORITHM.to_string(),
            implementation_version: ANN_IMPLEMENTATION_VERSION.to_string(),
            metric: ANN_METRIC.to_string(),
            quantization: ANN_QUANTIZATION.to_string(),
            connectivity: ANN_CONNECTIVITY,
            expansion_add: ANN_EXPANSION_ADD,
            expansion_search: 96,
            created_at: String::new(),
        }
    }

    pub(super) fn test_reader(
        data_dir: &Path,
        generation: u64,
        keys: &[&str],
        vectors: &[Vec<f32>],
    ) -> GenerationReader {
        test_reader_with_key(
            data_dir,
            generation,
            keys,
            vectors,
            crate::ann_format::test_key(),
            1,
        )
    }

    fn test_reader_with_key(
        data_dir: &Path,
        generation: u64,
        keys: &[&str],
        vectors: &[Vec<f32>],
        encryption: Arc<CipherKey>,
        epoch: u64,
    ) -> GenerationReader {
        assert_eq!(keys.len(), vectors.len());
        let dimensions = vectors.first().map(Vec::len).unwrap_or(2) as u32;
        let directory = data_dir.join("derived-indexes");
        fs::create_dir_all(&directory).unwrap();
        let flat_path = directory.join(format!("clip_image-{generation}.cpdvec"));
        let ann_path = directory.join(format!("clip_image-{generation}.cpdann"));
        let key_bytes = keys.iter().map(|key| key.len() as u64).sum();
        let header = Header::for_snapshot(
            generation,
            epoch,
            keys.len() as u64,
            dimensions,
            "clip_image",
            CLIP_MODEL_ID,
            CLIP_VECTOR_SPACE_REVISION,
            96,
            key_bytes,
            &encryption,
            crate::ann_format::TEST_SNAPSHOT_ID,
        )
        .unwrap();
        let mut writer = FlatFileWriter::create(&flat_path, header, encryption.clone()).unwrap();
        for key in keys {
            writer.push_key(key).unwrap();
        }
        for vector in vectors {
            writer.push_vector(vector).unwrap();
        }
        writer.finish().unwrap();
        let flat = MappedFlatIndex::open(&flat_path, encryption.clone()).unwrap();

        let options = usearch::IndexOptions {
            dimensions: dimensions as usize,
            metric: MetricKind::IP,
            quantization: ScalarKind::I8,
            connectivity: ANN_CONNECTIVITY as usize,
            expansion_add: ANN_EXPANSION_ADD as usize,
            expansion_search: 96,
            ..Default::default()
        };
        let built = Index::new(&options).unwrap();
        built.reserve(keys.len()).unwrap();
        for (ordinal, vector) in vectors.iter().enumerate() {
            built.add(ordinal as u64 + 1, vector).unwrap();
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&ann_path)
            .unwrap();
        let mut ann_bytes = Zeroizing::new(vec![0u8; built.serialized_length()]);
        built.save_to_buffer(&mut ann_bytes).unwrap();
        fs::write(
            &ann_path,
            encryption
                .seal(
                    &flat.header.graph_identity(keys.len() as u64).unwrap(),
                    &ann_bytes,
                )
                .unwrap(),
        )
        .unwrap();
        drop(built);
        let metadata = Index::metadata_from_buffer(&ann_bytes).unwrap();
        let index = Index::new(&metadata.into()).unwrap();
        // SAFETY: these bytes were serialized by usearch and remain immutable
        // in the fixture reader, whose index is dropped before the buffer.
        unsafe { index.view_from_buffer(&ann_bytes) }.unwrap();
        apply_expansion_search(&index, 96).unwrap();

        let mut manifest = test_manifest(generation, keys.len() as u64, dimensions);
        manifest.covered_epoch = epoch;
        manifest.flat_checksum_sha256 = sha256_file(&flat_path).unwrap();
        manifest.ann_checksum_sha256 = sha256_file(&ann_path).unwrap();
        GenerationReader {
            manifest,
            base: None,
            flat,
            data_dir: data_dir.to_path_buf(),
            tail_cache: query_snapshot::TailCache::default(),
            index,
            _ann_bytes: ann_bytes,
            _ann_file: file,
            last_used: Mutex::new(Instant::now()),
        }
    }

    #[test]
    fn candidate_count_is_bounded_and_overfetches() {
        assert_eq!(ann_candidate_count(10, 2), 10);
        assert!(ann_candidate_count(100_000, 200) >= 800);
        assert_eq!(ann_candidate_count(1_000_000, 20_000), ANN_MAX_CANDIDATES);
    }

    #[test]
    fn ann_expansion_covers_the_requested_page_and_remains_bounded() {
        let mut previous = 0;
        for rows in [0, 1, 50_000, 600_000, usize::MAX] {
            let expansion = expansion_search(rows);
            assert!(expansion > 0 && expansion <= ANN_MAX_CANDIDATES);
            assert!(expansion >= previous);
            for page in [1, 20, 200] {
                assert!(expansion >= ann_candidate_count(rows, page));
            }
            previous = expansion;
        }
    }

    #[test]
    fn startup_bootstrap_waits_for_clip_migration_and_an_idle_maintenance_guard() {
        assert!(!startup_bootstrap_ready(false, false));
        assert!(!startup_bootstrap_ready(true, true));
        assert!(startup_bootstrap_ready(true, false));
    }

    #[test]
    fn large_indexes_rebuild_before_the_query_tail_cap() {
        for rows in [100_000, 400_000, 1_000_000, 2_000_000, u64::MAX] {
            assert!(!tail_rebuild_due(
                rows,
                REBUILD_TAIL_ROWS - 1,
                Some(MIN_REBUILD_INTERVAL)
            ));
            assert!(tail_rebuild_due(
                rows,
                MAX_TAIL_ROWS / 2,
                Some(MIN_REBUILD_INTERVAL)
            ));
            assert!(!tail_rebuild_due(
                rows,
                MAX_TAIL_ROWS / 2,
                Some(Duration::ZERO)
            ));
            assert!(tail_rebuild_due(
                rows,
                MAX_TAIL_ROWS * 3 / 4,
                Some(Duration::ZERO)
            ));
        }
    }

    #[test]
    fn transient_failures_back_off_and_open_after_three_attempts() {
        let first = classify_ann_failure("temporary builder failure", 1);
        let second = classify_ann_failure("temporary builder failure", 2);
        let third = classify_ann_failure("temporary builder failure", 3);
        let fourth = classify_ann_failure("temporary builder failure", 4);

        assert_eq!(first.delay, Duration::from_secs(15 * 60));
        assert!(!first.circuit_open);
        assert!(!first.notify);
        assert_eq!(second.delay, Duration::from_secs(60 * 60));
        assert!(!second.circuit_open);
        assert_eq!(third.delay, Duration::from_secs(6 * 60 * 60));
        assert!(third.circuit_open);
        assert!(third.notify);
        assert_eq!(fourth.delay, Duration::from_secs(24 * 60 * 60));
        assert!(fourth.circuit_open);
    }

    #[test]
    fn deterministic_failures_open_the_circuit_immediately() {
        for (error, code) in [
            (
                "carbonpaper-ml.exe was not found for ANN construction",
                "builder_missing",
            ),
            ("Failed to constrain ANN builder job", "job_object_failed"),
            ("ANN builder failed: out of memory", "out_of_memory"),
            ("Failed to write graph: os error 112", "disk_full"),
        ] {
            let policy = classify_ann_failure(error, 1);
            assert_eq!(policy.code, code);
            assert_eq!(policy.delay, ANN_PERMANENT_FAILURE_BACKOFF);
            assert!(policy.circuit_open);
            assert!(policy.notify);
        }
    }

    #[test]
    fn retry_gate_respects_deadline_but_force_bypasses_it() {
        let now = Utc::now();
        let state = DerivedAnnBuildState {
            index_kind: DerivedIndexKind::ClipImage,
            consecutive_failures: 1,
            last_failure_at: now.to_rfc3339(),
            next_retry_at: (now + ChronoDuration::minutes(15)).to_rfc3339(),
            last_error_code: "build_failed".to_string(),
            last_error: "temporary".to_string(),
            circuit_open: false,
            notification_sent: false,
        };
        assert!(!ann_retry_due(Some(&state), now, false));
        assert!(ann_retry_due(Some(&state), now, true));
        assert!(ann_retry_due(
            Some(&state),
            now + ChronoDuration::minutes(16),
            false
        ));

        let mut corrupt = state;
        corrupt.next_retry_at = "not-a-timestamp".to_string();
        assert!(!ann_retry_due(Some(&corrupt), now, false));
        assert!(ann_retry_due(Some(&corrupt), now, true));
    }

    #[test]
    fn manifest_rejects_parent_paths_and_generation_mismatches() {
        let mut manifest = test_manifest(7, 1, CLIP_DIMENSIONS as u32);
        manifest.flat_file_name = "../evil.cpdvec".to_string();
        assert!(validate_manifest(&manifest).is_err());

        let mut manifest = test_manifest(7, 1, CLIP_DIMENSIONS as u32);
        manifest.flat_file_name = "clip_image-8.cpdvec".to_string();
        assert!(validate_manifest(&manifest).is_err());

        let mut manifest = test_manifest(7, 1, CLIP_DIMENSIONS as u32);
        manifest.ann_file_name = "clip_image-8.cpdann".to_string();
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn bounded_topk_matches_full_sort_including_tied_keys() {
        let rows = [
            (0.5, "z"),
            (0.9, "b"),
            (0.9, "a"),
            (0.4, "c"),
            (0.9, "d"),
            (0.9, "c"),
            (-0.1, "aa"),
        ];
        let mut full: Vec<ScoredSubject> = rows
            .iter()
            .map(|(score, subject_key)| ScoredSubject {
                subject_key: (*subject_key).to_string(),
                score: *score,
            })
            .collect();
        full.sort_unstable_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.subject_key.cmp(&b.subject_key))
        });
        full.truncate(4);

        let mut bounded = BoundedTopK::new(4);
        for (score, subject_key) in rows {
            bounded.push(score, subject_key);
        }
        assert_eq!(bounded.into_sorted(), full);
    }

    #[test]
    fn both_search_paths_mask_deletions_and_keep_the_latest_version_across_graphs() {
        let temp = tempfile::tempdir().unwrap();
        let base = Arc::new(test_reader(
            temp.path(),
            30,
            &["deleted", "updated", "untouched", "later"],
            &[
                vec![1.0, 0.0],
                vec![1.0, 0.0],
                vec![0.6, 0.8],
                vec![1.0, 0.0],
            ],
        ));
        let mut delta = test_reader(
            temp.path(),
            31,
            &["updated", "added", "later"],
            &[vec![0.0, 1.0], vec![0.8, 0.6], vec![1.0, 0.0]],
        );
        delta.base = Some(MaskedBase {
            reader: Arc::clone(&base),
            // A later mutation can move a key out of the loaded mask. The
            // exact tail must still suppress both versions of that key.
            changed: ["deleted", "updated", "added"].map(String::from).into(),
        });
        let tail = [
            DerivedAnnTailRow {
                subject_key: "later".into(),
                vector: None,
            },
            DerivedAnnTailRow {
                subject_key: "added".into(),
                vector: Some(vec![1.0, 0.0]),
            },
        ];
        let q = [1.0, 0.0];
        let found = ann_candidates(&delta, &tail, &q, 10, None).unwrap();
        assert_eq!(
            found,
            exact_candidates(&delta, &tail, &q, 10, None).unwrap()
        );
        assert_eq!(
            found
                .iter()
                .map(|row| (row.subject_key.as_str(), row.score))
                .collect::<Vec<_>>(),
            [("added", 1.0), ("untouched", 0.6), ("updated", 0.0)]
        );
        assert_eq!(exact_candidates(&base, &[], &q, 10, None).unwrap().len(), 4);
    }

    #[test]
    fn ann_topk_matches_exact_merge_with_updates_tombstones_and_ties() {
        let temp = tempfile::tempdir().unwrap();
        let reader = test_reader(
            temp.path(),
            30,
            &["a", "b", "c", "d"],
            &[
                vec![1.0, 0.0],
                vec![0.0, 1.0],
                vec![0.8, 0.6],
                vec![0.6, 0.8],
            ],
        );
        let tail = vec![
            DerivedAnnTailRow {
                subject_key: "a".to_string(),
                vector: Some(vec![0.2, 0.98]),
            },
            DerivedAnnTailRow {
                subject_key: "b".to_string(),
                vector: Some(vec![1.0, 0.0]),
            },
            DerivedAnnTailRow {
                subject_key: "c".to_string(),
                vector: None,
            },
            DerivedAnnTailRow {
                subject_key: "new-z".to_string(),
                vector: Some(vec![0.9, 0.44]),
            },
            DerivedAnnTailRow {
                subject_key: "new-a".to_string(),
                vector: Some(vec![0.9, 0.44]),
            },
        ];
        for k in [1, 2, 3, 10] {
            let actual = ann_candidates(&reader, &tail, &[1.0, 0.0], k, None).unwrap();
            let expected = exact_candidates(&reader, &tail, &[1.0, 0.0], k, None).unwrap();
            assert_eq!(actual, expected);
        }
        let keys: Vec<_> = ann_candidates(&reader, &tail, &[1.0, 0.0], 10, None)
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.subject_key)
            .collect();
        assert_eq!(keys, ["b", "new-a", "new-z", "d", "a"]);
    }

    #[test]
    fn ann_stops_before_searching_an_expired_query() {
        let temp = tempfile::tempdir().unwrap();
        let reader = test_reader(temp.path(), 31, &["a"], &[vec![1.0, 0.0]]);
        assert_eq!(
            ann_candidates(&reader, &[], &[1.0, 0.0], 1, Some(Instant::now())).unwrap_err(),
            "query_deadline_exceeded_during_ann"
        );
    }

    #[test]
    fn disarm_prevents_an_old_startup_token_from_installing() {
        let temp = tempfile::tempdir().unwrap();
        let storage = test_storage(temp.path());
        let state = ClipAnnState::default();
        let token = state.begin_arm().unwrap();
        state.disarm();

        assert!(!state.install_from_arm(
            token,
            &storage,
            test_reader(temp.path(), 11, &["a"], &[vec![1.0, 0.0]])
        ));
        assert!(!state.has_generation());
    }

    #[test]
    fn disarm_prevents_an_old_rebuild_token_from_installing() {
        let temp = tempfile::tempdir().unwrap();
        let storage = test_storage(temp.path());
        let state = ClipAnnState::default();
        let token = state.lifecycle_token();
        state.disarm();
        let prepared =
            PreparedGeneration::new(test_reader(temp.path(), 12, &["a"], &[vec![1.0, 0.0]]));
        let flat_path = temp
            .path()
            .join("derived-indexes")
            .join(&prepared.reader().manifest.flat_file_name);
        let ann_path = temp
            .path()
            .join("derived-indexes")
            .join(&prepared.reader().manifest.ann_file_name);

        assert!(!state
            .publish_from_lifecycle(token, &storage, prepared)
            .unwrap());
        assert!(!state.has_generation());
        assert!(!flat_path.exists());
        assert!(!ann_path.exists());
    }

    #[test]
    fn database_replacement_discards_rebuild_waiting_on_publish_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(test_storage(temp.path()));
        let state = Arc::new(ClipAnnState::default());
        let lifecycle_token = state.lifecycle_token();
        let replacement_guard = storage.derived_generation_publish_guard();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let build_storage = storage.clone();
        let build_state = state.clone();
        let build_path = temp.path().to_path_buf();
        let builder = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _publish_guard = build_storage.derived_generation_publish_guard();
            acquired_tx.send(()).unwrap();
            let prepared =
                PreparedGeneration::new(test_reader(&build_path, 15, &["old"], &[vec![1.0, 0.0]]));
            let flat_path = build_path
                .join("derived-indexes")
                .join(&prepared.reader().manifest.flat_file_name);
            let ann_path = build_path
                .join("derived-indexes")
                .join(&prepared.reader().manifest.ann_file_name);
            let published = build_state
                .publish_from_lifecycle(lifecycle_token, &build_storage, prepared)
                .unwrap();
            (published, flat_path, ann_path)
        });

        started_rx.recv().unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(50)).is_err());
        state.disarm();
        drop(replacement_guard);

        acquired_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let (published, flat_path, ann_path) = builder.join().unwrap();
        assert!(!published);
        assert!(!state.has_generation());
        assert!(!flat_path.exists());
        assert!(!ann_path.exists());
        assert!(state.begin_arm().is_some());
    }

    #[test]
    fn reader_switch_waits_for_old_tail_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(test_storage(temp.path()));
        let state = Arc::new(ClipAnnState::default());
        state.install_for_test(test_reader(temp.path(), 20, &["old"], &[vec![1.0, 0.0]]));
        let replacement = test_reader(
            temp.path(),
            21,
            &["old", "new"],
            &[vec![1.0, 0.0], vec![0.0, 1.0]],
        );

        let (tail_started_tx, tail_started_rx) = std::sync::mpsc::channel();
        let (release_tail_tx, release_tail_rx) = std::sync::mpsc::channel();
        let query_state = state.clone();
        let query_storage = storage.clone();
        let query = std::thread::spawn(move || {
            let (reader, tail) = query_state
                .generation_snapshot_with_tail(&query_storage, |generation| {
                    tail_started_tx
                        .send(generation.manifest.covered_epoch)
                        .unwrap();
                    release_tail_rx.recv().unwrap();
                    Ok(vec![DerivedAnnTailRow {
                        subject_key: "new".to_string(),
                        vector: Some(vec![0.0, 1.0]),
                    }])
                })
                .unwrap()
                .unwrap();
            (reader.manifest.generation, tail)
        });

        assert_eq!(tail_started_rx.recv().unwrap(), 1);
        let (install_started_tx, install_started_rx) = std::sync::mpsc::channel();
        let (install_done_tx, install_done_rx) = std::sync::mpsc::channel();
        let install_state = state.clone();
        let installer = std::thread::spawn(move || {
            install_started_tx.send(()).unwrap();
            install_state.install_for_test(replacement);
            install_done_tx.send(()).unwrap();
        });
        install_started_rx.recv().unwrap();
        assert!(install_done_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err());

        release_tail_tx.send(()).unwrap();
        let (generation, tail) = query.join().unwrap();
        assert_eq!(generation, 20);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].subject_key, "new");
        install_done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        installer.join().unwrap();
        assert_eq!(state.pin_generation().unwrap().manifest.generation, 21);
    }

    #[test]
    fn migration_guard_cannot_overlap_reader_installation() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(test_storage(temp.path()));
        let state = Arc::new(ClipAnnState::default());
        let token = state.begin_arm().unwrap();
        let (reader_ready_tx, reader_ready_rx) = std::sync::mpsc::channel();
        let (install_tx, install_rx) = std::sync::mpsc::channel();
        let (migration_acquired_tx, migration_acquired_rx) = std::sync::mpsc::channel();
        let install_storage = storage.clone();
        let install_state = state.clone();
        let install_path = temp.path().to_path_buf();
        let installer = std::thread::spawn(move || {
            let _publish_guard = install_storage.derived_generation_publish_guard();
            let reader = test_reader(&install_path, 13, &["a"], &[vec![1.0, 0.0]]);
            reader_ready_tx.send(()).unwrap();
            install_rx.recv().unwrap();
            assert!(install_state.install_from_arm(token, &install_storage, reader));
        });

        reader_ready_rx.recv().unwrap();
        let migration_storage = storage.clone();
        let migration = std::thread::spawn(move || {
            let _publish_guard = migration_storage.derived_generation_publish_guard();
            migration_acquired_tx.send(()).unwrap();
        });
        assert!(migration_acquired_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err());
        install_tx.send(()).unwrap();
        installer.join().unwrap();
        migration_acquired_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        migration.join().unwrap();
        assert!(state.has_generation());
    }

    #[test]
    fn flat_exact_stops_after_the_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let reader = test_reader(
            temp.path(),
            14,
            &["a", "b"],
            &[vec![1.0, 0.0], vec![0.0, 1.0]],
        );
        let error = exact_candidates(
            &reader,
            &[],
            &[1.0, 0.0],
            1,
            Some(std::time::Instant::now()),
        )
        .unwrap_err();
        assert_eq!(error, "query_deadline_exceeded_during_flat_exact");
    }

    #[test]
    fn disarm_does_not_invalidate_an_in_flight_reader() {
        let temp = tempfile::tempdir().unwrap();
        let flat_path = temp.path().join("flat.cpdvec");
        let ann_path = temp.path().join("graph.cpdann");
        let header = Header::for_snapshot(
            1,
            1,
            1,
            2,
            "clip_image",
            CLIP_MODEL_ID,
            CLIP_VECTOR_SPACE_REVISION,
            96,
            1,
            &crate::ann_format::test_key(),
            crate::ann_format::TEST_SNAPSHOT_ID,
        )
        .unwrap();
        let mut writer =
            FlatFileWriter::create(&flat_path, header, crate::ann_format::test_key()).unwrap();
        writer.push_key("a").unwrap();
        writer.push_vector(&[1.0, 0.0]).unwrap();
        writer.finish().unwrap();
        let flat = MappedFlatIndex::open(&flat_path, crate::ann_format::test_key()).unwrap();
        let options = usearch::IndexOptions {
            dimensions: 2,
            metric: MetricKind::IP,
            quantization: ScalarKind::I8,
            connectivity: ANN_CONNECTIVITY as usize,
            expansion_add: ANN_EXPANSION_ADD as usize,
            expansion_search: 96,
            ..Default::default()
        };
        let built = Index::new(&options).unwrap();
        built.reserve(1).unwrap();
        built.add(1, &[1.0, 0.0]).unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&ann_path)
            .unwrap();
        let mut ann_bytes = Zeroizing::new(vec![0u8; built.serialized_length()]);
        built.save_to_buffer(&mut ann_bytes).unwrap();
        fs::write(
            &ann_path,
            crate::ann_format::test_key()
                .seal(&flat.header.graph_identity(1).unwrap(), &ann_bytes)
                .unwrap(),
        )
        .unwrap();
        drop(built);
        let metadata = Index::metadata_from_buffer(&ann_bytes).unwrap();
        let index = Index::new(&metadata.into()).unwrap();
        // SAFETY: the fixture owns the serialized graph bytes for the reader's
        // lifetime; its index is dropped before those immutable backing bytes.
        unsafe { index.view_from_buffer(&ann_bytes) }.unwrap();

        let state = ClipAnnState::default();
        state.install_for_test(GenerationReader {
            base: None,
            manifest: DerivedAnnGeneration {
                index_kind: DerivedIndexKind::ClipImage,
                generation: 1,
                covered_epoch: 1,
                flat_file_name: "flat.cpdvec".to_string(),
                flat_checksum_sha256: String::new(),
                ann_file_name: "graph.cpdann".to_string(),
                ann_checksum_sha256: String::new(),
                row_count: 1,
                dimensions: 2,
                model_id: CLIP_MODEL_ID.to_string(),
                model_revision: CLIP_VECTOR_SPACE_REVISION.to_string(),
                embedding_version: CLIP_EMBEDDING_VERSION,
                sidecar_format_version: FORMAT_VERSION,
                ann_format_version: ANN_FILE_FORMAT_VERSION,
                algorithm: ANN_ALGORITHM.to_string(),
                implementation_version: ANN_IMPLEMENTATION_VERSION.to_string(),
                metric: ANN_METRIC.to_string(),
                quantization: ANN_QUANTIZATION.to_string(),
                connectivity: ANN_CONNECTIVITY,
                expansion_add: ANN_EXPANSION_ADD,
                expansion_search: 96,
                created_at: String::new(),
            },
            flat,
            data_dir: temp.path().to_path_buf(),
            tail_cache: query_snapshot::TailCache::default(),
            index,
            _ann_bytes: ann_bytes,
            _ann_file: file,
            last_used: Mutex::new(Instant::now()),
        });
        let pinned = state.pin_generation().unwrap();
        state.disarm();
        assert!(!state.has_generation());
        assert_eq!(pinned.flat.key(0).unwrap(), "a");
        assert_eq!(pinned.index.search(&[1.0, 0.0], 1).unwrap().keys, vec![1]);
    }

    #[test]
    fn a_restored_ann_index_searches_after_expansion_is_reapplied() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("restored.usearch");
        let options = usearch::IndexOptions {
            dimensions: 2,
            metric: MetricKind::IP,
            quantization: ScalarKind::I8,
            ..Default::default()
        };
        let index = Index::new(&options).unwrap();
        index.reserve(2).unwrap();
        index.add(1, &[1.0f32, 0.0]).unwrap();
        index.add(2, &[0.0f32, 1.0]).unwrap();
        index.save(path.to_str().unwrap()).unwrap();
        drop(index);
        let restored = Index::new(&options).unwrap();
        restored.load(path.to_str().unwrap()).unwrap();
        let expansion = expansion_search(restored.size());
        apply_expansion_search(&restored, expansion).unwrap();
        assert_eq!(restored.expansion_search(), expansion);
        assert_eq!(restored.search(&[1.0f32, 0.0], 1).unwrap().keys, vec![1]);
    }

    #[test]
    fn idle_reader_release_keeps_pinned_graph_valid_until_the_query_drops() {
        let temp = tempfile::tempdir().unwrap();
        let reader = test_reader(temp.path(), 45, &["a"], &[vec![1.0, 0.0]]);
        let state = ClipAnnState::default();
        state.install_for_test(reader);
        let pinned = state.pin_generation().unwrap();
        let lifetime = Arc::downgrade(&pinned);
        assert!(!state.evict_reader_if_idle(Duration::from_secs(300)));
        *pinned.last_used.lock().unwrap() = Instant::now() - Duration::from_secs(301);
        assert!(state.evict_reader_if_idle(Duration::from_secs(300)));
        assert!(!state.has_generation());
        assert_eq!(pinned.index.search(&[1.0, 0.0], 1).unwrap().keys, vec![1]);
        assert_eq!(&*pinned.flat.vector(0).unwrap(), &[1.0, 0.0]);
        drop(pinned);
        assert!(lifetime.upgrade().is_none());
    }

    #[test]
    fn search_readiness_distinguishes_missing_and_unloaded_readers() {
        let state = ClipAnnState::default();
        let token = state.begin_arm().unwrap();
        assert_eq!(
            state.search_status_enabled(true).fallback_reason,
            Some("generation_loading")
        );
        state.finish_arm(token, ArmStatus::Missing);
        let missing = state.search_status_enabled(true);
        assert!(!missing.ready);
        assert_eq!(missing.fallback_reason, Some("generation_missing"));

        let temp = tempfile::tempdir().unwrap();
        state.install_for_test(test_reader(temp.path(), 46, &["a"], &[vec![1.0, 0.0]]));
        let ready = state.search_status_enabled(true);
        assert!(ready.ready);
        assert_eq!(ready.ann_generation, Some(46));
        assert_eq!(ready.fallback_reason, None);
        assert!(!state.search_status_enabled(false).ready);
        assert!(state.evict_reader_if_idle(Duration::ZERO));
        assert_eq!(
            state.search_status_enabled(true).fallback_reason,
            Some("reader_unloaded")
        );
    }

    fn persistent_test_generation() -> (tempfile::TempDir, StorageState, ClipAnnState) {
        let temp = tempfile::tempdir().unwrap();
        let storage = crate::storage::test_storage_with_schema(temp.path().to_path_buf());
        let mut vector = vec![0.0; CLIP_DIMENSIONS];
        vector[0] = 1.0;
        let reader = test_reader_with_key(
            temp.path(),
            91,
            &["a"],
            &[vector],
            storage.protected_ann_write_key().unwrap(),
            0,
        );
        let state = ClipAnnState::default();
        assert!(state
            .publish_from_lifecycle(
                state.lifecycle_token(),
                &storage,
                PreparedGeneration::new(reader)
            )
            .unwrap());
        (temp, storage, state)
    }

    #[test]
    fn evicted_reader_reloads_the_same_persistent_generation_without_rebuilding() {
        let (temp, storage, state) = persistent_test_generation();
        let manifest = storage
            .get_derived_ann_generation(DerivedIndexKind::ClipImage)
            .unwrap()
            .unwrap();
        assert!(state.evict_reader_if_idle(Duration::ZERO));
        assert!(!state.rebuild_required());
        assert!(!automatic_build_needed(&storage).unwrap());
        assert!(
            !state.has_generation(),
            "a maintenance check must leave an evicted reader cold"
        );
        let token = state
            .begin_reader_reload()
            .expect("the next query starts a reload");
        assert!(
            state.begin_reader_reload().is_none(),
            "concurrent queries join the same reload"
        );
        let reader = load_current_generation(&storage).unwrap().unwrap();
        assert!(state.install_from_arm(token, &storage, reader));
        assert_eq!(
            state.pin_generation().unwrap().manifest.generation,
            manifest.generation
        );
        assert_eq!(
            storage
                .get_derived_ann_generation(DerivedIndexKind::ClipImage)
                .unwrap()
                .unwrap()
                .generation,
            manifest.generation
        );
        assert_eq!(
            sha256_file(
                &temp
                    .path()
                    .join("derived-indexes")
                    .join(manifest.ann_file_name)
            )
            .unwrap(),
            manifest.ann_checksum_sha256
        );
        assert!(state.resumable_worker.try_lock().unwrap().is_none());
    }

    #[test]
    fn missing_or_corrupt_persistent_files_require_reconstruction() {
        for corrupt in [false, true] {
            let (temp, storage, state) = persistent_test_generation();
            assert!(state.evict_reader_if_idle(Duration::ZERO));
            let path = temp.path().join("derived-indexes/clip_image-91.cpdann");
            if corrupt {
                fs::write(&path, b"damaged graph").unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            let token = state.begin_reader_reload().unwrap();
            let (message, rebuild) = match load_current_generation(&storage) {
                Err(error) => error.into_parts(),
                Ok(_) => panic!("a missing or damaged graph must not be loaded"),
            };
            assert!(rebuild);
            assert!(state.fail_arm(token, message, rebuild));
            assert!(state.rebuild_required());
            assert!(
                state.begin_reader_reload().is_none(),
                "queries must leave recovery to the builder"
            );
            assert_eq!(
                storage
                    .get_derived_ann_generation(DerivedIndexKind::ClipImage)
                    .unwrap()
                    .unwrap()
                    .generation,
                91
            );
        }
    }

    #[test]
    fn temporarily_locked_generation_retries_loading_without_reconstruction() {
        use std::os::windows::fs::OpenOptionsExt;

        let (temp, storage, state) = persistent_test_generation();
        assert!(state.evict_reader_if_idle(Duration::ZERO));
        let path = temp.path().join("derived-indexes/clip_image-91.cpdann");
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let token = state.begin_reader_reload().unwrap();
        let (message, rebuild) = match load_current_generation(&storage) {
            Err(error) => error.into_parts(),
            Ok(_) => panic!("a locked graph must defer loading"),
        };
        assert!(!rebuild);
        assert!(state.fail_arm(token, message, rebuild));
        assert!(!state.rebuild_required());
        drop(locked);
        let token = state.begin_reader_reload().unwrap();
        let reader = load_current_generation(&storage).unwrap().unwrap();
        assert!(state.install_from_arm(token, &storage, reader));
        assert_eq!(state.pin_generation().unwrap().manifest.generation, 91);
    }

    #[test]
    fn deferred_reader_authorization_can_retry_without_requesting_reconstruction() {
        let state = ClipAnnState::default();
        let token = state.begin_reader_reload().unwrap();
        let (message, rebuild) =
            GenerationLoadError::from("AUTH_REQUIRED".to_string()).into_parts();
        assert!(!rebuild);
        assert!(state.fail_arm(token, message, rebuild));
        assert!(!state.rebuild_required());
        assert!(state.begin_reader_reload().is_some());
    }
}
