//! HTTP MCP (Model Context Protocol) server for CarbonPaper.
//!
//! Exposes snapshot data to AI tools (e.g. Claude Desktop & Codex) via the MCP protocol
//! over Streamable HTTP. Binds to 127.0.0.1 only. Requires Bearer token auth.

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::post,
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Instant;
use tokio::sync::{oneshot, Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use tower_http::cors::CorsLayer;

use crate::credential_manager::CredentialManagerState;
use crate::mcp_contract;
use crate::mcp_token;
use crate::pii;
use crate::sensitive_filter::{
    filter_segment_with_findings, filter_visible_link, FilterMode, SensitiveFilterState,
};
use crate::storage::smart_cluster::{SmartClusterSummaryRecord, SmartClusterSummaryUpsert};
use crate::storage::{OcrResult, SearchResult, StorageState};
use tauri::{Emitter, Manager};

pub(crate) mod page;
mod recap;
mod wire;
use page::Page;
use recap::{tool_get_recap_day, tool_get_recap_days, tool_search_recaps};

// ==================== Default config ====================

const DEFAULT_MCP_PORT: u16 = 23816;

// ==================== Runtime state ====================

/// Tauri-managed state for the MCP server lifecycle.
pub struct McpRuntimeState {
    // All operations that can change the listener or the credential accepted by
    // it must hold this lock. In particular, a smoke test keeps it while its
    // bearer token is in use so it cannot race a restart or token rotation.
    lifecycle_lock: AsyncMutex<()>,
    server_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    active_port: Mutex<Option<u16>>,
    token_hash: Mutex<Option<[u8; 32]>>,
    last_error: Mutex<Option<String>>,
    generation: AtomicU64,
    mode: Mutex<&'static str>,
}

impl Default for McpRuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

impl McpRuntimeState {
    pub fn new() -> Self {
        Self {
            lifecycle_lock: AsyncMutex::new(()),
            server_handle: Mutex::new(None),
            shutdown_tx: Mutex::new(None),
            active_port: Mutex::new(None),
            token_hash: Mutex::new(None),
            last_error: Mutex::new(None),
            generation: AtomicU64::new(0),
            mode: Mutex::new("interactive"),
        }
    }

    pub fn is_running(&self) -> bool {
        let guard = self.server_handle.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            Some(h) => !h.is_finished(),
            None => false,
        }
    }

    pub(crate) fn mode(&self) -> &'static str {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn install_reader(
        &self,
        handle: tokio::task::JoinHandle<()>,
        shutdown: oneshot::Sender<()>,
        port: u16,
    ) {
        *self.server_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        *self.shutdown_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(shutdown);
        *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = "unattended";
        self.set_active_port(port);
        self.clear_last_error();
        self.bump_generation();
    }

    /// Serializes listener lifecycle, token-rotation, and smoke-test work.
    pub async fn lock_lifecycle(&self) -> AsyncMutexGuard<'_, ()> {
        self.lifecycle_lock.lock().await
    }

    /// Returns the port owned by the currently-live CarbonPaper listener.
    /// A completed server task is deliberately treated as having no active port,
    /// even if cleanup has not yet removed its bookkeeping.
    pub fn active_port(&self) -> Option<u16> {
        if !self.is_running() {
            return None;
        }
        *self.active_port.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_active_port(&self, port: u16) {
        let mut guard = self.active_port.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(port);
    }

    fn clear_active_port(&self) {
        let mut guard = self.active_port.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn set_token_hash(&self, hash: [u8; 32]) {
        let mut guard = self.token_hash.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(hash);
        self.bump_generation();
    }

    pub fn get_token_hash(&self) -> Option<[u8; 32]> {
        *self.token_hash.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Monotonically identifies a listener, port, or credential transition. It
    /// is exposed only as diagnostic state so the settings page can invalidate
    /// a report that no longer describes the current service.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn clear_last_error(&self) {
        let mut guard = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn set_last_error(&self, error: String) {
        let mut guard = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(error);
    }

    pub fn get_last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Internal shared state passed to axum handlers.
struct McpServerInner {
    app_handle: tauri::AppHandle,
    token_hash: [u8; 32],
}

const INTERACTIVE_AUTH_REQUIRED: &str = "AUTH_REQUIRED: This request requires the current CarbonPaper unlock. Unlock the app if needed, then retry the request.";

fn require_authenticated_session(app_handle: &tauri::AppHandle) -> Result<(), String> {
    let credentials = app_handle.state::<Arc<CredentialManagerState>>();
    credentials
        .valid_session_marker()
        .map(|_| ())
        .ok_or_else(|| INTERACTIVE_AUTH_REQUIRED.into())
}

fn require_same_session(
    credentials: &CredentialManagerState,
    admitted: Instant,
) -> Result<(), String> {
    if credentials.valid_session_marker() != Some(admitted) {
        return Err(INTERACTIVE_AUTH_REQUIRED.into());
    }
    Ok(())
}

// ==================== JSON-RPC types ====================

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Serialize)]
struct JsonRpcResponse {
    jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

impl JsonRpcResponse {
    fn success(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }
    fn error(id: Option<Value>, code: i64, message: String) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message,
                data: None,
            }),
        }
    }
}

// ==================== Auth middleware ====================

async fn auth_middleware(
    State(state): State<Arc<McpServerInner>>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let auth_header = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok());

    let token = match auth_header {
        Some(h) if h.starts_with("Bearer ") => &h[7..],
        _ => {
            tracing::warn!("MCP {} {} — 401 missing/invalid auth header", method, uri);
            return (
                StatusCode::UNAUTHORIZED,
                "Missing or invalid Authorization header",
            )
                .into_response();
        }
    };

    let provided_hash = mcp_token::hash_token(token);
    if !constant_time_eq(&provided_hash, &state.token_hash) {
        tracing::warn!("MCP {} {} — 401 invalid token", method, uri);
        return (StatusCode::UNAUTHORIZED, "Invalid token").into_response();
    }

    tracing::info!("MCP {} {} — auth ok", method, uri);
    next.run(req).await
}

/// Constant-time byte comparison to prevent timing attacks.
fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ==================== MCP handler ====================

async fn handle_mcp(
    State(state): State<Arc<McpServerInner>>,
    Json(req): Json<JsonRpcRequest>,
) -> Response {
    tracing::info!("MCP request: method={}", req.method);

    let resp = match req.method.as_str() {
        "initialize" => handle_initialize(req.id),
        "notifications/initialized" => JsonRpcResponse::success(req.id, serde_json::json!({})),
        "ping" => JsonRpcResponse::success(req.id, serde_json::json!({})),
        "tools/list" => handle_tools_list(req.id),
        "tools/call" => return handle_tools_call(&state, req.id, req.params).await,
        other => {
            tracing::warn!("MCP unknown method: {}", other);
            JsonRpcResponse::error(req.id, -32601, "Method not found".to_string())
        }
    };

    Json(resp).into_response()
}

