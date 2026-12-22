//! Metadata indexes and transactional accounting for the local processing inbox.
use super::{recap, Store};
use rusqlite::{Connection, Transaction};

// "staged" and "active" have the same encoded length, so activation
// doesn't relocate the ciphertext overflow chain in a rollback-journal DB.
// "preparing" was used by earlier versions and must still recover on startup.
pub(super) const PREPARING_INPUTS_SQL: &str =
    "SELECT task_id,digest FROM staged_inputs INDEXED BY staged_inputs_awaiting_activation
     WHERE state IN ('staged','preparing') LIMIT 32";
pub(super) const LIVE_INPUTS_SQL: &str =
    "SELECT task_id,screenshot_id FROM staged_inputs INDEXED BY staged_inputs_live_ready
     WHERE state!='retired' AND task_id>?1 ORDER BY task_id LIMIT 64";
// The state and expiry columns follow the ciphertext. Check an unchanged
// deadline in the existing (expires, task_id) index before looking through
// overflow pages. A mismatch still uses the original shorten-only predicate.
pub(super) const SHORTEN_EXPIRY_SQL: &str = "UPDATE staged_inputs SET expires=?2 WHERE task_id=?1
     AND NOT EXISTS (SELECT 1 FROM staged_inputs INDEXED BY staged_inputs_expire_order
         WHERE expires=?2 AND task_id=?1 AND state!='retired' AND state!='revoke_pending')
     AND expires>?2";
pub(super) const VALID_RECEIPT_SQL: &str = "SELECT EXISTS(SELECT 1 FROM staged_work w
     JOIN staged_inputs i INDEXED BY staged_inputs_live_ready USING(task_id)
     WHERE w.task_id=?1 AND w.consumer=?2 AND w.state='processing'
       AND w.lease_id=?3 AND w.deadline>?4 AND i.state!='retired' AND i.state='active')";
// Use the indexed boolean as a single expression: fetching state from
// the row would also cross all overflow pages of the preceding payload.
pub(super) const HAS_READY_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM staged_work w INDEXED BY staged_work_due
     CROSS JOIN staged_inputs i INDEXED BY staged_inputs_live_ready USING(task_id)
     WHERE w.consumer=?1 AND w.state='pending' AND w.next_attempt<=?2
       AND i.state!='retired' AND (i.state='active' AND i.payload IS NOT NULL)=1)";
pub(super) const OWNED_SCREENSHOTS_SQL: &str = "SELECT i.screenshot_id
     FROM (
        SELECT task_id FROM staged_work INDEXED BY staged_work_due WHERE consumer=?1 AND state='pending'
        UNION ALL
        SELECT task_id FROM staged_work INDEXED BY staged_work_processing_deadline WHERE consumer=?1 AND state='processing'
     ) w CROSS JOIN staged_inputs i INDEXED BY staged_inputs_live_ready USING(task_id)
     WHERE i.state!='retired' AND i.state IN ('active','staged','preparing')";
pub(super) const READY_SCREENSHOT_PAGE_SQL: &str = "SELECT i.screenshot_id
     FROM staged_inputs i INDEXED BY staged_inputs_ready_order
     CROSS JOIN staged_work w INDEXED BY staged_work_pending_claim USING(task_id)
     WHERE w.consumer=?1 AND w.state='pending' AND w.next_attempt<=?2
       AND i.state='active' AND i.payload IS NOT NULL AND i.screenshot_id>?3
     ORDER BY i.screenshot_id LIMIT ?4";
// Choose the FIFO candidate from metadata before loading any input BLOB. NULL
// payloads remain eligible so the existing integrity/revocation path can retire them.
pub(super) const CLAIM_INPUT_SQL: &str = "WITH candidate AS MATERIALIZED (
         SELECT i.task_id FROM staged_inputs i INDEXED BY staged_inputs_claim_order
         CROSS JOIN staged_work w INDEXED BY staged_work_pending_claim
         WHERE w.task_id=i.task_id AND w.consumer=?1 AND w.state='pending'
           AND w.next_attempt<=?2 AND i.state='active'
         ORDER BY i.created,i.task_id LIMIT 1
     )
     SELECT i.task_id,CASE WHEN length(i.binding)<=4096 THEN i.binding ELSE '' END,
         CASE WHEN length(i.payload) BETWEEN 28 AND ?3 THEN i.payload ELSE NULL END,
         i.digest,i.screenshot_id
     FROM candidate c JOIN staged_inputs i ON i.task_id=c.task_id";
