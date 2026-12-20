//! Repair is a safety net for missed capture enqueues. A page is a budget of
//! screenshots *visited*, even when the ledger already covers every row.
use super::super::connection::ForegroundReads;
use super::{validate_job_spec, DerivedIndexJobSpec, DerivedIndexKind, StorageState};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const PAGE: usize = 128;
const RECHECK: i64 = 3600;
const SAVE_EVERY: usize = 16;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize, Debug)]
pub(crate) struct RepairCursor {
    // NULL dates on imported images sort last and are only in full scans.
    before: Option<(Option<String>, i64)>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Checkpoint {
    window: Option<String>,
    cursor: RepairCursor,
    completed: i64,
    #[serde(default)]
    newest_id: Option<i64>,
}

#[derive(Default)]
pub(in crate::storage) struct RepairState {
    generation: Option<u64>,
    checkpoint: Checkpoint,
    unsaved: usize,
    last_probe: Option<Instant>,
    last_head: Option<Instant>,
}

pub(crate) struct RepairPage {
    pub(crate) hashes: Vec<String>,
    pub(crate) ids: Vec<i64>,
    pub(crate) next: Option<RepairCursor>,
    pub(crate) generation: u64,
    // Snapshot only the candidate revisions. OCR or metadata can change
    // between this short read and the transaction after decryption.
    sources: HashMap<String, (i64, i64)>,
    kind: DerivedIndexKind,
    head_id: Option<i64>,
    before: RepairCursor,
    window: Option<String>,
}

impl DerivedIndexKind {
    fn repair_key(self) -> (usize, &'static str) {
        match self {
            Self::ClipImage => (0, "clip_repair_cursor_v1"),
            Self::SemanticText => (1, "text_repair_cursor_v1"),
        }
    }
}

fn scan(
    conn: &Connection,
    kind: DerivedIndexKind,
    window: Option<&str>,
    before: &RepairCursor,
    limit: usize,
    generation: u64,
) -> rusqlite::Result<RepairPage> {
    let mut remaining = limit.clamp(1, PAGE);
    let mut page = RepairPage {
        hashes: Vec::new(),
        ids: Vec::new(),
        sources: HashMap::new(),
        next: None,
        generation,
        kind,
        head_id: None,
        before: before.clone(),
        window: window.map(str::to_owned),
    };
    let (stamp, id) = before.before.clone().unwrap_or_default();
    // Seek the duplicate-timestamp suffix by rowid separately. Comparing
    // (created_at,id) as one tuple can reread the whole tied prefix per page.
    let seeks: &[&str] = match &before.before {
        None => &[""],
        Some((Some(_), _)) if window.is_none() => &[
            "AND s.created_at=?3 AND s.id<?4",
            "AND s.created_at<?3",
            "AND s.created_at IS NULL",
        ],
        Some((Some(_), _)) => &["AND s.created_at=?3 AND s.id<?4", "AND s.created_at<?3"],
        Some((None, _)) => &["AND s.created_at IS NULL AND s.id<?4"],
    };
    let range = if window.is_some() {
        "AND s.created_at>=datetime('now',?2)"
    } else {
        ""
    };
    let (hash, subject) = match kind {
        DerivedIndexKind::ClipImage => ("s.image_hash", "s.image_hash"),
        DerivedIndexKind::SemanticText => ("NULL", "CAST(s.id AS TEXT)"),
    };
    for seek in seeks {
        // Only a missing job needs an OCR lookup. LIMIT counts *every*
        // visited live row, including subjects that already have a vector.
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT s.id,s.created_at,{hash},CASE WHEN NOT EXISTS (
                SELECT 1 FROM derived_index_jobs j WHERE j.index_kind=?1 AND j.subject_key={subject}
             ) AND EXISTS(SELECT 1 FROM ocr_results o WHERE o.screenshot_id=s.id AND o.is_deleted=0)
             THEN COALESCE((SELECT revision FROM screenshot_processing_revisions r WHERE r.screenshot_id=s.id),0) END
             FROM screenshots s INDEXED BY idx_screenshots_deleted_created_at
             WHERE s.is_deleted=0 {range} {seek}
             ORDER BY s.created_at DESC,s.id DESC LIMIT ?5"
        ))?;
        let mut rows = stmt.query(params![kind.as_str(), window, stamp, id, remaining as i64])?;
        while let Some(row) = rows.next()? {
            if let Some(revision) = row.get::<_, Option<i64>>(3)? {
                let id: i64 = row.get(0)?;
                let subject = match kind {
                    DerivedIndexKind::ClipImage => {
                        let hash: String = row.get(2)?;
                        page.hashes.push(hash.clone());
                        hash
                    }
                    DerivedIndexKind::SemanticText => {
                        page.ids.push(id);
                        id.to_string()
                    }
                };
                page.sources.insert(subject, (id, revision));
            }
            remaining -= 1;
            if remaining == 0 {
                page.next = Some(RepairCursor {
                    before: Some((row.get(1)?, row.get(0)?)),
                });
                return Ok(page);
            }
        }
    }
    Ok(page)
}