fn handle_initialize(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse::success(
        id,
        serde_json::json!({
            "protocolVersion": mcp_contract::MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "CarbonPaper",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Tool schema v3: use screenshot_id for screenshots, captured_at_ms for capture time, and ocr_processed_at_ms only for OCR completion. Time filters are [start_ms, end_ms) in Unix milliseconds. Recap dates use their saved calendar. Tool failures return isError=true with error.code and error.message."
        }),
    )
}

// ==================== Tool definitions ====================

fn handle_tools_list(id: Option<Value>) -> JsonRpcResponse {
    // Keep the tool table deterministic and independent of database/runtime
    // health. A backend may be temporarily unavailable when the tool is called;
    // that is a runtime result, not a change to the MCP tool contract.
    JsonRpcResponse::success(id, mcp_contract::tools_list_result())
}

#[cfg(test)]
mod tool_list_tests {
    use super::*;

    #[test]
    fn tools_list_matches_the_versioned_contract_and_dispatch_table() {
        let response = handle_tools_list(Some(serde_json::json!(1)));
        let tools = response
            .result
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|result| result.get("tools"))
            .and_then(Value::as_array)
            .expect("tools/list result should contain a tools array");

        assert_eq!(
            Value::Array(tools.clone()),
            mcp_contract::tool_definitions()
        );
        assert_eq!(DISPATCHED_TOOL_NAMES, mcp_contract::TOOL_NAMES);
        assert!(tools
            .iter()
            .any(|tool| { tool.get("name").and_then(Value::as_str) == Some("search_nl") }));
    }
}

#[cfg(test)]
#[test]
fn interactive_delivery_requires_the_original_unexpired_unlock() {
    let credentials = CredentialManagerState::new(std::path::PathBuf::new());
    credentials.set_session_timeout(-1);
    credentials.update_auth_time();
    let admitted = credentials.valid_session_marker().unwrap();
    assert!(require_same_session(&credentials, admitted).is_ok());

    credentials.invalidate_session();
    assert!(require_same_session(&credentials, admitted).is_err());
    credentials.update_auth_time();
    let new_session = credentials.valid_session_marker().unwrap();
    assert!(require_same_session(&credentials, admitted).is_err());
    assert!(require_same_session(&credentials, new_session).is_ok());

    credentials.set_session_timeout(0);
    assert!(require_same_session(&credentials, new_session).is_err());
}

// ==================== Tool dispatch ====================

macro_rules! define_mcp_tool_dispatch {
    ($($name:literal => $handler:ident),+ $(,)?) => {
        #[cfg(test)]
        const DISPATCHED_TOOL_NAMES: &[&str] = &[$($name),+];

        async fn dispatch_mcp_tool(
            app_handle: &tauri::AppHandle,
            tool_name: &str,
            args: Value,
        ) -> Result<Value, String> {
            match tool_name {
                $($name => $handler(app_handle, args).await,)+
                _ => Err(format!("Unknown tool: {}", tool_name)),
            }
        }
    };
}

define_mcp_tool_dispatch!(
    "get_snapshots_by_time_range" => tool_get_snapshots,
    "get_snapshot_details" => tool_get_snapshot_details,
    "search_ocr_text" => tool_search_ocr,
    "search_nl" => tool_search_nl,
    "get_smart_clusters" => tool_get_smart_clusters,
    "get_smart_cluster_ocr_corpus" => tool_get_smart_cluster_ocr_corpus,
    "get_smart_cluster_summary" => tool_get_smart_cluster_summary,
    "get_recap_days" => tool_get_recap_days,
    "get_recap_day" => tool_get_recap_day,
    "search_recaps" => tool_search_recaps,
    "upsert_smart_cluster_summary" => tool_upsert_smart_cluster_summary,
    "delete_smart_cluster_summary" => tool_delete_smart_cluster_summary,
);

/// Runs one contract tool in-process.
///
/// The MCP HTTP handler and the built-in AI search share this entry point, so
/// both see the same session check, maintenance gate and privacy filtering.
pub async fn call_tool(
    app_handle: &tauri::AppHandle,
    tool_name: &str,
    args: Value,
) -> Result<Value, String> {
    call_tool_with_session(app_handle, tool_name, args, std::convert::identity).await?
}

/// HTTP prepares its serialized response before rechecking authorization. The
/// in-process caller likewise receives its result only after the final check.
async fn call_tool_with_session<T>(
    app_handle: &tauri::AppHandle,
    tool_name: &str,
    args: Value,
    prepare: impl FnOnce(Result<Value, String>) -> T,
) -> Result<T, String> {
    if crate::maintenance::is_active() {
        return Err(crate::maintenance::MAINTENANCE_IN_PROGRESS.into());
    }
    mcp_contract::validate_arguments(tool_name, &args)?;
    let credentials = app_handle.state::<Arc<CredentialManagerState>>();
    let admitted = credentials
        .valid_session_marker()
        .ok_or(INTERACTIVE_AUTH_REQUIRED)?;
    let response = prepare(evaluate_tool(app_handle, tool_name, args).await);
    require_same_session(&credentials, admitted)?;
    Ok(response)
}

async fn evaluate_tool(
    app_handle: &tauri::AppHandle,
    tool_name: &str,
    args: Value,
) -> Result<Value, String> {
    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let privacy_revision = if mcp_contract::is_write_tool(tool_name) {
        None
    } else {
        Some(filter.require_dictionaries()?)
    };
    let mut result = dispatch_mcp_tool(app_handle, tool_name, args).await?;
    if let Some(key) = page::list_key(&result) {
        result["returned_count"] = result[key].as_array().unwrap().len().into();
    }
    if let Some(revision) = privacy_revision {
        filter.require_revision(revision)?;
    }
    Ok(result)
}

async fn handle_tools_call(
    state: &McpServerInner,
    id: Option<Value>,
    params: Option<Value>,
) -> Response {
    let params = match params {
        Some(p) => p,
        None => {
            return Json(JsonRpcResponse::error(id, -32602, "Missing params".into()))
                .into_response()
        }
    };

    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    tracing::info!("MCP tools/call: tool={}", tool_name);

    match call_tool_with_session(&state.app_handle, tool_name, args, |result| {
        Json(tool_call_response(id.clone(), result)).into_response()
    })
    .await
    {
        Ok(response) => response,
        Err(error) => Json(tool_call_response(id, Err(error))).into_response(),
    }
}

fn tool_call_response(id: Option<Value>, result: Result<Value, String>) -> JsonRpcResponse {
    match result {
        Ok(content) => JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": content.to_string() }],
                "isError": false
            }),
        ),
        Err(e) => JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{"type": "text", "text": mcp_contract::error_payload(&e).to_string()}],
                "isError": true
            }),
        ),
    }
}

// ==================== Privacy filtering ====================

pub(crate) use crate::sensitive_filter::{
    filter_identity, filter_joined_text, filter_url, Rejected,
};

