use super::*;
use crate::processing_stage::{Broker, ProcessingStaging};
use carbonpaper_app_bound::protocol::{self, BrokerError, Request, Response};
use rusqlite::{
    hooks::{AuthAction, AuthContext, Authorization},
    params, OptionalExtension, Params, StatementStatus,
};
use std::sync::{Arc, Mutex};

fn connection() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")
        .unwrap();
    initialize(&conn, "current").unwrap();
    conn
}

fn store(conn: Connection) -> Store {
    Store {
        connection: conn,
        checkpoint: Default::default(),
        dataset_id: "current".into(),
        generation: 1,
    }
}

fn input(conn: &Connection, id: i64, bytes: usize, state: &str, expires: i64, created: i64) {
    conn.execute(
        "INSERT INTO staged_inputs VALUES(?1,'current',?2,'{}',?3,'digest',?4,?5,?6)",
        params![
            format!("{id:064x}"),
            id,
            vec![0_u8; bytes],
            expires,
            state,
            created
        ],
    )
    .unwrap();
}

fn object(conn: &Connection, id: i64, bytes: usize, slot: &str, created: i64) {
    conn.execute(
        "INSERT INTO recap_objects VALUES(?1,'current',?2,'{}',?3,'digest','hash','active',?4)",
        params![format!("{id:064x}"), slot, vec![0_u8; bytes], created],
    )
    .unwrap();
}

#[test]
fn payload_accounting_follows_replacement_retirement_and_transaction_rollback() {
    let store = store(connection());
    input(&store.connection, 1, 9, "active", 1000, 1);
    object(&store.connection, 10, 5, "config", 1);
    assert_eq!(store.payload_bytes().unwrap(), 14);
    store
        .connection
        .execute(
            "INSERT INTO staged_work(task_id,consumer) VALUES(?1,1)",
            [format!("{:064x}", 1)],
        )
        .unwrap();
    store.connection.execute(
        "INSERT OR REPLACE INTO staged_inputs VALUES(?1,'current',1,'{}',zeroblob(4),'digest',1000,'active',2)",
        [format!("{:064x}", 2)],
    ).unwrap();
    assert_eq!(store.payload_bytes().unwrap(), 9);
    assert_eq!(
        store
            .connection
            .query_row("SELECT COUNT(*) FROM staged_work", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    store.connection.execute(
        "INSERT OR REPLACE INTO recap_objects VALUES(?1,'current','config','{}',zeroblob(3),'digest','hash','active',2)",
        [format!("{:064x}", 10)],
    ).unwrap();
    assert_eq!(store.payload_bytes().unwrap(), 7);
    {
        let tx = store.connection.unchecked_transaction().unwrap();
        input(&tx, 3, 20, "preparing", 1000, 3);
        tx.execute("UPDATE recap_objects SET payload=zeroblob(11)", [])
            .unwrap();
        assert_eq!(store.payload_bytes().unwrap(), 35);
    }
    assert_eq!(store.payload_bytes().unwrap(), 7);
    store
        .connection
        .execute(
            "UPDATE staged_inputs SET payload=X'01020304',state='revoke_pending'",
            [],
        )
        .unwrap();
    assert_eq!(store.payload_bytes().unwrap(), 7);
    store
        .connection
        .execute("UPDATE staged_inputs SET payload=NULL,state='retired'", [])
        .unwrap();
    assert_eq!(store.payload_bytes().unwrap(), 3);
    store
        .connection
        .execute("DELETE FROM recap_objects", [])
        .unwrap();
    assert_eq!(store.payload_bytes().unwrap(), 0);
}

#[test]
fn legacy_inboxes_and_restored_totals_reconcile_before_dataset_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("processing-staging.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE staged_inputs (
                task_id TEXT PRIMARY KEY,dataset_id TEXT NOT NULL,screenshot_id INTEGER NOT NULL,
                binding TEXT NOT NULL,payload BLOB,digest TEXT NOT NULL,expires INTEGER NOT NULL,
                state TEXT NOT NULL,created INTEGER NOT NULL,UNIQUE(dataset_id,screenshot_id));
             CREATE TABLE recap_objects (
                object_id TEXT PRIMARY KEY,dataset_id TEXT NOT NULL,slot TEXT NOT NULL,
                binding TEXT NOT NULL,payload BLOB NOT NULL,digest TEXT NOT NULL,
                content_hash TEXT NOT NULL,state TEXT NOT NULL,created INTEGER NOT NULL);",
        )
        .unwrap();
        input(&conn, 1, 13, "active", 1000, 1);
        input(&conn, 2, 40, "preparing", 1000, 2);
        conn.execute(
            "UPDATE staged_inputs SET dataset_id='previous' WHERE screenshot_id=2",
            [],
        )
        .unwrap();
        object(&conn, 10, 7, "config", 1);
        object(&conn, 11, 9, "day:old", 2);
        conn.execute(
            "UPDATE recap_objects SET dataset_id='previous' WHERE slot='day:old'",
            [],
        )
        .unwrap();
    }
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")
            .unwrap();
        initialize(&conn, "current").unwrap();
        let store = store(conn);
        assert_eq!(store.payload_bytes().unwrap(), 20);
        assert_eq!(
            store
                .connection
                .query_row("SELECT COUNT(*) FROM staged_inputs", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        input(&store.connection, 3, 11, "active", 1000, 3);
        store
            .connection
            .execute(
                "UPDATE staged_inputs SET dataset_id='previous' WHERE screenshot_id=3",
                [],
            )
            .unwrap();
        store
            .connection
            .execute("UPDATE staging_usage SET payload_bytes=0", [])
            .unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")
        .unwrap();
    initialize(&conn, "current").unwrap();
    assert_eq!(store(conn).payload_bytes().unwrap(), 20);
}

fn selected(conn: &Connection, sql: &str, parameters: impl Params) -> (Vec<String>, i32) {
    let mut stmt = conn.prepare(sql).unwrap();
    let mut rows = stmt.query(parameters).unwrap();
    let mut ids = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        ids.push(row.get(0).unwrap());
    }
    drop(rows);
    (ids, stmt.get_status(StatementStatus::VmStep))
}

