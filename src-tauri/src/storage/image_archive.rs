//! One-hop, byte-exact screenshot archives. The screenshot row points to an
//! immutable ciphertext. Its physical location and reverse edge change in the
//! same SQLCipher transaction; its logical filename and thumbnail stay stable.
mod codec;
mod worker;
pub(super) use worker::{ready_window, Migration};

use super::StorageState;
use crate::credential_manager::{
    decrypt_row_key_with_cng_silent, decrypt_row_keys_with_cng_measured, decrypt_with_master_key,
    encrypt_with_master_key, RowKeyDecryptTimings,
};
use codec::Bytes;
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::HashMap,
    io::{Read, Write},
    time::{Instant, SystemTime},
};

const MAX_CHILDREN: usize = 8;
const FULL: &str = ".cpfull.enc";
const PATCH: &str = ".cpdelta.enc";

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    bytes: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}

impl FileStamp {
    fn read(metadata: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            bytes: metadata.len(),
            modified: metadata.modified().ok()?,
            created: metadata.created().ok(),
        })
    }
}

struct CachedBaseCiphertext {
    bytes: Vec<u8>,
    stamp: FileStamp,
}

pub(super) fn logical(path: &str) -> &str {
    path.strip_suffix(FULL)
        .or_else(|| path.strip_suffix(PATCH))
        .unwrap_or(path)
}

pub(super) fn family(path: &str) -> [String; 3] {
    let path = logical(path);
    [
        path.to_string(),
        format!("{path}{FULL}"),
        format!("{path}{PATCH}"),
    ]
}

pub(super) fn unpack_independent(data: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut bytes = codec::decode(Bytes::new(data), None)?;
    Ok(std::mem::take(&mut bytes))
}

pub(super) fn check_backup_record(
    path: &str,
    plain: &[u8],
    expected: Option<i64>,
) -> Result<(), String> {
    if codec::parent(plain)? != expected || path.ends_with(PATCH) != expected.is_some() {
        return Err("Screenshot archive dependency disagrees with its encrypted record".into());
    }
    Ok(())
}

pub(super) fn backup_edges(conn: &Connection) -> Result<HashMap<i64, i64>, String> {
    let mut edges = HashMap::new();
    let upgraded: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('screenshots') WHERE name='archive_base')",
        [], |row| row.get(0),
    ).map_err(|e| e.to_string())?;
    if !upgraded {
        return Ok(edges);
    }
    // Grouping in reverse-index order also checks the bound without building
    // a second hash map for the whole archive.
    let mut stmt = conn
        .prepare(
            "SELECT c.id,c.archive_base,
                c.status='committed' AND c.image_path LIKE '%.cpdelta.enc' AND EXISTS(
                    SELECT 1 FROM screenshots p WHERE p.id=c.archive_base
                    AND p.archive_base=0 AND p.status='committed')
         FROM screenshots c WHERE c.archive_base>0 AND c.is_deleted=0 ORDER BY c.archive_base,c.id",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let (mut last_base, mut dependants) = (0, 0);
    for row in rows {
        let (child, base, valid) = row.map_err(|e| e.to_string())?;
        if base != last_base {
            last_base = base;
            dependants = 0;
        }
        dependants += 1;
        if !valid || dependants > MAX_CHILDREN {
            return Err("Invalid screenshot archive base in backup".into());
        }
        edges.insert(child, base);
    }
    Ok(edges)
}