fn ocr_layout(blocks: &[OcrResult]) -> Vec<(&str, Option<pii::Bounds>)> {
    blocks
        .iter()
        .map(|block| {
            (
                block.text.as_str(),
                pii::Bounds::from_points(&block.box_coords),
            )
        })
        .collect()
}

/// The OCR blocks of one screenshot, with context from nearby labels and
/// card numbers spanning multiple boxes.
pub(crate) fn filter_ocr_blocks(
    filter: &SensitiveFilterState,
    mode: FilterMode,
    blocks: Vec<OcrResult>,
) -> Result<Vec<OcrResult>, Rejected> {
    let findings = filter.inspect_ocr_blocks(&ocr_layout(&blocks));
    let mut kept = Vec::with_capacity(blocks.len());
    for (mut block, finding) in blocks.into_iter().zip(findings) {
        if let Some(text) = filter_segment_with_findings(filter, mode, &block.text, &finding)? {
            block.text = text;
            kept.push(block);
        }
    }
    Ok(kept)
}

fn split_card_ocr_ids(
    storage: &StorageState,
    filter: &SensitiveFilterState,
    hits: &[SearchResult],
) -> Result<HashSet<i64>, String> {
    if !filter.filters_bank_cards() {
        return Ok(HashSet::new());
    }
    // Search returns one OCR box per hit. Load neighbours in one batch only
    // for boxes that are short numeric fragments.
    let mut screenshots: Vec<_> = hits
        .iter()
        .filter(|hit| pii::is_bank_card_fragment(&hit.text))
        .map(|hit| hit.screenshot_id)
        .collect();
    screenshots.sort_unstable();
    screenshots.dedup();
    let blocks = storage.get_ocr_blocks_by_screenshot_ids(&screenshots)?;
    Ok(blocks
        .into_values()
        .flat_map(|blocks| {
            let marked = pii::split_bank_card_blocks(&ocr_layout(&blocks));
            blocks
                .into_iter()
                .zip(marked)
                .filter_map(|(block, marked)| marked.then_some(block.id))
        })
        .collect())
}

fn filter_ocr_hit(
    filter: &SensitiveFilterState,
    mode: FilterMode,
    mut hit: SearchResult,
    split_card: bool,
) -> Option<Value> {
    if let Some(title) = hit.window_title.take() {
        hit.window_title = Some(filter_identity(filter, mode, &title).ok()?);
    }
    let findings = if split_card {
        filter.inspect_bank_card_fragment(&hit.text)
    } else {
        filter.inspect(&hit.text, pii::Context::default())
    };
    hit.text = filter_segment_with_findings(filter, mode, &hit.text, &findings).ok()??;
    if findings
        .pii
        .iter()
        .any(|span| span.kind == pii::PiiKind::BankCard)
    {
        // The unfiltered match terms can repeat digits hidden from the text.
        hit.match_evidence = None;
    }
    Some(wire::ocr_hit(&hit))
}

fn text_flagged(filter: &SensitiveFilterState, text: &str) -> bool {
    filter.inspect(text, pii::Context::default()).is_flagged()
}

fn masked(filter: &SensitiveFilterState, text: &str) -> String {
    let findings = filter.inspect(text, pii::Context::default());
    filter.masked_text(text, &findings)
}

// ==================== Tool implementations ====================

const CENSORED_LABEL: &str = "[censored]";

fn value_flagged(filter: &SensitiveFilterState, value: &Value) -> bool {
    match value {
        Value::String(s) => text_flagged(filter, s),
        Value::Array(items) => items.iter().any(|v| value_flagged(filter, v)),
        Value::Object(map) => map.values().any(|v| value_flagged(filter, v)),
        _ => false,
    }
}

