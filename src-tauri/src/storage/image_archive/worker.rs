use super::*;
use std::collections::VecDeque;

const WINDOW: usize = 64;
const POOL: usize = 16;
pub(super) const SHARED_PATH_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM screenshots INDEXED BY idx_screenshots_live_image_path
    WHERE id<>?1 AND is_deleted=0 AND image_path IN (?2,?3,?4))";
pub(super) const WINDOW_SQL: &str = "SELECT id,created_at<=datetime('now','-5 minutes')
    FROM screenshots INDEXED BY idx_image_archive_pending
    WHERE archive_base IS NULL AND is_deleted=0 AND status='committed' AND content_key_encrypted IS NOT NULL
    ORDER BY id LIMIT ?1";

struct Anchor {
    source: Source,
    dimensions: (u32, u32),
    length: usize,
    children: usize,
    ciphertext: Option<CachedBaseCiphertext>,
}

/// Public row locations, sizes and bounded immutable ciphertext survive a
/// rewrite-budget cooldown. Plaintext and keys are released after each step.
/// A restored database gets a fresh instance with its diagnostics.
#[derive(Default)]
pub(in crate::storage) struct Migration {
    batch: Vec<i64>,
    anchors: VecDeque<Anchor>,
    pub(in crate::storage) optimized_images: u64,
}

impl Migration {
    pub(in crate::storage) fn has_window(&self) -> bool {
        !self.batch.is_empty()
    }

    pub(in crate::storage) fn step(
        &mut self,
        storage: &StorageState,
        generation: u64,
    ) -> Result<u64, String> {
        let _activity = storage.background_db_read();
        if storage.db_generation() != generation
            || storage.is_database_maintenance_pending()
            || crate::maintenance::is_active()
        {
            return Ok(0);
        }
        if self.batch.is_empty() {
            let _writer = storage
                .image_archive_writer
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            storage.reap_archive_batch()?;
            self.anchors.clear();
            if !storage.is_silent_read_authorized() {
                return Ok(0);
            }
            self.batch = storage.archive_window()?;
        }
        if !storage.is_silent_read_authorized() {
            self.batch.clear();
            self.anchors.clear();
            return Ok(0);
        }
        // Walk the oldest ready window backwards. Normal age/space retention
        // reaches the older leaves before the base.
        let Some(id) = self.batch.pop() else {
            return Ok(0);
        };
        if let Err(error) = storage.archive_one(id, self) {
            if !storage.is_silent_read_authorized() {
                return Ok(0);
            }
            let mut guard = storage.get_connection_named("image_archive_retry")?;
            let tx = guard
                .as_mut()
                .ok_or("Database not initialized")?
                .transaction()
                .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO image_archive_retry(id,retry_at)
                 SELECT id,unixepoch()+3600 FROM screenshots WHERE id=?1 AND archive_base IS NULL AND is_deleted=0
                 ON CONFLICT(id) DO UPDATE SET retry_at=excluded.retry_at",
                [id],
            ).map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE screenshots SET archive_base=-1 WHERE id=?1 AND archive_base IS NULL AND is_deleted=0",
                [id],
            ).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            tracing::warn!(id,%error,"Screenshot archive migration deferred");
        }
        Ok(1)
    }
}

impl StorageState {
    #[cfg(test)]
    pub(in crate::storage) fn archive_window_for_test(&self) -> Result<(), String> {
        let mut migration = Migration::default();
        while migration.step(self, self.db_generation())? != 0 {}
        Ok(())
    }

    fn archive_window(&self) -> Result<Vec<i64>, String> {
        let guard = self.get_connection_named("image_archive_window")?;
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        let due: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM image_archive_retry WHERE retry_at<=unixepoch())",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if due {
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            tx.execute("UPDATE screenshots SET archive_base=NULL WHERE archive_base=-1 AND is_deleted=0 AND id IN
                (SELECT id FROM image_archive_retry WHERE retry_at<=unixepoch() ORDER BY retry_at,id LIMIT 64)",[]).map_err(|e|e.to_string())?;
            tx.execute("DELETE FROM image_archive_retry WHERE id IN
                (SELECT id FROM image_archive_retry WHERE retry_at<=unixepoch() ORDER BY retry_at,id LIMIT 64)",[]).map_err(|e|e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
        }
        ready_window(conn)
    }

