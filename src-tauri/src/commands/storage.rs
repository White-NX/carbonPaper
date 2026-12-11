//! Authenticated Tauri API for screenshot storage, search, policy, and task data.
//!
//! Unless explicitly stated otherwise, commands in this module require a valid
//! credential session and serialize storage-layer DTOs directly to the frontend.
//! Screenshot and search wrappers live in `src/lib/monitor_api.js`; task and cluster
//! wrappers live in `src/lib/semantic_api.js`.

use super::check_auth_required;
use crate::credential_manager::CredentialManagerState;
use crate::storage::recent_searches::{RecentSearchAction, RecentSearchEntry};
use crate::storage::{self, StorageState};
use once_cell::sync::Lazy;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::Manager;

mod timeline_requests;
static TIMELINE_REQUESTS: Lazy<timeline_requests::TimelineRequests> =
    Lazy::new(timeline_requests::TimelineRequests::default);

/// Loads, updates or clears encrypted recent search history for the main window.
#[tauri::command]
pub async fn storage_recent_searches(
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    action: RecentSearchAction,
    legacy: Option<Vec<RecentSearchEntry>>,
) -> Result<Vec<RecentSearchEntry>, String> {
    check_auth_required(&credential_state)?;
    super::check_main_window(&window)?;
    let admitted = credential_state
        .valid_session_marker()
        .ok_or("AUTH_REQUIRED")?;
    let state = state.inner().clone();
    let result = tokio::task::spawn_blocking(move || {
        state.recent_searches(admitted, action, legacy.unwrap_or_default())
    })
    .await
    .map_err(|error| error.to_string())??;
    if credential_state.valid_session_marker() != Some(admitted) {
        return Err("AUTH_REQUIRED".into());
    }
    Ok(result)
}

/// Publishes an edited image, invalidates old evidence and queues recognition.
/// Authentication: required, main window only. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_save_edited_screenshot(
    app: tauri::AppHandle,
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    screenshot_id: i64,
    expected_image_hash: String,
    image_data: String,
) -> Result<storage::EditedScreenshotResponse, String> {
    check_auth_required(&credential_state)?;
    super::check_main_window(&window)?;
    let saved = crate::screenshot_editor::save(
        app.clone(),
        state.inner().clone(),
        credential_state.inner().clone(),
        screenshot_id,
        expected_image_hash,
        image_data,
    )
    .await?;
    use tauri::Emitter;
    let _ = app.emit("screenshot-edited", &saved);
    Ok(saved)
}

/// Retries recognition of the current saved edit without rewriting the image.
/// Authentication: required, main window only. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_retry_edited_screenshot_ocr(
    app: tauri::AppHandle,
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    screenshot_id: i64,
    expected_image_hash: String,
) -> Result<storage::EditOcrStatus, String> {
    check_auth_required(&credential_state)?;
    super::check_main_window(&window)?;
    let state = state.inner().clone();
    let status = tokio::task::spawn_blocking(move || {
        state.retry_edited_ocr_job(screenshot_id, &expected_image_hash)
    })
    .await
    .map_err(|error| error.to_string())??;
    app.state::<Arc<crate::screenshot_editor::ScreenshotEditRuntime>>()
        .wake();
    use tauri::Emitter;
    let _ = app.emit("screenshot-ocr-updated", &status);
    Ok(status)
}

/// Authentication: required. Fuses screenshot keywords and recap retrieval.
#[tauri::command]
pub async fn storage_search_unified(
    app: tauri::AppHandle,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    request: crate::ai::recap::UnifiedSearchQuery,
) -> Result<crate::ai::recap::UnifiedSearchResult, String> {
    check_auth_required(&credential_state)?;
    crate::ai::recap::search_unified(app, request).await
}

#[derive(Default, Clone)]
struct ThumbnailWarmupProgress {
    running: bool,
    cancel_requested: bool,
    total: u64,
    processed: u64,
    generated: u64,
    skipped: u64,
    errors: u64,
}

static THUMBNAIL_WARMUP_PROGRESS: Lazy<std::sync::Mutex<ThumbnailWarmupProgress>> =
    Lazy::new(|| std::sync::Mutex::new(ThumbnailWarmupProgress::default()));
static THUMBNAIL_WARMUP_RUNNING: AtomicBool = AtomicBool::new(false);
static THUMBNAIL_WARMUP_CANCEL: AtomicBool = AtomicBool::new(false);

