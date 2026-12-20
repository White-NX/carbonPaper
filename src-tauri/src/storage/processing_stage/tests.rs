use super::*;
use sha2::Digest;

#[path = "recap_tests.rs"]
mod recap_tests;
#[path = "smart_cluster_tests.rs"]
mod smart_cluster_tests;
use crate::{
    credential_manager::{get_cached_master_key, CredentialManagerState},
    processing_stage::{Broker, ProcessingInput, ProcessingStaging, STAGING_FILE},
};
use carbonpaper_app_bound::{
    crypto::KeyProtector,
    ledger::{Ledger, Principal},
    protocol::*,
};
use std::sync::{
    atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering},
    Arc, Mutex,
};

struct TestProtection;
impl KeyProtector for TestProtection {
    fn protect(&self, key: &TaskKey) -> carbonpaper_app_bound::protocol::Result<Vec<u8>> {
        Ok(key.0.iter().map(|v| v ^ 0xa5).collect())
    }
    fn unprotect(&self, bytes: &[u8]) -> carbonpaper_app_bound::protocol::Result<TaskKey> {
        Ok(TaskKey(bytes.iter().map(|v| v ^ 0xa5).collect()))
    }
}

struct TestBroker {
    ledger: Mutex<Ledger>,
    principal: Mutex<Principal>,
    clock: AtomicI64,
    online: AtomicBool,
    installed: AtomicBool,
    supported_consumers: AtomicU8,
    supported_storage_keys: AtomicBool,
    acquisitions: AtomicUsize,
    failed_acquisition: Mutex<Option<(String, Consumer)>>,
    fail_abandon: AtomicBool,
    inspected: Mutex<Vec<String>>,
    revocations: Mutex<Vec<carbonpaper_app_bound::revocation::Revocation>>,
}
impl Broker for TestBroker {
    fn persist_revocation(
        &self,
        intent: carbonpaper_app_bound::revocation::Revocation,
    ) -> carbonpaper_app_bound::protocol::Result<bool> {
        intent.validate()?;
        if !self.installed.load(Ordering::SeqCst) {
            return Ok(false);
        }
        self.revocations.lock().unwrap().push(intent);
        Ok(true)
    }
    fn installed(&self) -> carbonpaper_app_bound::protocol::Result<bool> {
        Ok(self.installed.load(Ordering::SeqCst))
    }
    fn supported(&self) -> bool {
        true
    }
    fn call(&self, request: Request) -> carbonpaper_app_bound::protocol::Result<Response> {
        if !self.online.load(Ordering::SeqCst) {
            return Err(BrokerError::Unavailable);
        }
        {
            let mut intents = self.revocations.lock().unwrap();
            self.ledger
                .lock()
                .unwrap()
                .apply_revocations(&self.principal.lock().unwrap().sid, &intents)?;
            intents.clear();
        }
        if matches!(&request, Request::AcquireTask { .. }) {
            self.acquisitions.fetch_add(1, Ordering::SeqCst);
        }
        if let Request::AcquireTask {
            task_id, consumer, ..
        } = &request
        {
            if self.failed_acquisition.lock().unwrap().as_ref()
                == Some(&(task_id.clone(), *consumer))
            {
                return Err(BrokerError::Protection);
            }
        }
        if matches!(&request, Request::AbandonConsumer { .. })
            && self.fail_abandon.load(Ordering::SeqCst)
        {
            return Err(BrokerError::Unavailable);
        }
        if let Request::InspectTask { task_id } = &request {
            self.inspected.lock().unwrap().push(task_id.clone());
        }
        let supported = self.supported_consumers.load(Ordering::SeqCst);
        if matches!(&request, Request::PrepareTask { consumers, .. } if consumers & !supported != 0)
        {
            return Err(BrokerError::InvalidRequest);
        }
        let mut response = self.ledger.lock().unwrap().handle(
            &self.principal.lock().unwrap(),
            request,
            self.clock.load(Ordering::SeqCst),
            &TestProtection,
        )?;
        if let Response::Status(status) = &mut response {
            status.supported_consumers = supported;
            status.supported_storage_keys = self.supported_storage_keys.load(Ordering::SeqCst);
        }
        Ok(response)
    }
}

struct Fixture {
    dir: Option<tempfile::TempDir>,
    storage: Option<StorageState>,
    broker: Option<Arc<TestBroker>>,
}

