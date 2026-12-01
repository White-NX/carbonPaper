use crate::{
    dispatcher,
    embeddings::QueryModels,
    mcp_contract, recap,
    repository::AgentRepository,
    sensitive_filter::{SensitiveFilterConfig, SensitiveFilterState},
};
use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use carbonpaper_app_bound::protocol::{
    AgentRequestContext, AgentViewBinding, BrokerError, Request as BrokerRequest,
    Response as BrokerResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReaderConfiguration {
    pub generation: String,
    pub port: u16,
    pub models_root: PathBuf,
    pub onnx_models_root: PathBuf,
    pub app_version: String,
}

struct ReaderState {
    binding: AgentViewBinding,
    key: Zeroizing<Vec<u8>>,
    repositories: Mutex<Vec<AgentRepository>>,
    filters: Mutex<ReaderFilters>,
    corpus: tokio::sync::Mutex<Option<CachedCorpus>>,
    models: QueryModels,
    reads: Arc<tokio::sync::Semaphore>,
    semantic_requests: tokio::sync::Semaphore,
    _runtime_locks: Vec<std::fs::File>,
    app_version: String,
}

const READ_CONCURRENCY: usize = 4;
const CACHE_IDLE: Duration = Duration::from_secs(60);

struct ReaderFilters {
    revision: Option<i64>,
    filter: Arc<SensitiveFilterState>,
}

impl ReaderFilters {
    fn update(&mut self, revision: i64, config: SensitiveFilterConfig) {
        if self.filter.get_config() != config {
            self.filter = Arc::new(self.filter.with_config(config));
        }
        self.revision = Some(revision);
    }
}

struct CachedCorpus {
    revision: i64,
    scope: recap::CorpusScope,
    corpus: Arc<recap::Corpus>,
    last_used: Instant,
}

impl ReaderState {
    fn filters(
        &self,
        repo: &AgentRepository,
        revision: i64,
    ) -> Result<Arc<SensitiveFilterState>, String> {
        {
            let filters = self.filters.lock().unwrap();
            if filters.revision == Some(revision) {
                return Ok(filters.filter.clone());
            }
        }
        let config = repo
            .get("privacy", "settings")?
            .ok_or("AGENT_PRIVACY_FILTER_UNAVAILABLE")?;
        repo.require_revision(revision)?;
        let mut filters = self.filters.lock().unwrap();
        if filters.revision.is_some_and(|current| current > revision) {
            return Err("AGENT_SYNC_INCOMPLETE: Text view changed during request".into());
        }
        if filters.revision != Some(revision) {
            filters.update(revision, config);
        }
        Ok(filters.filter.clone())
    }

    async fn read<T: Send + 'static>(
        self: &Arc<Self>,
        revision: i64,
        work: impl FnOnce(&AgentRepository, &Self) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let permit = self
            .reads
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "AGENT_UNAVAILABLE")?;
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            // A disconnected client can stop waiting while a blocking read still runs.
            let _permit = permit;
            let idle = state.repositories.lock().unwrap().pop();
            let repo = match idle {
                Some(repo) => repo,
                None => AgentRepository::open(
                    Path::new(&state.binding.view_path),
                    &state.key,
                    &state.binding,
                    true,
                )?,
            };
            let result = (|| {
                repo.require_revision(revision)?;
                let result = work(&repo, &state)?;
                repo.require_revision(revision)?;
                Ok(result)
            })();
            state.repositories.lock().unwrap().push(repo);
            result
        })
        .await
        .map_err(|_| "AGENT_READER_FAILED".to_string())?
    }

    async fn recap_corpus(
        self: &Arc<Self>,
        revision: i64,
        scope: recap::CorpusScope,
    ) -> Result<Arc<recap::Corpus>, String> {
        // Wait for a corpus build asynchronously, before taking a read permit.
        let mut cache = self.corpus.lock().await;
        if let Some(entry) = cache.as_mut().filter(|entry| {
            entry.revision == revision
                && entry.scope.covers(&scope)
                && entry.last_used.elapsed() < CACHE_IDLE
        }) {
            entry.last_used = Instant::now();
            return Ok(entry.corpus.clone());
        }
        let (corpus, scope) = self
            .read(revision, move |repo, state| {
                repo.require_complete()?;
                let filter = state.filters(repo, revision)?;
                Ok((Arc::new(recap::load_corpus(repo, &filter, &scope)?), scope))
            })
            .await?;
        let retired = cache.replace(CachedCorpus {
            revision,
            scope,
            corpus: corpus.clone(),
            last_used: Instant::now(),
        });
        drop(cache);
        drop(retired);
        Ok(corpus)
    }

    fn reap_idle(state: &Arc<Self>) {
        let state = Arc::downgrade(state);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CACHE_IDLE / 2).await;
                let Some(state) = state.upgrade() else { break };
                if let Ok(mut cache) = state.corpus.try_lock() {
                    if cache
                        .as_ref()
                        .is_some_and(|entry| entry.last_used.elapsed() >= CACHE_IDLE)
                    {
                        let retired = cache.take();
                        drop(cache);
                        drop(retired);
                    }
                }
                state.models.evict_idle(CACHE_IDLE);
            }
        });
    }
}
async fn broker(request: BrokerRequest) -> Result<BrokerResponse, BrokerError> {
    tokio::task::spawn_blocking(move || carbonpaper_app_bound::windows::transport::call(request))
        .await
        .map_err(|_| BrokerError::Unavailable)?
}