fn thumbnail_warmup_progress_json() -> serde_json::Value {
    let progress = THUMBNAIL_WARMUP_PROGRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    serde_json::json!({
        "running": progress.running,
        "cancel_requested": progress.cancel_requested,
        "total": progress.total,
        "processed": progress.processed,
        "generated": progress.generated,
        "skipped": progress.skipped,
        "errors": progress.errors,
    })
}

fn merge_policy_update(
    mut existing: serde_json::Value,
    update: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let existing_obj = existing
        .as_object_mut()
        .ok_or_else(|| "Existing policy is not a valid JSON object".to_string())?;
    let update_obj = update
        .as_object()
        .ok_or_else(|| "Policy update is not a valid JSON object".to_string())?;

    for (key, value) in update_obj {
        // AI endpoints carry encrypted keys and have their own commands.
        if key == crate::ai::config::POLICY_KEY {
            continue;
        }
        existing_obj.insert(key.clone(), value.clone());
    }

    Ok(existing)
}

fn redact_policy_for_frontend(policy: &mut serde_json::Value) {
    if let Some(obj) = policy.as_object_mut() {
        obj.remove("mcp_token_encrypted");
        obj.remove(crate::ai::config::POLICY_KEY);
    }
}

fn compose_index_health_response(storage_stats: storage::IndexStorageStats) -> serde_json::Value {
    serde_json::json!({
        "status": "success",
        "screenshots_count": storage_stats.screenshots_count,
        "ocr_rows_count": storage_stats.ocr_rows_count,
        "semantic_text_rows": storage_stats.semantic_text_rows,
        "vector_rows_count": storage_stats.clip_image_rows,
        "clip_image_index": {
            "actual_rows": storage_stats.clip_image_rows,
            "assessment": "rust_owned",
        },
        "semantic_index_backlog": storage_stats.semantic_index_backlog,
        "clip_index_backlog": storage_stats.clip_index_backlog,
        "smart_cluster_pending_count": storage_stats.smart_cluster_pending_count,
        "delete_queue": storage_stats.delete_queue,
    })
}

#[cfg(test)]
mod tests {
    use super::{compose_index_health_response, merge_policy_update, redact_policy_for_frontend};
    use crate::storage::{DeleteQueueStatus, DerivedIndexBacklog, IndexStorageStats};
    use serde_json::json;

    #[test]
    fn merge_policy_update_preserves_unmentioned_mcp_fields() {
        let existing = json!({
            "mcp_enabled": true,
            "mcp_port": 23816,
            "mcp_token_encrypted": "secret",
            "ai": { "providers": [] },
            "sensitive_filter": { "enabled": false },
            "storage_limit": "20"
        });
        let update = json!({
            "storage_limit": "10",
            "retention_period": "6months",
            "ai": null
        });

        let merged = merge_policy_update(existing, update).unwrap();

        assert_eq!(merged["storage_limit"], "10");
        assert_eq!(merged["retention_period"], "6months");
        assert_eq!(merged["mcp_enabled"], true);
        assert_eq!(merged["mcp_port"], 23816);
        assert_eq!(merged["mcp_token_encrypted"], "secret");
        assert_eq!(merged["ai"], json!({ "providers": [] }));
        assert_eq!(merged["sensitive_filter"]["enabled"], false);
    }

    #[test]
    fn merge_policy_update_rejects_non_object_update() {
        let err = merge_policy_update(json!({}), json!(null)).unwrap_err();
        assert!(err.contains("Policy update"));
    }

    #[test]
    fn redact_policy_for_frontend_removes_encrypted_mcp_token() {
        let mut policy = json!({
            "mcp_enabled": true,
            "mcp_token_encrypted": "secret",
            "ai": { "providers": [] }
        });

        redact_policy_for_frontend(&mut policy);

        assert_eq!(policy["mcp_enabled"], true);
        assert!(policy.get("mcp_token_encrypted").is_none());
        assert!(policy.get("ai").is_none());
    }

    #[test]
    fn compose_index_health_response_reports_rust_owned_counts() {
        let storage_stats = IndexStorageStats {
            screenshots_count: 10,
            ocr_rows_count: 12,
            semantic_text_rows: 8,
            clip_image_rows: 9,
            semantic_index_backlog: DerivedIndexBacklog::default(),
            clip_index_backlog: DerivedIndexBacklog::default(),
            smart_cluster_pending_count: 3,
            delete_queue: DeleteQueueStatus {
                pending_screenshots: 1,
                pending_ocr: 2,
                running: false,
            },
        };
        let response = compose_index_health_response(storage_stats);

        assert_eq!(response["screenshots_count"], 10);
        assert_eq!(response["ocr_rows_count"], 12);
        assert_eq!(response["semantic_text_rows"], 8);
        assert_eq!(response["vector_rows_count"], 9);
        assert_eq!(response["clip_image_index"]["actual_rows"], 9);
        assert_eq!(response["clip_image_index"]["assessment"], "rust_owned");
        assert!(response.get("monitor_available").is_none());
        assert!(response.get("worker_started").is_none());
    }

