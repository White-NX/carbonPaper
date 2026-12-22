use super::{meter, workload, StorageState};
use crate::{
    credential_manager::{cng_tests, CredentialManagerState},
    processing_stage::{Broker, ProcessingStaging},
};
use carbonpaper_app_bound::{
    crypto::{self, KeyProtector},
    ledger::{Ledger, Principal},
    protocol::{self, BrokerError, Request, Response, RuntimeRole, TaskKey},
};
use roaring::RoaringBitmap;
use rusqlite::{config::DbConfig, Connection};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc, Mutex,
    },
};

// Real ledger with a run-local protector instead of DPAPI or a service pipe.
struct Protector {
    key: TaskKey,
}
impl KeyProtector for Protector {
    fn protect(&self, key: &TaskKey) -> protocol::Result<Vec<u8>> {
        crypto::encrypt_storage_bytes(&self.key.0, &key.0).map_err(|_| BrokerError::Protection)
    }
    fn unprotect(&self, bytes: &[u8]) -> protocol::Result<TaskKey> {
        crypto::decrypt_storage_bytes(&self.key.0, bytes)
            .map(TaskKey)
            .map_err(|_| BrokerError::Protection)
    }
}

pub struct LocalBroker {
    ledger: Mutex<Ledger>,
    principal: Principal,
    protector: Arc<Protector>,
    now: AtomicI64,
}

impl Broker for LocalBroker {
    fn installed(&self) -> protocol::Result<bool> {
        Ok(true)
    }
    fn supported(&self) -> bool {
        true
    }
    fn call(&self, request: Request) -> protocol::Result<Response> {
        self.ledger.lock().unwrap().handle(
            &self.principal,
            request,
            self.now.load(Ordering::Relaxed),
            self.protector.as_ref(),
        )
    }
}

pub struct Archive {
    pub db: StorageState,
    broker: Arc<LocalBroker>,
    epoch: i64,
    keys: protocol::AgentViewKeys,
}