fn mask_json_strings(filter: &SensitiveFilterState, value: &mut Value) {
    match value {
        Value::String(s) => {
            if text_flagged(filter, s) {
                *s = masked(filter, s);
            }
        }
        Value::Array(items) => {
            for item in items {
                mask_json_strings(filter, item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                mask_json_strings(filter, item);
            }
        }
        _ => {}
    }
}

fn cleanse_smart_cluster_summary(
    mut summary: SmartClusterSummaryRecord,
    filter: &SensitiveFilterState,
) -> Option<SmartClusterSummaryRecord> {
    let flagged = |text: &Option<String>| text.as_deref().is_some_and(|s| text_flagged(filter, s));
    let title = flagged(&summary.title);
    let body = flagged(&summary.summary);
    let ocr = flagged(&summary.ocr_summary);
    let key_points = summary
        .key_points
        .as_ref()
        .is_some_and(|v| value_flagged(filter, v));
    let evidence = summary
        .evidence
        .as_ref()
        .is_some_and(|v| value_flagged(filter, v));

    if !(title || body || ocr || key_points || evidence) {
        return Some(summary);
    }

    match filter.mode() {
        FilterMode::Mask => {
            for (hit, field) in [
                (title, &mut summary.title),
                (body, &mut summary.summary),
                (ocr, &mut summary.ocr_summary),
            ] {
                if let (true, Some(text)) = (hit, field.as_mut()) {
                    *text = masked(filter, text);
                }
            }
            if let Some(value) = summary.key_points.as_mut() {
                mask_json_strings(filter, value);
            }
            if let Some(value) = summary.evidence.as_mut() {
                mask_json_strings(filter, value);
            }
            Some(summary)
        }
        FilterMode::RemoveParagraph => {
            for (hit, field) in [
                (title, &mut summary.title),
                (body, &mut summary.summary),
                (ocr, &mut summary.ocr_summary),
            ] {
                if hit {
                    *field = Some(CENSORED_LABEL.to_string());
                }
            }
            if key_points {
                summary.key_points = None;
            }
            if evidence {
                summary.evidence = None;
            }
            Some(summary)
        }
        FilterMode::Reject => None,
    }
}

fn cleanse_smart_cluster_record(
    mut cluster: crate::storage::smart_cluster::SmartClusterRecord,
    filter: &SensitiveFilterState,
) -> Option<crate::storage::smart_cluster::SmartClusterRecord> {
    let flagged = |text: Option<&str>| text.is_some_and(|s| text_flagged(filter, s));
    let anchor = text_flagged(filter, &cluster.anchor_text);
    let display_name = flagged(cluster.display_name.as_deref());
    let process_name = flagged(cluster.last_process_name.as_deref());
    let window_title = flagged(cluster.last_window_title.as_deref());

    if !(anchor || display_name || process_name || window_title) {
        return Some(cluster);
    }

    match filter.mode() {
        FilterMode::Mask => {
            if anchor {
                cluster.anchor_text = masked(filter, &cluster.anchor_text);
            }
            for (hit, field) in [
                (display_name, &mut cluster.display_name),
                (process_name, &mut cluster.last_process_name),
                (window_title, &mut cluster.last_window_title),
            ] {
                if let (true, Some(text)) = (hit, field.as_mut()) {
                    *text = masked(filter, text);
                }
            }
            Some(cluster)
        }
        FilterMode::RemoveParagraph => {
            if anchor {
                cluster.anchor_text = CENSORED_LABEL.to_string();
            }
            for (hit, field) in [
                (display_name, &mut cluster.display_name),
                (process_name, &mut cluster.last_process_name),
                (window_title, &mut cluster.last_window_title),
            ] {
                if hit {
                    *field = Some(CENSORED_LABEL.to_string());
                }
            }
            Some(cluster)
        }
        FilterMode::Reject => None,
    }
}

#[cfg(test)]
mod smart_cluster_filter_tests {
    use super::*;
    use crate::sensitive_filter::SensitiveFilterState;
    use crate::storage::smart_cluster::SmartClusterRecord;

    fn cluster() -> SmartClusterRecord {
        SmartClusterRecord {
            id: 1,
            anchor_text: "research notes".to_string(),
            display_name: Some("Research".to_string()),
            threshold: 0.5,
            enabled: true,
            dominant_color: None,
            created_at: String::new(),
            updated_at: String::new(),
            assignment_count: Some(1),
            recent_assignment_count: Some(1),
            last_assigned_at: None,
            last_process_name: None,
            last_window_title: None,
            summary: None,
        }
    }

    fn filter_with_mode(mode: &str) -> SensitiveFilterState {
        let filter = SensitiveFilterState::with_test_words(&["alice", "chrome", "private"]);
        let mut config = filter.get_config();
        config.mode = mode.to_string();
        filter.update_config(config);
        filter
    }

    #[test]
    fn rejects_clusters_when_any_new_metadata_field_is_sensitive() {
        let filter = filter_with_mode("reject");

        for field in ["display_name", "last_process_name", "last_window_title"] {
            let mut record = cluster();
            match field {
                "display_name" => record.display_name = Some("alice's notes".to_string()),
                "last_process_name" => record.last_process_name = Some("chrome".to_string()),
                "last_window_title" => {
                    record.last_window_title = Some("private portal".to_string())
                }
                _ => unreachable!(),
            }
            assert!(
                cleanse_smart_cluster_record(record, &filter).is_none(),
                "sensitive {field} should reject the cluster"
            );
        }
    }

    #[test]
    fn masks_new_metadata_fields_without_changing_safe_fields() {
        let filter = filter_with_mode("mask");
        let mut record = cluster();
        record.display_name = Some("alice's notes".to_string());
        record.last_process_name = Some("chrome".to_string());
        record.last_window_title = Some("private portal".to_string());

        let result = cleanse_smart_cluster_record(record, &filter).expect("cluster retained");

        assert_eq!(result.anchor_text, "research notes");
        assert!(result.display_name.unwrap().contains('█'));
        assert!(result.last_process_name.unwrap().contains('█'));
        assert!(result.last_window_title.unwrap().contains('█'));
    }

    #[test]
    fn censors_new_metadata_fields_in_remove_paragraph_mode() {
        let filter = filter_with_mode("remove_paragraph");
        let mut record = cluster();
        record.display_name = Some("alice's notes".to_string());
        record.last_process_name = Some("chrome".to_string());
        record.last_window_title = Some("private portal".to_string());

        let result = cleanse_smart_cluster_record(record, &filter).expect("cluster retained");

        assert_eq!(result.display_name.as_deref(), Some(CENSORED_LABEL));
        assert_eq!(result.last_process_name.as_deref(), Some(CENSORED_LABEL));
        assert_eq!(result.last_window_title.as_deref(), Some(CENSORED_LABEL));
    }

    #[test]
    fn personal_information_counts_like_a_sensitive_word() {
        let filter = filter_with_mode("remove_paragraph");
        let mut record = cluster();
        record.last_window_title = Some("13812345678 - 微信".to_string());

        let result = cleanse_smart_cluster_record(record, &filter).expect("cluster retained");

        assert_eq!(result.last_window_title.as_deref(), Some(CENSORED_LABEL));
        assert_eq!(result.anchor_text, "research notes");
    }
}

#[cfg(test)]
mod privacy_filter_tests {
    use super::*;

    fn filter(mode: FilterMode) -> SensitiveFilterState {
        let filter = SensitiveFilterState::with_test_words(&["private"]);
        let mut config = filter.get_config();
        config.mode = mode.as_str().to_string();
        filter.update_config(config);
        filter
    }

    fn block(id: i64, text: &str, left: f64, top: f64) -> OcrResult {
        let (right, bottom) = (left + 200.0, top + 20.0);
        OcrResult {
            id,
            screenshot_id: 1,
            text_layout: None,
            text: text.to_string(),
            confidence: 0.99,
            box_coords: vec![
                vec![left, top],
                vec![right, top],
                vec![right, bottom],
                vec![left, bottom],
            ],
            created_at: String::new(),
        }
    }

    fn texts(blocks: &[OcrResult]) -> Vec<&str> {
        blocks.iter().map(|block| block.text.as_str()).collect()
    }

    #[test]
    fn default_mode_removes_only_the_affected_segments() {
        let filter = SensitiveFilterState::with_test_words(&["private"]);
        assert_eq!(filter.mode(), FilterMode::RemoveParagraph);
        let blocks = vec![
            block(1, "会议纪要", 10.0, 10.0),
            block(2, "联系人手机 13812345678", 10.0, 40.0),
            block(3, "private roadmap", 10.0, 70.0),
            block(4, "下周三发布", 10.0, 100.0),
        ];

        let kept = filter_ocr_blocks(&filter, filter.mode(), blocks).unwrap();

        assert_eq!(texts(&kept), ["会议纪要", "下周三发布"]);
    }

    #[test]
    fn a_label_in_a_neighbouring_block_counts() {
        // Sixteen digits after OCR dropped two: an ID number only next to its label.
        let filter = filter(FilterMode::RemoveParagraph);
        let value = block(2, "1355782003011497", 300.0, 10.0);

        let alone =
            filter_ocr_blocks(&filter, FilterMode::RemoveParagraph, vec![value.clone()]).unwrap();
        assert_eq!(texts(&alone), ["1355782003011497"]);

        let label = block(1, "身份证号", 10.0, 10.0);
        let kept =
            filter_ocr_blocks(&filter, FilterMode::RemoveParagraph, vec![label, value]).unwrap();
        assert_eq!(texts(&kept), ["身份证号"]);
    }

    #[test]
    fn reject_withholds_the_record_and_mask_labels_the_match() {
        let blocks = || vec![block(1, "手机 13812345678", 10.0, 10.0)];
        assert!(
            filter_ocr_blocks(&filter(FilterMode::Reject), FilterMode::Reject, blocks()).is_err()
        );

        let kept =
            filter_ocr_blocks(&filter(FilterMode::Mask), FilterMode::Mask, blocks()).unwrap();
        assert_eq!(texts(&kept), ["手机 [PHONE_NUMBER]"]);
    }

    #[test]
    fn bank_card_split_across_ocr_blocks_uses_the_selected_filter_mode() {
        let blocks = || {
            vec![
                block(1, "2233", 10.0, 10.0),
                block(2, "0012", 216.0, 12.0),
                block(3, "3456", 422.0, 11.0),
                block(4, "0020", 628.0, 10.0),
                block(5, "2026", 10.0, 45.0),
            ]
        };

        for mode in [
            FilterMode::RemoveParagraph,
            FilterMode::Mask,
            FilterMode::Reject,
        ] {
            let filter = filter(mode);
            let mut config = filter.get_config();
            config.pii_entities = vec![pii::PiiKind::BankCard.name().into()];
            filter.update_config(config);
            let kept = filter_ocr_blocks(&filter, mode, blocks());
            match mode {
                FilterMode::RemoveParagraph => assert_eq!(texts(&kept.unwrap()), ["2026"]),
                FilterMode::Mask => assert_eq!(
                    texts(&kept.unwrap()),
                    [
                        "[CN_BANK_CARD]",
                        "[CN_BANK_CARD]",
                        "[CN_BANK_CARD]",
                        "[CN_BANK_CARD]",
                        "2026"
                    ]
                ),
                FilterMode::Reject => assert!(kept.is_err()),
            }
        }

        let mode = FilterMode::RemoveParagraph;
        let filter = filter(mode);
        let mut separated = blocks();
        separated[3] = block(4, "0020", 800.0, 10.0);
        let kept = filter_ocr_blocks(&filter, mode, separated).unwrap();
        assert_eq!(texts(&kept), ["2233", "0012", "3456", "0020", "2026"]);

        let mut config = filter.get_config();
        config
            .pii_entities
            .retain(|kind| kind != pii::PiiKind::BankCard.name());
        filter.update_config(config);
        let kept = filter_ocr_blocks(&filter, mode, blocks()).unwrap();
        assert_eq!(texts(&kept), ["2233", "0012", "3456", "0020", "2026"]);
    }

    #[cfg(windows)]
    #[test]
    fn bank_card_fragment_in_ocr_search_is_masked_before_the_agent_receives_it() {
        use crate::storage::{OcrResultInput, SaveScreenshotRequest};

        let directory = tempfile::tempdir().unwrap();
        let credentials =
            crate::credential_manager::cng_tests::storage_credentials(directory.path());
        let storage = StorageState::new(directory.path().into(), credentials);
        storage.initialize().unwrap();
        let blocks = ["2233", "0012", "3456", "0020"]
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                let block = block(index as i64, text, 10.0 + 206.0 * index as f64, 10.0);
                OcrResultInput {
                    text: block.text,
                    confidence: block.confidence,
                    box_coords: block.box_coords,
                    text_layout: None,
                }
            })
            .collect();
        let saved = storage
            .save_screenshot(&SaveScreenshotRequest {
                image_data: "AA==".into(),
                image_hash: "split-card-fixture".into(),
                width: 900,
                height: 100,
                window_title: None,
                process_name: None,
                metadata: None,
                ocr_results: Some(blocks),
                source: None,
                page_url: None,
                page_icon: None,
                visible_links: None,
            })
            .unwrap();
        assert_eq!(saved.added, 4);
        assert_eq!(storage.process_lazy_indexing_batch().unwrap(), 4);
        let mut hits = storage
            .search_text("0012", 20, 0, false, None, None, None, None)
            .unwrap();
        assert_eq!(hits.len(), 1);
        let mode = FilterMode::Mask;
        let filter = filter(mode);
        let split_cards = split_card_ocr_ids(&storage, &filter, &hits).unwrap();
        let hit = hits.pop().unwrap();
        assert!(hit.match_evidence.is_some());
        let split_card = split_cards.contains(&hit.id);
        let result = filter_ocr_hit(&filter, mode, hit, split_card).unwrap();
        assert_eq!(result["text"], "[CN_BANK_CARD]");
        assert!(result.get("match_evidence").is_none());
    }

    #[test]
    fn titles_urls_and_joined_snippets() {
        let mode = FilterMode::RemoveParagraph;
        let filter = filter(mode);

        assert_eq!(
            filter_identity(&filter, mode, "微信 - 张三").unwrap(),
            "微信 - 张三"
        );
        assert_eq!(
            filter_identity(&filter, mode, "13812345678 - 通话").unwrap(),
            CENSORED_LABEL
        );
        assert_eq!(
            filter_url(&filter, mode, "https://example.com/u?tel=138%201234%205678").unwrap(),
            CENSORED_LABEL
        );
        assert_eq!(
            filter_url(&filter, mode, "https://example.com/docs").unwrap(),
            "https://example.com/docs"
        );
        // A snippet joins several segments, so the whole text is replaced.
        assert_eq!(
            filter_joined_text(&filter, mode, "项目进展 联系 13812345678 下周发布").unwrap(),
            CENSORED_LABEL
        );
        assert_eq!(
            filter_joined_text(&filter, mode, "项目进展 下周发布").unwrap(),
            "项目进展 下周发布"
        );
        assert_eq!(
            filter_joined_text(&filter, mode, "2233 0012 3456 0120").unwrap(),
            CENSORED_LABEL
        );
    }

    #[test]
    fn visible_links_filter_destinations_even_when_labels_are_clean() {
        let url = "https://example.com/u?tel=138%201234%205678";
        for mode in [FilterMode::RemoveParagraph, FilterMode::Mask] {
            assert_eq!(
                filter_visible_link(&filter(mode), mode, "Example", url).unwrap(),
                Some(("Example".into(), CENSORED_LABEL.into()))
            );
        }
        let mode = FilterMode::Reject;
        assert!(filter_visible_link(&filter(mode), mode, "Example", url).is_err());
        let clean = "https://example.com/docs";
        assert_eq!(
            filter_visible_link(&filter(mode), mode, "Example", clean).unwrap(),
            Some(("Example".into(), clean.into()))
        );
    }

    #[test]
    fn long_numbers_are_masked_in_kept_segments_when_enabled() {
        let filter = filter(FilterMode::RemoveParagraph);
        let order = || vec![block(1, "订单编号：203496817759901245", 10.0, 10.0)];

        let kept = filter_ocr_blocks(&filter, FilterMode::RemoveParagraph, order()).unwrap();
        assert_eq!(texts(&kept), ["订单编号：203496817759901245"]);

        let mut config = filter.get_config();
        config.pii_mask_long_numbers = true;
        filter.update_config(config);
        let kept = filter_ocr_blocks(&filter, FilterMode::RemoveParagraph, order()).unwrap();
        assert_eq!(texts(&kept), ["订单编号：[LONG_NUMBER]"]);
    }
}

