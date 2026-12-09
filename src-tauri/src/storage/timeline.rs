//! Bounded timeline reads: only the labels, icons and timestamps rendered by the UI.
use super::{wire_time, StorageState};
use crate::credential_manager::{
    decrypt_row_key_with_cng_measured, decrypt_with_master_key, CredentialError,
    RowKeyDecryptTimings,
};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use std::ops::{Deref, Range};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(crate) const CANCELLED: &str = "TIMELINE_CANCELLED";

#[derive(Debug, Serialize)]
pub struct TimelineRecord {
    pub id: i64,
    pub image_path: String,
    pub timestamp: Option<i64>,
    pub created_at: String,
    pub window_title: Option<String>,
    pub process_name: Option<String>,
    pub process_icon: Option<String>,
    pub process_path: Option<String>,
    pub category: Option<String>,
}

/// Compact [screenshot ID, Unix milliseconds] pairs, ordered by time and ID.
/// Unlike display records this index is unsampled and contains no ciphertext.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct TimelineIndexEntry(pub i64, pub i64);

struct RawTimelineRow {
    id: i64,
    image_path: String,
    created_at: String,
    timestamp: Option<i64>,
    window_title: Option<String>,
    process_name: Option<String>,
    metadata: Option<String>,
    title_enc: Option<Vec<u8>>,
    process_enc: Option<Vec<u8>>,
    metadata_enc: Option<Vec<u8>>,
    key_enc: Option<Vec<u8>>,
    icon_id: Option<i64>,
    shared_icon_enc: Option<Vec<u8>>,
    shared_icon_key: Option<Vec<u8>>,
    category: Option<String>,
}

#[derive(Default)]
struct Timings {
    read_open: Duration,
    count: Duration,
    sql: Duration,
    sql_vm_steps: i32,
    hydration: Duration,
    cng: RowKeyDecryptTimings,
    rows: usize,
    processed: usize,
    icon_cache_hits: usize,
}

