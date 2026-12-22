use crate::{
    ocr_block_codec, ocr_key_wire, ocr_layout,
    source::{self, ArchiveReader, RawOcr},
    types::*,
};
use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit, Nonce,
};
use carbonpaper_app_bound::{
    payload::{payload_key_id, CipherKey},
    protocol::AgentViewBinding,
};
use once_cell::unsync::OnceCell;
use rand::RngCore;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::{collections::HashMap, path::Path};
use zeroize::Zeroizing;

mod blocks;
mod maintenance;
mod payload;
mod snapshots;
#[cfg(test)]
mod tests;

const FORMAT: &str = "3";
pub struct AgentRepository {
    pub(crate) conn: Connection,
    binding: AgentViewBinding,
    key: Zeroizing<Vec<u8>>,
    source: OnceCell<ArchiveReader>,
    needs_close_checkpoint: bool,
}

#[derive(Default)]
pub struct VectorPage {
    pub vectors: Vec<VectorText>,
    pub next_cursor: Option<i64>,
    pub(crate) headers: HashMap<i64, snapshots::SearchHeader>,
}
fn db<T>(v: rusqlite::Result<T>) -> Result<T, String> {
    v.map_err(|e| format!("AGENT_STORAGE_FAILED: {e}"))
}

pub fn seal_access_key(
    key: &[u8],
    binding: &AgentViewBinding,
    domain: &str,
    identity: &str,
    digest: &[u8],
    plaintext_key: &[u8],
) -> Result<Vec<u8>, String> {
    source::seal_key(key, binding, domain, identity, digest, plaintext_key)
}

pub fn seal_event(key: &[u8], event: &ExportEvent) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| "AGENT_INVALID_KEY")?;
    let data = Zeroizing::new(serde_json::to_vec(event).map_err(|_| "AGENT_INVALID_EVENT")?);
    let aad = format!(
        "CarbonPaper agent outbox v2:{}:{}",
        event.dataset_id, event.generation
    );
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let mut output = nonce.to_vec();
    output.extend(
        cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &data,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "AGENT_ENCRYPTION_FAILED")?,
    );
    Ok(output)
}
pub fn open_event(
    key: &[u8],
    binding: &AgentViewBinding,
    bytes: &[u8],
) -> Result<ExportEvent, String> {
    if bytes.len() < 28 || bytes.len() > 32 * 1024 * 1024 {
        return Err("AGENT_INVALID_EVENT".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| "AGENT_INVALID_KEY")?;
    let aad = format!(
        "CarbonPaper agent outbox v2:{}:{}",
        binding.dataset_id, binding.generation
    );
    let plain = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&bytes[..12]),
                Payload {
                    msg: &bytes[12..],
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "AGENT_EVENT_INTEGRITY_FAILED")?,
    );
    let event: ExportEvent = serde_json::from_slice(&plain).map_err(|_| "AGENT_INVALID_EVENT")?;
    if event.dataset_id != binding.dataset_id
        || event.generation != binding.generation
        || event.revision <= 0
    {
        return Err("AGENT_DATASET_MISMATCH".into());
    }
    Ok(event)
}