async fn tool_get_snapshots(app_handle: &tauri::AppHandle, args: Value) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;
    let page = Page::parse(&args, 500, 500)?;
    let range = mcp_contract::TimeRange::from_args(&args, true)?;
    let (start_ts, end_ts) = range.storage_seconds();
    let (start_ts, end_ts) = (start_ts.unwrap(), end_ts.unwrap());
    if start_ts > end_ts {
        return Ok(page.complete(vec![]));
    }

    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let filter = filter.inner().clone();

    tokio::task::spawn_blocking(move || {
        let mode = filter.mode();
        let records = storage.screenshots().in_time_range_paged(
            start_ts,
            end_ts,
            page.offset as i64,
            page.limit as i64,
        )?;
        // Metadata only: a flagged title or URL is replaced, or the record is
        // withheld in reject mode.
        Ok::<_, String>(page.filtered(records, |mut r| {
            if let Some(title) = r.window_title.take() {
                r.window_title = Some(filter_identity(&filter, mode, &title).ok()?);
            }
            if let Some(url) = r.page_url.take() {
                r.page_url = Some(filter_url(&filter, mode, &url).ok()?);
            }
            Some(wire::screenshot(&r))
        }))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

async fn tool_get_snapshot_details(
    app_handle: &tauri::AppHandle,
    args: Value,
) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;

    let id = mcp_contract::screenshot_id(&args)?;
    let page = Page::parse(&args, 100, 500)?;
    let include_coords = args
        .get("include_coords")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let filter = filter.inner().clone();

    let result = tokio::task::spawn_blocking(move || {
        let Some(mut r) = storage.screenshots().by_id(id)? else {
            return Ok(None);
        };
        r.metadata = None;
        r.page_icon = None;
        let ocr_results = storage.get_screenshot_ocr_results(r.id)?;
        let mode = filter.mode();

        let cleanse = || -> Result<Vec<OcrResult>, Rejected> {
            if let Some(title) = r.window_title.take() {
                r.window_title = Some(filter_identity(&filter, mode, &title)?);
            }
            if let Some(url) = r.page_url.take() {
                r.page_url = Some(filter_url(&filter, mode, &url)?);
            }
            if let Some(links) = r.visible_links.take() {
                let mut kept = Vec::with_capacity(links.len());
                for link in links {
                    if let Some((text, url)) =
                        filter_visible_link(&filter, mode, &link.text, &link.url)?
                    {
                        kept.push(crate::storage::VisibleLink { text, url });
                    }
                }
                r.visible_links = (!kept.is_empty()).then_some(kept);
            }
            filter_ocr_blocks(&filter, mode, ocr_results)
        };
        let cleansed = cleanse();
        Ok::<_, String>(Some(cleansed.map(|ocr| (r, ocr))))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))??;

    let mut result = snapshot_details_result(id, result, include_coords)?;
    page.complete_field(&mut result, "ocr_results");
    Ok(result)
}

fn snapshot_details_result(
    id: i64,
    result: Option<Result<(crate::storage::ScreenshotRecord, Vec<OcrResult>), Rejected>>,
    include_coords: bool,
) -> Result<Value, String> {
    let (r, ocr_results) = match result {
        None => {
            return Err(format!("SNAPSHOT_NOT_FOUND: Screenshot {id} was not found"));
        }
        Some(Err(Rejected)) => {
            return Err("PRIVACY_REJECTED: Rejected by user's privacy settings".into());
        }
        Some(Ok(cleansed)) => cleansed,
    };

    Ok(wire::details(&r, &ocr_results, include_coords))
}

async fn tool_search_ocr(app_handle: &tauri::AppHandle, args: Value) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;

    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or("Missing required parameter: query")?
        .to_string();
    let page = Page::parse(&args, 20, 500)?;
    let fuzzy = args.get("fuzzy").and_then(|v| v.as_bool()).unwrap_or(true);
    let process_names: Option<Vec<String>> = args
        .get("process_names")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let (start_time, end_time) =
        mcp_contract::TimeRange::from_args(&args, false)?.storage_seconds();
    if matches!((start_time, end_time), (Some(a), Some(b)) if a > b) {
        return Ok(page.complete(vec![]));
    }
    let categories: Option<Vec<String>> = args
        .get("categories")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let filter = filter.inner().clone();

    tokio::task::spawn_blocking(move || {
        let mode = filter.mode();
        let results = storage.search_text(
            &query,
            page.limit as i32,
            page.offset as i32,
            fuzzy,
            process_names,
            start_time,
            end_time,
            categories,
        )?;
        let split_cards = split_card_ocr_ids(&storage, &filter, &results)?;
        Ok::<_, String>(page.filtered(results, |hit| {
            let split_card = split_cards.contains(&hit.id);
            filter_ocr_hit(&filter, mode, hit, split_card)
        }))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))?
}