impl Fixture {
    fn parts(&mut self) -> (&std::path::Path, &mut StorageState, &Arc<TestBroker>) {
        (
            self.dir.as_ref().unwrap().path(),
            self.storage.as_mut().unwrap(),
            self.broker.as_ref().unwrap(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(storage) = self.storage.take() {
            storage.processing_stage.shutdown();
            drop(storage);
        }
        drop(self.broker.take());
        let dir = self.dir.take().unwrap();
        if std::thread::panicking() {
            let _ = dir.close();
        } else {
            dir.close().unwrap();
        }
    }
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let credentials = Arc::new(CredentialManagerState::new(dir.path().to_path_buf()));
    let mut storage = StorageState::new(dir.path().to_path_buf(), credentials);
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    storage.init_tables(&conn).unwrap();
    *storage.db.lock().unwrap() = Some(conn);
    let principal = Principal {
        sid: "test-user".into(),
        runtime_id: "test-release".into(),
        process_identity: "10:100".into(),
        role: carbonpaper_app_bound::protocol::RuntimeRole::Desktop,
    };
    let mut ledger = Ledger::open(&dir.path().join("test-service.db")).unwrap();
    ledger
        .register_owner(&principal.sid, &principal.runtime_id, true)
        .unwrap();
    let broker = Arc::new(TestBroker {
        ledger: Mutex::new(ledger),
        principal: Mutex::new(principal),
        clock: AtomicI64::new(now_secs()),
        online: AtomicBool::new(true),
        installed: AtomicBool::new(true),
        supported_consumers: AtomicU8::new(Consumer::ALL_MASK),
        supported_storage_keys: AtomicBool::new(true),
        acquisitions: AtomicUsize::new(0),
        failed_acquisition: Mutex::new(None),
        fail_abandon: AtomicBool::new(false),
        inspected: Mutex::new(Vec::new()),
        revocations: Mutex::new(Vec::new()),
    });
    storage.replace_processing_stage_for_tests(ProcessingStaging::with_test_broker(broker.clone()));
    storage
        .processing_stage
        .initialize(
            dir.path(),
            storage.processing_dataset_id().unwrap(),
            storage.db_generation(),
        )
        .unwrap();
    storage.processing_stage.refresh().unwrap();
    Fixture {
        dir: Some(dir),
        storage: Some(storage),
        broker: Some(broker),
    }
}

fn sql(storage: &StorageState, statement: &str) {
    storage
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .execute_batch(statement)
        .unwrap();
}

// When measuring the main file or copying it for replay, include the
// committed setup transactions even if they haven't filled the WAL yet.
fn checkpoint_fixture(conn: &Connection) {
    let busy: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(busy, 0);
}

fn staging_snapshot(dir: &std::path::Path) -> Vec<u8> {
    let path = dir.join(STAGING_FILE);
    let conn = Connection::open(&path).unwrap();
    assert!(conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM staged_inputs WHERE payload IS NOT NULL)",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    checkpoint_fixture(&conn);
    std::fs::read(path).unwrap()
}

fn insert_input(storage: &StorageState, id: i64, consumers: u8) -> ProcessingInput {
    {
        let guard = storage.db.lock().unwrap();
        let conn = guard.as_ref().unwrap();
        conn.execute(
            "INSERT INTO screenshots(id,image_path,image_hash,status) VALUES(?1,?2,?3,'committed')",
            params![id, format!("{id}.enc"), format!("hash-{id}")],
        )
        .unwrap();
        conn.execute("INSERT INTO screenshot_ocr_status(screenshot_id,status,postprocess_status) VALUES(?1,'completed','pending')", [id]).unwrap();
        conn.execute("INSERT INTO ocr_results(screenshot_id,text_hash,text_enc,text_key_encrypted) VALUES(?1,?2,X'01',X'02')", params![id, format!("text-{id}")]).unwrap();
    }
    let input = ProcessingInput {
        image_hash: format!("hash-{id}"),
        window_title: "Editor".into(),
        process_name: "code.exe".into(),
        timestamp_ms: 1234,
        ocr_text: format!("private captured input {id}"),
        source_revision: storage.staged_source_revision(id).unwrap(),
        clip: None,
        recap: None,
    };
    assert!(storage
        .processing_stage
        .stage(id, input.clone(), consumers)
        .unwrap());
    input
}

fn restart_stage(dir: &std::path::Path, storage: &mut StorageState, broker: &Arc<TestBroker>) {
    storage.processing_stage.shutdown();
    storage.replace_processing_stage_for_tests(ProcessingStaging::with_test_broker(broker.clone()));
    storage
        .processing_stage
        .initialize(
            dir,
            storage.processing_dataset_id().unwrap(),
            storage.db_generation(),
        )
        .unwrap();
    storage.processing_stage.refresh().unwrap();
}

fn category(storage: &StorageState, id: i64) -> Option<String> {
    storage
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .query_row("SELECT category FROM screenshots WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
}

#[test]
fn a_new_image_revision_replaces_staged_input_and_rejects_inflight_old_results() {
    let mut fixture = fixture();
    let (_dir, storage, _broker) = fixture.parts();
    let original = insert_input(storage, 7, Consumer::Classification.bit());
    let old = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap();
    sql(
        storage,
        "UPDATE screenshots SET image_hash='edited-seven' WHERE id=7;
        UPDATE ocr_results SET is_deleted=1 WHERE screenshot_id=7;",
    );
    let mut revised = original;
    revised.image_hash = "edited-seven".into();
    revised.ocr_text = "edited captured input".into();
    revised.source_revision = storage.staged_source_revision(7).unwrap();
    assert!(storage
        .processing_stage
        .stage(7, revised.clone(), Consumer::Classification.bit())
        .unwrap());
    assert!(storage
        .commit_staged_category(&old.receipt, Some("Old category"), Some(0.9))
        .is_err());
    let latest = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap();
    assert_ne!(old.receipt.task_id, latest.receipt.task_id);
    assert_eq!(latest.input.ocr_text, revised.ocr_text);
    assert_eq!(latest.receipt.source_revision, revised.source_revision);
    storage
        .commit_staged_category(&latest.receipt, Some("New category"), Some(0.9))
        .unwrap();
    assert_eq!(category(storage, 7).as_deref(), Some("New category"));
}

#[test]
fn legacy_receipt_upgrade_preserves_pending_results_and_indexes_retained_history() {
    let mut fixture = fixture();
    let (_, storage, _) = fixture.parts();
    insert_input(storage, 1, Consumer::Classification.bit());
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    storage
        .commit_staged_category(&receipt, None, None)
        .unwrap();
    let dataset = storage.processing_dataset_id().unwrap();
    {
        let guard = storage.db.lock().unwrap();
        let conn = guard.as_ref().unwrap();
        conn.execute_batch(
            "DROP INDEX idx_app_bound_receipts_queue;
            ALTER TABLE app_bound_receipts DROP COLUMN recorded_at;",
        )
        .unwrap();
        storage.init_processing_stage_schema(conn).unwrap();
        assert_eq!(
            conn.query_row("SELECT recorded_at FROM app_bound_receipts", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
        conn.execute(
            "WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<1000)
             INSERT INTO app_bound_receipts(task_id,consumer,dataset_id,receipt_json,acknowledged,recorded_at)
             SELECT printf('%064x',n),1,?1,'retained receipt',1,?2 FROM history",
            params![dataset, now_secs()],
        ).unwrap();
        conn.execute("INSERT INTO app_bound_receipts(task_id,consumer,dataset_id,receipt_json,acknowledged,recorded_at)
            VALUES('expired',1,?1,'old receipt',1,0)", [&dataset]).unwrap();
        for sql in [
            PRUNE_RECEIPTS_SQL,
            PENDING_RECEIPTS_SQL,
            PENDING_RECEIPT_COUNT_SQL,
            PENDING_CLASSIFICATION_COUNT_SQL,
        ] {
            let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let mut rows = statement.raw_query();
            let mut plan = String::new();
            while let Some(row) = rows.next().unwrap() {
                plan.push_str(&row.get::<_, String>(3).unwrap());
                plan.push('\n');
            }
            assert!(
                plan.contains("idx_app_bound_receipts_queue"),
                "receipt polling lost its queue index: {sql}\n{plan}"
            );
            assert!(
                !plan.contains("TEMP B-TREE"),
                "receipt polling sorts retained history: {plan}"
            );
        }
    }
    assert_eq!(storage.processing_dataset_id().unwrap(), dataset);
    assert_eq!(storage.pending_staged_receipt_count().unwrap(), 1);
    assert_eq!(
        storage
            .pending_staged_classification_receipt_count()
            .unwrap(),
        1
    );
    assert_eq!(
        storage.pending_staged_receipts().unwrap(),
        vec![receipt.clone()]
    );
    {
        let guard = storage.db.lock().unwrap();
        assert_eq!(
            guard
                .as_ref()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM app_bound_receipts", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1001
        );
    }
    storage.clear_staged_receipt(&receipt).unwrap();
    assert_eq!(
        storage
            .pending_staged_classification_receipt_count()
            .unwrap(),
        0
    );
    assert!(storage.pending_staged_receipts().unwrap().is_empty());
}

#[test]
fn locked_restart_only_recovers_pending_inputs_and_never_authorizes_archive_reads() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    let input = insert_input(storage, 1, 7);
    let bytes = staging_snapshot(dir);
    assert!(!bytes
        .windows(input.ocr_text.len())
        .any(|w| w == input.ocr_text.as_bytes()));
    let work = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap();
    storage
        .commit_staged_category(&work.receipt, Some("Development"), Some(0.9))
        .unwrap();
    storage
        .processing_stage
        .finish(storage, &work.receipt)
        .unwrap();
    restart_stage(dir, storage, broker);
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .is_none());
    let pending = storage
        .processing_stage
        .claim(storage, Consumer::MiniLm)
        .unwrap()
        .unwrap();
    assert_eq!(pending.input.ocr_text, input.ocr_text);
    assert!(!storage.credential_state.background_authorized());
    assert!(!storage.credential_state.is_session_valid());
    assert!(get_cached_master_key(&storage.credential_state).is_none());
    assert!(storage
        .processing_stage
        .check_receipt(&work.receipt)
        .is_err());
}

#[test]
fn callback_fields_cannot_retarget_an_issued_receipt() {
    let mut fixture = fixture();
    let (dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, 7);
    insert_input(storage, 2, 7);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    let mut variants = Vec::new();
    let mut changed = receipt.clone();
    changed.screenshot_id = if receipt.screenshot_id == 1 { 2 } else { 1 };
    variants.push(changed);
    let mut changed = receipt.clone();
    changed.task_id = random_id();
    variants.push(changed);
    let mut changed = receipt.clone();
    changed.dataset_id = random_id();
    variants.push(changed);
    let mut changed = receipt.clone();
    changed.source_revision += 1;
    variants.push(changed);
    let mut changed = receipt.clone();
    changed.db_generation += 1;
    variants.push(changed);
    let mut changed = receipt.clone();
    changed.consumer = Consumer::Clip;
    variants.push(changed);
    let mut changed = receipt.clone();
    changed.lease_id = random_id();
    variants.push(changed);
    let conn = Connection::open(dir.join(STAGING_FILE)).unwrap();
    conn.execute(
        "UPDATE staged_work SET deadline=?1",
        [now_secs() + DAY_SECS],
    )
    .unwrap();
    for changed in variants {
        assert!(storage.processing_stage.check_receipt(&changed).is_err());
        assert!(storage
            .commit_staged_category(&changed, Some("Injected"), Some(1.0))
            .is_err());
        assert!(storage.processing_stage.release(&changed, true).is_err());
    }
    assert_eq!(category(storage, 1), None);
    assert_eq!(category(storage, 2), None);
    storage
        .commit_staged_category(&receipt, Some("Development"), Some(0.9))
        .unwrap();
}

#[test]
fn malformed_input_does_not_request_a_key_or_block_the_next_task() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 1);
    insert_input(storage, 2, 1);
    Connection::open(dir.join(STAGING_FILE))
        .unwrap()
        .execute(
            "UPDATE staged_inputs SET binding='{',created=0 WHERE screenshot_id=1",
            [],
        )
        .unwrap();
    let work = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap();
    assert_eq!(work.receipt.screenshot_id, 2);
    assert_eq!(broker.acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn deletion_revokes_even_when_the_user_queue_lost_its_task_row() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 1);
    let snapshot = staging_snapshot(dir);
    Connection::open(dir.join(STAGING_FILE))
        .unwrap()
        .execute("DELETE FROM staged_inputs", [])
        .unwrap();
    sql(storage, "UPDATE screenshots SET is_deleted=1 WHERE id=1");
    storage.finish_staged_deletions().unwrap();
    sql(storage, "UPDATE screenshots SET is_deleted=0 WHERE id=1");
    storage.processing_stage.shutdown();
    std::fs::write(dir.join(STAGING_FILE), snapshot).unwrap();
    restart_stage(dir, storage, broker);
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .is_none());
}

#[test]
fn failed_deletion_keeps_the_outbox_and_blocks_further_key_claims() {
    let mut fixture = fixture();
    let (_dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 1);
    insert_input(storage, 2, 1);
    sql(storage, "UPDATE screenshots SET is_deleted=1 WHERE id=1");
    broker.online.store(false, Ordering::SeqCst);
    assert!(storage.finish_staged_deletions().is_err());
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .is_err());
    let count: i64 = storage
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM app_bound_revocations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(broker.acquisitions.load(Ordering::SeqCst), 0);
    broker.online.store(true, Ordering::SeqCst);
    storage.finish_staged_deletions().unwrap();
    assert_eq!(
        storage
            .processing_stage
            .claim(storage, Consumer::Classification)
            .unwrap()
            .unwrap()
            .receipt
            .screenshot_id,
        2
    );
}