    #[test]
    fn compose_index_health_response_reports_rust_backlog() {
        let storage_stats = IndexStorageStats {
            screenshots_count: 20,
            ocr_rows_count: 40,
            semantic_text_rows: 15,
            clip_image_rows: 9,
            semantic_index_backlog: DerivedIndexBacklog {
                claimable: 2,
                ready: 1,
                exhausted: 1,
                oldest_claimable_age_secs: Some(30),
            },
            clip_index_backlog: DerivedIndexBacklog {
                claimable: 4,
                ready: 2,
                exhausted: 3,
                oldest_claimable_age_secs: Some(60),
            },
            smart_cluster_pending_count: 0,
            delete_queue: DeleteQueueStatus {
                pending_screenshots: 0,
                pending_ocr: 0,
                running: false,
            },
        };
        let response = compose_index_health_response(storage_stats);

        assert_eq!(response["semantic_index_backlog"]["claimable"], 2);
        assert_eq!(response["semantic_index_backlog"]["exhausted"], 1);
        assert_eq!(response["clip_index_backlog"]["claimable"], 4);
        assert_eq!(response["clip_index_backlog"]["exhausted"], 3);
    }
}

/// Returns timeline records between millisecond timestamps `start_time` and `end_time`.
///
/// Authentication: required. `max_records` caps the result (sampling evenly across range).
/// `sample_bucket_ms` requests one overview header per aligned millisecond bucket.
/// Returns lightweight `TimelineRecord` objects. Frontend: `lib/monitor_api.js`.
#[expect(
    clippy::too_many_arguments,
    reason = "Preserves flat Tauri invoke parameters and independently injected application state."
)]
#[tauri::command]
pub async fn storage_get_timeline(
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    start_time: f64,
    end_time: f64,
    max_records: Option<i64>,
    request_id: Option<String>,
    include_details: Option<bool>,
    sample_bucket_ms: Option<i64>,
) -> Result<Vec<storage::TimelineRecord>, String> {
    check_auth_required(&credential_state)?;
    let request_id = request_id.unwrap_or_else(|| format!("legacy-{}", rand::random::<u64>()));
    if request_id.len() > 128 {
        return Err("Invalid timeline request id".into());
    }
    let ticket = TIMELINE_REQUESTS.begin(window.label(), &request_id)?;
    let cancelled = ticket.cancelled.clone();

    let start_ts = if start_time > 10_000_000_000.0 {
        start_time / 1000.0
    } else {
        start_time
    };
    let end_ts = if end_time > 10_000_000_000.0 {
        end_time / 1000.0
    } else {
        end_time
    };

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        if let Some(bucket_ms) = sample_bucket_ms {
            state.get_timeline_overview_headers(
                start_time..end_time,
                bucket_ms,
                max_records.unwrap_or(500),
                &cancelled,
            )
        } else if include_details.unwrap_or(true) {
            state.get_timeline_records(start_ts, end_ts, max_records.unwrap_or(500), &cancelled)
        } else {
            state.get_timeline_headers(start_ts, end_ts, max_records.unwrap_or(500), &cancelled)
        }
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Loads authenticated timeline labels and icons only for the requested screenshot IDs.
#[tauri::command]
pub async fn storage_get_timeline_details(
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    ids: Vec<i64>,
    request_id: Option<String>,
) -> Result<Vec<storage::TimelineRecord>, String> {
    check_auth_required(&credential_state)?;
    if ids.len() > 500 {
        return Err("Too many timeline detail IDs".into());
    }
    let request_id = request_id.unwrap_or_else(|| format!("details-{}", rand::random::<u64>()));
    if request_id.len() > 128 {
        return Err("Invalid timeline request id".into());
    }
    let ticket = TIMELINE_REQUESTS.begin(window.label(), &request_id)?;
    let cancelled = ticket.cancelled.clone();
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.get_timeline_details(&ids, &cancelled))
        .await
        .map_err(|error| format!("Task join error: {error:?}"))?
}