async fn tool_search_nl(app_handle: &tauri::AppHandle, args: Value) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;

    let query = args
        .get("query")
        .and_then(Value::as_str)
        .ok_or("Missing required parameter: query")?
        .to_string();
    let page = Page::parse(&args, 20, crate::clip_query::MAX_CLIP_RESULTS as usize)?;
    let process_names: Vec<String> = args
        .get("process_names")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let range = mcp_contract::TimeRange::from_args(&args, false)?;
    let (start_time, end_time) = range.storage_seconds();
    if matches!((start_time, end_time), (Some(a), Some(b)) if a > b) {
        return Ok(page.complete(vec![]));
    }

    // Use the same Rust CLIP path as the application search surface.
    let items = crate::clip_query::search(
        app_handle,
        crate::clip_query::ClipQueryRequest::new(
            &query,
            Some(page.limit as u64),
            Some(page.offset as u64),
            &process_names,
            start_time,
            end_time,
        ),
    )
    .await?;

    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let mode = filter.mode();
    let scanned = items.len();
    let items: Vec<(usize, Value)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(position, mut item)| {
            let title = item
                .get("metadata")
                .and_then(|m| m.get("window_title"))
                .and_then(Value::as_str)
                .or_else(|| item.get("window_title").and_then(Value::as_str))
                .map(str::to_string);
            if let Some(title) = title {
                let title = Value::String(filter_identity(&filter, mode, &title).ok()?);
                if let Some(meta) = item.get_mut("metadata").and_then(Value::as_object_mut) {
                    if meta.contains_key("window_title") {
                        meta.insert("window_title".into(), title.clone());
                    }
                }
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("window_title".into(), title);
                }
            }
            // The snippet joins several OCR segments; see filter_joined_text.
            let snippet = item
                .get("ocr_text")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(snippet) = snippet {
                let snippet = filter_joined_text(&filter, mode, &snippet).ok()?;
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("ocr_text".into(), Value::String(snippet));
                }
            }
            Some((position, item))
        })
        .collect();

    // Resolve screenshot_ids from image_hash and clean up output
    let hashes: Vec<String> = items
        .iter()
        .filter_map(|(_, item)| {
            item.get("image_path")
                .and_then(|v| v.as_str())
                .and_then(|p| p.strip_prefix("memory://"))
                .map(String::from)
        })
        .collect();

    let hash_to_id = if !hashes.is_empty() {
        let storage = app_handle.state::<Arc<StorageState>>();
        let storage = storage.inner().clone();
        tokio::task::spawn_blocking(move || storage.batch_get_screenshot_ids_by_hash(&hashes))
            .await
            .map_err(|e| format!("Task join error: {:?}", e))??
    } else {
        std::collections::HashMap::new()
    };

    // Build clean output: add screenshot_id, flatten metadata, remove internal fields
    let cleaned: Vec<Value> = items
        .iter()
        .filter_map(|(position, item)| {
            let image_path = item
                .get("image_path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let screenshot_id = image_path
                .strip_prefix("memory://")
                .and_then(|hash| hash_to_id.get(hash))?;
            let mut value = wire::visual_hit(item, *screenshot_id);
            value["result_offset"] = (page.offset + position).into();
            range
                .contains(value["captured_at_ms"].as_i64())
                .then_some(value)
        })
        .collect();

    Ok(page.exported(cleaned, scanned))
}