impl Archive {
    // The ledger persists a monotonic clock. Advancing it on each poll
    // prevents host CPU contention from changing the number of clock writes.
    pub fn advance(&self, ms: u64) {
        self.broker
            .now
            .store(self.epoch + (ms / 1000) as i64, Ordering::Relaxed);
    }
    pub fn maintain(&self) {
        self.db.processing_stage.reconcile(&self.db).unwrap();
        self.broker
            .ledger
            .lock()
            .unwrap()
            .maintenance(self.broker.now.load(Ordering::Relaxed))
            .unwrap();
    }
    fn checkpoint_setup(&self, dir: &Path) {
        let flush = |conn: &Connection| {
            let status = super::super::connection::checkpoint_wal_truncate(conn).unwrap();
            assert_eq!(status.busy, 0, "setup checkpoint busy");
        };
        flush(
            self.db
                .get_connection_named("restore")
                .unwrap()
                .as_ref()
                .unwrap(),
        );
        for name in ["keys.db", crate::processing_stage::STAGING_FILE] {
            let conn = Connection::open_with_flags(
                dir.join(name),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )
            .unwrap();
            flush(&conn);
        }
        let projection = Connection::open(&self.keys.binding.view_path).unwrap();
        super::super::connection::configure_sqlcipher_connection(
            &projection,
            &self.keys.content_key.0,
        )
        .unwrap();
        flush(&projection);
    }
    pub fn sync(&self) {
        self.db.sync_agent_access().unwrap();
        assert_eq!(self.db.agent_preparation().phase, "ready");
    }
    pub fn verify(&self, history: u32, shots: &[(i64, usize)], rows: usize, seconds: u64) {
        let keys = &self.keys;
        let repo = carbonpaper_agent_access::repository::AgentRepository::open(
            Path::new(&keys.binding.view_path),
            &keys.content_key.0,
            &keys.binding,
            true,
        )
        .unwrap();
        assert_eq!(
            repo.snapshot_count().unwrap(),
            history as usize + shots.len()
        );
        for &(id, n) in shots {
            assert!(repo.snapshot(id).unwrap().is_some());
            assert_eq!(repo.ocr(id).unwrap().len(), n);
        }
        assert_eq!(self.db.pending_staged_receipt_count().unwrap(), 0);
        assert!(self
            .db
            .background_scheduler_tasks()
            .unwrap()
            .iter()
            .all(|t| t.status == "completed"));
        let guard = self.db.get_connection_named("verify").unwrap();
        let conn = guard.as_ref().unwrap();
        let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as usize;
        assert_eq!(
            count("SELECT count(*) FROM screenshots WHERE status='committed'"),
            history as usize + shots.len()
        );
        assert_eq!(count("SELECT count(*) FROM screenshot_ocr_status WHERE status='completed' AND postprocess_status='completed'"),shots.len());
        assert_eq!(
            count("SELECT count(*) FROM derived_embeddings"),
            shots.len() * 2
        );
        assert_eq!(
            count("SELECT count(*) FROM derived_index_jobs WHERE status!='completed'"),
            0
        );
        assert_eq!(count("SELECT count(*) FROM smart_cluster_pending"), 0);
        assert_eq!(count("SELECT count(*) FROM agent_projection_gaps"), 0);
        assert_eq!(count("SELECT count(*) FROM agent_outbox"), 0);
        assert_eq!(
            count("SELECT coalesce(sum(end_ms-start_ms),0) FROM usage_intervals"),
            seconds as usize * 1000
        );
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM ocr_results WHERE screenshot_id>?1 AND text_hash!=''",
                [history],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, rows as i64);
        // Probe a shared term after every fold. Every new screenshot contains
        // this marker once, including sparse video frames.
        let hash = StorageState::compute_hmac_hash(
            "记录",
            &self.db.credential_state.get_hmac_key().unwrap(),
        );
        let hits = super::super::blind_index::BlindIndex::open(conn)
            .unwrap()
            .read(&hash, false)
            .unwrap()
            .unwrap();
        for &(id, _) in shots {
            let first: u32 = conn
                .query_row(
                    "SELECT min(id) FROM ocr_results WHERE screenshot_id=?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(hits.bitmap.contains(first));
        }
        let stage = Connection::open_with_flags(
            Path::new(&keys.binding.view_path)
                .with_file_name(crate::processing_stage::STAGING_FILE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let outstanding: i64 = stage
            .query_row(
                "SELECT count(*) FROM staged_work WHERE state!='completed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outstanding, 0);
        let evidence: i64 = stage
            .query_row(
                "SELECT count(*) FROM recap_objects WHERE state='active'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(evidence, shots.len() as i64);
    }
    pub fn close(self) {
        // A final writable open closes any deferred Agent WAL as well.
        let keys = &self.keys;
        drop(
            carbonpaper_agent_access::repository::AgentRepository::open(
                Path::new(&keys.binding.view_path),
                &keys.content_key.0,
                &keys.binding,
                false,
            )
            .unwrap(),
        );
        self.db.shutdown().unwrap();
        drop(self);
    }
}

// The same path must be restored because the ledger binds the Agent DB to
// its absolute path. Reuse a closed baseline, never a live database copy.
pub struct Baseline {
    dir: PathBuf,
    template: PathBuf,
    credentials: Arc<CredentialManagerState>,
    protector: Arc<Protector>,
    pub engine: serde_json::Value,
    pub copy_bytes: u64,
}

impl Baseline {
    pub fn create(root: &Path, history: u32) -> Self {
        let dir = root.join("archive");
        let template = root.join("template");
        fs::create_dir(&dir).unwrap();
        let credentials = cng_tests::storage_credentials(&dir);
        credentials.background_enabled_for_tests(true);
        credentials.grant_background_lease();
        let mut base = Self {
            dir,
            template,
            credentials,
            protector: Arc::new(Protector {
                key: crypto::new_key(),
            }),
            engine: serde_json::Value::Null,
            copy_bytes: 0,
        };
        let archive = base.open(true);
        let db = &archive.db;
        let status = {
            let guard = db.get_connection_named("seed").unwrap();
            super::super::connection::inspect_connection(guard.as_ref().unwrap()).unwrap()
        };
        assert_eq!(
            (&*status.journal_mode, &*status.synchronous),
            ("wal", "FULL")
        );
        base.engine = json!({"sqlite":status.engine.sqlite_version,"sqlcipher":status.engine.cipher_version,
            "synchronous":status.synchronous,"journal_mode":status.journal_mode});
        seed(&archive, history);
        archive.close();
        for file in fs::read_dir(&base.dir).unwrap() {
            let file = file.unwrap();
            if file.file_type().unwrap().is_file() {
                let name = file.file_name();
                assert!(
                    !name.to_string_lossy().ends_with("-wal"),
                    "baseline WAL still open"
                );
                base.copy_bytes += file.metadata().unwrap().len();
            }
        }
        fs::rename(&base.dir, &base.template).unwrap();
        base
    }

    pub fn restore(&self, last: bool) -> Archive {
        // Only this fixture's own archive, a direct child of the fresh run.
        assert_eq!(self.dir.parent(), self.template.parent());
        if self.dir.exists() {
            assert!(
                self.dir.ends_with("archive") && !self.dir.symlink_metadata().unwrap().is_symlink()
            );
            fs::remove_dir_all(&self.dir).unwrap();
        }
        if last {
            fs::rename(&self.template, &self.dir).unwrap();
        } else {
            fs::create_dir(&self.dir).unwrap();
            for file in fs::read_dir(&self.template).unwrap() {
                let file = file.unwrap();
                if file.file_type().unwrap().is_file() {
                    fs::copy(file.path(), self.dir.join(file.file_name())).unwrap();
                }
            }
        }
        let archive = self.open(false);
        archive.checkpoint_setup(&self.dir);
        archive
    }

    fn open(&self, first: bool) -> Archive {
        let principal = Principal {
            sid: "benchmark".into(),
            runtime_id: "benchmark".into(),
            process_identity: "1:1".into(),
            role: RuntimeRole::Desktop,
        };
        let mut ledger = Ledger::open(&self.dir.join("keys.db")).unwrap();
        if first {
            ledger
                .register_owner(&principal.sid, &principal.runtime_id, true)
                .unwrap();
        }
        let epoch = protocol::now_secs();
        let broker = Arc::new(LocalBroker {
            ledger: Mutex::new(ledger),
            principal,
            protector: self.protector.clone(),
            now: AtomicI64::new(epoch),
        });
        self.credentials.update_auth_time();
        let mut db = StorageState::new(self.dir.clone(), self.credentials.clone());
        db.replace_processing_stage_for_tests(ProcessingStaging::with_test_broker(broker.clone()));
        db.agent_writer.use_test_broker(broker.clone());
        db.initialize().unwrap();
        db.processing_stage.refresh().unwrap();
        assert!(db.processing_stage.available());
        db.protected.publish_pending_keys().unwrap();
        if first {
            db.begin_agent_access().unwrap();
        }
        assert!(db.agent_access_enabled());
        let generation = db.agent_binding().unwrap().generation;
        let Response::AgentKeys(keys) = broker
            .call(Request::AgentWriterKeys { generation })
            .unwrap()
        else {
            panic!("missing test projection")
        };
        let archive = Archive {
            db,
            broker,
            keys,
            epoch,
        };
        archive.sync();
        archive.db.credential_state.invalidate_session();
        archive
    }
}

// Sparse, pre-indexed history. One representative OCR locator per image
// spans the ID range of 48 lines/image. No historical pixels, OCR payloads
// or vector bodies are generated. Only replayed rows enter the work queues.
fn seed(archive: &Archive, history: u32) {
    if history == 0 {
        return;
    }
    meter::at("history", 0);
    let keys = &archive.keys;
    let projection = Connection::open(&keys.binding.view_path).unwrap();
    super::super::connection::configure_sqlcipher_connection(&projection, &keys.content_key.0)
        .unwrap();
    projection
        .execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
         INSERT INTO snapshots(id,revision,captured_at_ms,status)
         SELECT i,1,1609459200000+30000*i,'committed' FROM n",
            [history],
        )
        .unwrap();
    let guard = archive.db.get_connection_named("seed").unwrap();
    let c = guard.as_ref().unwrap();
    let triggers = DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER;
    assert!(c.db_config(triggers).unwrap());
    c.set_db_config(triggers, false).unwrap();
    let tx = c.unchecked_transaction().unwrap();
    tx.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
        INSERT INTO screenshots(id,image_hash,image_path,created_at,status)
        SELECT i,printf('baseline-%012d',i),printf('history/%d.enc',i),datetime(1609459200+30*i,'unixepoch'),'committed' FROM n",[history]).unwrap();
    tx.execute(
        "INSERT INTO ocr_results(id,screenshot_id,text_hash) SELECT id*48,id,'1' FROM screenshots",
        [],
    )
    .unwrap();
    let key = archive.db.credential_state.get_hmac_key().unwrap();
    let mut terms = BTreeMap::<String, RoaringBitmap>::new();
    for (i, text) in workload::PHRASES.iter().enumerate() {
        let ids: RoaringBitmap = (1 + i as u32..=history)
            .step_by(workload::PHRASES.len())
            .map(|x| x * 48)
            .collect();
        for token in StorageState::bigram_tokenize(text) {
            *terms.entry(token).or_default() |= &ids;
        }
    }
    let index = super::super::blind_index::BlindIndex::open(&tx).unwrap();
    let mut stats = Default::default();
    for (term, bitmap) in terms {
        index
            .replace(
                &StorageState::compute_hmac_hash(&term, &key),
                &bitmap,
                &mut stats,
            )
            .unwrap();
    }
    tx.commit().unwrap();
    assert!(c.set_db_config(triggers, true).unwrap());
}