#[test]
fn offline_deletion_commits_and_revokes_even_if_the_archive_queue_is_restored() {
    let mut fixture = fixture();
    let (_dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, Consumer::Classification.bit());
    insert_input(storage, 2, Consumer::Classification.bit());
    broker.online.store(false, Ordering::SeqCst);
    assert!(storage.delete_screenshot(1).unwrap());
    assert!(!storage.staged_screenshot_active(1).unwrap());
    assert_eq!(
        storage
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM app_bound_revocations", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        0
    );
    // An archive/queue rollback cannot remove the protected inbox obligation.
    sql(
        storage,
        "UPDATE screenshots SET is_deleted=0 WHERE id=1; DELETE FROM app_bound_revocations;",
    );
    broker.online.store(true, Ordering::SeqCst);
    storage.processing_stage.refresh().unwrap();
    storage.processing_stage.reconcile(storage).unwrap();
    assert!(!storage
        .processing_stage
        .owns_screenshot(1, Consumer::Classification));
    assert_eq!(
        storage
            .processing_stage
            .claim(storage, Consumer::Classification)
            .unwrap()
            .unwrap()
            .receipt
            .screenshot_id,
        2
    );
}

#[test]
fn offline_retirement_survives_missing_staging_and_a_new_dataset_attachment() {
    let mut fixture = fixture();
    let (_dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, Consumer::Classification.bit());
    let task = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap();
    storage.processing_stage.shutdown();
    broker.online.store(false, Ordering::SeqCst);
    storage.processing_stage.retire_dataset().unwrap();
    broker.online.store(true, Ordering::SeqCst);
    broker
        .call(Request::AttachDataset {
            dataset_id: carbonpaper_app_bound::protocol::random_id(),
        })
        .unwrap();
    assert!(broker
        .call(Request::AcquireTask {
            task_id: task.receipt.task_id,
            consumer: Consumer::Classification,
            ciphertext_digest: "a".repeat(64),
        })
        .is_err());
}