/// Finds the actual closest live screenshot to an explicit millisecond time.
/// Authentication and cancellation follow the other timeline reads.
#[tauri::command]
pub async fn storage_get_timeline_nearest(
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    time_ms: f64,
    request_id: String,
    max_distance_ms: Option<f64>,
    at_or_before: Option<bool>,
) -> Result<Vec<storage::TimelineRecord>, String> {
    check_auth_required(&credential_state)?;
    if !time_ms.is_finite() || request_id.len() > 128 {
        return Err("Invalid timeline request".into());
    }
    let ticket = TIMELINE_REQUESTS.begin(window.label(), &request_id)?;
    let cancelled = ticket.cancelled.clone();
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        state.get_timeline_nearest(
            time_ms,
            max_distance_ms,
            at_or_before.unwrap_or(false),
            &cancelled,
        )
    })
    .await
    .map_err(|error| format!("Task join error: {error:?}"))?
}

/// Returns IDs and millisecond timestamps, including range neighbours, without
/// decrypting screenshot details. An optional overview bucket bounds the read.
/// Authentication: required.
#[tauri::command]
pub async fn storage_get_timeline_index(
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    start_time_ms: f64,
    end_time_ms: f64,
    request_id: String,
    sample_bucket_ms: Option<i64>,
) -> Result<Vec<storage::TimelineIndexEntry>, String> {
    check_auth_required(&credential_state)?;
    if !start_time_ms.is_finite()
        || !end_time_ms.is_finite()
        || start_time_ms >= end_time_ms
        || request_id.len() > 128
    {
        return Err("Invalid timeline index request".into());
    }
    let ticket = TIMELINE_REQUESTS.begin(window.label(), &request_id)?;
    let cancelled = ticket.cancelled.clone();
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        state.get_timeline_index(start_time_ms, end_time_ms, sample_bucket_ms, &cancelled)
    })
    .await
    .map_err(|error| format!("Task join error: {error:?}"))?
}

/// Projects active usage intervals for a bounded timeline viewport.
/// Authentication and cancellation follow the other timeline reads.
#[tauri::command]
pub async fn storage_get_timeline_usage(
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    usage: tauri::State<'_, Arc<crate::usage::UsageRuntime>>,
    start_time_ms: i64,
    end_time_ms: i64,
    request_id: String,
) -> Result<storage::TimelineUsage, String> {
    check_auth_required(&credential_state)?;
    if request_id.len() > 128 {
        return Err("Invalid timeline request id".into());
    }
    let ticket = TIMELINE_REQUESTS.begin(window.label(), &request_id)?;
    let cancelled = ticket.cancelled.clone();
    let state = state.inner().clone();
    let usage = usage.inner().clone();
    tokio::task::spawn_blocking(move || {
        state.get_timeline_usage(start_time_ms, end_time_ms, usage.snapshot(), &cancelled)
    })
    .await
    .map_err(|error| format!("Task join error: {error:?}"))?
}

/// Stops a timeline read for the calling window. Authentication: required.
#[tauri::command]
pub fn storage_cancel_timeline(
    window: tauri::Window,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    request_id: String,
) -> Result<(), String> {
    check_auth_required(&credential_state)?;
    if request_id.len() > 128 {
        return Err("Invalid timeline request id".into());
    }
    TIMELINE_REQUESTS.cancel(window.label(), &request_id);
    Ok(())
}