impl StorageState {
    pub fn get_timeline_records(
        &self,
        start_ts: f64,
        end_ts: f64,
        limit: i64,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Vec<TimelineRecord>, String> {
        self.load_timeline_records(cancelled, "details", |conn, check, timings| {
            read_rows(conn, start_ts, end_ts, limit, check, timings)
        })
    }

    pub fn get_timeline_headers(
        &self,
        start_ts: f64,
        end_ts: f64,
        limit: i64,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Vec<TimelineRecord>, String> {
        self.load_timeline_records(cancelled, "headers", |conn, check, timings| {
            read_rows_with_details(conn, start_ts, end_ts, limit, false, check, timings)
        })
    }

    pub fn get_timeline_overview_headers(
        &self,
        range_ms: Range<f64>,
        bucket_ms: i64,
        limit: i64,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Vec<TimelineRecord>, String> {
        self.load_timeline_records(cancelled, "overview_headers", |conn, check, timings| {
            read_overview_headers(conn, range_ms, bucket_ms, limit, check, timings)
        })
    }

    pub fn get_timeline_details(
        &self,
        ids: &[i64],
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Vec<TimelineRecord>, String> {
        self.load_timeline_records(cancelled, "detail_ids", |conn, check, timings| {
            read_rows_by_ids(conn, ids, check, timings)
        })
    }

    pub fn get_timeline_nearest(
        &self,
        time_ms: f64,
        max_distance_ms: Option<f64>,
        at_or_before: bool,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Vec<TimelineRecord>, String> {
        self.load_timeline_records(cancelled, "nearest", |conn, check, timings| {
            read_nearest_rows(conn, time_ms, max_distance_ms, at_or_before, check, timings)
        })
    }

    pub fn get_timeline_index(
        &self,
        start_ms: f64,
        end_ms: f64,
        sample_bucket_ms: Option<i64>,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Vec<TimelineIndexEntry>, String> {
        let session = self.credential_state.session_marker();
        self.read_timeline_range("get_timeline_index", cancelled, session, |conn, check| {
            read_index_rows(conn, start_ms, end_ms, sample_bucket_ms, check)
        })
    }

    pub(super) fn check_timeline_read(
        &self,
        cancelled: &AtomicBool,
        session: Option<Instant>,
    ) -> Result<(), String> {
        if cancelled.load(Ordering::Acquire) {
            Err(CANCELLED.to_owned())
        } else if !self.credential_state.is_session_valid()
            || self.credential_state.silent_read_auth_required()
            || self.credential_state.session_marker() != session
        {
            Err("AUTH_REQUIRED".to_owned())
        } else {
            Ok(())
        }
    }

    pub(super) fn read_timeline_range<T>(
        &self,
        purpose: &'static str,
        cancelled: &Arc<AtomicBool>,
        session: Option<Instant>,
        read: impl FnOnce(&Connection, &dyn Fn() -> Result<(), String>) -> Result<T, String>,
    ) -> Result<T, String> {
        let check = || self.check_timeline_read(cancelled, session);
        check()?;
        let mut conn = self.open_read_connection_named(purpose)?;
        check()?;
        let stop = Arc::clone(cancelled);
        let credentials = Arc::clone(&self.credential_state);
        let cancellation = SqlCancellation::install(&mut conn, move || {
            stop.load(Ordering::Acquire)
                || !credentials.is_session_valid()
                || credentials.silent_read_auth_required()
                || credentials.session_marker() != session
        })?;
        // Boundary seeks and range rows must come from the same snapshot.
        let transaction = cancellation
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let result = read(&transaction, &check);
        check()?;
        let rows = result?;
        transaction.commit().map_err(|error| error.to_string())?;
        check()?;
        Ok(rows)
    }

    fn load_timeline_records(
        &self,
        cancelled: &Arc<AtomicBool>,
        purpose: &'static str,
        read: impl FnOnce(
            &Connection,
            &dyn Fn() -> Result<(), String>,
            &mut Timings,
        ) -> Result<Vec<RawTimelineRow>, String>,
    ) -> Result<Vec<TimelineRecord>, String> {
        let started = Instant::now();
        let mut timings = Timings::default();
        let admitted_session = self.credential_state.session_marker();
        let check = || self.check_timeline_read(cancelled, admitted_session);
        let result = (|| {
            check()?;
            let raw = {
                let opening = Instant::now();
                let mut conn = self.open_read_connection_named("get_timeline_records")?;
                timings.read_open = opening.elapsed();
                check()?;
                let stop = Arc::clone(cancelled);
                let credentials = Arc::clone(&self.credential_state);
                let cancellation = SqlCancellation::install(&mut conn, move || {
                    stop.load(Ordering::Acquire)
                        || !credentials.is_session_valid()
                        || credentials.silent_read_auth_required()
                        || credentials.session_marker() != admitted_session
                })?;
                let result = read(&cancellation, &check, &mut timings);
                // SQLite reports SQLITE_INTERRUPT; preserve the public cancel
                // or auth error instead of exposing a generic database failure.
                check()?;
                result?
            };
            timings.rows = raw.len();
            // No DB guard, native handle or decrypted key is retained by the
            // request cache. Every row and the final response recheck UI auth.
            let hydrating = Instant::now();
            let result = hydrate(
                raw,
                &check,
                &mut |ciphertext, cng| {
                    let key = match decrypt_row_key_with_cng_measured(
                        &self.credential_state,
                        ciphertext,
                        cng,
                        &|| {
                            cancelled.load(Ordering::Acquire)
                                || !self.credential_state.is_session_valid()
                                || self.credential_state.session_marker() != admitted_session
                        },
                    ) {
                        Ok(key) => key.map(Zeroizing::new),
                        Err(CredentialError::AuthRequired) => return Err("AUTH_REQUIRED".into()),
                        // Match the full screenshot reader's legacy fallback
                        // for an unreadable row, while never swallowing auth.
                        Err(_) => None,
                    };
                    check()?;
                    Ok(key)
                },
                &mut timings,
            );
            timings.hydration = hydrating.elapsed();
            result
        })();
        let total = started.elapsed();
        let assembly = timings
            .hydration
            .saturating_sub(timings.cng.lock_wait + timings.cng.decrypt);
        // Aggregate values only: no row ids, titles, links, ciphertext or keys.
        let status = match &result {
            Ok(_) => "complete",
            Err(error) if error == CANCELLED => "cancelled",
            Err(_) => "error",
        };
        macro_rules! report {
            ($level:ident) => {
                tracing::$level!(status, purpose, rows = timings.rows, processed = timings.processed,
                    cng_calls = timings.cng.calls, icon_cache_hits = timings.icon_cache_hits,
                    read_open = ?timings.read_open, count = ?timings.count, sql = ?timings.sql,
                    sql_vm_steps = timings.sql_vm_steps,
                    cng_wait = ?timings.cng.lock_wait, cng_decrypt = ?timings.cng.decrypt,
                    ?assembly, ?total, "[DIAG:DB] get_timeline_records timing");
            }
        }
        if total >= Duration::from_secs(1) {
            report!(warn);
        } else {
            report!(debug);
        }
        result
    }
}

/// The callback also runs inside sqlite3_step, before the first grouped/sorted
/// row is returned. Removing it on every exit prevents poisoning later reads.
struct SqlCancellation<'a>(&'a mut Connection);

impl<'a> SqlCancellation<'a> {
    fn install(
        conn: &'a mut Connection,
        stop: impl FnMut() -> bool + Send + 'static,
    ) -> Result<Self, String> {
        conn.progress_handler(1000, Some(stop))
            .map_err(|error| error.to_string())?;
        Ok(Self(conn))
    }
}

impl Deref for SqlCancellation<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl Drop for SqlCancellation<'_> {
    fn drop(&mut self) {
        let _ = self.0.progress_handler(0, None::<fn() -> bool>);
    }
}

fn timeline_rows_sql(bucket: Option<i64>) -> String {
    timeline_rows_sql_with_details(bucket, true)
}

fn timeline_projection(include_details: bool) -> &'static str {
    if include_details {
        "s.id, s.image_path, s.created_at,
         CAST(strftime('%s', s.created_at) AS INTEGER), s.window_title, cp_process(s.process_name),
         s.metadata, s.window_title_enc, s.process_name_enc, s.metadata_enc,
         s.content_key_encrypted, COALESCE(s.process_icon_id, s.page_icon_id),
         pi.icon_enc, pi.icon_key_encrypted, s.category"
    } else {
        // Do not fetch ciphertext or large metadata blobs just to draw frame positions.
        "s.id, s.image_path, s.created_at,
         CAST(strftime('%s', s.created_at) AS INTEGER), NULL, NULL, NULL,
         NULL, NULL, NULL, NULL, NULL, NULL, NULL, s.category"
    }
}

fn timeline_rows_sql_with_details(bucket: Option<i64>, include_details: bool) -> String {
    let selection = match bucket {
        Some(bucket) => format!(
            "SELECT MIN(id) AS picked_id FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
             WHERE is_deleted = 0 AND created_at BETWEEN ?1 AND ?2
             GROUP BY CAST(strftime('%s', created_at) AS INTEGER) / {bucket}"
        ),
        None => "SELECT id AS picked_id FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
                 WHERE is_deleted = 0 AND created_at BETWEEN ?1 AND ?2
                 ORDER BY created_at ASC, id ASC LIMIT ?3"
            .into(),
    };
    // Materialize the small ID set exactly once, then force it to drive primary
    // key hydration. Repeating the time predicate on s lets an unanalyzed DB
    // reverse the join and restart the GROUP BY coroutine for every screenshot.
    let projection = timeline_projection(include_details);
    let icon_join = if include_details {
        "LEFT JOIN page_icons pi ON pi.id = COALESCE(s.process_icon_id, s.page_icon_id)"
    } else {
        ""
    };
    format!(
        "WITH picks AS MATERIALIZED ({selection})
         SELECT {projection}
        FROM picks CROSS JOIN screenshots s ON s.id = picks.picked_id
         {icon_join}
        ORDER BY s.created_at ASC, s.id ASC LIMIT ?3"
    )
}

fn read_overview_headers(
    conn: &Connection,
    range_ms: Range<f64>,
    bucket_ms: i64,
    limit: i64,
    check: &dyn Fn() -> Result<(), String>,
    timings: &mut Timings,
) -> Result<Vec<RawTimelineRow>, String> {
    if bucket_ms <= 0 || bucket_ms % 1000 != 0 {
        return Err("Invalid timeline sample bucket".into());
    }
    let timestamp_seconds = |ms: f64| {
        if !ms.is_finite() || ms % bucket_ms as f64 != 0.0 {
            return Err("Unaligned timeline sample range".to_owned());
        }
        DateTime::<Utc>::from_timestamp_millis(ms as i64)
            .map(|date| date.timestamp())
            .ok_or_else(|| "Invalid timeline timestamp".to_owned())
    };
    let start = timestamp_seconds(range_ms.start)?;
    let end = timestamp_seconds(range_ms.end)?;
    let bucket = bucket_ms / 1000;
    if end <= start || (end - start) / bucket > limit.clamp(1, 500) {
        return Err("Invalid timeline sample range".into());
    }
    check()?;
    // One covering-index seek per bucket, even across years of dense history.
    let sql = format!(
        "WITH RECURSIVE buckets(bucket_start) AS (
             VALUES(?1)
             UNION ALL SELECT bucket_start + ?3 FROM buckets WHERE bucket_start + ?3 < ?2
         )
         SELECT {} FROM buckets CROSS JOIN screenshots s ON s.id = (
             SELECT id FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
             WHERE is_deleted = 0
               AND created_at >= datetime(bucket_start, 'unixepoch')
               AND created_at < datetime(bucket_start + ?3, 'unixepoch')
             ORDER BY created_at, id LIMIT 1
         )
         ORDER BY s.created_at, s.id",
        timeline_projection(false),
    );
    let started = Instant::now();
    let mut statement = conn.prepare(&sql).map_err(|error| error.to_string())?;
    let result = statement
        .query_map(params![start, end, bucket], RawTimelineRow::from_row)
        .map_err(|error| error.to_string())?
        .map(|row| {
            check()?;
            row.map_err(|error| error.to_string())
        })
        .collect();
    timings.sql = started.elapsed();
    timings.sql_vm_steps = statement.get_status(rusqlite::StatementStatus::VmStep);
    result
}

fn read_rows(
    conn: &Connection,
    start_ts: f64,
    end_ts: f64,
    limit: i64,
    check: &dyn Fn() -> Result<(), String>,
    timings: &mut Timings,
) -> Result<Vec<RawTimelineRow>, String> {
    read_rows_with_details(conn, start_ts, end_ts, limit, true, check, timings)
}

fn read_rows_with_details(
    conn: &Connection,
    start_ts: f64,
    end_ts: f64,
    limit: i64,
    include_details: bool,
    check: &dyn Fn() -> Result<(), String>,
    timings: &mut Timings,
) -> Result<Vec<RawTimelineRow>, String> {
    if !start_ts.is_finite() || !end_ts.is_finite() || start_ts > end_ts {
        return Err("Invalid timeline range".into());
    }
    let format = |ts: f64| {
        DateTime::<Utc>::from_timestamp(ts as i64, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
            .ok_or_else(|| "Invalid timeline timestamp".to_owned())
    };
    let start = format(start_ts)?;
    let end = format(end_ts)?;
    let limit = limit.clamp(1, 500);
    let counting = Instant::now();
    // Only distinguish <= limit from > limit. Stop the covering-index scan
    // after limit + 1 rather than counting an entire year of history.
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM (SELECT 1 FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
         WHERE is_deleted = 0 AND created_at BETWEEN ?1 AND ?2 LIMIT ?3)",
            params![start, end, limit + 1],
            |row| row.get(0),
        )
        .map_err(|e| format!("Timeline count failed: {e}"))?;
    timings.count = counting.elapsed();
    check()?;
    let bucket = if total > limit {
        Some(StorageState::snap_bucket_seconds(
            (end_ts - start_ts).max(1.0) / limit as f64,
        ))
    } else {
        None
    };
    let sql = if include_details {
        timeline_rows_sql(bucket)
    } else {
        timeline_rows_sql_with_details(bucket, false)
    };
    let querying = Instant::now();
    let result = (|| {
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let result = (|| {
            let rows = stmt
                .query_map(params![start, end, limit], RawTimelineRow::from_row)
                .map_err(|e| e.to_string())?;
            let mut result = Vec::new();
            for row in rows {
                check()?;
                result.push(row.map_err(|e| e.to_string())?);
            }
            Ok(result)
        })();
        timings.sql_vm_steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
        result
    })();
    timings.sql = querying.elapsed();
    result
}

impl RawTimelineRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            image_path: row.get(1)?,
            created_at: row.get(2)?,
            timestamp: row.get(3)?,
            window_title: row.get(4)?,
            process_name: row.get(5)?,
            metadata: row.get(6)?,
            title_enc: row.get(7)?,
            process_enc: row.get(8)?,
            metadata_enc: row.get(9)?,
            key_enc: row.get(10)?,
            icon_id: row.get(11)?,
            shared_icon_enc: row.get(12)?,
            shared_icon_key: row.get(13)?,
            category: row.get(14)?,
        })
    }
}