// A targeted claim has no FIFO competition. Start from the unique
// (dataset_id, screenshot_id) entry, including when its payload is damaged.
pub(super) const CLAIM_SCREENSHOT_SQL: &str =
    "SELECT i.task_id,CASE WHEN length(i.binding)<=4096 THEN i.binding ELSE '' END,
         CASE WHEN length(i.payload) BETWEEN 28 AND ?3 THEN i.payload ELSE NULL END,
         i.digest,i.screenshot_id
     FROM staged_inputs i CROSS JOIN staged_work w USING(task_id)
     WHERE i.dataset_id=?5 AND i.screenshot_id=?4 AND i.state='active'
       AND w.consumer=?1 AND w.state='pending' AND w.next_attempt<=?2";
pub(super) const PAYLOAD_TASKS_SQL: &str =
    "SELECT task_id,length(payload) FROM staged_inputs INDEXED BY staged_inputs_payload_order
     WHERE payload IS NOT NULL ORDER BY created,task_id LIMIT 128";
pub(super) const RECAP_EVICT_SQL: &str =
    "SELECT object_id FROM recap_objects INDEXED BY recap_objects_evict_order
     WHERE slot!='config' ORDER BY created,object_id LIMIT 1";
pub(super) const RECAP_PREPARING_SQL: &str =
    "SELECT object_id,digest,slot FROM recap_objects INDEXED BY recap_objects_awaiting_activation
     WHERE state IN ('staged','preparing') ORDER BY created LIMIT 32";

// Bound both ordered streams before merging. A revoke_pending task is due even
// with a future expiry, and the disjoint second stream avoids selecting it twice.
pub(super) const EXPIRED_INPUTS_SQL: &str = "SELECT task_id FROM (
         SELECT task_id,expires FROM (
             SELECT task_id,expires FROM staged_inputs INDEXED BY staged_inputs_revoke_order
             WHERE state='revoke_pending' ORDER BY expires,task_id LIMIT 128
         )
         UNION ALL
         SELECT task_id,expires FROM (
             SELECT task_id,expires FROM staged_inputs INDEXED BY staged_inputs_expire_order
             WHERE state!='retired' AND state!='revoke_pending' AND expires<=?1
             ORDER BY expires,task_id LIMIT 128
         )
         ORDER BY expires,task_id LIMIT 128
     )";

// SQLite returns one row per step, even with a multi-page limit.
const RECLAIM_PAGES: i64 = 256;

pub(super) fn reclaim_pages(conn: &Connection) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare_cached(&format!("PRAGMA incremental_vacuum({RECLAIM_PAGES})"))?;
    let mut rows = stmt.query([])?;
    let mut reclaimed = false;
    while rows.next()?.is_some() {
        reclaimed = true;
    }
    Ok(reclaimed)
}

pub(super) fn retire_input(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    retire_payloads(tx, || {
        tx.execute(
            "UPDATE staged_inputs SET payload=NULL,state='retired'
             WHERE task_id=?1 AND (payload IS NOT NULL OR state!='retired')",
            [id],
        )
    })
}

/// With secure_delete enabled, committing cleared overflow pages and later
/// filling them from the tail produces two sets of WAL frames. Reclaim a
/// small, newly freed chain in the same transaction so SQLite journals only
/// the final contents. The broker has already consumed the grant.
pub(super) fn retire_payloads(
    tx: &Transaction<'_>,
    retire: impl FnOnce() -> rusqlite::Result<usize>,
) -> rusqlite::Result<()> {
    let free_pages = || tx.pragma_query_value(None, "freelist_count", |row| row.get::<_, i64>(0));
    let before = free_pages()?;
    if retire()? == 0 {
        return Ok(());
    }
    // Completing the work row can itself free an index page. Requiring
    // an empty freelist here would disable the entire burst after that.
    // Only move a complete chain, with at most one old page per new page.
    // Leave larger backlogs and rollback journals to reconciliation.
    let after = free_pages()?;
    if (1..=RECLAIM_PAGES).contains(&after)
        && before <= after / 2
        && tx.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))? == "wal"
    {
        reclaim_pages(tx)?;
    }
    Ok(())
}

