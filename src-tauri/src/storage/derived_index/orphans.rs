use super::{delete_derived_subject_rows, read_derived_data_epoch, DerivedIndexKind, StorageState};
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const RECHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Default)]
enum Cursor {
    #[default]
    Start,
    After(String),
    Done,
}

#[derive(Clone, Default)]
pub(in crate::storage) struct DerivedSweep {
    generation: u64,
    next_run: Option<Instant>,
    jobs: Cursor,
    embeddings: Cursor,
}

fn scan_page(
    conn: &Connection,
    table: &str,
    kind: DerivedIndexKind,
    cursor: &mut Cursor,
    limit: u32,
    orphans: &mut HashSet<String>,
) -> Result<(), String> {
    let (comparison, bound) = match cursor {
        Cursor::Start => (">=", ""),
        Cursor::After(last) => (">", last.as_str()),
        Cursor::Done => return Ok(()),
    };
    // Apply the limit to visited keys, including live subjects. Both tables'
    // primary-key indexes cover this walk without loading the vector BLOBs.
    let live = match kind {
        DerivedIndexKind::ClipImage => "s.image_hash=t.subject_key",
        DerivedIndexKind::SemanticText => {
            "s.id=CAST(t.subject_key AS INTEGER)
            AND (s.created_at IS NULL OR s.created_at>=datetime('now',?4))"
        }
    };
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT t.subject_key, NOT EXISTS (
                SELECT 1 FROM screenshots s
                WHERE {live} AND s.is_deleted = 0
             )
             FROM {table} t
             WHERE t.index_kind = ?3 AND t.subject_key {comparison} ?1
             ORDER BY t.subject_key LIMIT ?2"
        ))
        .map_err(|error| format!("Failed to prepare expired index page: {error}"))?;
    let args = params![
        bound,
        limit,
        kind.as_str(),
        crate::minilm_index::SEMANTIC_TEXT_RETENTION
    ];
    let count = stmt.parameter_count();
    let mut rows = stmt
        .query(&args[..count])
        .map_err(|error| format!("Failed to query expired index page: {error}"))?;
    for visited in 1..=limit {
        let Some(row) = rows
            .next()
            .map_err(|error| format!("Failed to read expired index page: {error}"))?
        else {
            *cursor = Cursor::Done;
            break;
        };
        let decode = |error| format!("Failed to decode expired index subject: {error}");
        let orphaned = row.get::<_, bool>(1).map_err(decode)?;
        if orphaned || visited == limit {
            let subject: String = row.get(0).map_err(decode)?;
            if visited == limit {
                *cursor = Cursor::After(subject.clone());
            }
            if orphaned {
                orphans.insert(subject);
            }
        }
    }
    Ok(())
}

impl StorageState {
    /// The ordinary screenshot lifecycle removes CLIP subjects in its own
    /// transaction. Page through both tables for legacy or interrupted imports.
    /// Returns the subjects removed and whether this sweep has more keys.
    pub(crate) fn reap_orphaned_clip_image_batch(
        &self,
        limit: u32,
    ) -> Result<(usize, bool), String> {
        self.reap_derived_batch(DerivedIndexKind::ClipImage, limit)
    }

    pub(crate) fn reap_derived_batch(
        &self,
        kind: DerivedIndexKind,
        limit: u32,
    ) -> Result<(usize, bool), String> {
        let sweep = match kind {
            DerivedIndexKind::ClipImage => &self.clip_orphan_reconciliation,
            DerivedIndexKind::SemanticText => &self.text_expiry,
        };
        let mut cursor = sweep.lock().unwrap_or_else(|error| error.into_inner());
        if cursor.generation == self.db_generation()
            && cursor.next_run.is_some_and(|next| Instant::now() < next)
        {
            return Ok((0, false));
        }
        let mut guard = self.get_connection_named("reap_derived_batch")?;
        let generation = self.db_generation();
        let mut next = if cursor.generation == generation {
            cursor.clone()
        } else {
            DerivedSweep {
                generation,
                ..DerivedSweep::default()
            }
        };
        let conn = guard.as_mut().ok_or("Database not initialized")?;
        let tx = conn
            .transaction()
            .map_err(|error| format!("Failed to start expired index cleanup: {error}"))?;
        let limit = limit.clamp(1, 256);
        let mut orphans = HashSet::new();
        scan_page(
            &tx,
            "derived_index_jobs",
            kind,
            &mut next.jobs,
            limit,
            &mut orphans,
        )?;
        scan_page(
            &tx,
            "derived_embeddings",
            kind,
            &mut next.embeddings,
            limit,
            &mut orphans,
        )?;
        let mut removed = 0;
        let epochs = if orphans.is_empty() {
            None
        } else {
            // Check and delete in the same transaction, while new captures
            // cannot make a candidate live between the two operations.
            let before = read_derived_data_epoch(&tx, kind)?;
            for subject in &orphans {
                removed += usize::from(delete_derived_subject_rows(&tx, kind, subject)?);
            }
            Some((before, read_derived_data_epoch(&tx, kind)?))
        };
        tx.commit()
            .map_err(|error| format!("Failed to commit expired index cleanup: {error}"))?;
        if let Some((before, after)) = epochs {
            self.note_semantic_cache_removals(
                kind,
                orphans.iter().map(String::as_str),
                before,
                after,
            );
        }
        let has_more =
            !matches!(next.jobs, Cursor::Done) || !matches!(next.embeddings, Cursor::Done);
        if !has_more {
            next = DerivedSweep {
                generation,
                next_run: Some(Instant::now() + RECHECK_INTERVAL),
                ..DerivedSweep::default()
            };
        }
        *cursor = next;
        Ok((removed, has_more))
    }
}