pub(super) fn initialize(conn: &Connection) -> Result<(), String> {
    StorageState::add_column_if_missing(conn, "screenshots", "archive_base", "INTEGER")?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_image_archive_pending ON screenshots(id)
             WHERE archive_base IS NULL AND is_deleted=0 AND status='committed' AND content_key_encrypted IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_image_archive_children ON screenshots(archive_base,id)
             WHERE archive_base>0 AND is_deleted=0;
         CREATE TABLE IF NOT EXISTS image_archive_gc(path TEXT PRIMARY KEY, owner INTEGER NOT NULL,
             thumbnail INTEGER NOT NULL DEFAULT 0,retry_at INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_image_archive_gc_retry ON image_archive_gc(retry_at);
         CREATE TABLE IF NOT EXISTS image_archive_retry(id INTEGER PRIMARY KEY REFERENCES screenshots(id) ON DELETE CASCADE,
             retry_at INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS idx_image_archive_retry ON image_archive_retry(retry_at);
         CREATE TRIGGER IF NOT EXISTS image_archive_delete_retry_reset AFTER UPDATE OF is_deleted ON screenshots
             WHEN NEW.is_deleted=1 AND OLD.is_deleted=0 AND OLD.archive_base=-1 BEGIN
             DELETE FROM image_archive_retry WHERE id=NEW.id; END;
         CREATE TRIGGER IF NOT EXISTS image_archive_guard_delete BEFORE DELETE ON screenshots
             WHEN EXISTS(SELECT 1 FROM screenshots WHERE archive_base=OLD.id AND archive_base>0 AND is_deleted=0)
             BEGIN SELECT RAISE(ABORT,'Screenshot still has live archive dependants'); END;
         CREATE TRIGGER IF NOT EXISTS image_archive_guard_edit BEFORE UPDATE OF image_hash ON screenshots
             WHEN OLD.image_hash IS NOT NEW.image_hash AND EXISTS(
                 SELECT 1 FROM screenshots WHERE archive_base=OLD.id AND archive_base>0 AND is_deleted=0)
             BEGIN SELECT RAISE(ABORT,'Screenshot still has live archive dependants'); END;"
    ).map_err(|e| e.to_string())
}

struct Source {
    id: i64,
    path: String,
    hash: String,
    wrapped: Vec<u8>,
    parent: Option<i64>,
    created: String,
}

impl Source {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            path: row.get(1)?,
            hash: row.get(2)?,
            wrapped: row.get(3)?,
            parent: row.get(4)?,
            created: row.get(5)?,
        })
    }

    fn get(conn: &Connection, id: i64, include_deleted: bool) -> Result<Option<Self>, String> {
        conn.prepare_cached(
            "SELECT id,image_path,image_hash,content_key_encrypted,archive_base,COALESCE(created_at,'')
             FROM screenshots WHERE id=?1 AND status='committed' AND (is_deleted=0 OR ?2)
               AND content_key_encrypted IS NOT NULL",
        )
        .and_then(|mut query| query.query_row(params![id, include_deleted], Self::from_row))
        .optional()
        .map_err(|e| e.to_string())
    }

    fn accepts_child(&self, conn: &Connection) -> Result<bool, String> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM screenshots WHERE id=?1 AND image_path=?2 AND image_hash=?3
                 AND is_deleted=0 AND status='committed' AND archive_base=0)
               AND (SELECT count(*) FROM screenshots WHERE archive_base=?1 AND archive_base>0 AND is_deleted=0) < ?4",
            params![self.id,self.path,self.hash,MAX_CHILDREN as i64], |row|row.get(0),
        ).map_err(|e| e.to_string())
    }
}