#[test]
fn category_and_receipt_commit_atomically_and_duplicate_callback_does_not_rewrite() {
    let mut fixture = fixture();
    let (_dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, 1);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    sql(storage, "CREATE TRIGGER reject_receipt BEFORE INSERT ON app_bound_receipts BEGIN SELECT RAISE(ABORT,'simulated disk failure'); END");
    assert!(storage
        .commit_staged_category(&receipt, Some("Development"), Some(0.9))
        .is_err());
    assert_eq!(category(storage, 1), None);
    assert!(storage.pending_staged_receipts().unwrap().is_empty());
    sql(storage, "DROP TRIGGER reject_receipt");
    let first_commit = storage
        .commit_staged_category(&receipt, Some("Development"), Some(0.9))
        .unwrap();
    assert!(first_commit);
    assert_eq!(storage.pending_staged_receipt_count().unwrap(), 1);
    assert_eq!(
        storage
            .pending_staged_classification_receipt_count()
            .unwrap(),
        1
    );
    storage.processing_stage.finish(storage, &receipt).unwrap();
    let duplicate_commit = storage
        .commit_staged_category(&receipt, Some("Changed by replay"), Some(1.0))
        .unwrap();
    assert!(!duplicate_commit);
    assert_eq!(storage.pending_staged_receipt_count().unwrap(), 0);
    assert_eq!(
        storage
            .pending_staged_classification_receipt_count()
            .unwrap(),
        0
    );
    assert_eq!(category(storage, 1).as_deref(), Some("Development"));
}

#[test]
fn weighted_classification_scores_complete_without_exhausting_retries() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    let stage = Connection::open(dir.join(STAGING_FILE)).unwrap();
    for (id, score, failures) in [(1, 1.2196, 0), (2, 1.1574, 4)] {
        insert_input(storage, id, Consumer::Classification.bit());
        for _ in 0..failures {
            let work = storage
                .processing_stage
                .claim(storage, Consumer::Classification)
                .unwrap()
                .unwrap();
            storage
                .processing_stage
                .release(&work.receipt, true)
                .unwrap();
            // Exercise real failure accounting without sleeping through backoff.
            stage
                .execute(
                    "UPDATE staged_work SET next_attempt=0 WHERE task_id=?1 AND consumer=1",
                    [&work.receipt.task_id],
                )
                .unwrap();
        }
        let receipt = storage
            .processing_stage
            .claim(storage, Consumer::Classification)
            .unwrap()
            .unwrap()
            .receipt;
        assert_eq!(receipt.screenshot_id, id);
        assert!(storage
            .commit_staged_category(&receipt, Some("Development"), Some(score))
            .unwrap());
        assert_eq!(
            storage.pending_staged_receipts().unwrap(),
            vec![receipt.clone()]
        );
        storage.processing_stage.finish(storage, &receipt).unwrap();

        let (status, attempts): (String, i64) = stage
            .query_row(
                "SELECT state,attempts FROM staged_work WHERE task_id=?1 AND consumer=1",
                [&receipt.task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "completed");
        assert_eq!(attempts, failures);
        let (stored_score, postprocess_status): (f64, String) = storage
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .query_row(
                "SELECT s.category_confidence,o.postprocess_status FROM screenshots s
                 JOIN screenshot_ocr_status o ON o.screenshot_id=s.id WHERE s.id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_score, score);
        assert_eq!(postprocess_status, "completed");
        assert!(storage.pending_staged_receipts().unwrap().is_empty());
        let Response::TaskState(state) = broker
            .call(Request::InspectTask {
                task_id: receipt.task_id,
            })
            .unwrap()
        else {
            panic!("expected task state");
        };
        assert_eq!(state.finished_consumers, Consumer::Classification.bit());
        assert_eq!(state.abandoned_consumers, 0);
    }
}