async fn tool_get_smart_clusters(
    app_handle: &tauri::AppHandle,
    args: Value,
) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;
    let page = Page::parse(&args, 50, 200)?;

    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let filter = filter.inner().clone();

    let clusters = tokio::task::spawn_blocking(move || {
        let clusters = storage.list_smart_clusters()?;
        let clusters: Vec<_> = clusters
            .into_iter()
            .filter_map(|mut c| {
                c = cleanse_smart_cluster_record(c, &filter)?;
                c.summary = c
                    .summary
                    .and_then(|summary| cleanse_smart_cluster_summary(summary, &filter));
                Some(c)
            })
            .collect();
        Ok::<_, String>(clusters)
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))??;

    Ok(page.complete(
        clusters
            .iter()
            .map(|cluster| wire::archive(serde_json::json!(cluster)))
            .collect(),
    ))
}

async fn tool_get_smart_cluster_ocr_corpus(
    app_handle: &tauri::AppHandle,
    args: Value,
) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;

    let cluster_id = args
        .get("cluster_id")
        .or_else(|| args.get("smart_cluster_id"))
        .and_then(|v| v.as_i64())
        .ok_or("Missing required parameter: cluster_id")?;
    let page = Page::parse(&args, 50, 200)?;
    let include_empty_ocr = args
        .get("include_empty_ocr")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let filter = filter.inner().clone();

    let mut result = tokio::task::spawn_blocking(move || {
        let mode = filter.mode();
        let pages = storage.list_smart_cluster_ocr_corpus_blocks(
            cluster_id,
            page.offset as i64,
            page.limit as i64,
        )?;
        Ok::<_, String>(page.filtered(pages, |(mut item, blocks)| {
            if let Some(title) = item.window_title.take() {
                item.window_title = Some(filter_identity(&filter, mode, &title).ok()?);
            }
            // Rebuilt from the remaining segments, joined with spaces as
            // the unfiltered corpus is.
            let kept = filter_ocr_blocks(&filter, mode, blocks).ok()?;
            item.ocr_text = kept
                .iter()
                .map(|block| block.text.as_str())
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !include_empty_ocr && item.ocr_text.trim().is_empty() {
                return None;
            }
            Some(wire::corpus_item(&item))
        }))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))??;

    result["cluster_id"] = cluster_id.into();
    Ok(result)
}

async fn tool_get_smart_cluster_summary(
    app_handle: &tauri::AppHandle,
    args: Value,
) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;

    let cluster_id = args
        .get("cluster_id")
        .or_else(|| args.get("smart_cluster_id"))
        .and_then(|v| v.as_i64())
        .ok_or("Missing required parameter: cluster_id")?;
    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let filter = app_handle.state::<Arc<SensitiveFilterState>>();
    let filter = filter.inner().clone();

    let summary = tokio::task::spawn_blocking(move || {
        let summary = storage.get_smart_cluster_summary(cluster_id)?;
        Ok::<_, String>(summary.and_then(|s| cleanse_smart_cluster_summary(s, &filter)))
    })
    .await
    .map_err(|e| format!("Task join error: {:?}", e))??;

    Ok(serde_json::json!({
        "cluster_id": cluster_id,
        "summary": summary.map(|summary| wire::archive(serde_json::json!(summary))),
    }))
}

async fn tool_upsert_smart_cluster_summary(
    app_handle: &tauri::AppHandle,
    args: Value,
) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;

    let cluster_id = args
        .get("cluster_id")
        .or_else(|| args.get("smart_cluster_id"))
        .and_then(|v| v.as_i64())
        .ok_or("Missing required parameter: cluster_id")?;
    let as_string = |name: &str| {
        args.get(name)
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
    };
    let as_value = |name: &str| args.get(name).filter(|v| !v.is_null()).cloned();
    let input = SmartClusterSummaryUpsert {
        smart_cluster_id: cluster_id,
        title: as_string("title"),
        summary: as_string("summary"),
        ocr_summary: as_string("ocr_summary"),
        key_points: as_value("key_points"),
        evidence: as_value("evidence"),
        source_snapshot_count: args.get("source_snapshot_count").and_then(|v| v.as_i64()),
        source_hash: as_string("source_hash"),
        model_provider: as_string("model_provider"),
        model_name: as_string("model_name"),
        prompt_version: as_string("prompt_version"),
    };

    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let saved = tokio::task::spawn_blocking(move || storage.upsert_smart_cluster_summary(&input))
        .await
        .map_err(|e| format!("Task join error: {:?}", e))??;

    Ok(serde_json::json!({
        "status": "ok",
        "summary": wire::archive(serde_json::json!(saved)),
    }))
}

async fn tool_delete_smart_cluster_summary(
    app_handle: &tauri::AppHandle,
    args: Value,
) -> Result<Value, String> {
    require_authenticated_session(app_handle)?;

    let cluster_id = args
        .get("cluster_id")
        .or_else(|| args.get("smart_cluster_id"))
        .and_then(|v| v.as_i64())
        .ok_or("Missing required parameter: cluster_id")?;
    let storage = app_handle.state::<Arc<StorageState>>();
    let storage = storage.inner().clone();
    let deleted =
        tokio::task::spawn_blocking(move || storage.delete_smart_cluster_summary(cluster_id))
            .await
            .map_err(|e| format!("Task join error: {:?}", e))??;

    Ok(serde_json::json!({
        "status": "ok",
        "deleted": deleted,
        "cluster_id": cluster_id,
    }))
}

// ==================== Server lifecycle ====================