fn create_schema(conn: &Connection) -> Result<(), String> {
    db(conn.execute_batch("CREATE TABLE IF NOT EXISTS agent_metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS records(kind TEXT NOT NULL,key TEXT NOT NULL,revision INTEGER NOT NULL,
                    screenshot_id INTEGER,cluster_id INTEGER,date TEXT,captured_at_ms INTEGER,body TEXT,PRIMARY KEY(kind,key));

                CREATE INDEX IF NOT EXISTS agent_records_snapshot ON records(screenshot_id,kind) WHERE screenshot_id IS NOT NULL;
                CREATE INDEX IF NOT EXISTS agent_records_cluster ON records(cluster_id,kind) WHERE cluster_id IS NOT NULL;
                CREATE INDEX IF NOT EXISTS agent_records_day ON records(date,kind) WHERE date IS NOT NULL;
                CREATE TABLE IF NOT EXISTS ocr_access(ocr_id INTEGER PRIMARY KEY,screenshot_id INTEGER NOT NULL,
                    revision INTEGER NOT NULL,payload_digest BLOB,key_envelope BLOB);
                CREATE INDEX IF NOT EXISTS agent_ocr_snapshot ON ocr_access(screenshot_id);
                CREATE TABLE IF NOT EXISTS vector_access(key_id TEXT PRIMARY KEY,revision INTEGER NOT NULL,key_envelope BLOB);
                CREATE TABLE IF NOT EXISTS recap_search_access(key TEXT PRIMARY KEY,date TEXT NOT NULL,
                    revision INTEGER NOT NULL,payload_revision INTEGER NOT NULL,payload_digest BLOB,key_envelope BLOB);
                CREATE INDEX IF NOT EXISTS agent_recap_search_day ON recap_search_access(date,key);
                CREATE TABLE IF NOT EXISTS gaps(kind TEXT NOT NULL,key TEXT NOT NULL,revision INTEGER NOT NULL,PRIMARY KEY(kind,key));
                CREATE INDEX IF NOT EXISTS gap_repair_order ON gaps(CASE kind WHEN 'snapshot' THEN 0 WHEN 'cluster' THEN 0 WHEN 'calendar' THEN 0 ELSE 1 END,revision) WHERE kind!='privacy';
                CREATE TABLE IF NOT EXISTS retired_days(date TEXT PRIMARY KEY,revision INTEGER NOT NULL);"))?;
    db(conn.execute_batch(snapshots::SCHEMA))?;
    db(conn.execute_batch(blocks::SCHEMA))?;
    db(conn.execute_batch(maintenance::INDEXES))
}

impl AgentRepository {
    pub fn open(
        path: &Path,
        key: &[u8],
        binding: &AgentViewBinding,
        read_only: bool,
    ) -> Result<Self, String> {
        if key.len() != 32 {
            return Err("AGENT_INVALID_KEY".into());
        }
        let flags = if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
        let conn = db(Connection::open_with_flags(
            path,
            flags | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ))?;
        db(conn.execute_batch(&format!("PRAGMA key=\"x'{}'\";", hex::encode(key))))?;
        db(conn.busy_timeout(std::time::Duration::from_secs(3)))?;
        db(conn.execute_batch(
            "PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF; PRAGMA secure_delete=ON;",
        ))?;
        let version: String = db(conn.query_row("PRAGMA cipher_version", [], |r| r.get(0)))?;
        if version.is_empty() {
            return Err("AGENT_ENCRYPTION_UNAVAILABLE".into());
        }
        let existing: bool = db(conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='agent_metadata')", [], |r| r.get(0)))?;
        if read_only && !existing {
            return Err("AGENT_STORAGE_UNINITIALIZED".into());
        }
        if existing {
            let format: Option<String> = db(conn
                .query_row(
                    "SELECT value FROM agent_metadata WHERE key='format'",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if format.as_deref() != Some(FORMAT) {
                return Err(
                    "AGENT_STORAGE_FORMAT_UNSUPPORTED: Disable and re-enable unattended access"
                        .into(),
                );
            }
            let saved: String = db(conn.query_row(
                "SELECT value FROM agent_metadata WHERE key='binding'",
                [],
                |r| r.get(0),
            ))?;
            if serde_json::from_str::<AgentViewBinding>(&saved)
                .map_err(|_| "AGENT_INVALID_BINDING")?
                != *binding
            {
                return Err("AGENT_DATASET_MISMATCH".into());
            }
        }
        if read_only {
            db(conn.execute_batch("PRAGMA query_only=ON"))?;
        } else {
            if !existing {
                db(conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL"))?;
            }
            db(conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;"))?;
            if !existing {
                let tx = db(conn.unchecked_transaction())?;
                create_schema(&tx)?;
                db(tx.execute(
                    "INSERT INTO agent_metadata VALUES('format',?1),('binding',?2)",
                    params![
                        FORMAT,
                        serde_json::to_string(binding).map_err(|_| "AGENT_INVALID_BINDING")?
                    ],
                ))?;
                db(tx.commit())?;
            }
        }
        Ok(Self {
            conn,
            binding: binding.clone(),
            key: Zeroizing::new(key.to_vec()),
            source: OnceCell::new(),
            needs_close_checkpoint: false,
        })
    }

    /// Only bootstrap and search keys are shared here, never the archive master
    /// key or a screenshot content key. Both are bound to this Agent generation.
    pub fn configure_source(
        &mut self,
        bootstrap_key: &[u8],
        hmac_key: &[u8],
    ) -> Result<(), String> {
        self.configure_source_at(bootstrap_key, hmac_key, None)
    }

    pub fn source_configured(&self) -> Result<bool, String> {
        let keys: i64 = db(self.conn.query_row(
            "SELECT count(*) FROM agent_metadata WHERE key IN ('bootstrap','hmac')",
            [],
            |r| r.get(0),
        ))?;
        if keys == 2 {
            return Ok(true);
        }
        let empty:bool=db(self.conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM agent_metadata WHERE key NOT IN ('format','binding'))
            AND NOT EXISTS(SELECT 1 FROM snapshots UNION ALL SELECT 1 FROM records UNION ALL SELECT 1 FROM ocr_access
            UNION ALL SELECT 1 FROM block_access UNION ALL SELECT 1 FROM vector_access UNION ALL SELECT 1 FROM recap_search_access)",[],|r|r.get(0)))?;
        if !empty {
            return Err("AGENT_SOURCE_CONFIG_INCOMPLETE".into());
        }
        Ok(false)
    }

    pub fn configure_source_at(
        &mut self,
        bootstrap_key: &[u8],
        hmac_key: &[u8],
        checkpoint: Option<(&str, i64)>,
    ) -> Result<(), String> {
        let tx = db(self.conn.transaction())?;
        for (domain, key) in [("bootstrap", bootstrap_key), ("hmac", hmac_key)] {
            let sealed = source::seal_key(&self.key, &self.binding, domain, "", &[], key)?;
            db(tx.execute("INSERT INTO agent_metadata VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![domain,hex::encode(sealed)]))?;
        }
        if let Some((cursor, baseline)) = checkpoint {
            if baseline <= 0 {
                return Err("AGENT_INVALID_REVISION".into());
            }
            db(tx.execute(
                "INSERT INTO agent_metadata VALUES('floor',?1),('preparation_checkpoint',?2)",
                params![(baseline - 1).to_string(), cursor],
            ))?;
        }
        db(tx.commit())?;
        self.source.take();
        Ok(())
    }

    pub(crate) fn source(&self) -> Result<&ArchiveReader, String> {
        self.source.get_or_try_init(|| {
            let load = |domain: &str| -> Result<Zeroizing<Vec<u8>>, String> {
                let sealed: String = db(self.conn.query_row(
                    "SELECT value FROM agent_metadata WHERE key=?1",
                    [domain],
                    |r| r.get(0),
                ))?;
                source::open_key(
                    &self.key,
                    &self.binding,
                    domain,
                    "",
                    &[],
                    &hex::decode(sealed).map_err(|_| "AGENT_INVALID_SOURCE_KEY")?,
                )
            };
            ArchiveReader::open(&self.binding, &load("bootstrap")?, &load("hmac")?)
        })
    }

    pub fn checkpoint(&self) -> Result<i64, String> {
        let value: Option<String> = db(self
            .conn
            .query_row(
                "SELECT value FROM agent_metadata WHERE key='checkpoint'",
                [],
                |r| r.get(0),
            )
            .optional())?;
        Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
    }
    pub fn set_checkpoint(&self, id: i64) -> Result<(), String> {
        db(self.conn.execute("INSERT INTO agent_metadata VALUES('checkpoint',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [id.to_string()]))?;
        Ok(())
    }
    /// Desktop source cursors are opaque to the reader and remain scoped to
    /// this repository's dataset/generation binding.
    pub fn preparation_checkpoint(&self) -> Result<Option<String>, String> {
        db(self
            .conn
            .query_row(
                "SELECT value FROM agent_metadata WHERE key='preparation_checkpoint'",
                [],
                |r| r.get(0),
            )
            .optional())
    }
    pub fn has_gaps(&self) -> Result<bool, String> {
        db(self
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM gaps)", [], |r| r.get(0)))
    }
    pub fn has_content_gaps(&self) -> Result<bool, String> {
        db(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM gaps WHERE kind!='privacy')",
            [],
            |r| r.get(0),
        ))
    }
    pub fn repairable_gap_batch(&self) -> Result<Vec<(String, String, i64)>, String> {
        let mut stmt = db(self.conn.prepare(
            "SELECT kind,key,revision FROM gaps WHERE kind!='privacy' ORDER BY CASE kind WHEN 'snapshot' THEN 0 WHEN 'cluster' THEN 0 WHEN 'calendar' THEN 0 ELSE 1 END,revision LIMIT 64",
        ))?;
        let rows = db(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))?;
        db(rows.collect())
    }
    pub fn get<T: DeserializeOwned>(&self, kind: &str, key: &str) -> Result<Option<T>, String> {
        if kind == "snapshot" {
            let id = key.parse().map_err(|_| "AGENT_INVALID_RECORD")?;
            return self
                .snapshot(id)?
                .map(|v| {
                    serde_json::from_value(json!(v)).map_err(|_| "AGENT_INVALID_RECORD".into())
                })
                .transpose();
        }
        Ok(self
            .json_rows(
                "SELECT body FROM records WHERE kind=?1 AND key=?2 AND body IS NOT NULL",
                params![kind, key],
            )?
            .pop())
    }
    pub fn all<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<T>, String> {
        if kind == "snapshot" {
            return self
                .snapshots_where("ORDER BY CAST(s.id AS TEXT)", [])?
                .into_iter()
                .map(|v| {
                    serde_json::from_value(json!(v)).map_err(|_| "AGENT_INVALID_RECORD".into())
                })
                .collect();
        }
        self.json_rows(
            "SELECT body FROM records WHERE kind=?1 AND body IS NOT NULL ORDER BY key",
            [kind],
        )
    }
    pub fn snapshot(&self, id: i64) -> Result<Option<SnapshotText>, String> {
        Ok(self.snapshots_where("AND s.id=?1", [id])?.pop())
    }
    pub fn snapshot_count(&self) -> Result<usize, String> {
        db(self
            .conn
            .query_row("SELECT COUNT(*) FROM snapshots WHERE deleted=0", [], |r| {
                r.get::<_, i64>(0)
            }))
        .map(|v| v.max(0) as usize)
    }
    pub fn revision(&self) -> Result<String, String> {
        use sha2::{Digest, Sha256};
        let revision: Option<String> = db(self
            .conn
            .query_row(
                "SELECT value FROM agent_metadata WHERE key='revision'",
                [],
                |r| r.get(0),
            )
            .optional())?;
        Ok(hex::encode(Sha256::digest(
            format!(
                "{}:{}:{}",
                self.binding.dataset_id,
                self.binding.generation,
                revision.unwrap_or_else(|| "0".into())
            )
            .as_bytes(),
        )))
    }

    pub(crate) fn require_revision(&self, revision: i64) -> Result<(), String> {
        let mut stmt = db(self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM agent_metadata WHERE key='revision' AND value=?1)",
        ))?;
        if !db(stmt.query_row([revision.to_string()], |r| r.get::<_, bool>(0)))? {
            return Err("AGENT_SYNC_INCOMPLETE: Text view changed during request".into());
        }
        Ok(())
    }

    pub(crate) fn require_complete(&self) -> Result<(), String> {
        if self.has_gaps()? {
            return Err("AGENT_SYNC_INCOMPLETE: Unlock CarbonPaper to repair the text view".into());
        }
        Ok(())
    }

    pub fn ocr(&self, id: i64) -> Result<Vec<OcrText>, String> {
        if self.snapshot(id)?.is_none() {
            return Ok(Vec::new());
        }
        self.ocr_for_screenshots(&[id])
    }
    pub(crate) fn ocr_for_screenshots(&self, ids: &[i64]) -> Result<Vec<OcrText>, String> {
        Ok(self
            .hydrate_ocr(self.source()?.ocr_for_screenshots(ids)?)?
            .into_iter()
            .map(|(row, _)| row)
            .collect())
    }
    pub fn ocr_ids(&self, ids: &[i64]) -> Result<Vec<OcrText>, String> {
        Ok(self
            .hydrate_ocr(self.source()?.ocr_ids(ids)?)?
            .into_iter()
            .map(|(row, _)| row)
            .collect())
    }
    fn hydrate_ocr(&self, rows: Vec<RawOcr>) -> Result<Vec<(OcrText, Vec<u8>)>, String> {
        let mut blocks = blocks::BlockCache::default();
        let mut access=db(self.conn.prepare_cached("SELECT screenshot_id,payload_digest,key_envelope FROM ocr_access WHERE ocr_id=?1 AND key_envelope IS NOT NULL"))?;
        let mut output = Vec::with_capacity(rows.len());
        for mut row in rows {
            let (text, digest) = match (row.slot, &row.key, row.ciphertext.as_deref()) {
                (Some(slot), Some(group), None) => {
                    let (text, meta, processed) =
                        blocks.read(self, group, row.screenshot_id, slot, row.id)?;
                    row.confidence = meta.confidence;
                    row.coordinates = meta.box_coords.into_iter().map(Vec::from).collect();
                    row.processed_at_ms = row.processed_at_ms.or(processed);
                    (
                        text,
                        source::ocr_block_digest(group.id, slot, &group.scope_tag).to_vec(),
                    )
                }
                (None, group, Some(ciphertext)) => {
                    let grant: Option<(i64, Vec<u8>, Vec<u8>)> = db(access
                        .query_row([row.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                        .optional())?;
                    let (shot, digest, sealed) =
                        grant.ok_or("AGENT_SYNC_INCOMPLETE: OCR authorization is unavailable")?;
                    if shot != row.screenshot_id || digest != source::digest(ciphertext) {
                        return Err("AGENT_SOURCE_CHANGED".into());
                    }
                    let key = source::open_key(
                        &self.key,
                        &self.binding,
                        "ocr",
                        &row.id.to_string(),
                        &digest,
                        &sealed,
                    )?;
                    let plain = Zeroizing::new(if let Some(group) = group {
                        let integrity = |_| "AGENT_SOURCE_INTEGRITY_FAILED";
                        ocr_key_wire::verify_scope(
                            &key,
                            &self.binding.dataset_id,
                            shot,
                            group.id,
                            &group.scope_tag,
                        )
                        .map_err(integrity)?;
                        let aad =
                            ocr_key_wire::aad(&self.binding.dataset_id, shot, group.id, row.id)
                                .map_err(integrity)?;
                        ocr_key_wire::open(&key, &aad, ciphertext).map_err(integrity)?
                    } else {
                        carbonpaper_app_bound::crypto::decrypt_storage_bytes(&key, ciphertext)
                            .map_err(|_| "AGENT_SOURCE_INTEGRITY_FAILED")?
                    });
                    (ocr_layout::decode_text(&plain)?.to_owned(), digest)
                }
                _ => return Err("AGENT_INVALID_OCR_SOURCE".into()),
            };
            output.push((
                OcrText {
                    ocr_id: row.id,
                    screenshot_id: row.screenshot_id,
                    text,
                    confidence: row.confidence,
                    box_coords: row.coordinates,
                    ocr_processed_at_ms: row.processed_at_ms,
                },
                digest,
            ));
        }
        Ok(output)
    }

    /// Used by the desktop to finish the existing HMAC index during locked
    /// capture. No CNG context is needed once a row has an Agent authorization.
    pub fn unindexed_ocr(&self, cursor: i64, limit: usize) -> Result<Vec<OcrText>, String> {
        self.ocr_ids(&self.source()?.unindexed_ids(cursor, limit)?)
    }

    pub fn unindexed_ocr_with_digests(
        &self,
        cursor: i64,
        limit: usize,
    ) -> Result<Vec<(OcrText, Vec<u8>)>, String> {
        self.hydrate_ocr(
            self.source()?
                .ocr_ids(&self.source()?.unindexed_ids(cursor, limit)?)?,
        )
    }
    pub fn source_hmac_key(&self) -> Result<&[u8], String> {
        Ok(&self.source()?.hmac_key)
    }
    pub fn ocr_payload_digest(&self, id: i64) -> Result<Vec<u8>, String> {
        self.hydrate_ocr(self.source()?.ocr_ids(&[id])?)?
            .pop()
            .map(|(_, digest)| digest)
            .ok_or_else(|| "AGENT_SYNC_INCOMPLETE: OCR authorization is unavailable".into())
    }

    pub fn vector_envelope(&self, id: &str) -> Result<Option<Vec<u8>>, String> {
        db(self
            .conn
            .query_row(
                "SELECT key_envelope FROM vector_access WHERE key_id=?1 AND key_envelope IS NOT NULL",
                [id],
                |r| r.get(0),
            )
            .optional())
    }

    #[cfg(test)]
    pub fn snapshot_retired(&self, id: i64) -> Result<bool, String> {
        snapshots::retired(&self.conn, id)
    }

    pub fn vector_page(&self, kind: &str, cursor: i64, limit: usize) -> Result<VectorPage, String> {
        let rows = self.source()?.vectors(kind, cursor, limit)?;
        if rows.is_empty() {
            return Ok(VectorPage::default());
        }
        // Pagination follows source rows, including those filtered by the view.
        let next_cursor = (rows.len() == limit).then(|| rows.last().unwrap().screenshot_id);
        let ids: Vec<_> = rows.iter().map(|row| row.screenshot_id).collect();
        let headers = self.search_headers(&ids)?;
        let mut keys = HashMap::<String, CipherKey>::new();
        let mut lookup = db(self.conn.prepare_cached(
            "SELECT key_envelope FROM vector_access WHERE key_id=?1 AND key_envelope IS NOT NULL",
        ))?;
        let mut vectors = Vec::with_capacity(headers.len());
        for raw in rows {
            if !headers.contains_key(&raw.screenshot_id) {
                continue;
            }
            let id = payload_key_id(&raw.ciphertext)?;
            if !keys.contains_key(&id) {
                let sealed: Option<Vec<u8>> = db(lookup.query_row([&id], |r| r.get(0)).optional())?;
                let sealed =
                    sealed.ok_or("AGENT_SYNC_INCOMPLETE: Vector authorization is unavailable")?;
                let key = source::open_key(&self.key, &self.binding, "vectors", &id, &[], &sealed)?;
                keys.insert(
                    id.clone(),
                    CipherKey::new(
                        id.clone(),
                        self.binding.dataset_id.clone(),
                        "vectors".into(),
                        &key,
                    )?,
                );
            }
            let bytes =
                keys[&id].open(&format!("{}:{}", raw.kind, raw.subject), &raw.ciphertext)?;
            if bytes.is_empty() || bytes.len() % 4 != 0 || bytes.len() > 4096 * 4 {
                return Err("AGENT_INVALID_VECTOR".into());
            }
            let vector: Vec<f32> = bytes
                .chunks_exact(4)
                .map(|v| f32::from_le_bytes(v.try_into().unwrap()))
                .collect();
            if vector.iter().any(|v| !v.is_finite()) {
                return Err("AGENT_INVALID_VECTOR".into());
            }
            vectors.push(VectorText {
                kind: raw.kind,
                screenshot_id: raw.screenshot_id,
                model_id: raw.model_id,
                model_revision: raw.model_revision,
                vector,
            });
        }
        Ok(VectorPage {
            vectors,
            next_cursor,
            headers,
        })
    }

    pub(crate) fn recap_vectors(
        &self,
        date: &str,
        revision: i64,
    ) -> Result<Vec<RecapContent>, String> {
        let mut stmt = db(self.conn.prepare("SELECT key,payload_revision,payload_digest,key_envelope FROM recap_search_access WHERE date=?1 AND key_envelope IS NOT NULL ORDER BY key"))?;
        let grants = db(db(stmt.query_map([date], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        }))?
        .collect::<rusqlite::Result<Vec<_>>>())?;
        let mut output = Vec::new();
        for (id, payload_revision, digest, sealed) in grants {
            if payload_revision != revision {
                continue;
            }
            let Some(bytes) = self.source()?.recap_search(&id, date, payload_revision)? else {
                return Err("AGENT_SOURCE_CHANGED".into());
            };
            if source::digest(&bytes) != digest {
                return Err("AGENT_SOURCE_CHANGED".into());
            }
            let key = source::open_key(
                &self.key,
                &self.binding,
                "recap_search",
                &id,
                &digest,
                &sealed,
            )?;
            let plain = Zeroizing::new(
                carbonpaper_app_bound::crypto::decrypt_storage_bytes(&key, &bytes)
                    .map_err(|_| "AGENT_SOURCE_INTEGRITY_FAILED")?,
            );
            output.push(serde_json::from_slice(&plain).map_err(|_| "AGENT_INVALID_RECAP_INDEX")?);
        }
        Ok(output)
    }

    pub fn apply(&mut self, event: &ExportEvent) -> Result<(), String> {
        self.apply_batch(std::slice::from_ref(event))
    }

    pub fn apply_batch(&mut self, events: &[ExportEvent]) -> Result<(), String> {
        self.apply_batch_with_checkpoints(events, None, None)
    }

    /// Commit a historical source page and its resume cursor together, without
    /// a second transaction or a write to the capture database.
    pub fn apply_preparation_batch(
        &mut self,
        events: &[ExportEvent],
        checkpoint: &str,
    ) -> Result<(), String> {
        self.apply_batch_with_checkpoints(events, None, Some(checkpoint))
    }

    /// Publish the durable outbox position in the same transaction as its rows.
    pub fn apply_outbox_batch(
        &mut self,
        events: &[ExportEvent],
        checkpoint: i64,
    ) -> Result<(), String> {
        self.apply_batch_with_checkpoints(events, Some(checkpoint), None)
    }

    fn apply_batch_with_checkpoints(
        &mut self,
        events: &[ExportEvent],
        checkpoint: Option<i64>,
        preparation: Option<&str>,
    ) -> Result<(), String> {
        if events.is_empty() && checkpoint.is_none() && preparation.is_none() {
            return Ok(());
        }
        let tx = db(self.conn.transaction())?;
        let floor:i64=db(tx.query_row("SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM agent_metadata WHERE key='floor'),0)",[],|r|r.get(0)))?;
        for event in events {
            Self::apply_event(&tx, &self.key, &self.binding, event, floor)?;
            // Retain the normal close-time checkpoint for removals, gaps
            // and source-only changes, even if a later batch adds content.
            self.needs_close_checkpoint |= !matches!(
                &event.change,
                TextChange::Put { .. } | TextChange::SnapshotState { deleted: false, .. }
            );
        }
        if let Some(revision) = events.iter().map(|event| event.revision).max() {
            db(tx.execute("INSERT INTO agent_metadata VALUES('revision',?1) ON CONFLICT(key) DO UPDATE SET value=CAST(MAX(CAST(agent_metadata.value AS INTEGER),CAST(excluded.value AS INTEGER)) AS TEXT)",[revision.to_string()]))?;
        }
        if let Some(checkpoint) = checkpoint {
            db(tx.execute("INSERT INTO agent_metadata VALUES('checkpoint',?1) ON CONFLICT(key) DO UPDATE SET value=CAST(MAX(CAST(agent_metadata.value AS INTEGER),CAST(excluded.value AS INTEGER)) AS TEXT)",[checkpoint.to_string()]))?;
        }
        if let Some(preparation) = preparation {
            db(tx.execute("INSERT INTO agent_metadata VALUES('preparation_checkpoint',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [preparation]))?;
        }
        db(tx.commit())
    }

    fn apply_event(
        tx: &Connection,
        key: &[u8],
        binding: &AgentViewBinding,
        event: &ExportEvent,
        floor: i64,
    ) -> Result<(), String> {
        if event.dataset_id != binding.dataset_id
            || event.generation != binding.generation
            || event.revision <= 0
        {
            return Err("AGENT_DATASET_MISMATCH".into());
        }
        let revision = event.revision;
        if revision <= floor {
            return Ok(());
        }
        match &event.change {
            TextChange::Put { record } => {
                let (kind, id) = record.identity();
                let parent = match record {
                    TextRecord::OcrAccess(v) => Some(v.screenshot_id),
                    TextRecord::OcrBlock(v) => Some(v.screenshot_id),
                    TextRecord::Assignment(v) => Some(v.screenshot_id),
                    _ => None,
                };
                if let Some(parent) = parent {
                    if snapshots::retired(tx, parent)? {
                        // A parent restore and its children can arrive in different
                        // batches. Reconcile against the archive after the parent.
                        return Self::defer_gap(tx, kind, &id, revision);
                    }
                }
                match record {
                    TextRecord::Snapshot(v) => snapshots::put(tx, v, revision)?,
                    TextRecord::OcrBlock(v) => blocks::put(tx, key, binding, v, revision)?,
                    TextRecord::OcrAccess(v) => {
                        if v.ocr_id <= 0 || v.screenshot_id <= 0 || v.payload_digest.len() != 32 {
                            return Err("AGENT_INVALID_OCR_ACCESS".into());
                        }
                        source::open_key(
                            key,
                            binding,
                            "ocr",
                            &id,
                            &v.payload_digest,
                            &v.key_envelope,
                        )?;
                        db(tx.execute("INSERT INTO ocr_access VALUES(?1,?2,?3,?4,?5)
                            ON CONFLICT(ocr_id) DO UPDATE SET screenshot_id=excluded.screenshot_id,revision=excluded.revision,
                                payload_digest=excluded.payload_digest,key_envelope=excluded.key_envelope WHERE ocr_access.revision<excluded.revision",
                            params![v.ocr_id,v.screenshot_id,revision,v.payload_digest,v.key_envelope]))?;
                    }
                    TextRecord::VectorAccess(v) => {
                        if hex::decode(&v.key_id).map_or(true, |v| v.len() != 16) {
                            return Err("AGENT_INVALID_VECTOR_ACCESS".into());
                        }
                        source::open_key(key, binding, "vectors", &v.key_id, &[], &v.key_envelope)?;
                        db(tx.execute("INSERT INTO vector_access VALUES(?1,?2,?3) ON CONFLICT(key_id) DO UPDATE SET revision=excluded.revision,key_envelope=excluded.key_envelope WHERE vector_access.revision<excluded.revision",params![v.key_id,revision,v.key_envelope]))?;
                    }
                    TextRecord::RecapSearchAccess(v) => {
                        if v.payload_digest.len() != 32 {
                            return Err("AGENT_INVALID_RECAP_ACCESS".into());
                        }
                        source::open_key(
                            key,
                            binding,
                            "recap_search",
                            &v.key,
                            &v.payload_digest,
                            &v.key_envelope,
                        )?;
                        db(tx.execute("INSERT INTO recap_search_access SELECT ?1,?2,?3,?4,?5,?6 WHERE NOT EXISTS(SELECT 1 FROM retired_days WHERE date=?2)
                            ON CONFLICT(key) DO UPDATE SET date=excluded.date,revision=excluded.revision,payload_revision=excluded.payload_revision,
                            payload_digest=excluded.payload_digest,key_envelope=excluded.key_envelope WHERE recap_search_access.revision<excluded.revision",
                            params![v.key,v.date,revision,v.revision,v.payload_digest,v.key_envelope]))?;
                    }
                    _ => {
                        let (snapshot, cluster, date, captured, body): (
                            Option<i64>,
                            Option<i64>,
                            Option<&str>,
                            Option<i64>,
                            serde_json::Value,
                        ) = match record {
                            TextRecord::Cluster(v) => {
                                (None, Some(v.cluster_id), None, None, json!(v))
                            }
                            TextRecord::Summary(v) => {
                                (None, Some(v.cluster_id), None, None, json!(v))
                            }
                            TextRecord::Assignment(v) => (
                                Some(v.screenshot_id),
                                Some(v.cluster_id),
                                None,
                                None,
                                json!(v),
                            ),
                            TextRecord::Recap(v) => {
                                if v.part == "search" || !v.content.vectors.is_empty() {
                                    return Err("AGENT_SOURCE_ACCESS_REQUIRED".into());
                                }
                                (None, None, Some(v.date.as_str()), None, json!(v))
                            }
                            TextRecord::Calendar(v) => {
                                (None, None, Some(v.date.as_str()), None, json!(v))
                            }
                            TextRecord::Privacy(v) => (None, None, None, None, json!(v)),
                            _ => unreachable!(),
                        };
                        let retired: bool = db(tx.query_row("SELECT EXISTS(SELECT 1 FROM retired_days WHERE date=?1 AND (?3<>'calendar' OR revision>=?2))
                            OR EXISTS(SELECT 1 FROM records WHERE kind='cluster' AND key=CAST(?4 AS TEXT) AND body IS NULL AND ?3<>'cluster')",
                            params![date,revision,kind,cluster],|r|r.get(0)))?;
                        if !retired {
                            let body = body.to_string();
                            let stored = if matches!(kind, "recap" | "summary") {
                                payload::encode(body)?
                            } else {
                                rusqlite::types::Value::Text(body)
                            };
                            let changed = db(tx.execute("INSERT INTO records VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(kind,key) DO UPDATE SET revision=excluded.revision,screenshot_id=excluded.screenshot_id,
                                cluster_id=excluded.cluster_id,date=excluded.date,captured_at_ms=excluded.captured_at_ms,body=excluded.body WHERE records.revision<excluded.revision",
                                params![kind,id,revision,snapshot,cluster,date,captured,stored]))?;
                            if changed > 0 && kind == "calendar" {
                                db(tx.execute(
                                    "DELETE FROM retired_days WHERE date=?1 AND revision<?2",
                                    params![date, revision],
                                ))?;
                            }
                        }
                    }
                }
                db(tx.execute(
                    "DELETE FROM gaps WHERE kind=?1 AND key=?2 AND revision<=?3",
                    params![kind, id, revision],
                ))?;
            }
            TextChange::Delete { kind, key } => {
                if Self::delete(tx, kind, key, revision)? {
                    if kind == "snapshot" {
                        Self::delete_children(tx, key, revision)?;
                    }
                    if kind == "cluster" {
                        db(tx.execute("UPDATE records SET body=NULL,revision=MAX(revision,?2) WHERE cluster_id=CAST(?1 AS INTEGER)",params![key,revision]))?;
                    }
                }
            }
            TextChange::SnapshotState {
                screenshot_id,
                category,
                status,
                deleted,
            } => {
                let id = screenshot_id.to_string();
                if *deleted {
                    if Self::delete(tx, "snapshot", &id, revision)? {
                        Self::delete_children(tx, &id, revision)?;
                    }
                } else {
                    db(tx.execute("UPDATE snapshots SET category=?2,status=?3,revision=?4 WHERE id=?1 AND deleted=0 AND revision<?4",params![id,category,status,revision]))?;
                }
            }
            TextChange::Gap { kind, key } => Self::defer_gap(tx, kind, key, revision)?,
            TextChange::DeleteDay { date } => {
                let changed = db(tx.execute("INSERT INTO retired_days SELECT ?1,?2 WHERE NOT EXISTS(SELECT 1 FROM records WHERE kind='calendar' AND key=?1 AND revision>?2)
                    ON CONFLICT(date) DO UPDATE SET revision=excluded.revision WHERE retired_days.revision<excluded.revision",params![date,revision]))?;
                if changed > 0 {
                    db(tx.execute(
                        "UPDATE records SET body=NULL,revision=MAX(revision,?2) WHERE date=?1",
                        params![date, revision],
                    ))?;
                    db(tx.execute("UPDATE recap_search_access SET key_envelope=NULL,payload_digest=NULL,revision=MAX(revision,?2) WHERE date=?1",params![date,revision]))?;
                    db(tx.execute("DELETE FROM gaps WHERE (kind,key) IN (SELECT kind,key FROM records WHERE date=?1) OR (kind='recap' AND key IN (SELECT 'search:'||key FROM recap_search_access WHERE date=?1))",[date]))?;
                }
            }
            TextChange::SourceChanged => {}
        }
        Ok(())
    }

    fn defer_gap(conn: &Connection, kind: &str, key: &str, revision: i64) -> Result<(), String> {
        if Self::record_revision(conn, kind, key)?.is_none_or(|v| v < revision) {
            db(conn.execute("INSERT INTO gaps VALUES(?1,?2,?3) ON CONFLICT(kind,key) DO UPDATE SET revision=MAX(gaps.revision,excluded.revision)",params![kind,key,revision]))?;
        }
        Ok(())
    }

    fn record_revision(conn: &Connection, kind: &str, key: &str) -> Result<Option<i64>, String> {
        if kind == "snapshot" || kind == "ocr_block" {
            let sql = if kind == "snapshot" {
                "SELECT revision FROM snapshots WHERE id=?1"
            } else {
                "SELECT revision FROM block_access WHERE id=?1"
            };
            return db(conn.query_row(sql, [key], |r| r.get(0)).optional());
        }
        if kind == "ocr" {
            return db(conn
                .query_row(
                    "SELECT revision FROM ocr_access WHERE ocr_id=CAST(?1 AS INTEGER)",
                    [key],
                    |r| r.get(0),
                )
                .optional());
        }
        if kind == "vector_key" {
            return db(conn
                .query_row(
                    "SELECT revision FROM vector_access WHERE key_id=?1",
                    [key],
                    |r| r.get(0),
                )
                .optional());
        }
        if kind == "recap" {
            if let Some(key) = key.strip_prefix("search:") {
                return db(conn
                    .query_row(
                        "SELECT revision FROM recap_search_access WHERE key=?1",
                        [key],
                        |r| r.get(0),
                    )
                    .optional());
            }
        }
        db(conn
            .query_row(
                "SELECT revision FROM records WHERE kind=?1 AND key=?2",
                params![kind, key],
                |r| r.get(0),
            )
            .optional())
    }
    fn delete(conn: &Connection, kind: &str, key: &str, revision: i64) -> Result<bool, String> {
        let changed = if kind == "snapshot" {
            snapshots::delete(conn, key, revision)?
        } else if kind == "ocr_block" {
            blocks::delete(conn, key, revision)?
        } else if kind == "ocr" {
            let id = key.parse::<i64>().map_err(|_| "AGENT_INVALID_RECORD")?;
            db(conn.execute("INSERT INTO ocr_access VALUES(?1,0,?2,NULL,NULL) ON CONFLICT(ocr_id) DO UPDATE SET revision=excluded.revision,key_envelope=NULL,payload_digest=NULL WHERE ocr_access.revision<excluded.revision",params![id,revision]))?
        } else if kind == "vector_key" {
            db(conn.execute("INSERT INTO vector_access VALUES(?1,?2,NULL) ON CONFLICT(key_id) DO UPDATE SET revision=excluded.revision,
                key_envelope=NULL WHERE vector_access.revision<excluded.revision",params![key,revision]))?
        } else if kind == "recap" && key.starts_with("search:") {
            db(conn.execute("INSERT INTO recap_search_access VALUES(?1,'',?2,0,NULL,NULL) ON CONFLICT(key) DO UPDATE SET revision=excluded.revision,key_envelope=NULL,payload_digest=NULL WHERE recap_search_access.revision<excluded.revision",params![&key[7..],revision]))?
        } else {
            db(conn.execute("INSERT INTO records(kind,key,revision,body) VALUES(?1,?2,?3,NULL) ON CONFLICT(kind,key) DO UPDATE SET body=NULL,revision=excluded.revision WHERE records.revision<excluded.revision",params![kind,key,revision]))?
        };
        db(conn.execute(
            "DELETE FROM gaps WHERE kind=?1 AND key=?2 AND revision<=?3",
            params![kind, key, revision],
        ))?;
        Ok(changed > 0)
    }
    fn delete_children(conn: &Connection, id: &str, revision: i64) -> Result<(), String> {
        db(conn.execute("UPDATE block_access SET envelope=NULL,slots=NULL,revision=MAX(revision,?2) WHERE screenshot_id=?1",params![id,revision]))?;
        db(conn.execute("UPDATE records SET body=NULL,revision=MAX(revision,?2) WHERE screenshot_id=CAST(?1 AS INTEGER)",params![id,revision]))?;
        db(conn.execute("UPDATE ocr_access SET key_envelope=NULL,payload_digest=NULL,revision=MAX(revision,?2) WHERE screenshot_id=CAST(?1 AS INTEGER)",params![id,revision]))?;
        db(conn.execute("DELETE FROM gaps WHERE (kind,key) IN (SELECT kind,key FROM records WHERE screenshot_id=CAST(?1 AS INTEGER)) OR (kind='ocr' AND CAST(key AS INTEGER) IN (SELECT ocr_id FROM ocr_access WHERE screenshot_id=CAST(?1 AS INTEGER)))",[id]))?;
        Ok(())
    }
}