#[test]
fn native_staged_classification_keeps_a_newer_user_correction() {
    let mut fixture = fixture();
    let (_, storage, _) = fixture.parts();
    insert_input(storage, 1, Consumer::Classification.bit());
    let work = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap();
    let user_revision = storage.classification_user_revision(1).unwrap();
    storage
        .update_category_with_feedback(1, "User choice")
        .unwrap();
    assert!(storage
        .commit_staged_category_if_user_unchanged(
            &work.receipt,
            Some("Automatic"),
            Some(1.3),
            Some(user_revision)
        )
        .unwrap());
    let category: String = storage
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .query_row("SELECT category FROM screenshots WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(category, "User choice");
    storage
        .processing_stage
        .finish(storage, &work.receipt)
        .unwrap();
}

#[test]
fn invalid_classification_scores_do_not_commit_or_consume_the_lease() {
    let mut fixture = fixture();
    let (_dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, Consumer::Classification.bit());
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    for score in [-0.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(
            storage
                .commit_staged_category(&receipt, Some("Development"), Some(score))
                .unwrap_err(),
            "invalid classification result"
        );
        assert_eq!(category(storage, 1), None);
        assert!(storage.pending_staged_receipts().unwrap().is_empty());
        storage.processing_stage.check_receipt(&receipt).unwrap();
    }
    storage
        .commit_staged_category(&receipt, Some("Unclassified"), Some(0.0))
        .unwrap();
    storage.processing_stage.finish(storage, &receipt).unwrap();
}

#[test]
fn reconciliation_reclaims_the_full_staging_vacuum_budget_and_preserves_active_inputs() {
    let mut fixture = fixture();
    let (dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, Consumer::MiniLm.bit());
    let path = dir.join(STAGING_FILE);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "WITH RECURSIVE entries(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM entries WHERE n<128)
             INSERT INTO staged_inputs(task_id,dataset_id,screenshot_id,binding,payload,digest,expires,state,created)
             SELECT printf('%064x',n+1000000),'vacuum-fixture',-n,'{}',zeroblob(16384),'',unixepoch()+86400,'retired',unixepoch() FROM entries;
             UPDATE staged_inputs SET payload=NULL WHERE screenshot_id<0;",
        )
        .unwrap();
    let free_pages = || {
        connection
            .query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = free_pages();
    assert!(before > 256);
    checkpoint_fixture(&connection);
    let bytes_before = std::fs::metadata(&path).unwrap().len();

    storage.processing_stage.reconcile(storage).unwrap();

    let reclaimed = before - free_pages();
    // SQLite may also retire one pointer-map page while freeing 256 data pages.
    assert!(
        (256..=257).contains(&reclaimed),
        "reclaimed {reclaimed} pages"
    );
    assert!(std::fs::metadata(&path).unwrap().len() < bytes_before);
    assert_eq!(
        storage
            .processing_stage
            .claim(storage, Consumer::MiniLm)
            .unwrap()
            .unwrap()
            .receipt
            .screenshot_id,
        1,
    );
}

#[test]
fn committed_result_recovers_an_expired_process_lease_without_reprocessing() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 3);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    storage
        .commit_staged_category(&receipt, Some("Development"), Some(0.9))
        .unwrap();
    broker.online.store(false, Ordering::SeqCst);
    assert!(storage.processing_stage.finish(storage, &receipt).is_err());
    broker.online.store(true, Ordering::SeqCst);
    broker.principal.lock().unwrap().process_identity = "10:200".into();
    broker.clock.fetch_add(LEASE_TTL_SECS + 1, Ordering::SeqCst);
    restart_stage(dir, storage, broker);
    storage.processing_stage.reconcile(storage).unwrap();
    assert!(storage.pending_staged_receipts().unwrap().is_empty());
    assert_eq!(category(storage, 1).as_deref(), Some("Development"));
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .is_none());
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::MiniLm)
        .unwrap()
        .is_some());
}

#[test]
fn recovered_completion_does_not_revoke_other_consumers() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 3);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    storage
        .commit_staged_category(&receipt, Some("Development"), Some(0.9))
        .unwrap();
    broker
        .call(Request::FinishConsumer {
            task_id: receipt.task_id.clone(),
            consumer: receipt.consumer,
            lease_id: receipt.lease_id.clone(),
        })
        .unwrap();
    let mut old_receipt = receipt.clone();
    old_receipt.lease_id = random_id();
    storage
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .execute(
            "UPDATE app_bound_receipts SET receipt_json=?1",
            [serde_json::to_string(&old_receipt).unwrap()],
        )
        .unwrap();
    restart_stage(dir, storage, broker);
    storage.processing_stage.reconcile(storage).unwrap();
    assert!(storage.pending_staged_receipts().unwrap().is_empty());
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::MiniLm)
        .unwrap()
        .is_some());
}