impl StorageState {
    /// Repair only fills holes. An enqueue, completion or lease that won
    /// the race with OCR decryption must never be overwritten. Use short
    /// transactions so adjacent changes share journal and index pages.
    pub(crate) fn publish_missing_jobs(
        &self,
        page: &RepairPage,
        jobs: &[(&DerivedIndexJobSpec, bool)],
        empty_code: &str,
        empty_reason: &str,
    ) -> Result<(usize, usize), String> {
        let mut queued = 0;
        let mut excluded = 0;
        for group in jobs.chunks(16) {
            let guard = self.get_connection_named("publish_missing_jobs")?;
            let conn = guard.as_ref().ok_or("Database not initialized")?;
            if self.db_generation() != page.generation {
                return Err("index repair dataset changed".into());
            }
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            {
                let mut insert = tx.prepare_cached(
                    "INSERT INTO derived_index_jobs
                    (index_kind,subject_key,status,model_id,model_revision,embedding_version,
                     source_fingerprint,error_code,error)
                    SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9
                    FROM screenshots s LEFT JOIN screenshot_processing_revisions r ON r.screenshot_id=s.id
                    WHERE s.id=?10 AND s.is_deleted=0 AND COALESCE(r.revision,0)=?11
                      AND (?1!='clip_image' OR s.image_hash=?2)
                    ON CONFLICT(index_kind,subject_key) DO NOTHING",
                ).map_err(|e| e.to_string())?;
                for &(spec, has_text) in group {
                    // A malformed imported row must not starve all later pages.
                    if let Err(error) = validate_job_spec(spec) {
                        tracing::debug!("skipping invalid index repair subject: {error}");
                        continue;
                    }
                    let &(id, revision) = page
                        .sources
                        .get(&spec.subject_key)
                        .filter(|_| spec.index_kind == page.kind)
                        .ok_or("subject outside index repair page")?;
                    let changed = insert
                        .execute(params![
                            spec.index_kind.as_str(),
                            spec.subject_key,
                            if has_text { "pending" } else { "discarded" },
                            spec.model_id,
                            spec.model_revision,
                            spec.embedding_version,
                            spec.source_fingerprint,
                            (!has_text).then_some(empty_code),
                            (!has_text).then_some(empty_reason),
                            id,
                            revision
                        ])
                        .map_err(|e| e.to_string())?;
                    if changed == 0 {
                        continue;
                    }
                    if has_text {
                        queued += 1;
                    } else {
                        // A vector without a ledger entry was never visible.
                        tx.execute(
                            "DELETE FROM derived_embeddings WHERE index_kind=?1 AND subject_key=?2",
                            params![spec.index_kind.as_str(), spec.subject_key],
                        )
                        .map_err(|e| e.to_string())?;
                        excluded += 1;
                    }
                }
            }
            tx.commit().map_err(|e| e.to_string())?;
        }
        Ok((queued, excluded))
    }

    /// Manual rebuilds start at the newest row and never move the automatic
    /// cursor. No database lock survives the page or the subsequent decryption.
    pub(crate) fn manual_repair_page(
        &self,
        kind: DerivedIndexKind,
        window: Option<&str>,
        cursor: &RepairCursor,
        limit: usize,
    ) -> Result<RepairPage, String> {
        let guard = self.get_connection_named("manual_index_repair_page")?;
        scan(
            guard.as_ref().ok_or("Database not initialized")?,
            kind,
            window,
            cursor,
            limit,
            self.db_generation(),
        )
        .map_err(|e| e.to_string())
    }