#[test]
fn empty_and_live_queue_probes_do_not_walk_retired_history() {
    let conn = connection();
    conn.execute_batch(
        "WITH RECURSIVE entries(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM entries WHERE n<2000)
         INSERT INTO staged_inputs
         SELECT printf('%064x',n),'current',n,zeroblob(2048),NULL,'',1000,'retired',n FROM entries;",
    ).unwrap();
    input(&conn, 3000, 4, "active", 2000, 1);
    let (preparing, steps) = selected(&conn, PREPARING_INPUTS_SQL, []);
    assert!(preparing.is_empty());
    assert!(steps < 128, "empty prepare visited history: {steps}");
    let (expired, steps) = selected(&conn, EXPIRED_INPUTS_SQL, [1500]);
    assert!(expired.is_empty());
    assert!(steps < 256, "empty expiry visited history: {steps}");
    let (live, steps) = selected(&conn, LIVE_INPUTS_SQL, [""]);
    assert_eq!(live, [format!("{:064x}", 3000)]);
    assert!(steps < 128, "live probe visited retired rows: {steps}");
}

fn cache_misses(conn: &Connection) -> u32 {
    cache_stat(conn, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS)
}

fn cache_stat(conn: &Connection, op: i32) -> u32 {
    let (mut current, mut highwater) = (0, 0);
    // SAFETY: this test exclusively owns the live connection, and both output
    // pointers remain valid for the call. Other diagnostics keep their counters.
    let result = unsafe {
        rusqlite::ffi::sqlite3_db_status(conn.handle(), op, &mut current, &mut highwater, 0)
    };
    assert_eq!(result, rusqlite::ffi::SQLITE_OK);
    current as u32
}