#[test]
fn exhausted_consumer_waits_for_unlock_while_other_consumers_keep_their_grants() {
    let mut fixture = fixture();
    let (dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, 3);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    let conn = Connection::open(dir.join(STAGING_FILE)).unwrap();
    conn.execute("UPDATE staged_work SET attempts=4 WHERE consumer=1", [])
        .unwrap();
    storage.processing_stage.release(&receipt, true).unwrap();
    storage.processing_stage.reconcile(storage).unwrap();
    let state: String = conn
        .query_row("SELECT state FROM staged_work WHERE consumer=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(state, "waiting_for_auth");
    assert!(!storage
        .processing_stage
        .owns_screenshot(1, Consumer::Classification));
    assert_eq!(storage.recover_incomplete_ocr_postprocess().unwrap(), 1);
    assert_eq!(
        storage.list_pending_ocr_postprocess_ids(10).unwrap(),
        vec![1]
    );

    // The archive fallback has its own retry budget and can persist the same
    // weighted score through the ordinary postprocess completion callbacks.
    assert!(storage
        .update_screenshot_category(1, "Development", Some(1.2196))
        .unwrap());
    storage
        .set_ocr_postprocess_status(1, "completed", None)
        .unwrap();
    assert_eq!(category(storage, 1).as_deref(), Some("Development"));
    assert!(storage
        .list_pending_ocr_postprocess_ids(10)
        .unwrap()
        .is_empty());
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .is_none());
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::MiniLm)
        .unwrap()
        .is_some());
}

#[test]
fn task_dpapi_failures_survive_restart_then_release_only_the_affected_consumer_to_archive_work() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    insert_input(
        storage,
        1,
        Consumer::Classification.bit() | Consumer::MiniLm.bit(),
    );
    insert_input(storage, 2, Consumer::Classification.bit());
    let connection = Connection::open(dir.join(STAGING_FILE)).unwrap();
    let task_id: String = connection
        .query_row(
            "SELECT task_id FROM staged_inputs WHERE screenshot_id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    *broker.failed_acquisition.lock().unwrap() = Some((task_id.clone(), Consumer::Classification));
    for attempt in 1..=5 {
        broker.fail_abandon.store(attempt == 5, Ordering::SeqCst);
        assert!(storage
            .processing_stage
            .claim_screenshot(storage, Consumer::Classification, 1)
            .unwrap()
            .is_none());
        let attempts: i64 = connection
            .query_row(
                "SELECT attempts FROM staged_work WHERE task_id=?1 AND consumer=1",
                [&task_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attempts, attempt);
        connection
            .execute(
                "UPDATE staged_work SET next_attempt=0 WHERE task_id=?1",
                [&task_id],
            )
            .unwrap();
        if attempt == 2 {
            restart_stage(dir, storage, broker);
        }
        // Status remains healthy: only acquisition for this task is failing.
        storage.processing_stage.refresh().unwrap();
        assert!(storage.processing_stage.available());
    }
    assert!(!storage
        .processing_stage
        .owns_screenshot(1, Consumer::Classification));
    assert!(!storage
        .processing_stage
        .owned_screenshot_ids(Consumer::Classification)
        .unwrap()
        .contains(&1));
    assert_eq!(storage.recover_incomplete_ocr_postprocess().unwrap(), 2);
    assert!(storage
        .list_pending_ocr_postprocess_ids(10)
        .unwrap()
        .contains(&1));
    assert!(storage
        .update_screenshot_category(1, "Development", Some(0.9))
        .unwrap());
    storage
        .set_ocr_postprocess_status(1, "completed", None)
        .unwrap();
    // The persisted abandonment is retried after another process restart.
    broker.fail_abandon.store(false, Ordering::SeqCst);
    restart_stage(dir, storage, broker);
    storage.processing_stage.reconcile(storage).unwrap();
    let Response::TaskState(state) = broker.call(Request::InspectTask { task_id }).unwrap() else {
        panic!()
    };
    assert_eq!(state.abandoned_consumers, Consumer::Classification.bit());
    assert!(!state.retired);
    assert!(storage
        .processing_stage
        .claim_screenshot(storage, Consumer::MiniLm, 1)
        .unwrap()
        .is_some());
    assert!(storage
        .processing_stage
        .claim_screenshot(storage, Consumer::Classification, 2)
        .unwrap()
        .is_some());
}

#[test]
fn offline_staging_reclaims_free_pages_without_discarding_live_task_inputs() {
    let mut fixture = fixture();
    let (directory, storage, broker) = fixture.parts();
    insert_input(storage, 1, Consumer::Classification.bit());
    let path = directory.join(STAGING_FILE);
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TABLE collection_fixture(payload BLOB); INSERT INTO collection_fixture VALUES(zeroblob(4*1024*1024)); DELETE FROM collection_fixture;").unwrap();
    let free_before: i64 = connection
        .pragma_query_value(None, "freelist_count", |row| row.get(0))
        .unwrap();
    checkpoint_fixture(&connection);
    let size_before = std::fs::metadata(&path).unwrap().len();
    broker.online.store(false, Ordering::SeqCst);
    storage.processing_stage.refresh().unwrap_err();
    storage.processing_stage.reconcile(storage).unwrap();
    let free_after: i64 = connection
        .pragma_query_value(None, "freelist_count", |row| row.get(0))
        .unwrap();
    assert!(free_before - free_after >= 256);
    assert!(std::fs::metadata(&path).unwrap().len() < size_before);
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM staged_inputs WHERE state='active' AND payload IS NOT NULL",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    broker.online.store(true, Ordering::SeqCst);
    storage.processing_stage.refresh().unwrap();
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .is_some());
}