/// Aggregates screenshot counts into `bucket_ms` timeline buckets.
///
/// Authentication: required. Optional `bucket_offset_ms` shifts bucket boundaries to align
/// with local timezone dates. Returns an array of `DensityBucket` objects. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_timeline_density(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    start_time: f64,
    end_time: f64,
    bucket_ms: i64,
    bucket_offset_ms: Option<i64>,
) -> Result<Vec<storage::DensityBucket>, String> {
    check_auth_required(&credential_state)?;

    let start_ts = if start_time > 10_000_000_000.0 {
        start_time / 1000.0
    } else {
        start_time
    };
    let end_ts = if end_time > 10_000_000_000.0 {
        end_time / 1000.0
    } else {
        end_time
    };

    let bucket_seconds = (bucket_ms / 1000).max(1);
    let offset_seconds = bucket_offset_ms.unwrap_or(0) / 1000;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        state.get_screenshot_density(start_ts, end_ts, bucket_seconds, offset_seconds)
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Returns the most recent captures, newest first, for the search landing area.
///
/// Authentication: required. `limit` defaults to 60 and is clamped to 500 by the
/// storage layer. Returns an array of `RecentCapture` objects.
/// Frontend: `lib/monitor_api.js`.
///
/// Separate from [`storage_search`] on purpose: an empty search query reaches a
/// fallback that joins `ocr_results`, which counts text blocks rather than
/// screenshots and cannot use an index for its ordering. See
/// `storage/screenshot_reader.rs::ScreenshotReader::recent`.
#[tauri::command]
pub async fn storage_list_recent_screenshots(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    limit: Option<i64>,
) -> Result<Vec<storage::RecentCapture>, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    let limit = limit.unwrap_or(60);
    tokio::task::spawn_blocking(move || state.screenshots().recent(limit))
        .await
        .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Searches OCR records with pagination, fuzzy matching, process, time, and category filters.
///
/// Authentication: required. Returns an array of `SearchResult` objects; optional
/// filters are omitted as JSON `null`. Frontend: `lib/monitor_api.js`.
#[expect(
    clippy::too_many_arguments,
    reason = "Preserves flat Tauri invoke parameters and independently injected application state."
)]
#[tauri::command]
pub async fn storage_search(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    query: String,
    limit: Option<i32>,
    offset: Option<i32>,
    fuzzy: Option<bool>,
    process_names: Option<Vec<String>>,
    start_time: Option<f64>,
    end_time: Option<f64>,
    categories: Option<Vec<String>>,
) -> Result<Vec<storage::SearchResult>, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    let limit = limit.unwrap_or(20);
    let offset = offset.unwrap_or(0);
    let fuzzy = fuzzy.unwrap_or(true);
    tokio::task::spawn_blocking(move || {
        state.search_text(
            &query,
            limit,
            offset,
            fuzzy,
            process_names,
            start_time,
            end_time,
            categories,
        )
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Loads and decrypts a full screenshot selected by `id` or legacy `path`.
///
/// Authentication: required. Exactly one selector should be supplied. Returns a status
/// object containing image data and metadata. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_image(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    id: Option<i64>,
    path: Option<String>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let (data, mime_type) = match (id, path.as_deref()) {
            (Some(id), _) => state.read_image_by_id(id)?,
            (None, Some(path)) => state.read_image(path)?,
            (None, None) => return Err("Image not found".to_string()),
        };
        Ok(serde_json::json!({
            "status": "success",
            "data": data,
            "mime_type": mime_type
        }))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Loads or creates a thumbnail selected by `id` or legacy `path`.
///
/// Authentication: required. Returns a status object containing the encoded thumbnail.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_thumbnail(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    id: Option<i64>,
    path: Option<String>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let (data, mime_type) = match (id, path.as_deref()) {
            (Some(id), _) => state.read_thumbnail_by_id(id)?,
            (None, Some(path)) => state.read_thumbnail(path)?,
            (None, None) => return Err("Image not found".to_string()),
        };
        Ok(serde_json::json!({
            "status": "success",
            "data": data,
            "mime_type": mime_type
        }))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Loads thumbnails for multiple screenshot `ids` in one IPC call.
///
/// Authentication: required. Returns an object keyed by screenshot ID with per-item
/// thumbnail results. `cached_only` skips generation for speculative prefetches.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_batch_get_thumbnails(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    ids: Vec<i64>,
    cached_only: Option<bool>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let results_map = state.batch_read_thumbnails_by_ids(&ids, cached_only.unwrap_or(false));

        let mut results = serde_json::Map::new();
        for (id_str, result) in results_map {
            let entry = match result {
                Ok((data, mime_type)) => serde_json::json!({
                    "status": "success",
                    "data": data,
                    "mime_type": mime_type
                }),
                Err(e) => serde_json::json!({
                    "status": "error",
                    "error": e
                }),
            };
            results.insert(id_str, entry);
        }

        Ok(serde_json::json!({ "results": results }))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Starts background generation of missing thumbnails.
///
/// Authentication: required. Returns `{ "started", "running", "progress" }`; repeated
/// calls report the active or completed state. Frontend: `App.jsx`.
#[tauri::command]
pub async fn storage_warmup_thumbnails(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    if state.thumbnail_warmup_done.load(Ordering::SeqCst) {
        return Ok(serde_json::json!({
            "started": false,
            "cached": true,
            "progress": thumbnail_warmup_progress_json()
        }));
    }

    match state.is_thumbnail_warmup_done() {
        Ok(true) => {
            state.thumbnail_warmup_done.store(true, Ordering::SeqCst);
            return Ok(serde_json::json!({
                "started": false,
                "cached": true,
                "progress": thumbnail_warmup_progress_json()
            }));
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(
                "[Warmup] Failed to check sentinel: {}, proceeding with warmup",
                e
            );
        }
    }

    if THUMBNAIL_WARMUP_RUNNING.swap(true, Ordering::SeqCst) {
        return Ok(serde_json::json!({
            "started": false,
            "running": true,
            "progress": thumbnail_warmup_progress_json()
        }));
    }

    THUMBNAIL_WARMUP_CANCEL.store(false, Ordering::SeqCst);
    {
        let mut progress = THUMBNAIL_WARMUP_PROGRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *progress = ThumbnailWarmupProgress {
            running: true,
            ..ThumbnailWarmupProgress::default()
        };
    }

    tokio::task::spawn_blocking(move || {
        let paths = match state.get_all_image_paths() {
            Ok(paths) => paths,
            Err(e) => {
                tracing::warn!("[Warmup] Failed to list image paths: {}", e);
                let mut progress = THUMBNAIL_WARMUP_PROGRESS
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                progress.running = false;
                progress.errors += 1;
                THUMBNAIL_WARMUP_RUNNING.store(false, Ordering::SeqCst);
                return;
            }
        };

        {
            let mut progress = THUMBNAIL_WARMUP_PROGRESS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            progress.total = paths.len() as u64;
        }

        const MAX_BATCH_ITEMS: usize = 32;
        const MAX_BATCH_MS: u128 = 200;
        const BATCH_PAUSE_MS: u64 = 250;

        let mut batch_items = 0usize;
        let mut batch_started = Instant::now();

        for path in &paths {
            if THUMBNAIL_WARMUP_CANCEL.load(Ordering::SeqCst) {
                tracing::info!("[Warmup] Thumbnail warmup cancelled");
                break;
            }

            let mut generated_delta = 0;
            let mut skipped_delta = 0;
            let mut errors_delta = 0;
            match state.ensure_thumbnail_cached(path) {
                Ok(true) => generated_delta = 1,
                Ok(false) => skipped_delta = 1,
                Err(e) => {
                    tracing::warn!("[Warmup] Error for {}: {}", path, e);
                    errors_delta = 1;
                }
            }

            {
                let mut progress = THUMBNAIL_WARMUP_PROGRESS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                progress.processed += 1;
                progress.generated += generated_delta;
                progress.skipped += skipped_delta;
                progress.errors += errors_delta;
            }

            batch_items += 1;
            if batch_items >= MAX_BATCH_ITEMS || batch_started.elapsed().as_millis() >= MAX_BATCH_MS
            {
                std::thread::sleep(Duration::from_millis(BATCH_PAUSE_MS));
                batch_items = 0;
                batch_started = Instant::now();
            }
        }

        let cancelled = THUMBNAIL_WARMUP_CANCEL.load(Ordering::SeqCst);
        if !cancelled {
            if let Err(e) = state.mark_thumbnail_warmup_done() {
                tracing::warn!("[Warmup] Failed to write sentinel: {}", e);
            }
            state.thumbnail_warmup_done.store(true, Ordering::SeqCst);
        }

        {
            let mut progress = THUMBNAIL_WARMUP_PROGRESS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            progress.running = false;
            progress.cancel_requested = cancelled;
        }
        THUMBNAIL_WARMUP_RUNNING.store(false, Ordering::SeqCst);
        tracing::info!(
            "[Warmup] Thumbnail warmup finished cancelled={} progress={}",
            cancelled,
            thumbnail_warmup_progress_json()
        );
    });

    Ok(serde_json::json!({
        "started": true,
        "running": true,
        "progress": thumbnail_warmup_progress_json()
    }))
}

/// Returns the current thumbnail warmup progress object.
///
/// Authentication: required. The object includes running, totals, processed counts,
/// failures, and cancellation state.
#[tauri::command]
pub async fn storage_get_thumbnail_warmup_status(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;
    Ok(thumbnail_warmup_progress_json())
}

/// Requests cancellation of thumbnail warmup and returns its updated progress object.
///
/// Authentication: required. Cancellation is cooperative.
#[tauri::command]
pub fn storage_cancel_thumbnail_warmup(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    {
        let mut progress = THUMBNAIL_WARMUP_PROGRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if progress.running {
            THUMBNAIL_WARMUP_CANCEL.store(true, Ordering::SeqCst);
            progress.cancel_requested = true;
        }
    }
    Ok(thumbnail_warmup_progress_json())
}

/// Returns a screenshot record and all associated OCR rows selected by `id` or `path`.
///
/// Authentication: required. Returns `{ "status": "success" | "not_found",
/// "record", "ocr_results", "document_ref" }`. The document view deliberately
/// omits the encrypted locator; only the authenticated resume command reads it.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_screenshot_details(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    id: Option<i64>,
    path: Option<String>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let record = if let Some(id) = id {
            state.screenshots().by_id(id)?
        } else if let Some(ref p) = path {
            state.screenshots().by_image_path(p)?
        } else {
            return Err("Either id or path must be provided".into());
        };

        match &record {
            Some(r) => {
                let mut record = serde_json::to_value(r).map_err(|error| error.to_string())?;
                record["status"] = serde_json::json!(state.screenshot_status(r.id)?);
                let ocr_results = state.get_screenshot_ocr_results(r.id)?;
                let edit_ocr = state.edited_ocr_status(r.id)?;
                let document_ref = match state.get_screenshot_document_ref(r.id) {
                    Ok(reference) => reference.map(|reference| reference.public_view()),
                    Err(error) => {
                        tracing::warn!(
                            "[OFFICE:STORAGE] ignoring unreadable document reference for screenshot {}: {}",
                            r.id,
                            error
                        );
                        None
                    }
                };
                Ok(serde_json::json!({
                    "status": "success",
                    "record": record,
                    "ocr_results": ocr_results,
                    "edit_ocr": edit_ocr,
                    "document_ref": document_ref
                }))
            }
            None => Ok(serde_json::json!({
                "status": "not_found",
                "record": null,
                "ocr_results": [],
                "document_ref": null
            })),
        }
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Queues one screenshot for safe background deletion and index cleanup.
///
/// Authentication: required. `screenshot_id` identifies the record. Returns
/// `{ "status": "success", "deleted": boolean, "vector_deleted": number | null }`.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_delete_screenshot(
    app: tauri::AppHandle,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    screenshot_id: i64,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;
    let deleted = state.delete_screenshot(screenshot_id)?;
    if deleted {
        crate::tray_panel::invalidate_records(&app);
    }
    Ok(serde_json::json!({
        "status": "success",
        "deleted": deleted,
        "vector_deleted": serde_json::Value::Null
    }))
}

/// Queues screenshots in the requested millisecond time range for safe background deletion.
///
/// Authentication: required. Returns `{ "status": "success", "deleted_count": number,
/// "vector_deleted": number | null }`. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_delete_by_time_range(
    app: tauri::AppHandle,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    start_time: f64,
    end_time: f64,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;
    let deleted_count = state.delete_screenshots_by_time_range(start_time, end_time)?;
    if deleted_count > 0 {
        crate::tray_panel::invalidate_records(&app);
    }
    Ok(serde_json::json!({
        "status": "success",
        "deleted_count": deleted_count,
        "vector_deleted": serde_json::Value::Null
    }))
}