fn read_rows_by_ids(
    conn: &Connection,
    ids: &[i64],
    check: &dyn Fn() -> Result<(), String>,
    timings: &mut Timings,
) -> Result<Vec<RawTimelineRow>, String> {
    if ids.len() > 500 {
        return Err("Too many timeline detail IDs".into());
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    check()?;
    let started = Instant::now();
    // Force rowid seeks for this bounded ID list, including before ANALYZE.
    let sql = format!(
        "SELECT {} FROM screenshots s NOT INDEXED
         LEFT JOIN page_icons pi ON pi.id = COALESCE(s.process_icon_id, s.page_icon_id)
         WHERE s.is_deleted = 0 AND s.id IN ({}) ORDER BY s.created_at, s.id",
        timeline_projection(true),
        vec!["?"; ids.len()].join(",")
    );
    let mut statement = conn.prepare(&sql).map_err(|error| error.to_string())?;
    let result = statement
        .query_map(rusqlite::params_from_iter(ids), RawTimelineRow::from_row)
        .map_err(|error| error.to_string())?
        .map(|row| {
            check()?;
            row.map_err(|error| error.to_string())
        })
        .collect();
    timings.sql = started.elapsed();
    timings.sql_vm_steps = statement.get_status(rusqlite::StatementStatus::VmStep);
    result
}

// Covering-index seeks keep hover/click selection independent of the
// sampled display data and of the number of screenshots in the database.
const NEAREST_BEFORE_SQL: &str = "SELECT id, CAST(strftime('%s', created_at) AS INTEGER)
    FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
    WHERE is_deleted = 0 AND created_at <= ?1
    ORDER BY created_at DESC, id DESC LIMIT 1";
const NEAREST_AFTER_SQL: &str = "SELECT id, CAST(strftime('%s', created_at) AS INTEGER)
    FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
    WHERE is_deleted = 0 AND created_at > ?1
    ORDER BY created_at ASC, id ASC LIMIT 1";

const INDEX_RANGE_SQL: &str = "SELECT id, CAST(strftime('%s', created_at) AS INTEGER) * 1000
    FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
    WHERE is_deleted = 0 AND created_at BETWEEN ?1 AND ?2
    ORDER BY created_at ASC, id ASC";

const INDEX_NEXT_SAMPLE_SQL: &str = "SELECT id, CAST(strftime('%s', created_at) AS INTEGER) * 1000
    FROM screenshots INDEXED BY idx_screenshots_deleted_created_at
    WHERE is_deleted = 0 AND created_at BETWEEN datetime(?1, 'unixepoch') AND ?2
    ORDER BY created_at ASC, id ASC LIMIT 1";
const MAX_INDEX_BUCKETS: i64 = 2046;

fn read_index_sample_rows(
    conn: &Connection,
    start: i64,
    end: i64,
    end_text: &str,
    bucket: i64,
    check: &dyn Fn() -> Result<(), String>,
    entries: &mut Vec<TimelineIndexEntry>,
) -> Result<(), String> {
    let mut statement = conn
        .prepare(INDEX_NEXT_SAMPLE_SQL)
        .map_err(|error| error.to_string())?;
    let mut pivot = start;
    // Seek directly past the selected capture's bucket. Empty buckets and the
    // remaining captures in occupied buckets need no scan or row-key unwrap.
    while pivot <= end {
        check()?;
        let entry = statement
            .query_row(params![pivot, end_text], |row| {
                Ok(TimelineIndexEntry(row.get(0)?, row.get(1)?))
            })
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(entry) = entry else { break };
        let next = ((entry.1 / 1000).div_euclid(bucket) + 1) * bucket;
        if next <= pivot {
            return Err("Invalid timeline sample timestamp".into());
        }
        pivot = next;
        entries.push(entry);
    }
    Ok(())
}

fn read_index_rows(
    conn: &Connection,
    start_ms: f64,
    end_ms: f64,
    sample_bucket_ms: Option<i64>,
    check: &dyn Fn() -> Result<(), String>,
) -> Result<Vec<TimelineIndexEntry>, String> {
    if !start_ms.is_finite() || !end_ms.is_finite() || start_ms >= end_ms {
        return Err("Invalid timeline index range".into());
    }
    let utc = |time: f64| {
        DateTime::<Utc>::from_timestamp_millis(time.floor() as i64)
            .ok_or_else(|| "Invalid timeline timestamp".to_owned())
    };
    let start_time = utc(start_ms)?;
    let end_time = utc(end_ms)?;
    let bucket_seconds = match sample_bucket_ms {
        Some(ms) if ms > 0 && ms % 1000 == 0 => {
            let bucket = ms / 1000;
            let buckets = end_time.timestamp().div_euclid(bucket)
                - start_time.timestamp().div_euclid(bucket)
                + 1;
            if buckets > MAX_INDEX_BUCKETS {
                return Err("Too many timeline index buckets".into());
            }
            Some(bucket)
        }
        Some(_) => return Err("Invalid timeline index bucket".into()),
        None => None,
    };
    let start = start_time.format("%Y-%m-%d %H:%M:%S").to_string();
    let end = end_time.format("%Y-%m-%d %H:%M:%S").to_string();
    let mut result = Vec::new();
    // Include the immediate outside neighbours so empty spans and viewport
    // edges resolve against the complete history, just like nearest selection.
    let before_sql = NEAREST_BEFORE_SQL.replace("created_at <= ?1", "created_at < ?1");
    let neighbour = |sql: &str, pivot: &str| {
        check()?;
        conn.query_row(sql, [pivot], |row| {
            Ok(TimelineIndexEntry(
                row.get(0)?,
                row.get::<_, i64>(1)? * 1000,
            ))
        })
        .optional()
        .map_err(|error| error.to_string())
    };
    if let Some(entry) = neighbour(&before_sql, &start)? {
        result.push(entry);
    }
    let after = neighbour(NEAREST_AFTER_SQL, &end)?;
    check()?;
    // Keep the left bracket first and the right bracket last, without sorting
    // or reading screenshot payloads for a potentially large visible range.
    if let Some(bucket) = bucket_seconds {
        read_index_sample_rows(
            conn,
            start_time.timestamp(),
            end_time.timestamp(),
            &end,
            bucket,
            check,
            &mut result,
        )?;
    } else {
        let mut statement = conn
            .prepare(INDEX_RANGE_SQL)
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![start, end], |row| {
                Ok(TimelineIndexEntry(row.get(0)?, row.get(1)?))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            check()?;
            result.push(row.map_err(|error| error.to_string())?);
        }
    }
    if let Some(entry) = after {
        result.push(entry);
    }
    check()?;
    Ok(result)
}

fn read_nearest_rows(
    conn: &Connection,
    time_ms: f64,
    max_distance_ms: Option<f64>,
    at_or_before: bool,
    check: &dyn Fn() -> Result<(), String>,
    timings: &mut Timings,
) -> Result<Vec<RawTimelineRow>, String> {
    if !time_ms.is_finite()
        || max_distance_ms.is_some_and(|distance| !distance.is_finite() || distance < 0.0)
    {
        return Err("Invalid timeline timestamp".into());
    }
    let target = DateTime::<Utc>::from_timestamp_millis(time_ms.floor() as i64)
        .ok_or_else(|| "Invalid timeline timestamp".to_owned())?;
    let pivot = target.format("%Y-%m-%d %H:%M:%S").to_string();
    let started = Instant::now();
    let mut steps = 0;
    let mut nearest: Option<(i64, f64)> = None;
    let queries: &[_] = if at_or_before {
        &[NEAREST_BEFORE_SQL]
    } else {
        &[NEAREST_BEFORE_SQL, NEAREST_AFTER_SQL]
    };
    for &sql in queries {
        check()?;
        let mut statement = conn.prepare(sql).map_err(|error| error.to_string())?;
        let candidate = statement
            .query_row([&pivot], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .optional()
            .map_err(|error| error.to_string())?;
        steps += statement.get_status(rusqlite::StatementStatus::VmStep);
        if let Some((id, seconds)) = candidate {
            let distance = (seconds as f64 * 1000.0 - time_ms).abs();
            // Equal distances prefer the earlier snapshot.
            if nearest.is_none_or(|(_, current)| distance < current) {
                nearest = Some((id, distance));
            }
        }
    }
    check()?;
    let seek_time = started.elapsed();
    let rows =
        match nearest.filter(|(_, distance)| max_distance_ms.is_none_or(|max| *distance <= max)) {
            Some((id, _)) => read_rows_by_ids(conn, &[id], check, timings)?,
            None => Vec::new(),
        };
    timings.sql += seek_time;
    timings.sql_vm_steps += steps;
    Ok(rows)
}

fn decrypt_string(
    data: Option<&Vec<u8>>,
    key: Option<&[u8]>,
    plain: Option<String>,
) -> Option<String> {
    match (data, key) {
        (Some(data), Some(key)) => decrypt_with_master_key(key, data)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        _ => plain,
    }
}

fn hydrate(
    rows: Vec<RawTimelineRow>,
    check: &dyn Fn() -> Result<(), String>,
    unwrap: &mut impl FnMut(
        &[u8],
        &mut RowKeyDecryptTimings,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, String>,
    timings: &mut Timings,
) -> Result<Vec<TimelineRecord>, String> {
    let mut icons: HashMap<i64, Option<Zeroizing<String>>> = HashMap::new();
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        check()?;
        let key = row
            .key_enc
            .as_ref()
            .map(|key| unwrap(key, &mut timings.cng))
            .transpose()?
            .flatten();
        let key = key.as_ref().map(|key| key.as_slice());
        let title = decrypt_string(row.title_enc.as_ref(), key, row.window_title);
        let process = decrypt_string(row.process_enc.as_ref(), key, row.process_name);
        let metadata =
            decrypt_string(row.metadata_enc.as_ref(), key, row.metadata).map(Zeroizing::new);
        let metadata = metadata
            .as_ref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
        let mut icon = metadata
            .as_ref()
            .and_then(|meta| meta.get("process_icon"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let process_path = metadata
            .as_ref()
            .and_then(|meta| meta.get("process_path"))
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        if icon.is_none() {
            if let Some(id) = row.icon_id {
                check()?;
                if let Some(cached) = icons.get(&id) {
                    timings.icon_cache_hits += 1;
                    icon = cached.as_ref().map(|value| value.to_string());
                } else if let (Some(data), Some(key)) =
                    (row.shared_icon_enc.as_ref(), row.shared_icon_key.as_ref())
                {
                    let key = unwrap(key, &mut timings.cng)?;
                    check()?;
                    icon = decrypt_string(Some(data), key.as_ref().map(|key| key.as_slice()), None);
                    icons.insert(id, icon.clone().map(Zeroizing::new));
                }
            }
        }
        records.push(TimelineRecord {
            id: row.id,
            image_path: row.image_path,
            created_at: wire_time::from_sqlite_utc(&row.created_at),
            timestamp: row.timestamp,
            window_title: title,
            process_name: process,
            process_icon: icon,
            process_path,
            category: row.category,
        });
        timings.processed += 1;
    }
    check()?;
    Ok(records)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod query_regression;