#[test]
fn source_mutation_and_database_generation_fence_archive_writes() {
    let mut fixture = fixture();
    let (_dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, 1);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    sql(storage, "DELETE FROM ocr_results WHERE screenshot_id=1");
    assert!(!storage.staged_source_is_current(&receipt).unwrap());
    assert!(storage
        .commit_staged_category(&receipt, Some("Stale"), Some(0.9))
        .is_err());
    insert_input(storage, 2, 1);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    storage.bump_db_generation();
    assert!(storage
        .commit_staged_category(&receipt, Some("Stale"), Some(0.9))
        .is_err());
    assert_eq!(category(storage, 2), None);
}

#[test]
fn cold_dataset_reset_revokes_old_grants_and_changes_the_identity() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 1);
    let old_dataset = storage.processing_dataset_id().unwrap();
    let snapshot = staging_snapshot(dir);
    storage.processing_stage.shutdown();
    storage.replace_processing_stage_for_tests(ProcessingStaging::with_test_broker(broker.clone()));
    storage
        .processing_stage
        .initialize(dir, old_dataset.clone(), storage.db_generation())
        .unwrap();
    assert!(!storage.processing_stage.status().installed);
    storage.reset_processing_dataset().unwrap();
    let new_dataset = storage.processing_dataset_id().unwrap();
    assert_ne!(old_dataset, new_dataset);
    storage.processing_stage.shutdown();
    std::fs::write(dir.join(STAGING_FILE), snapshot).unwrap();
    storage
        .processing_stage
        .initialize(dir, old_dataset, storage.db_generation())
        .unwrap();
    assert_eq!(
        storage.processing_stage.refresh().unwrap_err(),
        "app_bound_dataset_mismatch"
    );
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .is_none());
}

#[test]
fn disable_preserves_completed_state_and_uninstall_clears_enabled_status() {
    let mut fixture = fixture();
    let (dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 3);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    storage
        .commit_staged_category(&receipt, None, None)
        .unwrap();
    storage.processing_stage.finish(storage, &receipt).unwrap();
    storage
        .processing_stage
        .set_policy(false, Limits::default())
        .unwrap();
    let state: String = Connection::open(dir.join(STAGING_FILE))
        .unwrap()
        .query_row("SELECT state FROM staged_work WHERE consumer=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(state, "completed");
    storage
        .processing_stage
        .set_policy(true, Limits::default())
        .unwrap();
    assert!(storage
        .processing_stage
        .claim(storage, Consumer::MiniLm)
        .unwrap()
        .is_none());
    broker.installed.store(false, Ordering::SeqCst);
    storage.processing_stage.refresh().unwrap();
    assert!(!storage.processing_stage.status().enabled);
    assert!(!storage.processing_stage.available());
}

#[test]
fn maintenance_visits_tasks_beyond_its_first_batch() {
    let mut fixture = fixture();
    let (_dir, storage, broker) = fixture.parts();
    for id in 1..=70 {
        insert_input(storage, id, 1);
    }
    storage.processing_stage.reconcile(storage).unwrap();
    storage.processing_stage.reconcile(storage).unwrap();
    let mut inspected = broker.inspected.lock().unwrap().clone();
    inspected.sort();
    inspected.dedup();
    assert_eq!(inspected.len(), 70);
}

#[test]
fn malformed_durable_receipt_does_not_block_valid_completions() {
    let mut fixture = fixture();
    let (_dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, 1);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    storage
        .commit_staged_category(&receipt, None, None)
        .unwrap();
    sql(storage, "INSERT INTO app_bound_receipts(task_id,consumer,dataset_id,receipt_json) VALUES('bad',1,'bad','{')");
    assert_eq!(
        storage.pending_staged_receipts().unwrap(),
        vec![receipt.clone()]
    );
    storage.processing_stage.reconcile(storage).unwrap();
    assert!(storage.pending_staged_receipts().unwrap().is_empty());
}

#[test]
fn missing_local_stage_cannot_skip_dataset_retirement() {
    let mut fixture = fixture();
    let (_dir, storage, broker) = fixture.parts();
    insert_input(storage, 1, 1);
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::Classification)
        .unwrap()
        .unwrap()
        .receipt;
    storage.processing_stage.shutdown();
    storage.processing_stage.retire_dataset().unwrap();
    let Response::Status(status) = broker.call(Request::Status {}).unwrap() else {
        panic!()
    };
    assert_eq!(status.active_tasks, 0);
    assert!(status.dataset_id.is_none());
    assert!(broker
        .call(Request::AcquireTask {
            task_id: receipt.task_id,
            consumer: receipt.consumer,
            ciphertext_digest: "a".repeat(64)
        })
        .is_err());
}