    fn reap_archive_batch(&self) -> Result<(), String> {
        let paths = {
            let guard = self.get_connection_named("image_archive_gc_candidates")?;
            let mut stmt = guard
                .as_ref()
                .ok_or("Database not initialized")?
                .prepare_cached(
                    "SELECT path FROM image_archive_gc WHERE retry_at<=unixepoch() LIMIT 32",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
                .map_err(|e| e.to_string())?
        };
        for path in paths {
            if let Err(error) = self.reap_archive_path(&path) {
                let guard = self.get_connection_named("image_archive_gc_retry")?;
                guard
                    .as_ref()
                    .ok_or("Database not initialized")?
                    .execute(
                        "UPDATE image_archive_gc SET retry_at=unixepoch()+30 WHERE path=?1",
                        [path],
                    )
                    .map_err(|e| e.to_string())?;
                tracing::debug!(%error,"Screenshot archive cleanup deferred");
            }
        }
        Ok(())
    }

    fn archive_one(&self, id: i64, migration: &mut Migration) -> Result<(), String> {
        let Some(source) = self
            .archive_source(id, false)?
            .filter(|s| s.parent.is_none())
        else {
            return Ok(());
        };
        // Very old/imported archives may assign the same filename to multiple
        // records. Their existing shared physical file stays independent.
        let shared = {
            let names = family(&source.path);
            let guard = self.get_connection_named("image_archive_shared_path")?;
            let conn = guard.as_ref().ok_or("Database not initialized")?;
            conn.prepare_cached(SHARED_PATH_SQL)
                .and_then(|mut stmt| {
                    stmt.query_row(params![id, names[0], names[1], names[2]], |row| {
                        row.get::<_, bool>(0)
                    })
                })
                .map_err(|e| e.to_string())?
        };
        if shared {
            return self.mark_independent(&source);
        }
        // Legacy absolute paths outside this directory cannot be published into
        // a sibling slot. Settle them before decryption and encoding instead of
        // repeatedly treating this permanent exclusion as a retryable failure.
        if std::path::Path::new(&source.path).is_absolute()
            && !self.archive_path_is_managed(&source.path)?
        {
            return self.mark_independent(&source);
        }
        let size = std::fs::metadata(self.resolve_image_path(&source.path))
            .map_err(|e| e.to_string())?
            .len();
        if !source.path.ends_with(".enc")
            || size > codec::MAX_BYTES as u64 + 28
            || source
                .path
                .strip_suffix(".enc")
                .is_some_and(|legacy| self.resolve_image_path(legacy).exists())
        {
            return self.mark_independent(&source);
        }
        let key = self.archive_key(&source)?;
        let raw = self.archive_plain(&source, &key)?;
        let dimensions = codec::jpeg_dimensions(&raw);
        let mut best = codec::independent(&raw, dimensions.is_some())?;
        let mut parent = None;
        let mut dictionary = None;
        let anchors = &mut migration.anchors;
        if let Some(dimensions) = dimensions {
            let candidate = anchors
                .iter_mut()
                .filter(|a| {
                    a.children < MAX_CHILDREN
                        && a.dimensions == dimensions
                        && (&a.source.created, a.source.id) > (&source.created, source.id)
                })
                .min_by_key(|a| a.length.abs_diff(raw.len()));
            if let Some(a) = candidate {
                // An intervening edit/delete can retire a candidate; independent
                // storage is always available for the current image.
                if let Ok(dict) = self.archive_dictionary_cached(&a.source, &mut a.ciphertext) {
                    if let Some(patch) = codec::delta(&raw, a.source.id, &dict, best.len())? {
                        best = patch;
                        parent = Some(&a.source);
                        dictionary = Some(dict);
                    }
                }
            }
        }
        if !self.is_silent_read_authorized() {
            return Err("AUTH_REQUIRED".into());
        }
        if *best != *raw
            && !codec::decode(best.clone(), dictionary.as_ref().map(|d| d.as_slice()))
                .is_ok_and(|decoded| *decoded == *raw)
        {
            parent = None;
            best = codec::independent(&raw, false)?;
            if *codec::decode(best.clone(), None)? != *raw {
                return Err("Archive candidate did not reproduce the original screenshot".into());
            }
        }
        let published = {
            let _writer = self
                .image_archive_writer
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *best == *raw {
                self.mark_independent(&source)?;
                true
            } else {
                let changed = self.publish_archive(&source, parent, &best, &key)?;
                if changed {
                    migration.optimized_images += 1;
                }
                changed
            }
        };
        if published {
            if let Some(id) = parent.map(|p| p.id) {
                if let Some(a) = anchors.iter_mut().find(|a| a.source.id == id) {
                    a.children += 1;
                    if a.children >= MAX_CHILDREN {
                        a.ciphertext = None;
                    }
                }
            } else if let Some(dimensions) = dimensions.filter(|_| raw.len() <= codec::MAX_ANCHOR) {
                if let Some(current) = self
                    .archive_source(source.id, false)?
                    .filter(|s| s.hash == source.hash && s.parent == Some(0))
                {
                    if anchors.len() >= POOL {
                        anchors.pop_front();
                    }
                    anchors.push_back(Anchor {
                        source: current,
                        dimensions,
                        length: raw.len(),
                        children: 0,
                        ciphertext: None,
                    });
                }
            }
        }
        Ok(())
    }

    fn mark_independent(&self, s: &Source) -> Result<(), String> {
        let guard = self.get_connection_named("image_archive_mark_independent")?;
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        let updated=conn.execute(
            "UPDATE screenshots SET archive_base=0 WHERE id=?1 AND image_hash=?2 AND image_path=?3
            AND archive_base IS NULL AND is_deleted=0 AND status='committed'",
            params![s.id, s.hash, s.path],
        )
        .map_err(|e| e.to_string())?;
        if updated == 1 {
            conn.execute("DELETE FROM image_archive_retry WHERE id=?1", [s.id])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

pub(in crate::storage) fn ready_window(conn: &Connection) -> Result<Vec<i64>, String> {
    let mut stmt = conn.prepare_cached(WINDOW_SQL).map_err(|e| e.to_string())?;
    let mut ids = Vec::new();
    let mut aged = false;
    let rows = stmt
        .query_map([WINDOW as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<bool>>(1)?))
        })
        .map_err(|e| e.to_string())?;
    for pair in rows {
        let (id, old) = pair.map_err(|e| e.to_string())?;
        ids.push(id);
        aged |= old.unwrap_or(true);
    }
    if !aged && ids.len() < WINDOW {
        ids.clear();
    }
    Ok(ids)
}
