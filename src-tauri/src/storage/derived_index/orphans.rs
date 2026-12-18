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
pub(in crate::storage) struct ClipOrphanReconciliation {
    generation: u64,
    next_run: Option<Instant>,
    jobs: Cursor,
    embeddings: Cursor,
}

fn scan_page(
    conn: &Connection,
    table: &str,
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
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT t.subject_key, NOT EXISTS (
                SELECT 1 FROM screenshots s
                WHERE s.image_hash = t.subject_key AND s.is_deleted = 0
             )
             FROM {table} t
             WHERE t.index_kind = 'clip_image' AND t.subject_key {comparison} ?1
             ORDER BY t.subject_key LIMIT ?2"
        ))
        .map_err(|error| format!("Failed to prepare orphaned CLIP page: {error}"))?;
    let mut rows = stmt
        .query(params![bound, limit])
        .map_err(|error| format!("Failed to query orphaned CLIP page: {error}"))?;
    for visited in 1..=limit {
        let Some(row) = rows
            .next()
            .map_err(|error| format!("Failed to read orphaned CLIP page: {error}"))?
        else {
            *cursor = Cursor::Done;
            break;
        };
        let decode = |error| format!("Failed to decode orphaned CLIP subject: {error}");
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
        let mut cursor = self
            .clip_orphan_reconciliation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if cursor.generation == self.db_generation()
            && cursor.next_run.is_some_and(|next| Instant::now() < next)
        {
            return Ok((0, false));
        }
        let mut guard = self.get_connection_named("reap_orphaned_clip_image_batch")?;
        let generation = self.db_generation();
        let mut next = if cursor.generation == generation {
            cursor.clone()
        } else {
            ClipOrphanReconciliation {
                generation,
                ..ClipOrphanReconciliation::default()
            }
        };
        let conn = guard.as_mut().ok_or("Database not initialized")?;
        let tx = conn
            .transaction()
            .map_err(|error| format!("Failed to start orphaned CLIP cleanup: {error}"))?;
        let limit = limit.clamp(1, 256);
        let mut orphans = HashSet::new();
        scan_page(
            &tx,
            "derived_index_jobs",
            &mut next.jobs,
            limit,
            &mut orphans,
        )?;
        scan_page(
            &tx,
            "derived_embeddings",
            &mut next.embeddings,
            limit,
            &mut orphans,
        )?;
        let kind = DerivedIndexKind::ClipImage;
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
            .map_err(|error| format!("Failed to commit orphaned CLIP cleanup: {error}"))?;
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
            next = ClipOrphanReconciliation {
                generation,
                next_run: Some(Instant::now() + RECHECK_INTERVAL),
                ..ClipOrphanReconciliation::default()
            };
        }
        *cursor = next;
        Ok((removed, has_more))
    }
}