    /// A timer can advance through empty pages without scheduling a model
    /// request or touching the durable scheduler. A page with work is replayed
    /// by the normal authorised scheduler, including after cancellation.
    pub(crate) fn automatic_repair_page(
        &self,
        kind: DerivedIndexKind,
        window: Option<&str>,
        probe: bool,
    ) -> Result<Option<RepairPage>, String> {
        if self.is_database_maintenance_pending()
            || crate::maintenance::is_active()
            || self
                .foreground_db_activity
                .foreground_reads(Duration::from_secs(2))
                != ForegroundReads::Idle
        {
            return Ok(None);
        }
        let (slot, key) = kind.repair_key();
        let guard = if probe {
            let Some(guard) = self.try_get_connection_named("automatic_index_repair_page")? else {
                return Ok(None);
            };
            guard
        } else {
            self.get_connection_named("automatic_index_repair_page")?
        };
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        let generation = self.db_generation();
        let mut states = self.index_repair.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut states[slot];
        if state.generation != Some(generation) {
            let saved = conn
                .query_row(
                    "SELECT value FROM app_metadata WHERE key=?1 AND length(value)<=1024",
                    [key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            *state = RepairState {
                generation: Some(generation),
                checkpoint: saved
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default(),
                ..Default::default()
            };
        }
        if state.checkpoint.window.as_deref() != window {
            state.checkpoint = Checkpoint {
                window: window.map(str::to_owned),
                ..Default::default()
            };
            state.unsaved = 0;
            state.last_probe = None;
            state.last_head = None;
        }
        let due = |last: Option<Instant>, secs| {
            last.is_none_or(|at| at.elapsed() >= Duration::from_secs(secs))
        };
        if probe && !due(state.last_probe, 10) {
            return Ok(None);
        }
        state.last_probe = Some(Instant::now());
        // A failed fresh enqueue should not wait for a large historical scan.
        // Periodically inspect one head page if the capture watermark moved.
        if state.checkpoint.newest_id.is_none() || due(state.last_head, 30) {
            let latest: i64 = conn
                .query_row("SELECT COALESCE(MAX(id),0) FROM screenshots", [], |row| {
                    row.get(0)
                })
                .map_err(|e| e.to_string())?;
            if state.checkpoint.newest_id.is_some_and(|id| latest > id) {
                let mut page = scan(
                    conn,
                    kind,
                    window,
                    &RepairCursor::default(),
                    PAGE,
                    generation,
                )
                .map_err(|e| e.to_string())?;
                page.head_id = Some(latest);
                page.before = state.checkpoint.cursor.clone();
                return Ok(Some(page));
            }
            state.checkpoint.newest_id = Some(latest);
            state.last_head = Some(Instant::now());
        }
        let age = chrono::Utc::now()
            .timestamp()
            .saturating_sub(state.checkpoint.completed);
        if (0..RECHECK).contains(&age) {
            return Ok(None);
        }
        let page = scan(
            conn,
            kind,
            window,
            &state.checkpoint.cursor,
            PAGE,
            generation,
        )
        .map_err(|e| e.to_string())?;
        Ok(Some(page))
    }

    pub(crate) fn probe_index_repair(
        &self,
        kind: DerivedIndexKind,
        window: Option<&str>,
    ) -> Result<bool, String> {
        let Some(page) = self.automatic_repair_page(kind, window, true)? else {
            return Ok(false);
        };
        if page.hashes.is_empty() && page.ids.is_empty() {
            self.finish_repair_page(&page)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Save after work is durable. A crash can repeat up to sixteen small
    /// metadata pages, never skip a candidate or write one checkpoint per image.
    pub(crate) fn finish_repair_page(&self, page: &RepairPage) -> Result<(), String> {
        let (slot, key) = page.kind.repair_key();
        let guard = self.get_connection_named("index_repair_checkpoint")?;
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        let mut states = self.index_repair.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut states[slot];
        if self.db_generation() != page.generation
            || state.generation != Some(page.generation)
            || state.checkpoint.cursor != page.before
            || state.checkpoint.window != page.window
        {
            return Ok(());
        }
        if let Some(id) = page.head_id {
            state.checkpoint.newest_id = Some(id);
            state.last_head = Some(Instant::now());
            return Ok(());
        }
        let next = Checkpoint {
            window: page.window.clone(),
            newest_id: state.checkpoint.newest_id,
            cursor: page.next.clone().unwrap_or_default(),
            completed: if page.next.is_none() {
                chrono::Utc::now().timestamp()
            } else {
                0
            },
        };
        if page.next.is_none() || state.unsaved + 1 >= SAVE_EVERY {
            let value = serde_json::to_string(&next).map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO app_metadata(key,value) VALUES(?1,?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE value IS NOT excluded.value",
                params![key, value],
            ).map_err(|e| e.to_string())?;
            state.unsaved = 0;
        } else {
            state.unsaved += 1;
        }
        state.checkpoint = next;
        Ok(())
    }
}