/// Lists distinct process names and their screenshot counts.
///
/// Authentication: required. Returns `[{ "process_name": string, "count": number }]`.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_list_processes(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
) -> Result<Vec<serde_json::Value>, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    let processes = tokio::task::spawn_blocking(move || state.list_distinct_processes())
        .await
        .map_err(|e| format!("Task join error: {:?}", e))??;
    Ok(processes
        .into_iter()
        .map(|(name, count)| {
            serde_json::json!({
                "process_name": name,
                "count": count
            })
        })
        .collect())
}

/// Returns per-process storage usage statistics.
///
/// Authentication: required. Returns an array of `ProcessStorageStat` objects.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_process_stats(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
) -> Result<Vec<storage::ProcessStorageStat>, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.get_process_stats())
        .await
        .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Returns a paginated month/thumbnail summary for `process_name`.
///
/// Authentication: required. `page` defaults to 0 and `page_size` to 60; returns a
/// `ProcessMonthlyThumbnailPage`. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_process_monthly_thumbnails(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    process_name: String,
    page: Option<i64>,
    page_size: Option<i64>,
    time_zone: Option<String>,
) -> Result<storage::ProcessMonthlyThumbnailPage, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        state.get_process_monthly_thumbnails(
            &process_name,
            page.unwrap_or(0),
            page_size.unwrap_or(60),
            time_zone.as_deref(),
        )
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Queues soft deletion for all records from a process and optional `month`.
///
/// Authentication: required. Returns `SoftDeleteResult`. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_soft_delete(
    app: tauri::AppHandle,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    process_name: String,
    month: Option<String>,
    time_zone: Option<String>,
) -> Result<storage::SoftDeleteResult, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    let result = tokio::task::spawn_blocking(move || {
        state.soft_delete_process_month(&process_name, month.as_deref(), time_zone.as_deref())
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))??;
    crate::tray_panel::invalidate_records(&app);
    Ok(result)
}