#[test]
fn idle_recap_probe_includes_due_damaged_inputs_without_opening_ciphertext() {
    let conn = connection();
    let id = format!("{:064x}", 1);
    input(&conn, 1, 512 * 1024, "active", 2000, 1);
    conn.execute(
        "INSERT INTO staged_work(task_id,consumer,next_attempt) VALUES(?1,?2,?3)",
        params![id, protocol::Consumer::Recap.bit(), i64::MAX],
    )
    .unwrap();
    let stage = ProcessingStaging::new();
    *stage.store.lock().unwrap() = Some(store(conn));
    assert!(!stage.recap_claim_due().unwrap());
    stage
        .with_store(|s| {
            s.connection
                .execute_batch(
                    "UPDATE staged_inputs SET payload=NULL; UPDATE staged_work SET next_attempt=0;",
                )
                .unwrap();
            Ok(())
        })
        .unwrap();
    assert!(stage.recap_claim_due().unwrap());
}

#[test]
fn live_receipts_and_matching_expiry_do_not_load_ciphertext() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stage.db");
    let id = format!("{:064x}", 1);
    {
        let conn = Connection::open(&path).unwrap();
        initialize(&conn, "current").unwrap();
        input(&conn, 1, 512 * 1024, "active", 2000, 1);
        conn.execute(
            "INSERT INTO staged_work(task_id,consumer,state,lease_id,deadline)
             VALUES(?1,2,'processing','lease',1500)",
            [&id],
        )
        .unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    let valid = |now| {
        conn.query_row(VALID_RECEIPT_SQL, params![id, 2, "lease", now], |r| {
            r.get::<_, bool>(0)
        })
        .unwrap()
    };
    let before = cache_misses(&conn);
    assert!(valid(1499));
    assert!(!valid(1500));
    assert_eq!(
        conn.execute(SHORTEN_EXPIRY_SQL, params![id, 2000]).unwrap(),
        0
    );
    let reads = cache_misses(&conn).wrapping_sub(before);
    assert!(reads < 32, "metadata probes read {reads} pages");
    conn.execute("UPDATE staged_inputs SET state='revoke_pending'", [])
        .unwrap();
    assert!(!valid(1499));
    assert_eq!(
        conn.execute(SHORTEN_EXPIRY_SQL, params![id, 1000]).unwrap(),
        1
    );
}

#[test]
fn retiring_an_input_journals_the_relocated_pages_once_and_survives_rollback() {
    fn writes(combine: bool) -> u32 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stage.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA page_size=4096; PRAGMA auto_vacuum=INCREMENTAL;
             PRAGMA secure_delete=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;",
        )
        .unwrap();
        initialize(&conn, "current").unwrap();
        input(&conn, 1, 384 * 1024, "active", 1000, 1);
        input(&conn, 2, 512 * 1024, "active", 1000, 2);
        conn.execute(
            "UPDATE staged_inputs SET payload=randomblob(length(payload))",
            [],
        )
        .unwrap();
        let live: Vec<u8> = conn
            .query_row(
                "SELECT payload FROM staged_inputs WHERE screenshot_id=2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // Model a few pages freed by a preceding work or index update.
        conn.execute_batch(
            "CREATE TABLE previous(payload BLOB);
             INSERT INTO previous VALUES(zeroblob(8192)); DELETE FROM previous;",
        )
        .unwrap();
        let prior: i64 = conn
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .unwrap();
        assert!((1..=4).contains(&prior));
        let id = format!("{:064x}", 1);
        let tx = conn.unchecked_transaction().unwrap();
        retire_input(&tx, &id).unwrap();
        tx.rollback().unwrap();
        assert_eq!(
            conn.query_row("SELECT payload_bytes FROM staging_usage", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            896 * 1024
        );
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let before = cache_stat(&conn, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE);
        if combine {
            let tx = conn.unchecked_transaction().unwrap();
            retire_input(&tx, &id).unwrap();
            tx.commit().unwrap();
        } else {
            conn.execute(
                "UPDATE staged_inputs SET payload=NULL,state='retired' WHERE task_id=?1",
                [&id],
            )
            .unwrap();
        }
        reclaim_pages(&conn).unwrap();
        let written = cache_stat(&conn, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE) - before;
        drop(conn);
        let reopened = store(Connection::open(path).unwrap());
        assert_eq!(reopened.payload_bytes().unwrap(), 512 * 1024);
        assert_eq!(
            reopened
                .connection
                .query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let intact: bool = reopened.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM staged_inputs WHERE screenshot_id=2 AND state='active' AND payload=?1)
             AND EXISTS(SELECT 1 FROM staged_inputs WHERE screenshot_id=1 AND state='retired' AND payload IS NULL)",
            [&live], |r| r.get(0)).unwrap();
        assert!(intact);
        written
    }
    let separate = writes(false);
    let combined = writes(true);
    assert!(
        combined * 4 < separate * 3,
        "combined={combined}, separate={separate}"
    );
}

