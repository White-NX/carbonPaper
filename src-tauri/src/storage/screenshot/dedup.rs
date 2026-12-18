use super::StorageState;
use rusqlite::{params, params_from_iter, Connection};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const RECONCILIATION_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RECONCILIATION_BATCH: i64 = 256;

const UNUSED_ICON: &str = "
      NOT EXISTS (
          SELECT 1 FROM screenshots INDEXED BY idx_screenshots_live_page_icon
          WHERE is_deleted = 0 AND page_icon_id = page_icons.id
      )
      AND NOT EXISTS (
          SELECT 1 FROM screenshots INDEXED BY idx_screenshots_live_process_icon
          WHERE is_deleted = 0 AND process_icon_id = page_icons.id
      )";

const UNUSED_LINK_SET: &str = "
      NOT EXISTS (
          SELECT 1 FROM screenshots INDEXED BY idx_screenshots_live_link_set
          WHERE is_deleted = 0 AND link_set_id = link_sets.id
      )";

pub(super) fn prune_deleted_references(
    conn: &Connection,
    icons: &HashSet<i64>,
    links: &HashSet<i64>,
) -> Result<(), String> {
    for (ids, table, unused) in [
        (icons, "page_icons", UNUSED_ICON),
        (links, "link_sets", UNUSED_LINK_SET),
    ] {
        if ids.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; ids.len()].join(",");
        conn.execute(
            &format!("DELETE FROM {table} WHERE id IN ({placeholders}) AND {unused}"),
            params_from_iter(ids),
        )
        .map_err(|error| format!("Failed to clean up screenshot references: {error}"))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(in crate::storage) struct DedupReconciliation {
    generation: u64,
    next_run: Option<Instant>,
    icon_from: Option<i64>,
    link_set_from: Option<i64>,
}

impl Default for DedupReconciliation {
    fn default() -> Self {
        Self {
            generation: 0,
            next_run: None,
            icon_from: Some(i64::MIN),
            link_set_from: Some(i64::MIN),
        }
    }
}

impl StorageState {
    /// Reclaim old orphan rows in bounded id ranges when the delete queues are idle.
    pub(crate) fn reconcile_orphaned_dedup_batch(&self) -> Result<(), String> {
        let mut cursor = self
            .dedup_reconciliation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if cursor.generation == self.db_generation()
            && cursor.next_run.is_some_and(|next| Instant::now() < next)
        {
            return Ok(());
        }
        let mut guard = self.get_connection_named("reconcile_orphaned_dedup_batch")?;
        let generation = self.db_generation();
        let mut next = if cursor.generation == generation {
            *cursor
        } else {
            DedupReconciliation {
                generation,
                ..DedupReconciliation::default()
            }
        };
        let conn = guard.as_mut().ok_or("Database not initialized")?;
        let tx = conn
            .transaction()
            .map_err(|error| format!("Failed to start reference reconciliation: {error}"))?;
        for (from, table, unused) in [
            (&mut next.icon_from, "page_icons", UNUSED_ICON),
            (&mut next.link_set_from, "link_sets", UNUSED_LINK_SET),
        ] {
            let Some(first) = *from else { continue };
            let last: Option<i64> = tx
                .query_row(
                    &format!(
                        "SELECT max(id) FROM (
                            SELECT id FROM {table} WHERE id >= ?1 ORDER BY id LIMIT ?2
                         )"
                    ),
                    params![first, RECONCILIATION_BATCH],
                    |row| row.get(0),
                )
                .map_err(|error| {
                    format!("Failed to read reference reconciliation page: {error}")
                })?;
            if let Some(last) = last {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE id BETWEEN ?1 AND ?2 AND {unused}"),
                    params![first, last],
                )
                .map_err(|error| format!("Failed to reconcile screenshot references: {error}"))?;
            }
            *from = last.and_then(|id| id.checked_add(1));
        }
        tx.commit()
            .map_err(|error| format!("Failed to commit reference reconciliation: {error}"))?;
        if next.icon_from.is_none() && next.link_set_from.is_none() {
            next = DedupReconciliation {
                generation,
                next_run: Some(Instant::now() + RECONCILIATION_INTERVAL),
                ..DedupReconciliation::default()
            };
        }
        *cursor = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::storage::test_storage_with_schema;

    #[test]
    fn finalization_reclaims_batch_references_and_reconciliation_reclaims_old_orphans() {
        let temp = tempfile::tempdir().unwrap();
        let storage = test_storage_with_schema(temp.path().into());
        let execute = |sql: &str| {
            storage
                .get_connection_named("dedup_test_setup")
                .unwrap()
                .as_ref()
                .unwrap()
                .execute_batch(sql)
                .unwrap();
        };
        let ids = |table: &str| -> String {
            storage
                .get_connection_named("dedup_test_ids")
                .unwrap()
                .as_ref()
                .unwrap()
                .query_row(
                    &format!(
                        "SELECT group_concat(id, ',') FROM (SELECT id FROM {table} ORDER BY id)"
                    ),
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        execute(
            "INSERT INTO page_icons (id,content_hash,icon_enc,icon_key_encrypted)
             VALUES (1,'a',X'01',X'02'),(2,'b',X'01',X'02'),(3,'c',X'01',X'02'),(4,'old',X'01',X'02');
             INSERT INTO link_sets (id,content_hash,links_enc,links_key_encrypted)
             VALUES (1,'shared',X'01',X'02'),(2,'batch',X'01',X'02'),(3,'old',X'01',X'02');
             INSERT INTO screenshots (id,image_path,image_hash,is_deleted,page_icon_id,process_icon_id,link_set_id)
             VALUES (1,'a','a',1,1,2,1),(2,'b','b',1,3,3,2),(3,'c','c',1,3,NULL,2),(4,'d','d',0,2,1,1);
             INSERT INTO delete_queue_screenshots (id) VALUES (1),(2),(3),(99);
             CREATE TRIGGER reject_link_cleanup BEFORE DELETE ON link_sets WHEN OLD.id=2
             BEGIN SELECT RAISE(ABORT,'injected'); END;",
        );

        assert!(storage
            .finalize_screenshot_delete_batch(&[1, 2, 99])
            .is_err());
        assert_eq!(ids("screenshots"), "1,2,3,4");
        assert_eq!(ids("delete_queue_screenshots"), "1,2,3,99");
        assert_eq!(ids("page_icons"), "1,2,3,4");
        assert_eq!(ids("link_sets"), "1,2,3");

        execute("DROP TRIGGER reject_link_cleanup;");
        assert_eq!(
            storage
                .finalize_screenshot_delete_batch(&[1, 2, 2, 99])
                .unwrap(),
            2
        );
        assert_eq!(ids("screenshots"), "3,4");
        assert_eq!(ids("delete_queue_screenshots"), "3");
        assert_eq!(ids("page_icons"), "1,2,4");
        assert_eq!(ids("link_sets"), "1,3");

        storage.reconcile_orphaned_dedup_batch().unwrap();
        assert_eq!(ids("page_icons"), "1,2");
        assert_eq!(ids("link_sets"), "1");
    }

    #[test]
    fn reconciliation_is_bounded_and_retries_rollbacks_and_database_replacements() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let storage = test_storage_with_schema(temp.path().into());
        let execute = |sql: &str| {
            storage
                .get_connection_named("dedup_batch_setup")
                .unwrap()
                .as_ref()
                .unwrap()
                .execute_batch(sql)
                .unwrap();
        };
        let counts = || -> (i64, i64) {
            storage
                .get_connection_named("dedup_batch_counts")
                .unwrap()
                .as_ref()
                .unwrap()
                .query_row(
                    "SELECT (SELECT count(*) FROM page_icons),(SELECT count(*) FROM link_sets)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
        };
        execute(
            "WITH RECURSIVE n(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM n WHERE id<600)
             INSERT INTO page_icons(id,content_hash,icon_enc,icon_key_encrypted)
             SELECT id,CAST(id AS TEXT),X'01',X'02' FROM n;
             INSERT INTO link_sets(id,content_hash,links_enc,links_key_encrypted)
             SELECT id,content_hash,X'01',X'02' FROM page_icons;
             CREATE TRIGGER reject_reconciliation BEFORE DELETE ON link_sets WHEN OLD.id=256
             BEGIN SELECT RAISE(ABORT,'injected'); END;",
        );
        assert!(storage.reconcile_orphaned_dedup_batch().is_err());
        assert_eq!(counts(), (600, 600));
        execute("DROP TRIGGER reject_reconciliation;");
        for remaining in [344, 88, 0, 0] {
            storage.reconcile_orphaned_dedup_batch().unwrap();
            assert_eq!(counts(), (remaining, remaining));
        }

        execute("INSERT INTO page_icons(id,content_hash,icon_enc,icon_key_encrypted) VALUES(1,'later',X'01',X'02');");
        storage.reconcile_orphaned_dedup_batch().unwrap();
        assert_eq!(
            counts(),
            (1, 0),
            "a completed pass should wait before scanning again"
        );
        storage.db_generation.fetch_add(1, Ordering::SeqCst);
        storage.reconcile_orphaned_dedup_batch().unwrap();
        assert_eq!(counts(), (0, 0), "a replaced database needs a fresh pass");
    }
}
