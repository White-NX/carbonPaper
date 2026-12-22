use super::{tests::TestProtection, *};

const LIVE_OBJECTS: u64 = 16_384;

#[test]
fn clock_only_passes_share_wal_pages_but_each_clock_is_durable() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("keys.db");
    let mut ledger = Ledger::open(&path).unwrap();
    ledger.register_owner("test", "test-runtime", true).unwrap();
    ledger
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let snapshot = std::fs::read(&path).unwrap();
    let reader = Connection::open(&path).unwrap();
    for t in 1..=4 {
        ledger.maintenance(t).unwrap();
        let clock: i64 = reader
            .query_row("SELECT clock FROM owners WHERE sid='test'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(clock, t);
        if t < 4 {
            // A full sync in the WAL makes each clock visible without
            // writing the same main database page on every timer tick.
            assert_eq!(std::fs::read(&path).unwrap(), snapshot);
        }
    }
    assert_ne!(std::fs::read(&path).unwrap(), snapshot);
    ledger.maintenance(5).unwrap();
    drop(reader);
    drop(ledger);
    let mut ledger = Ledger::open(&path).unwrap();
    ledger.maintenance(1).unwrap();
    assert_eq!(
        ledger
            .conn
            .query_row("SELECT clock FROM owners WHERE sid='test'", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        5
    );
}

#[test]
fn durable_clock_updates_share_the_log_and_survive_a_rollback_mode_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("keys.db");
    let (_, who, _) = super::tests::fixture();
    let mut ledger = Ledger::open(&path).unwrap();
    ledger
        .register_owner(&who.sid, &who.runtime_id, true)
        .unwrap();
    let conn = &ledger.conn;
    let mode: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    for (setting, expected) in [("secure_delete", 1), ("synchronous", 2), ("auto_vacuum", 2)] {
        assert_eq!(
            conn.pragma_query_value(None, setting, |r| r.get::<_, i64>(0))
                .unwrap(),
            expected
        );
    }
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    for t in 1..=32 {
        ledger
            .handle(&who, Request::Status {}, t, &TestProtection)
            .unwrap();
    }
    let page: u64 = ledger
        .conn
        .pragma_query_value(None, "page_size", |r| r.get::<_, i64>(0))
        .unwrap() as u64;
    let bytes = std::fs::metadata(directory.path().join("keys.db-wal"))
        .unwrap()
        .len();
    assert!(
        bytes > 0 && bytes <= 32 + 32 * (page + 24),
        "clock WAL bytes: {bytes}"
    );
    let clock = |conn: &Connection| {
        conn.query_row("SELECT clock FROM owners WHERE sid=?1", [&who.sid], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    // A second reader sees committed authority before any checkpoint.
    assert_eq!(clock(&Connection::open(&path).unwrap()), 32);
    drop(ledger);
    let old = Connection::open(&path).unwrap();
    crate::journal::configure(&old, false).unwrap();
    assert_eq!(
        old.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    assert_eq!(clock(&old), 32);
}

fn file_fixture() -> (tempfile::TempDir, Ledger, Principal) {
    let directory = tempfile::tempdir().unwrap();
    let mut ledger = Ledger::open(&directory.path().join("keys.db")).unwrap();
    let who = Principal {
        sid: "user-a".into(),
        runtime_id: "release-a".into(),
        process_identity: "10:100".into(),
        role: RuntimeRole::Desktop,
    };
    ledger
        .register_owner(&who.sid, &who.runtime_id, true)
        .unwrap();
    let tx = ledger.conn.transaction().unwrap();
    tx.execute(
        "WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<?2)
         INSERT INTO recap_objects(id,owner,dataset,slot,binding,state,created,expires,prepared_until,bytes)
         SELECT printf('%064x',n),?1,'dataset','context',printf('%01024d',n),'active',n+100,9999999,9999999,1024
         FROM history",
        params![who.sid, LIVE_OBJECTS as i64],
    )
    .unwrap();
    tx.execute(
        "WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<?2)
         INSERT INTO tasks(id,owner,dataset,screenshot_id,binding,state,created,expires,prepared_until,bytes)
         SELECT printf('%064x',n),?1,'dataset',n,'retained binding','retired',100,9999999,100,1024
         FROM history",
        params![who.sid, LIVE_OBJECTS as i64],
    )
    .unwrap();
    tx.commit().unwrap();
    // A background service cannot rely on retaining its entire live index in RAM.
    ledger.conn.pragma_update(None, "cache_size", -64).unwrap();
    ledger.conn.execute_batch("PRAGMA shrink_memory").unwrap();
    (directory, ledger, who)
}

fn cache_misses(conn: &Connection) -> i32 {
    let (mut current, mut high) = (0, 0);
    // SAFETY: the connection owns this live SQLite handle, and both writable
    // counters remain valid for the synchronous status call.
    assert_eq!(
        unsafe {
            rusqlite::ffi::sqlite3_db_status(
                conn.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                &mut current,
                &mut high,
                0,
            )
        },
        rusqlite::ffi::SQLITE_OK
    );
    current
}

#[test]
fn status_does_not_read_all_live_objects_when_nothing_has_expired() {
    let (_directory, mut ledger, who) = file_fixture();
    let before = cache_misses(&ledger.conn);
    let Response::Status(status) = ledger
        .handle(&who, Request::Status {}, 102, &TestProtection)
        .unwrap()
    else {
        panic!("expected broker status");
    };
    let pages = cache_misses(&ledger.conn) - before;
    assert_eq!(status.active_tasks, LIVE_OBJECTS);
    assert_eq!(status.active_bytes, LIVE_OBJECTS * 1024);
    assert!(pages < 96, "an idle request read {pages} database pages");
}

#[test]
fn capacity_eviction_reads_only_the_oldest_eligible_object() {
    let (_directory, ledger, who) = file_fixture();
    let before = cache_misses(&ledger.conn);
    let tx = ledger.conn.unchecked_transaction().unwrap();
    Ledger::make_room(&tx, &who.sid, 1, LIVE_OBJECTS * 1024).unwrap();
    tx.commit().unwrap();
    let pages = cache_misses(&ledger.conn) - before;
    assert_eq!(
        Ledger::usage(&ledger.conn, &who.sid).unwrap(),
        (LIVE_OBJECTS - 1, (LIVE_OBJECTS - 1) * 1024)
    );
    let state: String = ledger
        .conn
        .query_row(
            "SELECT state FROM recap_objects WHERE id=printf('%064x',1)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "retired");
    assert!(pages < 96, "one eviction read {pages} database pages");
}

#[test]
fn usage_tracks_replacements_owner_changes_rollback_and_legacy_reopen() {
    let (mut ledger, who, dataset) = super::tests::fixture();
    ledger.register_owner("other", "release-a", true).unwrap();
    let task = super::tests::prepare(&mut ledger, &who, &dataset, 1, Consumer::Clip.bit());
    let Response::RecapKey(object) = ledger
        .handle(
            &who,
            Request::PrepareRecapObject {
                dataset_id: dataset.clone(),
                slot: "context".into(),
                payload_bytes: 40,
            },
            102,
            &TestProtection,
        )
        .unwrap()
    else {
        panic!("expected recap key");
    };
    assert_eq!(Ledger::usage(&ledger.conn, &who.sid).unwrap(), (2, 80));
    ledger.conn.execute(
        "INSERT OR REPLACE INTO recap_objects(id,owner,dataset,slot,binding,state,created,expires,prepared_until,bytes)
         VALUES(?1,?2,?3,'context','binding','active',102,9999999,9999999,80)",
        params![object.binding.object_id, who.sid, dataset],
    ).unwrap();
    assert_eq!(Ledger::usage(&ledger.conn, &who.sid).unwrap(), (2, 120));
    {
        let tx = ledger.conn.unchecked_transaction().unwrap();
        tx.execute(
            "UPDATE tasks SET owner='other',bytes=100 WHERE id=?1",
            [&task.task.task_id],
        )
        .unwrap();
        tx.execute("DELETE FROM recap_objects", []).unwrap();
        assert_eq!(Ledger::usage(&tx, &who.sid).unwrap(), (0, 0));
        assert_eq!(Ledger::usage(&tx, "other").unwrap(), (1, 100));
        tx.rollback().unwrap();
    }
    assert_eq!(Ledger::usage(&ledger.conn, &who.sid).unwrap(), (2, 120));
    assert_eq!(Ledger::usage(&ledger.conn, "other").unwrap(), (0, 0));

    // Reopening a pre-accounting ledger must rebuild totals and retain its keys.
    ledger
        .conn
        .execute_batch(
            "DROP TABLE broker_usage;
         DELETE FROM broker_metadata WHERE key='request_metadata_schema';",
        )
        .unwrap();
    let mut ledger = Ledger::from_connection(ledger.conn).unwrap();
    assert_eq!(Ledger::usage(&ledger.conn, &who.sid).unwrap(), (2, 120));
    assert_eq!(Ledger::usage(&ledger.conn, "other").unwrap(), (0, 0));
    let lease =
        super::tests::acquire(&mut ledger, &who, &task.task.task_id, Consumer::Clip, 110).unwrap();
    assert_eq!(lease.key.0, task.key.0);
    ledger
        .handle(
            &who,
            Request::RevokeTask {
                task_id: task.task.task_id,
            },
            111,
            &TestProtection,
        )
        .unwrap();
    assert_eq!(Ledger::usage(&ledger.conn, &who.sid).unwrap(), (1, 80));
    ledger
        .conn
        .execute("DELETE FROM recap_objects", [])
        .unwrap();
    assert_eq!(Ledger::usage(&ledger.conn, &who.sid).unwrap(), (0, 0));
    ledger.unregister_owner(&who.sid).unwrap();
    let rows: i64 = ledger
        .conn
        .query_row(
            "SELECT COUNT(*) FROM broker_usage WHERE owner=?1",
            [&who.sid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn eviction_merges_global_fifo_order_and_preserves_configuration() {
    let (ledger, who, dataset) = super::tests::fixture();
    let task_id = "2".repeat(64);
    let object_id = "1".repeat(64);
    let config_id = "0".repeat(64);
    ledger.conn.execute(
        "INSERT INTO tasks(id,owner,dataset,screenshot_id,binding,state,created,expires,prepared_until,bytes)
         VALUES(?1,?2,?3,1,'binding','active',100,9999999,9999999,40)",
        params![task_id,who.sid,dataset],
    ).unwrap();
    for (id, slot, created) in [(&object_id, "context", 100), (&config_id, "config", 1)] {
        ledger.conn.execute(
            "INSERT INTO recap_objects(id,owner,dataset,slot,binding,state,created,expires,prepared_until,bytes)
             VALUES(?1,?2,?3,?4,'binding','active',?5,9999999,9999999,40)",
            params![id,who.sid,dataset,slot,created],
        ).unwrap();
    }
    let tx = ledger.conn.unchecked_transaction().unwrap();
    Ledger::make_room(&tx, &who.sid, 1, 120).unwrap();
    let first: String = tx
        .query_row(
            "SELECT state FROM recap_objects WHERE id=?1",
            [&object_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(first, "retired");
    Ledger::make_room(&tx, &who.sid, 1, 80).unwrap();
    let task: String = tx
        .query_row("SELECT state FROM tasks WHERE id=?1", [&task_id], |row| {
            row.get(0)
        })
        .unwrap();
    let config: String = tx
        .query_row(
            "SELECT state FROM recap_objects WHERE id=?1",
            [&config_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(task, "retired");
    assert_eq!(config, "active");
    assert_eq!(Ledger::usage(&tx, &who.sid).unwrap(), (1, 40));
    tx.commit().unwrap();
}