async fn authorize(
    State(state): State<Arc<ReaderState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(secret) = request
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .filter(|s| s.len() <= 256)
    else {
        return (StatusCode::UNAUTHORIZED, "Bearer credential required").into_response();
    };
    let token_hash = hex::encode(Sha256::digest(secret.as_bytes()));
    match broker(BrokerRequest::AgentAuthorize{token_hash}).await {
        Ok(BrokerResponse::AgentContext(context)) if context.dataset_id==state.binding.dataset_id && context.generation==state.binding.generation=>{request.extensions_mut().insert(context);next.run(request).await},
        Err(BrokerError::Busy)=>(StatusCode::SERVICE_UNAVAILABLE,Json(json!({"error":{"code":"AGENT_SYNC_INCOMPLETE","message":"CarbonPaper text preparation or synchronization is incomplete"}}))).into_response(),
        Err(BrokerError::Unavailable)=>(StatusCode::SERVICE_UNAVAILABLE,"Agent authorization service unavailable").into_response(),
        _=>(StatusCode::UNAUTHORIZED,"Credential is invalid, expired or revoked").into_response(),
    }
}

#[derive(Deserialize)]
struct RpcRequest {
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}
fn rpc(id: Option<Value>, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn rpc_error(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
async fn handle(
    State(state): State<Arc<ReaderState>>,
    Extension(context): Extension<AgentRequestContext>,
    Json(request): Json<RpcRequest>,
) -> Response {
    let id = request.id;
    if request.jsonrpc != "2.0" {
        return Json(rpc_error(id, -32600, "Invalid JSON-RPC version")).into_response();
    }
    let result = match request.method.as_str() {
        "initialize" => rpc(
            id.clone(),
            json!({"protocolVersion":mcp_contract::MCP_PROTOCOL_VERSION,"capabilities":{"tools":{}},
            "serverInfo":{"name":"CarbonPaper","version":state.app_version},
            "instructions":"Unattended, read-only text access. Tool schema v3 uses screenshot_id, captured_at_ms and half-open Unix millisecond time ranges. Images, files and write tools are unavailable."}),
        ),
        "ping" | "notifications/initialized" => rpc(id.clone(), json!({})),
        "tools/list" => rpc(id.clone(), dispatcher::tools_list()),
        "tools/call" => {
            let params = request.params.unwrap_or(Value::Null);
            let name = params["name"].as_str().unwrap_or_default().to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let outcome = call(state, context.source_revision, name, args).await;
            let failed = outcome.is_err();
            let output = crate::page::fit(
                outcome.unwrap_or_else(|e| mcp_contract::error_payload(&e)),
                100_000,
            );
            rpc(
                id.clone(),
                json!({"content":[{"type":"text","text":output.to_string()}],"isError":failed}),
            )
        }
        _ => rpc_error(id.clone(), -32601, "Method not found"),
    };
    // No serialized history leaves this process after a grant, dataset, source
    // or privacy revision changes, including an already admitted request.
    match broker(BrokerRequest::AgentCheck { context }).await {
        Ok(BrokerResponse::Ok) => Json(result).into_response(),
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(rpc_error(
                id,
                -32001,
                "Credential or text view changed during request",
            )),
        )
            .into_response(),
    }
}
async fn call(
    state: Arc<ReaderState>,
    revision: i64,
    name: String,
    args: Value,
) -> Result<Value, String> {
    if matches!(
        name.as_str(),
        "upsert_smart_cluster_summary" | "delete_smart_cluster_summary"
    ) {
        return Err("READ_ONLY_GRANT: Unattended credentials authorize text reads only".into());
    }
    mcp_contract::validate_arguments(&name, &args)?;
    let semantic = name == "search_nl" || name == "search_recaps" && args["mode"] != "keyword";
    // Queue model work separately so it cannot take every database read permit.
    let _semantic_permit = if semantic {
        Some(
            state
                .semantic_requests
                .acquire()
                .await
                .map_err(|_| "AGENT_UNAVAILABLE")?,
        )
    } else {
        None
    };
    if name == "search_recaps" {
        let started = Instant::now();
        let scope = recap::CorpusScope::for_search(&args)?;
        let corpus = state.recap_corpus(revision, scope).await?;
        let query = if semantic && corpus.has_indexed_chunks() {
            state
                .models
                .embed_minilm(args["query"].as_str().unwrap().to_string())
                .await
                .ok()
        } else {
            None
        };
        return state
            .read(revision, move |repo, _| {
                repo.require_complete()?;
                let vector = query
                    .as_ref()
                    .map(|(id, rev, v)| (id.as_str(), rev.as_str(), v.as_slice()));
                recap::search_corpus(&corpus, &args, vector, started)
            })
            .await;
    }
    let query = if name == "search_nl" {
        Some(
            state
                .models
                .embed_clip(args["query"].as_str().unwrap().to_string())
                .await?,
        )
    } else {
        None
    };
    state
        .read(revision, move |repo, state| {
            let filter = state.filters(repo, revision)?;
            let vector = query
                .as_ref()
                .map(|(id, rev, v)| (id.as_str(), rev.as_str(), v.as_slice()));
            dispatcher::call(repo, &filter, &name, args, vector)
        })
        .await
}

pub async fn serve(configuration: ReaderConfiguration) -> Result<(), String> {
    if configuration.port == 0 {
        return Err("AGENT_INVALID_PORT".into());
    }
    let identity = carbonpaper_app_bound::windows::identity::inspect_process(std::process::id())
        .map_err(|e| e.to_string())?;
    let verified = carbonpaper_app_bound::windows::identity::verify_main(identity)
        .map_err(|e| e.to_string())?;
    if verified.principal.role != carbonpaper_app_bound::protocol::RuntimeRole::McpReader {
        return Err("AGENT_READER_IDENTITY_DENIED".into());
    }
    let runtime_root = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .ok_or("AGENT_RUNTIME_MISSING")?
        .to_path_buf();
    let (manifest, _) =
        carbonpaper_app_bound::manifest::read_manifest(&runtime_root).map_err(|e| e.to_string())?;
    // Pin all executable, model runtime and dictionary bytes before accepting
    // traffic. User-downloadable model weights remain data, never executable code.
    let mut runtime_locks = Vec::new();
    for name in [
        "carbonpaper-semantic-worker.exe",
        "onnxruntime/1.24.2/onnxruntime.dll",
        "onnxruntime/1.24.2/onnxruntime_providers_shared.dll",
        "onnxruntime/1.24.2/DirectML.dll",
        "compliance_process/dicts/dict_01.dict.enc",
        "compliance_process/dicts/dict_02.dict.enc",
        "compliance_process/dicts/dict_03.dict.enc",
        "compliance_process/dicts/dict_04.dict.enc",
        "compliance_process/dicts/dict_05.dict.enc",
    ] {
        if let Some(expected) = manifest.files.get(name) {
            let mut file =
                carbonpaper_app_bound::windows::identity::locked_file(&runtime_root.join(name))
                    .map_err(|e| e.to_string())?;
            carbonpaper_app_bound::windows::identity::verify_file(&mut file, expected)
                .map_err(|e| e.to_string())?;
            runtime_locks.push(file);
        } else if name.contains("dict_") {
            return Err("AGENT_PRIVACY_FILTER_UNAVAILABLE".into());
        }
    }
    let BrokerResponse::AgentKeys(keys) = broker(BrokerRequest::AgentReaderKeys {
        generation: configuration.generation,
    })
    .await
    .map_err(|e| e.to_string())?
    else {
        return Err("AGENT_KEYS_UNAVAILABLE".into());
    };
    let key = Zeroizing::new(keys.content_key.0.clone());
    let binding = keys.binding;
    let filters = SensitiveFilterState::default();
    // The desktop synchronizes privacy configuration as encrypted typed data.
    let repo = AgentRepository::open(
        std::path::Path::new(&binding.view_path),
        &key,
        &binding,
        true,
    )?;
    repo.source()?;
    if let Some(config) = repo.get("privacy", "settings")? {
        filters.update_config(config);
    } else {
        return Err("AGENT_PRIVACY_FILTER_UNAVAILABLE".into());
    }
    filters.load_dicts(&runtime_root)?;
    let state = Arc::new(ReaderState {
        binding,
        key,
        repositories: Mutex::new(vec![repo]),
        filters: Mutex::new(ReaderFilters {
            revision: None,
            filter: Arc::new(filters),
        }),
        corpus: tokio::sync::Mutex::new(None),
        models: QueryModels::new(
            runtime_root,
            configuration.models_root,
            configuration.onnx_models_root,
            manifest
                .files
                .contains_key("carbonpaper-semantic-worker.exe")
                && manifest
                    .files
                    .contains_key("onnxruntime/1.24.2/onnxruntime.dll"),
        ),
        reads: Arc::new(tokio::sync::Semaphore::new(READ_CONCURRENCY)),
        semantic_requests: tokio::sync::Semaphore::new(READ_CONCURRENCY),
        _runtime_locks: runtime_locks,
        app_version: configuration.app_version,
    });
    ReaderState::reap_idle(&state);
    let router = Router::new()
        .route("/mcp", post(handle))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), authorize))
        .with_state(state);
    let socket = tokio::net::TcpSocket::new_v4().map_err(|e| e.to_string())?;
    socket
        .bind(([127, 0, 0, 1], configuration.port).into())
        .map_err(|e| format!("AGENT_PORT_UNAVAILABLE: {e}"))?;
    let listener = socket.listen(128).map_err(|e| e.to_string())?;
    println!("{}", json!({"state":"ready","port":configuration.port}));
    axum::serve(listener, router)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        sensitive_filter::FilterMode,
        types::{ExportEvent, TextChange, TextRecord},
    };

    #[tokio::test]
    async fn corpus_and_privacy_follow_the_published_revision() {
        let (_dir, mut writer, binding) = crate::reader_tests::fixture();
        let key = Zeroizing::new(vec![7; 32]);
        let repo =
            AgentRepository::open(Path::new(&binding.view_path), &key, &binding, true).unwrap();
        let publish = |writer: &mut AgentRepository, revision, config| {
            writer
                .apply(&ExportEvent {
                    dataset_id: binding.dataset_id.clone(),
                    generation: binding.generation.clone(),
                    revision,
                    change: TextChange::Put {
                        record: TextRecord::Privacy(config),
                    },
                })
                .unwrap();
        };
        let config = SensitiveFilterConfig::default();
        publish(&mut writer, 1, config.clone());
        let filter = Arc::new(SensitiveFilterState::with_test_words(&["private fixture"]));
        let state = Arc::new(ReaderState {
            binding: binding.clone(),
            key,
            repositories: Mutex::new(vec![repo]),
            filters: Mutex::new(ReaderFilters {
                revision: None,
                filter: filter.clone(),
            }),
            corpus: tokio::sync::Mutex::new(None),
            models: QueryModels::new(PathBuf::new(), PathBuf::new(), PathBuf::new(), false),
            reads: Arc::new(tokio::sync::Semaphore::new(READ_CONCURRENCY)),
            semantic_requests: tokio::sync::Semaphore::new(READ_CONCURRENCY),
            _runtime_locks: Vec::new(),
            app_version: String::new(),
        });
        let corpus = state
            .recap_corpus(1, recap::CorpusScope::All)
            .await
            .unwrap();
        let next_page = state
            .recap_corpus(1, recap::CorpusScope::All)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&corpus, &next_page));
        assert!(Arc::ptr_eq(&filter, &state.filters.lock().unwrap().filter));

        publish(&mut writer, 2, config.clone());
        let stale = call(
            state.clone(),
            1,
            "search_recaps".into(),
            json!({"query":"notes","mode":"keyword"}),
        )
        .await
        .unwrap_err();
        assert!(stale.starts_with("AGENT_SYNC_INCOMPLETE"));
        let updated = state
            .recap_corpus(2, recap::CorpusScope::All)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&corpus, &updated));
        assert!(Arc::ptr_eq(&filter, &state.filters.lock().unwrap().filter));

        publish(
            &mut writer,
            3,
            SensitiveFilterConfig {
                mode: "mask".into(),
                ..config
            },
        );
        state
            .recap_corpus(3, recap::CorpusScope::All)
            .await
            .unwrap();
        assert_eq!(filter.mode(), FilterMode::RemoveParagraph);
        let current_filter = state.filters.lock().unwrap().filter.clone();
        assert_eq!(current_filter.mode(), FilterMode::Mask);
        assert!(current_filter.contains_sensitive("private fixture"));
        assert_eq!(state.repositories.lock().unwrap().len(), 1);
    }
}
