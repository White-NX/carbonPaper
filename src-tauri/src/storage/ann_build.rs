//! Resumable ANN input. Stable epoch ranges stream directly to the encrypted
//! sidecar. A changing range can fall back to an independent frozen copy.
use super::{DerivedAnnGeneration, DerivedAnnSnapshotRow, DerivedIndexKind, StorageState};
use crate::task_error::TaskError;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

// Keep at most one secondary graph. Its complete change range (even keys
// deleted since the base) must fit the normal small-index admission limit.
const DELTA_LIMIT: u64 = crate::background_policy::SMALL_ANN_ROWS;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AnnDelta {
    pub base_generation: u64,
    pub base_epoch: u64,
    pub cursor_epoch: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) enum AnnInput {
    // Checkpoints written before streaming used the SQLite scratch table.
    #[default]
    Frozen,
    Snapshot,
    Delta(AnnDelta),
}

fn delta_source(payload: bool) -> String {
    let table = if payload {
        "derived_embeddings_read e"
    } else {
        "derived_embeddings e INDEXED BY idx_derived_embeddings_visibility"
    };
    // CROSS JOIN fixes the small epoch range as the outer loop. The other
    // tables are probed by subject, never scanned from the start per page.
    format!(
        "FROM derived_ann_changes c INDEXED BY idx_derived_ann_changes_epoch
         CROSS JOIN {table}
         CROSS JOIN derived_index_jobs j INDEXED BY idx_derived_jobs_completed_visibility
         WHERE c.index_kind=?1 AND e.subject_key=c.subject_key
           AND j.index_kind=e.index_kind AND j.subject_key=e.subject_key
           AND {}",
        super::derived_index::QUERY_VISIBLE_EMBEDDING_PREDICATE,
    )
}

pub(super) fn delta_page_sql() -> String {
    format!(
        "SELECT c.change_epoch, e.subject_key, e.dimensions,
                cp_unseal(e.vector_f32,'vectors',e.index_kind||':'||e.subject_key)
         {}
           AND (c.change_epoch,c.subject_key) > (?2,?3)
           AND c.change_epoch <= ?4
         ORDER BY c.change_epoch,c.subject_key LIMIT ?5",
        delta_source(true)
    )
}