/// Queues soft deletion for the supplied screenshot IDs.
///
/// Authentication: required. Returns `SoftDeleteScreenshotsResult`.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_soft_delete_screenshots(
    app: tauri::AppHandle,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    screenshot_ids: Vec<i64>,
) -> Result<storage::SoftDeleteScreenshotsResult, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    let result =
        tokio::task::spawn_blocking(move || state.soft_delete_screenshots(&screenshot_ids))
            .await
            .map_err(|e| format!("Task join error: {:?}", e))??;
    crate::tray_panel::invalidate_records(&app);
    Ok(result)
}

/// Returns pending and completed soft-delete queue counts.
///
/// Authentication: required. Returns `DeleteQueueStatus`.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_delete_queue_status(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
) -> Result<storage::DeleteQueueStatus, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.get_delete_queue_status())
        .await
        .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Returns Rust-owned encrypted-storage and derived-index statistics.
///
/// Authentication: required. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_index_health(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let storage_state = state.inner().clone();
    let storage_stats =
        tokio::task::spawn_blocking(move || storage_state.get_index_storage_stats())
            .await
            .map_err(|e| format!("Task join error: {:?}", e))??;

    Ok(compose_index_health_response(storage_stats))
}

/// Scores visible links using aggregate storage statistics.
///
/// Authentication: not required; input contains link features rather than stored user
/// records. Returns an array of `ScoredLink` objects for the browser integration.
#[tauri::command]
pub async fn storage_compute_link_scores(
    state: tauri::State<'_, Arc<StorageState>>,
    links: Vec<storage::VisibleLink>,
) -> Result<Vec<storage::ScoredLink>, String> {
    state.compute_link_scores(&links)
}