#[test]
fn activating_a_large_input_preserves_overflow_pages_and_recovers_both_prepare_states() {
    let dir = tempfile::tempdir().unwrap();
    let conn = Connection::open(dir.path().join("stage.db")).unwrap();
    conn.execute_batch(
        "PRAGMA secure_delete=ON;PRAGMA journal_mode=DELETE;PRAGMA synchronous=FULL;",
    )
    .unwrap();
    initialize(&conn, "current").unwrap();
    input(&conn, 1, 256 * 1024, "preparing", 1000, 1);
    input(&conn, 2, 256 * 1024, "staged", 1000, 2);
    let (ids, _) = selected(&conn, PREPARING_INPUTS_SQL, []);
    assert_eq!(ids.len(), 2);
    let before = cache_stat(&conn, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE);
    conn.execute(
        "UPDATE staged_inputs SET state='active' WHERE task_id=?1",
        [format!("{:064x}", 2)],
    )
    .unwrap();
    let written = cache_stat(&conn, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE) - before;
    assert!(written < 16, "activation rewrote {written} pages");
    assert_eq!(
        selected(&conn, PREPARING_INPUTS_SQL, []).0,
        [format!("{:064x}", 1)]
    );
}

#[test]
fn ready_probes_preserve_eligibility_and_order_without_loading_input_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("processing-staging.db");
    {
        let conn = Connection::open(&path).unwrap();
        initialize(&conn, "current").unwrap();
        for id in 1..=27 {
            let state = match id {
                22 => "preparing",
                23 => "retired",
                _ => "active",
            };
            input(&conn, id, 256 * 1024, state, 2000, id);
            let work_state = match id {
                25 => "processing",
                26 => "completed",
                _ => "pending",
            };
            conn.execute(
                "INSERT INTO staged_work(task_id,consumer,state,next_attempt) VALUES(?1,?2,?3,?4)",
                params![
                    format!("{id:064x}"),
                    if id == 27 { 4 } else { 2 },
                    work_state,
                    if id == 21 { 2000 } else { (id * 7) % 10 },
                ],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE staged_inputs SET payload=NULL WHERE screenshot_id=24",
            [],
        )
        .unwrap();
    }
    // Reopen with a cold SQLite page cache. Cached filesystem reads still count
    // here, so this catches metadata probes walking large BLOB overflow pages.
    let conn =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    for (consumer, expected) in [(2, true), (1, false)] {
        let before = cache_misses(&conn);
        let ready: bool = conn
            .query_row(HAS_READY_SQL, [consumer, 1000], |r| r.get(0))
            .unwrap();
        assert_eq!(ready, expected);
        let reads = cache_misses(&conn).wrapping_sub(before);
        assert!(reads < 32, "ready check loaded payload pages: {reads}");
    }
    let before = cache_misses(&conn);
    let mut owned = conn.prepare(OWNED_SCREENSHOTS_SQL).unwrap();
    let mut ids = owned
        .query_map([2], |r| r.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    ids.sort_unstable();
    assert_eq!(ids, (1..=22).chain([24, 25]).collect::<Vec<_>>());
    let reads = cache_misses(&conn).wrapping_sub(before);
    assert!(reads < 32, "ownership check loaded payload pages: {reads}");
    for (consumer, after, limit, expected) in [
        (2, 0, 64, (1..=20).collect::<Vec<i64>>()),
        (2, 3, 5, (4..=8).collect::<Vec<i64>>()),
        (4, 0, 64, vec![27]),
    ] {
        let before = cache_misses(&conn);
        let mut stmt = conn.prepare(READY_SCREENSHOT_PAGE_SQL).unwrap();
        let ids = stmt
            .query_map([consumer, 1000, after, limit], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(ids, expected);
        let reads = cache_misses(&conn).wrapping_sub(before);
        assert!(reads < 64, "ready page loaded payload pages: {reads}");
    }
}

#[test]
fn claim_reads_only_the_selected_payload_and_preserves_fifo_targeting_and_invalid_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("processing-staging.db");
    {
        let conn = Connection::open(&path).unwrap();
        initialize(&conn, "current").unwrap();
        for id in 1..=20 {
            let state = match id {
                18 => "preparing",
                19 => "retired",
                _ => "active",
            };
            let created = match id {
                1 | 4 | 18 | 19 => 0,
                3 => 1,
                5 => 2,
                2 | 6 => 4,
                _ => 10,
            };
            input(&conn, id, 256 * 1024, state, 2000, created);
            conn.execute(
                "INSERT INTO staged_work(task_id,consumer,state,next_attempt) VALUES(?1,?2,?3,?4)",
                params![
                    format!("{id:064x}"),
                    if id == 4 { 4 } else { 2 },
                    match id {
                        3 => "processing",
                        5 => "completed",
                        _ => "pending",
                    },
                    if id == 1 { 2000 } else { 0 },
                ],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE staged_inputs SET payload=NULL WHERE screenshot_id=20",
            [],
        )
        .unwrap();
    }
    for (consumer, target, expected) in [
        (2, None, Some(2)),
        (4, None, Some(4)),
        (2, Some(9), Some(9)),
        (2, Some(20), Some(20)),
        (2, Some(1), None),
        (2, Some(3), None),
        (2, Some(5), None),
        (2, Some(18), None),
        (2, Some(19), None),
    ] {
        let conn =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let before = cache_misses(&conn);
        let args = params![consumer, 1000, 307200, target, "current"];
        let (sql, args) = if target.is_some() {
            (CLAIM_SCREENSHOT_SQL, args)
        } else {
            (CLAIM_INPUT_SQL, &args[..3])
        };
        let row = conn
            .query_row(sql, args, |r| {
                Ok((
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                ))
            })
            .optional()
            .unwrap();
        assert_eq!(row.as_ref().map(|r| r.0), expected);
        if let Some((id, binding, payload)) = row {
            assert_eq!(binding, "{}");
            assert_eq!(
                payload.as_ref().map(Vec::len),
                if id == 20 { None } else { Some(256 * 1024) }
            );
        }
        let reads = cache_misses(&conn).wrapping_sub(before);
        assert!(reads < 160, "claim loaded unselected payloads: {reads}");
    }
}

#[test]
fn ordered_ready_pages_and_targeted_claims_seek_through_large_queues() {
    let conn = connection();
    conn.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<16384)
            INSERT INTO staged_inputs
            SELECT printf('%064x',i),'current',i,'{}',zeroblob(32),'',2000,'active',i FROM n;
            INSERT INTO staged_work(task_id,consumer) SELECT task_id,1 FROM staged_inputs;",
    )
    .unwrap();
    let mut page = conn.prepare(READY_SCREENSHOT_PAGE_SQL).unwrap();
    let ids = page
        .query_map([1, 1000, 16000, 64], |r| r.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(ids, (16001..=16064).collect::<Vec<_>>());
    assert_eq!(page.get_status(rusqlite::StatementStatus::Sort), 0);
    assert!(page.get_status(rusqlite::StatementStatus::VmStep) < 2500);
    let mut claim = conn.prepare(CLAIM_SCREENSHOT_SQL).unwrap();
    let found: i64 = claim
        .query_row(params![1, 1000, 1000, 16384, "current"], |r| r.get(4))
        .unwrap();
    assert_eq!(found, 16384);
    assert!(claim.get_status(rusqlite::StatementStatus::VmStep) < 128);
    let mut owned = conn.prepare(OWNED_SCREENSHOTS_SQL).unwrap();
    assert!(owned.query([2]).unwrap().next().unwrap().is_none());
    assert!(
        owned.get_status(rusqlite::StatementStatus::VmStep) < 256,
        "ownership scanned unrelated work"
    );
}

#[test]
fn expiry_preserves_future_revocations_global_order_and_batch_limit() {
    let conn = connection();
    for id in 1..=300 {
        let state = match id % 4 {
            0 => "retired",
            1 => "revoke_pending",
            2 => "active",
            _ => "preparing",
        };
        let expires = if id % 3 == 0 { 200 } else { id % 101 };
        input(&conn, id, 0, state, expires, id);
    }
    let (expected, _) = selected(
        &conn,
        "SELECT task_id FROM staged_inputs WHERE state='revoke_pending'
         OR (state!='retired' AND expires<=?1) ORDER BY expires,task_id LIMIT 128",
        [100],
    );
    let (actual, _) = selected(&conn, EXPIRED_INPUTS_SQL, [100]);
    assert_eq!(actual.len(), 128);
    assert_eq!(actual, expected);
    conn.execute(
        "DELETE FROM staged_inputs WHERE state!='revoke_pending'",
        [],
    )
    .unwrap();
    let (future, _) = selected(&conn, EXPIRED_INPUTS_SQL, [0]);
    assert!(
        future.contains(&format!("{:064x}", 9)),
        "future revoke was excluded"
    );
}

fn deny_payload_reads(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read {
            table_name: "staged_inputs" | "recap_objects",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }
}

#[test]
fn a_capacity_check_below_the_limit_does_not_read_payload_tables() {
    let mut conn = connection();
    input(&conn, 1, 30, "active", 1000, 1);
    object(&conn, 10, 20, "config", 1);
    object(&conn, 11, 10, "day:old", 1);
    conn.authorizer(Some(deny_payload_reads)).unwrap();
    let stage = ProcessingStaging::new();
    *stage.store.lock().unwrap() = Some(store(conn));
    stage.status.lock().unwrap().limits.capacity_bytes = 100;
    stage.make_local_room(40).unwrap();
    assert!(stage.make_recap_room(40).unwrap());
}

#[derive(Default)]
struct EvictionBroker {
    revoked: Mutex<Vec<(String, String)>>,
}
impl Broker for EvictionBroker {
    fn installed(&self) -> protocol::Result<bool> {
        Ok(true)
    }
    fn supported(&self) -> bool {
        true
    }
    fn call(&self, request: Request) -> protocol::Result<Response> {
        match request {
            Request::RevokeRecapObjects { object_ids } => {
                self.revoked
                    .lock()
                    .unwrap()
                    .extend(object_ids.into_iter().map(|id| ("recap".into(), id)));
                Ok(Response::Ok)
            }
            Request::RevokeTasks { task_ids } => {
                self.revoked
                    .lock()
                    .unwrap()
                    .extend(task_ids.into_iter().map(|id| ("input".into(), id)));
                Ok(Response::Ok)
            }
            _ => Err(BrokerError::InvalidRequest),
        }
    }
}

#[test]
fn capacity_eviction_preserves_fifo_config_and_exact_usage() {
    let conn = connection();
    input(&conn, 1, 30, "active", 1000, 1);
    object(&conn, 10, 20, "config", 0);
    object(&conn, 12, 10, "day:new", 1);
    object(&conn, 11, 10, "day:old", 1);
    let broker = Arc::new(EvictionBroker::default());
    let stage = ProcessingStaging::with_test_broker(broker.clone());
    *stage.store.lock().unwrap() = Some(store(conn));
    stage.status.lock().unwrap().limits.capacity_bytes = 65;
    assert!(stage.make_recap_room(5).unwrap());
    assert_eq!(stage.with_store(Store::payload_bytes).unwrap(), 60);
    assert_eq!(
        *broker.revoked.lock().unwrap(),
        [("recap".into(), format!("{:064x}", 11))]
    );
    assert!(!stage.make_recap_room(50).unwrap());
    assert_eq!(stage.with_store(Store::payload_bytes).unwrap(), 50);
    stage.make_local_room(40).unwrap();
    assert_eq!(stage.with_store(Store::payload_bytes).unwrap(), 20);
    assert_eq!(
        *broker.revoked.lock().unwrap(),
        [
            ("recap".into(), format!("{:064x}", 11)),
            ("recap".into(), format!("{:064x}", 12)),
            ("input".into(), format!("{:064x}", 1)),
        ]
    );
    stage
        .with_store(|s| {
            assert_eq!(
                s.connection
                    .query_row("SELECT slot FROM recap_objects", [], |r| r
                        .get::<_, String>(0))
                    .unwrap(),
                "config"
            );
            assert_eq!(
                s.connection
                    .query_row("SELECT state,payload IS NULL FROM staged_inputs", [], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
                    })
                    .unwrap(),
                ("retired".into(), true)
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn input_eviction_accounts_for_space_already_released_by_recap() {
    let conn = connection();
    input(&conn, 1, 30, "active", 1000, 1);
    input(&conn, 2, 30, "active", 1000, 2);
    object(&conn, 10, 20, "config", 0);
    object(&conn, 11, 40, "day:old", 1);
    let broker = Arc::new(EvictionBroker::default());
    let stage = ProcessingStaging::with_test_broker(broker.clone());
    *stage.store.lock().unwrap() = Some(store(conn));
    stage.status.lock().unwrap().limits.capacity_bytes = 100;
    stage.make_local_room(40).unwrap();
    assert_eq!(stage.with_store(Store::payload_bytes).unwrap(), 50);
    assert_eq!(
        *broker.revoked.lock().unwrap(),
        [
            ("recap".into(), format!("{:064x}", 11)),
            ("input".into(), format!("{:064x}", 1)),
        ]
    );
    stage
        .with_store(|s| {
            assert_eq!(
                s.connection
                    .query_row(
                        "SELECT state,payload IS NOT NULL FROM staged_inputs WHERE screenshot_id=2",
                        [],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
                    )
                    .unwrap(),
                ("active".into(), true)
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn unchanged_broker_state_does_not_rewrite_indexed_metadata() {
    let conn = connection();
    input(&conn, 1, 9, "active", 1000, 1);
    let id = format!("{:064x}", 1);
    conn.execute(
        "INSERT INTO staged_work(task_id,consumer,state) VALUES(?1,2,'waiting_for_auth')",
        [&id],
    )
    .unwrap();
    let stage = ProcessingStaging::new();
    *stage.store.lock().unwrap() = Some(store(conn));
    let changes = || {
        stage
            .with_store(|s| {
                s.connection
                    .query_row("SELECT total_changes()", [], |r| r.get::<_, i64>(0))
                    .map_err(|e| e.to_string())
            })
            .unwrap()
    };
    let mut state = protocol::TaskState {
        task: protocol::TaskBinding {
            task_id: id.clone(),
            dataset_id: "current".into(),
            screenshot_id: 1,
            source_revision: 0,
            input_version: 1,
            consumers: 2,
            payload_bytes: 9,
            expires_at: 2000,
        },
        active: true,
        retired: false,
        finished_consumers: 0,
        abandoned_consumers: 2,
        expires_at: 2000,
    };
    let before = changes();
    stage.apply_task_state(&id, &state).unwrap();
    assert_eq!(changes(), before);
    state.expires_at = 500;
    stage.apply_task_state(&id, &state).unwrap();
    assert_eq!(changes(), before + 1);
    assert_eq!(
        stage
            .with_store(|s| s
                .connection
                .query_row("SELECT expires FROM staged_inputs", [], |r| r
                    .get::<_, i64>(0))
                .map_err(|e| e.to_string()))
            .unwrap(),
        500
    );
    state.retired = true;
    stage.apply_task_state(&id, &state).unwrap();
    assert_eq!(stage.with_store(Store::payload_bytes).unwrap(), 0);
    let retired = changes();
    stage.apply_task_state(&id, &state).unwrap();
    assert_eq!(changes(), retired);
}