pub(super) fn input_page_sql(snapshot: bool) -> String {
    // With both cursor bounds, SQLite can choose a range scan of the job
    // primary key for every embedding. The completed-job covering index keeps
    // this join a point lookup, including every visibility contract field.
    let source = super::derived_index::visible_embedding_payload_source(
        "INDEXED BY idx_derived_jobs_completed_visibility",
    );
    let fence = if snapshot {
        "AND NOT EXISTS (SELECT 1 FROM derived_ann_changes c
           WHERE c.index_kind=e.index_kind AND c.subject_key=e.subject_key AND c.change_epoch>?5)"
    } else {
        ""
    };
    format!(
        "SELECT e.subject_key, e.dimensions,
                cp_unseal(e.vector_f32,'vectors',e.index_kind||':'||e.subject_key)
         {source}
           AND e.subject_key > ?2 AND e.subject_key <= ?4 {fence}
         ORDER BY e.subject_key LIMIT ?3"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AnnCheckpointFile {
    pub name: String,
    pub checksum: String,
    pub rows: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AnnBuildCheckpoint {
    #[serde(skip)]
    pub runtime_generation: Option<u64>,
    #[serde(default)]
    pub input: AnnInput,
    pub generation: u64,
    pub dataset_id: String,
    pub encryption_key_id: String,
    pub snapshot_id: String,
    pub model_fingerprint: String,
    pub covered_epoch: u64,
    pub scan_upper: String,
    pub scan_cursor: String,
    pub expected_rows: u64,
    pub frozen_rows: u64,
    pub key_bytes: u64,
    pub phase: String,
    pub materialized_rows: u64,
    pub materialized_key_bytes: u64,
    pub flat_checksum: Option<String>,
    pub graph_bytes: u64,
    pub complete: Option<AnnCheckpointFile>,
    pub previous: Option<AnnCheckpointFile>,
    pub copy_offset: u64,
}

impl AnnBuildCheckpoint {
    pub(crate) fn delta(&self) -> Option<&AnnDelta> {
        match &self.input {
            AnnInput::Delta(delta) => Some(delta),
            _ => None,
        }
    }

    pub(crate) fn flat_name(&self) -> String {
        format!("clip_image-{}.cpdvec", self.generation)
    }
    pub(crate) fn ann_name(&self) -> String {
        format!("clip_image-{}.cpdann", self.generation)
    }
    pub(crate) fn flat_bytes(&self) -> u64 {
        8192 + (self.expected_rows.max(self.frozen_rows) + 1) * 8
            + self.key_bytes
            + self.expected_rows.max(self.frozen_rows)
                * (512 * 4 + carbonpaper_app_bound::payload::OVERHEAD as u64)
    }
    pub(crate) fn small(&self) -> bool {
        self.expected_rows.max(self.frozen_rows) <= crate::background_policy::SMALL_ANN_ROWS
            && self.flat_bytes() <= crate::background_policy::SMALL_ANN_BYTES
            && self.graph_bytes <= crate::background_policy::SMALL_ANN_BYTES
    }
}

fn sql_integer(value: u64) -> Result<i64, TaskError> {
    i64::try_from(value).map_err(|_| "ANN cursor exceeds SQLite range".into())
}

fn current_dataset(conn: &rusqlite::Connection, dataset: &str) -> Result<(), TaskError> {
    let actual: String = conn
        .query_row(
            "SELECT value FROM app_metadata WHERE key='app_bound_dataset_id'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if actual != dataset {
        return Err(TaskError::Paused("ANN_database_changed"));
    }
    Ok(())
}

fn update_state(conn: &rusqlite::Connection, state: &AnnBuildCheckpoint) -> Result<(), TaskError> {
    current_dataset(conn, &state.dataset_id)?;
    let changes = conn.execute("UPDATE ann_build_checkpoints SET state_json=?2 WHERE index_kind='clip_image' AND generation=?1 AND dataset_id=?3",
        params![sql_integer(state.generation)?, serde_json::to_string(state).map_err(|e| e.to_string())?, state.dataset_id]).map_err(|e| e.to_string())?;
    if changes != 1 {
        return Err(TaskError::Paused("ANN_build_was_replaced"));
    }
    Ok(())
}

impl StorageState {
    /// Pin the metadata used by the authenticated flat header. The epoch
    /// index contains the last change per subject. Newer writes can only
    /// remove members from this range, never introduce replacements into it.
    pub(crate) fn plan_ann_delta(
        &self,
        base: &DerivedAnnGeneration,
    ) -> Result<Option<(AnnDelta, u64, u64, u64)>, String> {
        let limit = DELTA_LIMIT.min(base.row_count / 3) as i64;
        self.with_vector_scan_connection("plan_ann_delta", |conn| {
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            let epoch =
                super::derived_index::read_derived_data_epoch(&tx, DerivedIndexKind::ClipImage)?;
            let after = i64::try_from(base.covered_epoch).map_err(|e| e.to_string())?;
            let changes: i64 = tx
                .query_row(
                    "SELECT count(*) FROM (SELECT 1 FROM derived_ann_changes
                 WHERE index_kind='clip_image' AND change_epoch>?1 LIMIT ?2)",
                    params![after, limit + 1],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if changes == 0 || changes > limit || epoch <= after {
                return Ok(None);
            }
            let sql = format!(
                "SELECT count(*), coalesce(sum(length(CAST(e.subject_key AS BLOB))),0),
                        count(*) FILTER(WHERE e.dimensions<>?3 OR e.model_id<>?4
                          OR e.model_revision<>?5 OR e.embedding_version<>?6)
                 {} AND c.change_epoch>?2",
                delta_source(false)
            );
            let (rows, bytes, invalid): (i64, i64, i64) = tx
                .query_row(
                    &sql,
                    params![
                        "clip_image",
                        after,
                        base.dimensions,
                        base.model_id,
                        base.model_revision,
                        base.embedding_version
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(|e| e.to_string())?;
            if rows == 0 || invalid != 0 {
                return Ok(None);
            }
            Ok(Some((
                AnnDelta {
                    base_generation: base.generation,
                    base_epoch: base.covered_epoch,
                    cursor_epoch: after + 1,
                },
                epoch as u64,
                rows as u64,
                bytes as u64,
            )))
        })
    }

    /// Load only keys. A key moved beyond the delta epoch is already
    /// suppressed in both graphs by the exact query tail.
    pub(crate) fn ann_delta_keys(
        &self,
        after: u64,
        through: u64,
    ) -> Result<HashSet<String>, String> {
        self.with_vector_scan_connection("ann_delta_keys", |conn| {
            let mut query = conn.prepare(
                "SELECT subject_key FROM derived_ann_changes INDEXED BY idx_derived_ann_changes_epoch
                 WHERE index_kind='clip_image' AND change_epoch>?1 AND change_epoch<=?2 LIMIT ?3"
            ).map_err(|e| e.to_string())?;
            let keys = query
                .query_map(
                    params![sql_integer(after)?, sql_integer(through)?, DELTA_LIMIT as i64 + 1],
                    |r| r.get::<_, String>(0),
                )
                .map_err(|e| e.to_string())?
                .collect::<rusqlite::Result<HashSet<_>>>()
                .map_err(|e| e.to_string())?;
            if keys.len() as u64 > DELTA_LIMIT {
                return Err("ANN delta exceeds its change limit".into());
            }
            Ok(keys)
        })
    }

    pub(crate) fn stream_ann_page(
        &self,
        next: &mut AnnBuildCheckpoint,
        limit: u32,
    ) -> Result<Vec<DerivedAnnSnapshotRow>, TaskError> {
        self.check_ann_runtime(next)?;
        // Preserve the typed pause on a dataset swap across the read
        // connection's string error boundary.
        let rows = self.with_vector_scan_connection("stream_ann_page", |conn| {
            Ok(read_input_page(conn, next, limit))
        })??;
        if let Some(last) = rows.last() {
            next.scan_cursor.clone_from(&last.subject_key);
        }
        self.check_ann_runtime(next)?;
        Ok(rows)
    }

    pub(crate) fn check_ann_runtime(&self, state: &AnnBuildCheckpoint) -> Result<(), TaskError> {
        if state
            .runtime_generation
            .is_some_and(|generation| generation != self.db_generation())
        {
            return Err(TaskError::Paused("ANN_database_generation_changed"));
        }
        Ok(())
    }
    pub(crate) fn cleanup_ann_inputs(&self, state: &AnnBuildCheckpoint) -> Result<bool, TaskError> {
        let guard = self.get_connection_named("cleanup_ann_inputs")?;
        self.check_ann_runtime(state)?;
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        current_dataset(conn, &state.dataset_id)?;
        let deleted = conn.execute("DELETE FROM ann_build_inputs WHERE rowid IN (SELECT rowid FROM ann_build_inputs LIMIT 256)", []).map_err(|e| e.to_string())?;
        Ok(deleted > 0)
    }
    pub(crate) fn ann_build_checkpoint(&self) -> Result<Option<AnnBuildCheckpoint>, TaskError> {
        let guard = self.get_connection_named("ann_build_checkpoint")?;
        let json: Option<String> = guard
            .as_ref()
            .ok_or("Database not initialized")?
            .query_row(
                "SELECT state_json FROM ann_build_checkpoints WHERE index_kind='clip_image'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        json.map(|s| {
            serde_json::from_str(&s).map_err(|e| {
                TaskError::InvalidCheckpoint(format!("invalid ANN checkpoint metadata: {e}"))
            })
        })
        .transpose()
    }

    pub(crate) fn begin_ann_build(&self, state: &mut AnnBuildCheckpoint) -> Result<(), TaskError> {
        let guard = self.get_connection_named("begin_ann_build")?;
        self.check_ann_runtime(state)?;
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        current_dataset(&tx, &state.dataset_id)?;
        // Fixed keyset bound: new keys beyond it belong to the ANN change tail.
        if state.delta().is_none() {
            state.scan_upper = tx.query_row("SELECT COALESCE(MAX(subject_key),'') FROM derived_embeddings WHERE index_kind='clip_image'", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        }
        tx.execute("INSERT INTO ann_build_checkpoints(index_kind,generation,dataset_id,state_json) VALUES('clip_image',?1,?2,?3)
            ON CONFLICT(index_kind) DO UPDATE SET generation=excluded.generation,dataset_id=excluded.dataset_id,state_json=excluded.state_json",
            params![sql_integer(state.generation)?, state.dataset_id, serde_json::to_string(state).map_err(|e| e.to_string())?]).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| TaskError::from(e.to_string()))
    }

    pub(crate) fn save_ann_build_checkpoint(
        &self,
        state: &AnnBuildCheckpoint,
    ) -> Result<(), TaskError> {
        let guard = self.get_connection_named("save_ann_build_checkpoint")?;
        self.check_ann_runtime(state)?;
        update_state(guard.as_ref().ok_or("Database not initialized")?, state)
    }

    pub(crate) fn freeze_ann_page(
        &self,
        state: &mut AnnBuildCheckpoint,
        limit: u32,
    ) -> Result<(), TaskError> {
        let guard = self.get_connection_named("freeze_ann_page")?;
        self.check_ann_runtime(state)?;
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let page = read_input_page(&tx, state, limit)?;
        let mut next = state.clone();
        if page.is_empty() {
            next.phase = "materialize".into();
        }
        for row in page {
            if row.dimensions != 512 || row.vector_f32.len() != 2048 {
                return Err("ANN frozen input contract mismatch".into());
            }
            let encrypted = self.protected.seal(
                "vectors",
                &format!("clip_image:{}", row.subject_key),
                &row.vector_f32,
            )?;
            tx.execute("INSERT INTO ann_build_inputs(generation,ordinal,subject_key,vector_f32) VALUES(?1,?2,?3,?4)",
                params![sql_integer(next.generation)?, sql_integer(next.frozen_rows)?, row.subject_key, encrypted]).map_err(|e| e.to_string())?;
            next.frozen_rows += 1;
            next.key_bytes += row.subject_key.len() as u64;
            next.scan_cursor = row.subject_key;
        }
        update_state(&tx, &next)?;
        tx.commit().map_err(|e| e.to_string())?;
        *state = next;
        Ok(())
    }

    pub(crate) fn frozen_ann_page(
        &self,
        state: &AnnBuildCheckpoint,
        after: u64,
        limit: u32,
    ) -> Result<Vec<DerivedAnnSnapshotRow>, TaskError> {
        let guard = self.get_connection_named("frozen_ann_page")?;
        self.check_ann_runtime(state)?;
        let conn = guard.as_ref().ok_or("Database not initialized")?;
        current_dataset(conn, &state.dataset_id)?;
        let mut stmt = conn.prepare("SELECT subject_key,cp_unseal(vector_f32,'vectors','clip_image:'||subject_key) FROM ann_build_inputs WHERE generation=?1 AND ordinal>=?2 ORDER BY ordinal LIMIT ?3").map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(
                params![sql_integer(state.generation)?, sql_integer(after)?, limit],
                |r| {
                    Ok(DerivedAnnSnapshotRow {
                        subject_key: r.get(0)?,
                        dimensions: 512,
                        vector_f32: r.get(1)?,
                    })
                },
            )
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| TaskError::from(e.to_string()))
    }
}

fn read_input_page(
    conn: &rusqlite::Connection,
    state: &mut AnnBuildCheckpoint,
    limit: u32,
) -> Result<Vec<DerivedAnnSnapshotRow>, TaskError> {
    current_dataset(conn, &state.dataset_id)?;
    let epoch = sql_integer(state.covered_epoch)?;
    if let AnnInput::Delta(delta) = &mut state.input {
        let after = delta.cursor_epoch;
        let mut stmt = conn.prepare(&delta_page_sql()).map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(params![
                "clip_image",
                after,
                state.scan_cursor,
                epoch,
                limit
            ])
            .map_err(|e| e.to_string())?;
        let mut page = Vec::new();
        let mut cursor = after;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            cursor = row.get(0).map_err(|e| e.to_string())?;
            page.push(decode_input_row(row, 1).map_err(|e| e.to_string())?);
        }
        delta.cursor_epoch = cursor;
        return Ok(page);
    }
    let snapshot = matches!(state.input, AnnInput::Snapshot);
    let sql = input_page_sql(snapshot);
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let args = params![
        "clip_image",
        state.scan_cursor,
        limit,
        state.scan_upper,
        epoch
    ];
    let args = &args[..stmt.parameter_count()];
    let rows = stmt
        .query_map(args, |r| decode_input_row(r, 0))
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| TaskError::from(e.to_string()))
}

fn decode_input_row(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<DerivedAnnSnapshotRow> {
    Ok(DerivedAnnSnapshotRow {
        subject_key: row.get(offset)?,
        dimensions: row.get(offset + 1)?,
        vector_f32: row.get(offset + 2)?,
    })
}
