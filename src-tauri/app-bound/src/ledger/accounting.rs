//! Service-owned totals and compact indexes for request-time maintenance.
use super::*;

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    // Replacement deletes must update totals in the same transaction too.
    db(conn.pragma_update(None, "recursive_triggers", true))?;
    let tx = db(conn.unchecked_transaction())?;
    let indexed: bool = db(tx
        .query_row(
            "SELECT value>=1 FROM broker_metadata WHERE key='request_metadata_schema'",
            [],
            |row| row.get(0),
        )
        .optional())?
    .unwrap_or(false);
    if !indexed {
        // The previous state-first indexes still scanned every live object for
        // expiry. Replace them once, without retaining duplicate wide indexes.
        db(tx.execute_batch(
            "DROP INDEX IF EXISTS broker_tasks_live;
             DROP INDEX IF EXISTS recap_objects_live;
             INSERT INTO broker_metadata(key,value) VALUES('request_metadata_schema',1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value;",
        ))?;
    }
    db(tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS broker_tasks_live
            ON tasks(owner,expires,bytes) WHERE state!='retired';
         CREATE INDEX IF NOT EXISTS broker_tasks_prepare_expiry
            ON tasks(owner,prepared_until) WHERE state='prepared';
         CREATE INDEX IF NOT EXISTS broker_tasks_fifo
            ON tasks(owner,created,id) WHERE state!='retired';
         CREATE INDEX IF NOT EXISTS recap_objects_live
            ON recap_objects(owner,expires,bytes) WHERE state!='retired';
         CREATE INDEX IF NOT EXISTS recap_objects_prepare_expiry
            ON recap_objects(owner,prepared_until) WHERE state='prepared';
         CREATE INDEX IF NOT EXISTS recap_objects_fifo
            ON recap_objects(owner,created,id) WHERE state!='retired' AND slot!='config';
         CREATE TABLE IF NOT EXISTS broker_usage (
            owner TEXT PRIMARY KEY REFERENCES owners(sid) ON DELETE CASCADE,
            active_tasks INTEGER NOT NULL
                CHECK(typeof(active_tasks)='integer' AND active_tasks>=0),
            active_bytes INTEGER NOT NULL
                CHECK(typeof(active_bytes)='integer' AND active_bytes>=0)
         );
         CREATE TRIGGER IF NOT EXISTS broker_usage_owner_insert AFTER INSERT ON owners BEGIN
            INSERT INTO broker_usage(owner,active_tasks,active_bytes) VALUES(NEW.sid,0,0);
         END;",
    ))?;
    let owners = {
        let mut stmt = db(tx.prepare("SELECT sid FROM owners"))?;
        let rows = db(stmt.query_map([], |row| row.get::<_, String>(0)))?;
        db(rows.collect::<rusqlite::Result<Vec<_>>>())?
    };
    for sid in owners {
        // Stream each owner's covering indexes instead of sorting all live
        // objects into a temporary GROUP BY table during startup.
        let (count, bytes): (i64, i64) = db(tx.query_row(
            "SELECT COUNT(*),COALESCE(SUM(bytes),0) FROM (
                SELECT bytes FROM tasks INDEXED BY broker_tasks_live WHERE owner=?1 AND state!='retired'
                UNION ALL SELECT bytes FROM recap_objects INDEXED BY recap_objects_live WHERE owner=?1 AND state!='retired'
             )",
            [&sid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ))?;
        db(tx.execute(
            "INSERT INTO broker_usage(owner,active_tasks,active_bytes) VALUES(?1,?2,?3)
             ON CONFLICT(owner) DO UPDATE SET active_tasks=excluded.active_tasks,active_bytes=excluded.active_bytes
             WHERE broker_usage.active_tasks!=excluded.active_tasks OR broker_usage.active_bytes!=excluded.active_bytes",
            params![sid, count, bytes],
        ))?;
    }
    for table in ["tasks", "recap_objects"] {
        db(tx.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS {table}_usage_insert AFTER INSERT ON {table}
             WHEN NEW.state!='retired' BEGIN
                UPDATE broker_usage SET active_tasks=active_tasks+1,
                    active_bytes=active_bytes+NEW.bytes WHERE owner=NEW.owner;
             END;
             CREATE TRIGGER IF NOT EXISTS {table}_usage_delete AFTER DELETE ON {table}
             WHEN OLD.state!='retired' BEGIN
                UPDATE broker_usage SET active_tasks=active_tasks-1,
                    active_bytes=active_bytes-OLD.bytes WHERE owner=OLD.owner;
             END;
             CREATE TRIGGER IF NOT EXISTS {table}_usage_update
             AFTER UPDATE OF owner,state,bytes ON {table}
             WHEN (OLD.state!='retired')!=(NEW.state!='retired')
                OR (NEW.state!='retired' AND (OLD.owner!=NEW.owner OR OLD.bytes!=NEW.bytes)) BEGIN
                UPDATE broker_usage SET
                    active_tasks=active_tasks
                        +CASE WHEN owner=NEW.owner AND NEW.state!='retired' THEN 1 ELSE 0 END
                        -CASE WHEN owner=OLD.owner AND OLD.state!='retired' THEN 1 ELSE 0 END,
                    active_bytes=active_bytes
                        +CASE WHEN owner=NEW.owner AND NEW.state!='retired' THEN NEW.bytes ELSE 0 END
                        -CASE WHEN owner=OLD.owner AND OLD.state!='retired' THEN OLD.bytes ELSE 0 END
                    WHERE owner IN (OLD.owner,NEW.owner);
             END;"
        )))?;
    }
    // Recalibrate once at open so older services and restored ledgers cannot
    // supply stale totals. Subsequent requests read one row and never rescan.
    db(tx.commit())
}