/// Start the MCP HTTP server.
/// Automatically stops any existing server before starting. The caller must hold
/// [`McpRuntimeState::lock_lifecycle`] for the complete operation.
pub async fn start_server(
    app_handle: tauri::AppHandle,
    port: u16,
    token_hash: [u8; 32],
) -> Result<(), String> {
    use tauri::Manager;

    // Stop any existing server first
    {
        let mcp_runtime = app_handle.state::<McpRuntimeState>();
        stop_server(&mcp_runtime).await;
    }

    let inner = Arc::new(McpServerInner {
        app_handle: app_handle.clone(),
        token_hash,
    });

    let app = Router::new()
        .route("/mcp", post(handle_mcp))
        .layer(middleware::from_fn_with_state(
            inner.clone(),
            auth_middleware,
        ))
        .layer(CorsLayer::permissive())
        .with_state(inner);

    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();

    // Keep the default exclusive bind behavior. On Windows, enabling
    // SO_REUSEADDR can allow another local process to share a listener port,
    // which would undermine the smoke test's ownership check.
    let socket =
        tokio::net::TcpSocket::new_v4().map_err(|e| format!("Failed to create socket: {}", e))?;
    socket
        .bind(addr)
        .map_err(|e| format!("Failed to bind port {}: {}", port, e))?;
    let listener = socket
        .listen(1024)
        .map_err(|e| format!("Failed to listen on port {}: {}", port, e))?;

    tracing::info!("MCP server listening on http://127.0.0.1:{}/mcp", port);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let handle = tokio::spawn(async move {
        // Use select! so that when shutdown_rx fires, the serve future
        // (including TcpListener) is synchronously dropped by Rust's
        // ownership rules, immediately freeing the port.
        tokio::select! {
            res = axum::serve(listener, app) => {
                if let Err(e) = res {
                    tracing::error!("MCP server error: {:?}", e);
                }
            }
            _ = shutdown_rx => {
                tracing::info!("MCP server shutdown signal received");
            }
        }
    });

    let mcp_runtime = app_handle.state::<McpRuntimeState>();
    mcp_runtime.clear_last_error();
    {
        let mut guard = mcp_runtime
            .server_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(handle);
    }
    {
        let mut guard = mcp_runtime
            .shutdown_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(shutdown_tx);
    }
    mcp_runtime.set_active_port(port);
    *mcp_runtime.mode.lock().unwrap_or_else(|e| e.into_inner()) = "interactive";
    mcp_runtime.bump_generation();

    Ok(())
}

/// Stop the MCP HTTP server. The caller must hold
/// [`McpRuntimeState::lock_lifecycle`] for the complete operation.
pub async fn stop_server(mcp_runtime: &McpRuntimeState) {
    // Clear this before tearing down the task so no status or probe can mistake
    // a listener that is in the process of stopping for an active endpoint.
    mcp_runtime.clear_active_port();
    *mcp_runtime.mode.lock().unwrap_or_else(|e| e.into_inner()) = "interactive";
    mcp_runtime.bump_generation();

    // Send shutdown signal — select! in the server task will drop the
    // serve future (and TcpListener).
    let tx = {
        let mut guard = mcp_runtime
            .shutdown_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    if let Some(tx) = tx {
        let _ = tx.send(());
        tracing::info!("MCP shutdown signal sent");
    }
    let handle = {
        let mut guard = mcp_runtime
            .server_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    if let Some(mut handle) = handle {
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
        tracing::info!("MCP server task joined");
    }
}

/// Auto-start the MCP server on app launch (called from setup if mcp_enabled).
///
/// v2 MCP tokens are encrypted with the Windows Hello master key, so auto-start
/// intentionally fails with AUTH_REQUIRED while CarbonPaper is locked. The
/// renderer-visible status remains enabled/not running until the user unlocks
/// and explicitly starts MCP again.
pub async fn auto_start(
    app_handle: tauri::AppHandle,
    credential_state: &CredentialManagerState,
    storage_state: &StorageState,
    mcp_runtime: &McpRuntimeState,
) -> Result<(), String> {
    let _lifecycle_guard = mcp_runtime.lock_lifecycle().await;
    auto_start_under_lifecycle(app_handle, credential_state, storage_state, mcp_runtime).await
}

pub(crate) async fn auto_start_under_lifecycle(
    app_handle: tauri::AppHandle,
    credential_state: &CredentialManagerState,
    storage_state: &StorageState,
    mcp_runtime: &McpRuntimeState,
) -> Result<(), String> {
    if storage_state.agent_access_enabled() {
        return crate::agent_access::start_reader(app_handle, storage_state, mcp_runtime).await;
    }
    let policy = storage_state.load_policy()?;

    let port = port_from_policy(&policy);

    let encrypted_b64 = policy
        .get("mcp_token_encrypted")
        .and_then(|v| v.as_str())
        .ok_or("No MCP token found in policy")?;

    let token = match mcp_token::decrypt_token(credential_state, encrypted_b64) {
        Ok(token) => token,
        Err(e) => {
            mcp_runtime.set_last_error(e.clone());
            let state = if e.contains("AUTH_REQUIRED") {
                "pending_auth"
            } else {
                "error"
            };
            let _ = app_handle.emit(
                "mcp-status-changed",
                serde_json::json!({ "state": state, "error": e.clone() }),
            );
            return Err(e);
        }
    };
    let token_hash = mcp_token::hash_token(&token);

    mcp_runtime.set_token_hash(token_hash);

    match start_server(app_handle.clone(), port, token_hash).await {
        Ok(()) => Ok(()),
        Err(e) => {
            mcp_runtime.set_last_error(e.clone());
            let _ = app_handle.emit(
                "mcp-status-changed",
                serde_json::json!({ "state": "error", "error": e.clone() }),
            );
            Err(e)
        }
    }
}

pub async fn restore_if_enabled(
    app_handle: tauri::AppHandle,
    credential_state: &CredentialManagerState,
    storage_state: &StorageState,
    mcp_runtime: &McpRuntimeState,
) -> Result<bool, String> {
    let _lifecycle_guard = mcp_runtime.lock_lifecycle().await;
    let policy = storage_state.load_policy()?;
    let enabled = policy
        .get("mcp_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if !enabled || mcp_runtime.is_running() {
        return Ok(false);
    }

    match auto_start_under_lifecycle(
        app_handle.clone(),
        credential_state,
        storage_state,
        mcp_runtime,
    )
    .await
    {
        Ok(()) => {
            let _ = app_handle.emit(
                "mcp-status-changed",
                serde_json::json!({ "state": "running" }),
            );
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// Get the configured port from policy.
pub(crate) fn port_from_policy(policy: &Value) -> u16 {
    policy
        .get("mcp_port")
        .and_then(|v| v.as_u64())
        .and_then(|v| u16::try_from(v).ok())
        .filter(|port| *port != 0)
        .unwrap_or(DEFAULT_MCP_PORT)
}

#[cfg(test)]
mod runtime_state_tests {
    use super::*;

    #[test]
    fn policy_port_rejects_zero_and_values_outside_u16() {
        assert_eq!(port_from_policy(&serde_json::json!({ "mcp_port": 1 })), 1);
        assert_eq!(
            port_from_policy(&serde_json::json!({ "mcp_port": 65535 })),
            65535
        );
        assert_eq!(
            port_from_policy(&serde_json::json!({ "mcp_port": 0 })),
            DEFAULT_MCP_PORT
        );
        assert_eq!(
            port_from_policy(&serde_json::json!({ "mcp_port": 65536 })),
            DEFAULT_MCP_PORT
        );
    }
}