/// Merges and persists a partial storage policy update.
///
/// Authentication: required. `policy` must be a JSON object. Returns the merged policy
/// with encrypted secrets redacted. Frontend: settings controllers using `invoke`.
#[tauri::command]
pub async fn storage_set_policy(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    policy: serde_json::Value,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let existing = state
        .load_policy()
        .map_err(|e| format!("Failed to load policy: {}", e))?;
    let merged = merge_policy_update(existing, policy)?;

    state
        .save_policy(&merged)
        .map_err(|e| format!("Failed to save policy: {}", e))?;
    let mut response = merged;
    redact_policy_for_frontend(&mut response);
    Ok(response)
}

/// Returns the current storage policy with encrypted secrets redacted.
///
/// Authentication: required. Returns a JSON object consumed by frontend settings.
#[tauri::command]
pub async fn storage_get_policy(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;

    let mut policy = state
        .load_policy()
        .map_err(|e| format!("Failed to load policy: {}", e))?;
    redact_policy_for_frontend(&mut policy);
    Ok(policy)
}

/// Updates a screenshot category and records durable native learning feedback.
///
/// Authentication: required. Returns `{ "status": "success", "updated": boolean }`.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_update_category(
    app: tauri::AppHandle,
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    screenshot_id: i64,
    category: String,
) -> Result<serde_json::Value, String> {
    check_auth_required(&credential_state)?;
    let updated = state.update_category_with_feedback(screenshot_id, &category)?;
    if updated {
        crate::classification::start_feedback(&app);
    }
    Ok(serde_json::json!({"status": "success", "updated": updated}))
}

/// Lists distinct categories currently stored in SQLite.
///
/// Authentication: required. Returns an array of strings.
/// Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_get_categories_from_db(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
) -> Result<Vec<String>, String> {
    check_auth_required(&credential_state)?;

    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.get_categories_from_db())
        .await
        .map_err(|e| format!("Task join error: {:?}", e))?
}

/// Looks up categories for multiple image hashes.
///
/// Authentication: required. Returns a JSON object mapping each hash to a category or
/// `null`. Frontend: `lib/monitor_api.js`.
#[tauri::command]
pub async fn storage_batch_get_categories(
    credential_state: tauri::State<'_, Arc<CredentialManagerState>>,
    state: tauri::State<'_, Arc<StorageState>>,
    image_hashes: Vec<String>,
) -> Result<std::collections::HashMap<String, Option<String>>, String> {
    check_auth_required(&credential_state)?;

    state.batch_get_categories_by_hash(&image_hashes)
}