pub(super) fn retire(
    conn: &Connection,
    id: i64,
    path: &str,
    thumbnail: bool,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO image_archive_gc(path,owner,thumbnail) VALUES(?1,?2,?3)
        ON CONFLICT(path) DO UPDATE SET thumbnail=max(thumbnail,excluded.thumbnail)",
        params![path, id, thumbnail],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

impl StorageState {
    fn archive_source(&self, id: i64, include_deleted: bool) -> Result<Option<Source>, String> {
        if let Some(guard) = self.try_get_connection_named("image_archive_source")? {
            return Source::get(guard.as_ref().unwrap(), id, include_deleted);
        }
        self.with_read_connection_named("image_archive_source", |conn| {
            Source::get(conn, id, include_deleted)
        })
    }

    fn archive_key(&self, source: &Source) -> Result<Bytes, String> {
        if !self.is_silent_read_authorized() {
            return Err("AUTH_REQUIRED".into());
        }
        decrypt_row_key_with_cng_silent(&self.credential_state, &source.wrapped)
            .map(Bytes::new)
            .map_err(|e| e.to_string())
    }

    fn archive_path_is_managed(&self, path: &str) -> Result<bool, String> {
        let root = self
            .screenshot_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let root = match std::fs::canonicalize(root) {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.to_string()),
        };
        let path = self.resolve_image_path(path);
        let parent = std::fs::canonicalize(path.parent().ok_or("Invalid archive source")?)
            .map_err(|error| error.to_string())?;
        Ok(parent.starts_with(root))
    }

    fn archive_ciphertext(&self, source: &Source) -> Result<Vec<u8>, String> {
        if !self.is_silent_read_authorized() {
            return Err("AUTH_REQUIRED".into());
        }
        let started = Instant::now();
        let file = std::fs::File::open(self.resolve_image_path(&source.path))
            .map_err(|e| e.to_string())?;
        let mut data = Vec::new();
        file.take(codec::MAX_BYTES as u64 + 29)
            .read_to_end(&mut data)
            .map_err(|e| e.to_string())?;
        super::rewrite_budget::charge_io(data.len() as u64, 0, started.elapsed());
        if data.len() > codec::MAX_BYTES + 28 {
            return Err("Snapshot exceeds the archive record limit".into());
        }
        Ok(data)
    }

    fn archive_plain(&self, source: &Source, key: &[u8]) -> Result<Bytes, String> {
        let data = self.archive_ciphertext(source)?;
        decrypt_with_master_key(key, &data)
            .map(Bytes::new)
            .map_err(|e| e.to_string())
    }

    pub(super) fn archive_dictionary(&self, id: i64) -> Result<Bytes, String> {
        // A soft-deleted parent may serve a live child until the delete queue
        // detaches it. No public image lookup includes deleted screenshots.
        let source = self
            .archive_source(id, true)?
            .filter(|s| s.parent == Some(0))
            .ok_or("Screenshot archive base changed")?;
        let key = self.archive_key(&source)?;
        let plain = self.archive_plain(&source, &key)?;
        if codec::parent(&plain)?.is_some() {
            return Err("Nested screenshot archive dependency".into());
        }
        codec::aligned(&codec::decode(plain, None)?)
    }

    fn archive_dictionary_cached(
        &self,
        expected: &Source,
        ciphertext: &mut Option<CachedBaseCiphertext>,
    ) -> Result<Bytes, String> {
        // Only immutable ciphertext is retained between rewrite permits. Recheck
        // the database version and authorization before decrypting it each time.
        let current = match self.archive_source(expected.id, true)?.filter(|source| {
            source.parent == Some(0)
                && source.path == expected.path
                && source.hash == expected.hash
                && source.wrapped == expected.wrapped
        }) {
            Some(source) => source,
            None => {
                *ciphertext = None;
                return Err("Screenshot archive base changed".into());
            }
        };
        let key = self.archive_key(&current)?;
        let stamp = match std::fs::metadata(self.resolve_image_path(&current.path)) {
            Ok(metadata) => FileStamp::read(&metadata),
            Err(error) => {
                *ciphertext = None;
                return Err(error.to_string());
            }
        };
        if ciphertext
            .as_ref()
            .is_some_and(|cached| Some(cached.stamp) != stamp)
        {
            *ciphertext = None;
        }
        let fetched = if ciphertext.is_none() {
            Some(self.archive_ciphertext(&current)?)
        } else {
            None
        };
        if !self.is_silent_read_authorized() {
            return Err("AUTH_REQUIRED".into());
        }
        let encrypted = ciphertext
            .as_ref()
            .map(|cached| cached.bytes.as_slice())
            .or(fetched.as_deref())
            .unwrap();
        let plain = decrypt_with_master_key(&key, encrypted)
            .map(Bytes::new)
            .map_err(|e| e.to_string())?;
        if codec::parent(&plain)?.is_some() {
            return Err("Nested screenshot archive dependency".into());
        }
        let dictionary = codec::aligned(&codec::decode(plain, None)?)?;
        if let (Some(bytes), Some(stamp)) = (
            fetched.filter(|data| data.len() <= codec::MAX_ANCHOR + 28),
            stamp,
        ) {
            *ciphertext = Some(CachedBaseCiphertext { bytes, stamp });
        }
        Ok(dictionary)
    }

    pub(super) fn unpack_image(&self, data: Vec<u8>) -> Result<Vec<u8>, String> {
        let mut data = Bytes::new(data);
        let dictionary = codec::parent(&data)?
            .map(|id| self.archive_dictionary(id))
            .transpose()?;
        data = codec::decode(data, dictionary.as_ref().map(|v| v.as_slice()))?;
        Ok(std::mem::take(&mut data))
    }

    /// The caller holds the archive writer lock across reservation and
    /// publication. A crash before the switch leaves a queued orphan.
    fn publish_archive(
        &self,
        source: &Source,
        base: Option<&Source>,
        body: &[u8],
        key: &[u8],
    ) -> Result<bool, String> {
        let target = format!(
            "{}{}",
            logical(&source.path),
            if base.is_some() { PATCH } else { FULL }
        );
        let path = self.resolve_image_path(&target);
        if target == source.path {
            return Err("Snapshot archive slot already active".into());
        }
        // Only write siblings of files inside the screenshot root. Imported
        // absolute legacy paths outside this root stay in their original form.
        let root = std::fs::canonicalize(
            self.screenshot_dir
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_path(),
        )
        .map_err(|e| e.to_string())?;
        let parent = std::fs::canonicalize(path.parent().ok_or("Invalid archive destination")?)
            .map_err(|e| e.to_string())?;
        if !parent.starts_with(&root) {
            return Err("Screenshot archive destination outside screenshot directory".into());
        }
        if path.try_exists().map_err(|e| e.to_string())?
            && (!self.reap_archive_path(&target)?
                || path.try_exists().map_err(|e| e.to_string())?)
        {
            return Err("Screenshot archive destination already exists".into());
        }
        {
            let guard = self.get_connection_named("image_archive_reserve")?;
            let conn = guard.as_ref().ok_or("Database not initialized")?;
            // Encoding ran outside the writer lock. An edit may already have
            // retired the source. Never recreate its pre-redaction ciphertext.
            let current: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM screenshots WHERE id=?1 AND image_path=?2 AND image_hash=?3
                    AND archive_base IS ?4 AND status='committed' AND is_deleted=0)",
                params![source.id,source.path,source.hash,source.parent], |row|row.get(0),
            ).map_err(|e| e.to_string())?;
            if !current || base.map(|b| b.accepts_child(conn)).transpose()? == Some(false) {
                return Ok(false);
            }
            retire(conn, source.id, &target, false)?;
        }
        if !self.is_silent_read_authorized() {
            return Err("AUTH_REQUIRED".into());
        }
        let encrypted = encrypt_with_master_key(key, body).map_err(|e| e.to_string())?;
        let started = Instant::now();
        let mut file = std::fs::File::create_new(&path).map_err(|e| e.to_string())?;
        file.write_all(&encrypted)
            .and_then(|()| file.sync_all())
            .map_err(|e| e.to_string())?;
        super::rewrite_budget::charge_io(0, encrypted.len() as u64, started.elapsed());
        drop(file);
        let mut verify = Vec::with_capacity(encrypted.len());
        let started = Instant::now();
        std::fs::File::open(&path)
            .and_then(|f| f.take(encrypted.len() as u64 + 1).read_to_end(&mut verify))
            .map_err(|e| e.to_string())?;
        super::rewrite_budget::charge_io(verify.len() as u64, 0, started.elapsed());
        if verify != encrypted {
            return Err("Screenshot archive file verification failed".into());
        }
        drop(verify);
        if !self.is_silent_read_authorized() {
            return Err("AUTH_REQUIRED".into());
        }
        let mut guard = self.get_connection_named("image_archive_publish")?;
        if !self.is_silent_read_authorized() {
            return Err("AUTH_REQUIRED".into());
        }
        let tx = guard
            .as_mut()
            .ok_or("Database not initialized")?
            .transaction()
            .map_err(|e| e.to_string())?;
        if let Some(anchor) = base {
            if !anchor.accepts_child(&tx)? {
                return Ok(false);
            }
        }
        let changed = tx
            .execute(
                "UPDATE screenshots SET image_path=?1,archive_base=?2 WHERE id=?3 AND image_hash=?4
            AND image_path=?5 AND archive_base IS ?6 AND status='committed' AND is_deleted=0",
                params![
                    target,
                    base.map_or(0, |b| b.id),
                    source.id,
                    source.hash,
                    source.path,
                    source.parent
                ],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute("DELETE FROM image_archive_gc WHERE path=?1", [&target])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM image_archive_retry WHERE id=?1", [source.id])
            .map_err(|e| e.to_string())?;
        retire(&tx, source.id, &source.path, false)?;
        tx.commit().map_err(|e| e.to_string())?;
        drop(guard);
        // A failed unlink is already durable work. It must not roll back a
        // successfully published image or delete the new file.
        let _ = self.reap_archive_path(&source.path);
        Ok(true)
    }

    pub(super) fn reap_archive_path(&self, path: &str) -> Result<bool, String> {
        let row = {
            let guard = self.get_connection_named("image_archive_gc_probe")?;
            let conn = guard.as_ref().ok_or("Database not initialized")?;
            conn.query_row(
                "SELECT thumbnail,EXISTS(SELECT 1 FROM screenshots WHERE id=g.owner AND image_path=g.path)
                    OR EXISTS(SELECT 1 FROM screenshots WHERE is_deleted=0 AND image_path=g.path)
                 FROM image_archive_gc g WHERE path=?1",
                [path], |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            ).optional().map_err(|e| e.to_string())?
        };
        let Some((thumbnail, referenced)) = row else {
            return Ok(false);
        };
        if !referenced {
            if thumbnail {
                self.remove_screenshot_files(path)?;
            } else {
                let root = self
                    .screenshot_dir
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if root.try_exists().map_err(|e| e.to_string())? {
                    super::image_io::remove_screenshot_file(
                        &root.canonicalize().map_err(|e| e.to_string())?,
                        &self.resolve_image_path(path),
                    )?;
                }
            }
        }
        let guard = self.get_connection_named("image_archive_gc_done")?;
        guard
            .as_ref()
            .ok_or("Database not initialized")?
            .execute("DELETE FROM image_archive_gc WHERE path=?1", [path])
            .map_err(|e| e.to_string())?;
        Ok(!referenced)
    }

    /// Called under image_archive_writer. Only live children matter. Decode
    /// the old base once, then publish each survivor separately, durably. An
    /// interrupted edit/delete simply resumes with the remaining indexed edges.
    pub(super) fn detach_archive_children(&self, id: i64) -> Result<(), String> {
        let mut children = {
            let guard = self.get_connection_named("image_archive_children")?;
            let conn = guard.as_ref().ok_or("Database not initialized")?;
            let mut stmt = conn.prepare_cached(
                "SELECT id,image_path,image_hash,content_key_encrypted,archive_base,COALESCE(created_at,'')
                 FROM screenshots WHERE archive_base=?1 AND archive_base>0 AND is_deleted=0 ORDER BY id LIMIT ?2",
            ).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![id, MAX_CHILDREN as i64 + 1], Source::from_row)
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())?
        };
        if children.is_empty() {
            return Ok(());
        }
        if children.len() > MAX_CHILDREN {
            return Err("Invalid screenshot archive fan-out".into());
        }
        let dictionary = self.archive_dictionary(id)?;
        let wrapped: Vec<_> = children
            .iter_mut()
            .map(|s| std::mem::take(&mut s.wrapped))
            .collect();
        let keys = decrypt_row_keys_with_cng_measured(
            &self.credential_state,
            &wrapped,
            &mut RowKeyDecryptTimings::default(),
            &|| !self.is_silent_read_authorized(),
        )
        .map_err(|e| e.to_string())?
        .ok_or("AUTH_REQUIRED")?;
        for (source, key) in children.into_iter().zip(keys) {
            let stored = self.archive_plain(&source, &key)?;
            if codec::parent(&stored)? != Some(id) {
                return Err("Screenshot archive edge mismatch".into());
            }
            let bytes = codec::decode(stored, Some(&dictionary))?;
            let full = codec::independent(&bytes, false)?;
            self.publish_archive(&source, None, &full, &key)?;
        }
        // Publication is conditional on the source version. Before allowing
        // the physical unlink, prove that all surviving edges really moved.
        let guard = self.get_connection_named("image_archive_detached")?;
        let remaining: bool = guard.as_ref().ok_or("Database not initialized")?.query_row(
            "SELECT EXISTS(SELECT 1 FROM screenshots WHERE archive_base=?1 AND archive_base>0 AND is_deleted=0)",
            [id], |row| row.get(0),
        ).map_err(|e| e.to_string())?;
        if remaining {
            return Err("Screenshot archive base still has live dependants".into());
        }
        Ok(())
    }

    pub(crate) fn process_screenshot_delete_batch(&self, limit: i64) -> Result<usize, String> {
        let (generation, candidates) = {
            let _activity = self.background_db_read();
            if self.is_database_maintenance_pending() || crate::maintenance::is_active() {
                return Ok(0);
            }
            (
                self.db_generation(),
                self.fetch_screenshot_delete_candidates(limit)?,
            )
        };
        let mut done = Vec::new();
        for item in candidates {
            if self.is_database_maintenance_pending() || crate::maintenance::is_active() {
                break;
            }
            let _activity = self.background_db_read();
            if self.db_generation() != generation {
                return Ok(0);
            }
            let _writer = self
                .image_archive_writer
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let state = {
                let guard = self.get_connection_named("image_archive_delete_check")?;
                let conn = guard.as_ref().ok_or("Database not initialized")?;
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM screenshots WHERE image_path=?2 AND is_deleted=0)
                     FROM screenshots WHERE id=?1 AND is_deleted=1 AND image_path=?2 AND image_hash=?3",
                    params![item.id, item.image_path, item.image_hash], |row| row.get::<_, bool>(0),
                ).optional().map_err(|e| e.to_string())?
            };
            let Some(shared) = state else { continue };
            let result = self.detach_archive_children(item.id).and_then(|()| {
                if shared {
                    Ok(())
                } else {
                    self.remove_screenshot_files(&item.image_path)
                }
            });
            match result {
                Ok(()) => done.push(item.id),
                Err(error) => {
                    let guard = self.get_connection_named("image_archive_delete_retry")?;
                    guard
                        .as_ref()
                        .ok_or("Database not initialized")?
                        .execute(
                            "INSERT INTO image_archive_retry(id,retry_at) VALUES(?1,unixepoch()+30)
                         ON CONFLICT(id) DO UPDATE SET retry_at=excluded.retry_at",
                            [item.id],
                        )
                        .map_err(|e| e.to_string())?;
                    tracing::warn!(id=item.id,%error,"Screenshot deletion remains queued");
                }
            }
        }
        if done.is_empty() {
            return Ok(0);
        }
        let _activity = self.background_db_read();
        if self.db_generation() != generation {
            return Ok(0);
        }
        self.finalize_screenshot_delete_batch(&done)
    }
}

#[cfg(test)]
pub(super) mod tests;