impl Store {
    pub(super) fn drained(&self) -> Result<bool, String> {
        self.connection.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM staged_inputs INDEXED BY staged_inputs_live_ready WHERE state!='retired')
                AND NOT EXISTS(SELECT 1 FROM staged_inputs INDEXED BY staged_inputs_payload_order WHERE payload IS NOT NULL)
                AND NOT EXISTS(SELECT 1 FROM staged_work INDEXED BY staged_work_pending_claim WHERE state='pending')
                AND NOT EXISTS(SELECT 1 FROM staged_work INDEXED BY staged_work_processing_deadline WHERE state='processing')
                AND NOT EXISTS(SELECT 1 FROM recap_objects)",
            [],
            |row| row.get(0),
        ).map_err(|e| e.to_string())
    }

    pub(super) fn payload_bytes(&self) -> Result<u64, String> {
        let bytes: i64 = self
            .connection
            .query_row(
                "SELECT payload_bytes FROM staging_usage WHERE id=1",
                [],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        u64::try_from(bytes).map_err(|_| "invalid staging payload accounting".into())
    }
}

pub(super) fn initialize(conn: &Connection, dataset: &str) -> Result<(), String> {
    // Replacements must run delete triggers too, so accounting follows the same
    // transaction for INSERT OR REPLACE as for explicit deletes and updates.
    conn.pragma_update(None, "recursive_triggers", true)
        .map_err(|error| error.to_string())?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS staged_inputs (
            task_id TEXT PRIMARY KEY,dataset_id TEXT NOT NULL,screenshot_id INTEGER NOT NULL,
            binding TEXT NOT NULL,payload BLOB,digest TEXT NOT NULL,expires INTEGER NOT NULL,
            state TEXT NOT NULL,created INTEGER NOT NULL,UNIQUE(dataset_id,screenshot_id)
         );
         CREATE TABLE IF NOT EXISTS staged_work (
            task_id TEXT NOT NULL REFERENCES staged_inputs(task_id) ON DELETE CASCADE,
            consumer INTEGER NOT NULL,state TEXT NOT NULL DEFAULT 'pending',lease_id TEXT,
            deadline INTEGER NOT NULL DEFAULT 0,attempts INTEGER NOT NULL DEFAULT 0,
            next_attempt INTEGER NOT NULL DEFAULT 0,error_code TEXT,
            PRIMARY KEY(task_id,consumer)
         );
         DROP INDEX IF EXISTS staged_work_ready;
         CREATE INDEX IF NOT EXISTS staged_work_due
            ON staged_work(consumer,next_attempt,task_id) WHERE state='pending';
         CREATE INDEX IF NOT EXISTS staged_work_pending_claim
            ON staged_work(task_id,consumer,next_attempt) WHERE state='pending';
         DROP INDEX IF EXISTS staged_inputs_preparing;
         CREATE INDEX IF NOT EXISTS staged_inputs_awaiting_activation
            ON staged_inputs(task_id,digest) WHERE state IN ('staged','preparing');
         DROP INDEX IF EXISTS staged_inputs_live;
         CREATE INDEX IF NOT EXISTS staged_inputs_live_ready
            ON staged_inputs(task_id,screenshot_id,state,(state='active' AND payload IS NOT NULL))
            WHERE state!='retired';
         DROP INDEX IF EXISTS staged_inputs_ready;
         CREATE INDEX IF NOT EXISTS staged_inputs_ready_order
            ON staged_inputs(screenshot_id,task_id) WHERE state='active' AND payload IS NOT NULL;
         CREATE INDEX IF NOT EXISTS staged_inputs_claim_order
            ON staged_inputs(created,task_id,screenshot_id) WHERE state='active';
         CREATE INDEX IF NOT EXISTS staged_inputs_revoke_order
            ON staged_inputs(expires,task_id) WHERE state='revoke_pending';
         CREATE INDEX IF NOT EXISTS staged_inputs_expire_order
            ON staged_inputs(expires,task_id) WHERE state!='retired' AND state!='revoke_pending';
         CREATE INDEX IF NOT EXISTS staged_inputs_retired_expiry
            ON staged_inputs(expires) WHERE state='retired';
         CREATE INDEX IF NOT EXISTS staged_inputs_payload_order
            ON staged_inputs(created,task_id,length(payload)) WHERE payload IS NOT NULL;
         CREATE INDEX IF NOT EXISTS staged_work_waiting_retry
            ON staged_work(error_code,next_attempt,task_id,consumer) WHERE state='waiting_for_auth';
         CREATE INDEX IF NOT EXISTS staged_work_processing_deadline
            ON staged_work(deadline) WHERE state='processing';",
    )
    .map_err(|error| error.to_string())?;
    recap::initialize(&tx)?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS recap_objects_evict_order
            ON recap_objects(created,object_id,length(payload)) WHERE slot!='config';
         CREATE INDEX IF NOT EXISTS recap_objects_dataset
            ON recap_objects(dataset_id);
         CREATE INDEX IF NOT EXISTS recap_objects_config_size
            ON recap_objects(length(payload)) WHERE slot='config';
         DROP INDEX IF EXISTS recap_objects_preparing;
         CREATE INDEX IF NOT EXISTS recap_objects_awaiting_activation
            ON recap_objects(created,object_id,digest,slot) WHERE state IN ('staged','preparing');
         CREATE TABLE IF NOT EXISTS staging_usage (
            id INTEGER PRIMARY KEY CHECK(id=1),
            payload_bytes INTEGER NOT NULL
                CHECK(typeof(payload_bytes)='integer' AND payload_bytes>=0)
         );
         INSERT INTO staging_usage(id,payload_bytes)
         SELECT 1,
            (SELECT COALESCE(SUM(length(payload)),0) FROM staged_inputs
             INDEXED BY staged_inputs_payload_order WHERE payload IS NOT NULL)
            + (SELECT COALESCE(SUM(length(payload)),0) FROM recap_objects
               INDEXED BY recap_objects_evict_order WHERE slot!='config')
            + (SELECT COALESCE(SUM(length(payload)),0) FROM recap_objects
               INDEXED BY recap_objects_config_size WHERE slot='config')
         ON CONFLICT(id) DO UPDATE SET payload_bytes=excluded.payload_bytes
         WHERE staging_usage.payload_bytes!=excluded.payload_bytes;",
    )
    .map_err(|error| error.to_string())?;

    for table in ["staged_inputs", "recap_objects"] {
        tx.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS {table}_payload_insert AFTER INSERT ON {table}
             WHEN COALESCE(length(NEW.payload),0)>0 BEGIN
                UPDATE staging_usage SET payload_bytes=payload_bytes+length(NEW.payload) WHERE id=1;
             END;
             CREATE TRIGGER IF NOT EXISTS {table}_payload_delete AFTER DELETE ON {table}
             WHEN COALESCE(length(OLD.payload),0)>0 BEGIN
                UPDATE staging_usage SET payload_bytes=payload_bytes-length(OLD.payload) WHERE id=1;
             END;
             CREATE TRIGGER IF NOT EXISTS {table}_payload_update AFTER UPDATE OF payload ON {table}
             WHEN COALESCE(length(NEW.payload),0)!=COALESCE(length(OLD.payload),0) BEGIN
                UPDATE staging_usage SET payload_bytes=payload_bytes
                    +COALESCE(length(NEW.payload),0)-COALESCE(length(OLD.payload),0) WHERE id=1;
             END;"
        ))
        .map_err(|error| error.to_string())?;
    }

    // Rebuild from the actual file before pruning: old versions and restored
    // inboxes can have absent or stale totals. These deletes then charge normally.
    let stale_datasets = {
        let mut stmt = tx
            .prepare("SELECT DISTINCT dataset_id FROM staged_inputs WHERE dataset_id!=?1")
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([dataset], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?
    };
    for stale in stale_datasets {
        tx.execute("DELETE FROM staged_inputs WHERE dataset_id=?1", [stale])
            .map_err(|error| error.to_string())?;
    }
    tx.execute(
        "DELETE FROM recap_objects INDEXED BY recap_objects_dataset WHERE dataset_id!=?1",
        [dataset],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE staged_work SET state='pending',lease_id=NULL WHERE state='processing'",
        [],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;