#[test]
fn staged_vector_and_receipt_share_a_transaction_and_an_exact_subject() {
    use crate::storage::{DerivedEmbeddingWrite, DerivedIndexJobSpec, DerivedIndexKind};
    let mut fixture = fixture();
    let (_dir, storage, _broker) = fixture.parts();
    insert_input(storage, 1, Consumer::MiniLm.bit());
    let receipt = storage
        .processing_stage
        .claim(storage, Consumer::MiniLm)
        .unwrap()
        .unwrap()
        .receipt;
    let spec = DerivedIndexJobSpec {
        index_kind: DerivedIndexKind::SemanticText,
        subject_key: "1".into(),
        model_id: "test-model".into(),
        model_revision: "test-revision".into(),
        embedding_version: 1,
        source_fingerprint: "test-source".into(),
    };
    storage.ensure_derived_index_job(&spec).unwrap();
    let lease_token = storage.mark_derived_index_job_processing(&spec).unwrap();
    let write = DerivedEmbeddingWrite {
        job: spec.clone(),
        lease_token,
        vector: vec![0.6, 0.8],
    };
    let mut wrong = write.clone();
    wrong.job.subject_key = "2".into();
    assert!(storage.commit_staged_embedding(&wrong, &receipt).is_err());
    sql(storage,"CREATE TRIGGER reject_vector_receipt BEFORE INSERT ON app_bound_receipts BEGIN SELECT RAISE(ABORT,'simulated disk failure'); END");
    assert!(storage.commit_staged_embedding(&write, &receipt).is_err());
    assert!(storage
        .get_query_visible_embedding(spec.index_kind, "1")
        .unwrap()
        .is_none());
    assert!(storage.pending_staged_receipts().unwrap().is_empty());
    sql(storage, "DROP TRIGGER reject_vector_receipt");
    storage.commit_staged_embedding(&write, &receipt).unwrap();
    assert!(storage
        .get_query_visible_embedding(spec.index_kind, "1")
        .unwrap()
        .is_some());
    assert_eq!(storage.pending_staged_receipts().unwrap(), vec![receipt]);
}

#[test]
fn protected_derived_history_survives_a_locked_restart_with_registered_keys() {
    let mut fixture = fixture();
    let (directory, storage, broker) = fixture.parts();
    storage.credential_state.background_enabled_for_tests(true);
    storage
        .credential_state
        .fixture_read_access_for_tests(false);
    storage.credential_state.invalidate_session();
    storage.protected.allow_plaintext_fixtures(false);
    storage.publish_protected_keys().unwrap();
    let cluster = storage
        .create_smart_cluster("Protected background topic", 0.5, None, None)
        .unwrap();
    let ann_key = storage.protected_ann_write_key().unwrap();
    assert_eq!(
        storage.list_smart_clusters().unwrap()[0].anchor_text,
        "Protected background topic"
    );
    storage.protected.reset();
    restart_stage(directory, storage, broker);
    {
        let guard = storage.db.lock().unwrap();
        storage
            .protected
            .initialize(guard.as_ref().unwrap())
            .unwrap();
    }
    storage.publish_protected_keys().unwrap();
    assert!(!storage.credential_state.protected_read_authorized());
    assert!(get_cached_master_key(&storage.credential_state).is_none());
    assert_eq!(storage.list_smart_clusters().unwrap()[0].id, cluster);
    assert_eq!(
        storage
            .protected_ann_resume_key(&ann_key.id)
            .unwrap()
            .bytes(),
        ann_key.bytes()
    );
    broker.online.store(false, Ordering::SeqCst);
    storage.processing_stage.refresh().unwrap_err();
    assert!(storage
        .list_smart_clusters()
        .unwrap_err()
        .contains("AUTH_REQUIRED"));
    broker.online.store(true, Ordering::SeqCst);
    storage.processing_stage.refresh().unwrap();
    broker.supported_storage_keys.store(false, Ordering::SeqCst);
    storage.processing_stage.refresh().unwrap();
    storage.clear_protected_read_cache();
    assert!(storage
        .list_smart_clusters()
        .unwrap_err()
        .contains("AUTH_REQUIRED"));
}

#[test]
fn read_only_storage_grants_never_resume_index_encryption_and_disable_clears_read_access() {
    let mut fixture = fixture();
    let (directory, storage, broker) = fixture.parts();
    storage.credential_state.background_enabled_for_tests(true);
    storage.publish_protected_keys().unwrap();
    let old_key = storage.protected_ann_write_key().unwrap();
    let mut binding = StorageKeyBinding {
        key_id: "77".repeat(16),
        dataset_id: storage.processing_dataset_id().unwrap(),
        content_dataset_id: storage.protected_ann_write_key().unwrap().dataset.clone(),
        public_key_fingerprint: hex::encode(sha2::Sha256::digest(
            crate::credential_manager::get_cached_public_key(&storage.credential_state).unwrap(),
        )),
        purpose: "ann".into(),
        wrapped_key_digest: String::new(),
    };
    let wrapped =
        crate::credential_manager::wrap_storage_domain_key(&storage.credential_state, &[8; 32])
            .unwrap();
    binding.wrapped_key_digest = hex::encode(sha2::Sha256::digest(&wrapped));
    {
        let guard = storage.db.lock().unwrap();
        guard
            .as_ref()
            .unwrap()
            .execute(
                "INSERT INTO protected_storage_keys VALUES(?1,'ann',?2,?3,?4)",
                params![
                    binding.key_id,
                    binding.dataset_id,
                    binding.public_key_fingerprint,
                    wrapped
                ],
            )
            .unwrap();
    }
    storage.protected.reset();
    restart_stage(directory, storage, broker);
    {
        let guard = storage.db.lock().unwrap();
        storage
            .protected
            .initialize(guard.as_ref().unwrap())
            .unwrap();
    }
    storage
        .credential_state
        .fixture_read_access_for_tests(false);
    storage.credential_state.invalidate_session();
    broker
        .call(Request::RegisterStorageKey {
            binding: binding.clone(),
            key: TaskKey(vec![8; 32]),
            write_origin: false,
        })
        .unwrap();
    assert!(storage.protected_ann_read_key(&binding.key_id).is_ok());
    assert!(storage.protected_ann_resume_key(&binding.key_id).is_err());
    storage
        .processing_stage
        .set_policy(false, Limits::default())
        .unwrap();
    storage.clear_protected_read_cache();
    assert!(storage
        .protected_ann_read_key(&old_key.id)
        .unwrap_err()
        .contains("AUTH_REQUIRED"));
    storage
        .processing_stage
        .set_policy(true, Limits::default())
        .unwrap();
    assert!(storage
        .protected_ann_read_key(&old_key.id)
        .unwrap_err()
        .contains("AUTH_REQUIRED"));
}
