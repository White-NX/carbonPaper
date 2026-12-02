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

#[cfg(test)]
type TestBroker = Arc<dyn Fn(BrokerRequest) -> Result<BrokerResponse, BrokerError> + Send + Sync>;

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
    #[cfg(test)]
    test_broker: Option<TestBroker>,
    #[cfg(test)]
    test_sync_wait_delays_ms: Option<&'static [u64]>,
}

const READ_CONCURRENCY: usize = 4;
const CACHE_IDLE: Duration = Duration::from_secs(60);
const SYNC_WAIT_DELAYS_MS: &[u64] = &[25, 50, 75, 100, 150, 200, 200, 200];
const MAX_VIEW_CHANGE_ATTEMPTS: usize = 3;

type QueryEmbedding = (String, String, Vec<f32>);

#[derive(Default)]
struct QueryEmbeddingCache {
    clip: Option<QueryEmbedding>,
    minilm: Option<Option<QueryEmbedding>>,
}

#[derive(Clone)]
struct AuthorizedSession {
    context: AgentRequestContext,
    token_hash: String,
}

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

    fn sync_wait_delays_ms(&self) -> &'static [u64] {
        #[cfg(test)]
        if let Some(delays) = self.test_sync_wait_delays_ms {
            return delays;
        }
        SYNC_WAIT_DELAYS_MS
    }

    async fn broker_call(&self, request: BrokerRequest) -> Result<BrokerResponse, BrokerError> {
        #[cfg(test)]
        if let Some(handler) = &self.test_broker {
            return handler(request);
        }
        broker(request).await
    }

    async fn authorize_with_wait(
        &self,
        token_hash: &str,
    ) -> Result<AgentRequestContext, BrokerError> {
        let delays = self.sync_wait_delays_ms();
        let mut attempt = 0;
        loop {
            match self
                .broker_call(BrokerRequest::AgentAuthorize {
                    token_hash: token_hash.to_owned(),
                })
                .await
            {
                Ok(BrokerResponse::AgentContext(context))
                    if context.dataset_id == self.binding.dataset_id
                        && context.generation == self.binding.generation =>
                {
                    return Ok(context);
                }
                Ok(_) => return Err(BrokerError::AccessDenied),
                Err(BrokerError::Busy) => {
                    let Some(&delay_ms) = delays.get(attempt) else {
                        return Err(BrokerError::Busy);
                    };
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Err(error) => return Err(error),
            }
        }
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

fn sync_incomplete_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": {
                "code": "AGENT_SYNC_INCOMPLETE",
                "message": "CarbonPaper text preparation or synchronization is incomplete"
            }
        })),
    )
        .into_response()
}

fn service_unavailable_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Agent authorization service unavailable",
    )
        .into_response()
}

fn unauthorized_rpc_response(id: Option<Value>) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(rpc_error(
            id,
            -32001,
            "Credential is invalid, expired or revoked",
        )),
    )
        .into_response()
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
    match state.authorize_with_wait(&token_hash).await {
        Ok(context) => {
            request.extensions_mut().insert(AuthorizedSession {
                context,
                token_hash,
            });
            next.run(request).await
        }
        Err(BrokerError::Busy) => sync_incomplete_response(),
        Err(BrokerError::Unavailable) => service_unavailable_response(),
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            "Credential is invalid, expired or revoked",
        )
            .into_response(),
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
    Extension(session): Extension<AuthorizedSession>,
    Json(request): Json<RpcRequest>,
) -> Response {
    let id = request.id;
    if request.jsonrpc != "2.0" {
        return Json(rpc_error(id, -32600, "Invalid JSON-RPC version")).into_response();
    }
    let mut context = session.context;
    let mut embeddings = QueryEmbeddingCache::default();
    for attempt in 0..MAX_VIEW_CHANGE_ATTEMPTS {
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
                let params = request.params.as_ref().unwrap_or(&Value::Null);
                let name = params["name"].as_str().unwrap_or_default().to_string();
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let outcome = call_with_cache(
                    state.clone(),
                    context.source_revision,
                    name,
                    args,
                    &mut embeddings,
                )
                .await;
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
        match state
            .broker_call(BrokerRequest::AgentCheck {
                context: context.clone(),
            })
            .await
        {
            Ok(BrokerResponse::Ok) => return Json(result).into_response(),
            Err(BrokerError::Busy) => {
                if attempt + 1 >= MAX_VIEW_CHANGE_ATTEMPTS {
                    return sync_incomplete_response();
                }
                match state.authorize_with_wait(&session.token_hash).await {
                    Ok(refreshed) => context = refreshed,
                    Err(BrokerError::Busy) => return sync_incomplete_response(),
                    Err(BrokerError::Unavailable) => return service_unavailable_response(),
                    Err(_) => return unauthorized_rpc_response(id),
                }
            }
            Err(BrokerError::Unavailable) => return service_unavailable_response(),
            _ => return unauthorized_rpc_response(id),
        }
    }
    sync_incomplete_response()
}
#[cfg(test)]
async fn call(
    state: Arc<ReaderState>,
    revision: i64,
    name: String,
    args: Value,
) -> Result<Value, String> {
    let mut cache = QueryEmbeddingCache::default();
    call_with_cache(state, revision, name, args, &mut cache).await
}
async fn call_with_cache(
    state: Arc<ReaderState>,
    revision: i64,
    name: String,
    args: Value,
    cache: &mut QueryEmbeddingCache,
) -> Result<Value, String> {
    if matches!(
        name.as_str(),
        "upsert_smart_cluster_summary" | "delete_smart_cluster_summary"
    ) {
        return Err("READ_ONLY_GRANT: Unattended credentials authorize text reads only".into());
    }
    mcp_contract::validate_arguments(&name, &args)?;
    let semantic = name == "search_nl" || name == "search_recaps" && args["mode"] != "keyword";
    if name == "search_recaps" {
        let started = Instant::now();
        let scope = recap::CorpusScope::for_search(&args)?;
        let corpus = state.recap_corpus(revision, scope).await?;
        let query = if semantic && corpus.has_indexed_chunks() {
            if cache.minilm.is_none() {
                // Queue model work separately so it cannot take every database read permit.
                let _semantic_permit = state
                    .semantic_requests
                    .acquire()
                    .await
                    .map_err(|_| "AGENT_UNAVAILABLE")?;
                let computed = state
                    .models
                    .embed_minilm(args["query"].as_str().unwrap().to_string())
                    .await
                    .ok();
                cache.minilm = Some(computed);
            }
            cache.minilm.as_ref().and_then(Clone::clone)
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
        if cache.clip.is_none() {
            // Queue model work separately so it cannot take every database read permit.
            let _semantic_permit = state
                .semantic_requests
                .acquire()
                .await
                .map_err(|_| "AGENT_UNAVAILABLE")?;
            let computed = state
                .models
                .embed_clip(args["query"].as_str().unwrap().to_string())
                .await?;
            cache.clip = Some(computed);
        }
        cache.clip.clone()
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

fn build_router(state: Arc<ReaderState>) -> Router {
    Router::new()
        .route("/mcp", post(handle))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), authorize))
        .with_state(state)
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
        #[cfg(test)]
        test_broker: None,
        #[cfg(test)]
        test_sync_wait_delays_ms: None,
    });
    ReaderState::reap_idle(&state);
    let router = build_router(state);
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
            test_broker: None,
            test_sync_wait_delays_ms: None,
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

    async fn send_mcp_http(port: u16, token: &str, body: &Value) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let payload = body.to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        );
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let response = String::from_utf8(raw).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, body.to_string())
    }

    fn test_reader_state(
        binding: AgentViewBinding,
        key: Zeroizing<Vec<u8>>,
        repo: AgentRepository,
        broker: TestBroker,
    ) -> Arc<ReaderState> {
        let filter = Arc::new(SensitiveFilterState::default());
        Arc::new(ReaderState {
            binding,
            key,
            repositories: Mutex::new(vec![repo]),
            filters: Mutex::new(ReaderFilters {
                revision: None,
                filter,
            }),
            corpus: tokio::sync::Mutex::new(None),
            models: QueryModels::new(PathBuf::new(), PathBuf::new(), PathBuf::new(), false),
            reads: Arc::new(tokio::sync::Semaphore::new(READ_CONCURRENCY)),
            semantic_requests: tokio::sync::Semaphore::new(READ_CONCURRENCY),
            _runtime_locks: Vec::new(),
            app_version: "0.9.2".into(),
            test_broker: Some(broker),
            test_sync_wait_delays_ms: Some(&[5, 5, 5]),
        })
    }

    async fn spawn_test_server(state: Arc<ReaderState>) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });
        (port, handle)
    }

    fn test_context(binding: &AgentViewBinding, revision: i64) -> AgentRequestContext {
        AgentRequestContext {
            grant_id: "grant-1".into(),
            owner: "S-1-5-21-test".into(),
            dataset_id: binding.dataset_id.clone(),
            generation: binding.generation.clone(),
            authorization_revision: 1,
            grant_revision: 1,
            source_revision: revision,
        }
    }

    #[tokio::test]
    async fn authorize_waits_for_transient_sync_and_distinguishes_503_from_401() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_dir, mut writer, binding) = crate::reader_tests::fixture();
        let key = Zeroizing::new(vec![7; 32]);
        writer
            .apply(&ExportEvent {
                dataset_id: binding.dataset_id.clone(),
                generation: binding.generation.clone(),
                revision: 1,
                change: TextChange::Put {
                    record: TextRecord::Privacy(SensitiveFilterConfig::default()),
                },
            })
            .unwrap();
        let repo =
            AgentRepository::open(Path::new(&binding.view_path), &key, &binding, true).unwrap();

        let mode = Arc::new(AtomicUsize::new(0));
        let auth_calls = Arc::new(AtomicUsize::new(0));
        let broker_mode = mode.clone();
        let broker_calls = auth_calls.clone();
        let broker_binding = binding.clone();
        let broker: TestBroker = Arc::new(move |request| match request {
            BrokerRequest::AgentAuthorize { .. } => {
                let n = broker_calls.fetch_add(1, Ordering::SeqCst);
                match broker_mode.load(Ordering::SeqCst) {
                    // Transient Busy on first two attempts, then ready.
                    0 if n < 2 => Err(BrokerError::Busy),
                    0 => Ok(BrokerResponse::AgentContext(test_context(
                        &broker_binding,
                        1,
                    ))),
                    // Persistent Busy -> HTTP 503 AGENT_SYNC_INCOMPLETE.
                    1 => Err(BrokerError::Busy),
                    // Invalid/revoked credential -> immediate HTTP 401.
                    _ => Err(BrokerError::AccessDenied),
                }
            }
            BrokerRequest::AgentCheck { .. } => Ok(BrokerResponse::Ok),
            _ => Err(BrokerError::InvalidRequest),
        });

        let state = test_reader_state(binding, key, repo, broker);
        let (port, server) = spawn_test_server(state).await;
        let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});

        let (status, _) = send_mcp_http(port, "valid-token", &ping).await;
        assert_eq!(status, 200);
        assert_eq!(auth_calls.load(Ordering::SeqCst), 3);

        mode.store(1, Ordering::SeqCst);
        let (status, body) = send_mcp_http(port, "valid-token", &ping).await;
        assert_eq!(status, 503);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"]["code"], "AGENT_SYNC_INCOMPLETE");

        mode.store(2, Ordering::SeqCst);
        let before = auth_calls.load(Ordering::SeqCst);
        let (status, _) = send_mcp_http(port, "revoked-token", &ping).await;
        assert_eq!(status, 401);
        assert_eq!(auth_calls.load(Ordering::SeqCst) - before, 1);

        server.abort();
    }

    #[tokio::test]
    async fn in_flight_view_change_retries_or_returns_503_while_revocation_returns_401() {
        use crate::types::SnapshotText;
        use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

        let (_dir, mut writer, binding) = crate::reader_tests::fixture();
        let key = Zeroizing::new(vec![7; 32]);
        let publish_privacy = |writer: &mut AgentRepository, revision: i64| {
            writer
                .apply(&ExportEvent {
                    dataset_id: binding.dataset_id.clone(),
                    generation: binding.generation.clone(),
                    revision,
                    change: TextChange::Put {
                        record: TextRecord::Privacy(SensitiveFilterConfig::default()),
                    },
                })
                .unwrap();
        };
        publish_privacy(&mut writer, 1);
        let repo =
            AgentRepository::open(Path::new(&binding.view_path), &key, &binding, true).unwrap();

        let writer = Arc::new(Mutex::new(writer));
        let current_revision = Arc::new(AtomicI64::new(1));
        let scenario = Arc::new(AtomicUsize::new(0));
        let broker_writer = writer.clone();
        let broker_rev = current_revision.clone();
        let broker_scenario = scenario.clone();
        let broker_binding = binding.clone();
        let broker: TestBroker = Arc::new(move |request| match request {
            BrokerRequest::AgentAuthorize { .. } => Ok(BrokerResponse::AgentContext(test_context(
                &broker_binding,
                broker_rev.load(Ordering::SeqCst),
            ))),
            BrokerRequest::AgentCheck { context } => match broker_scenario.load(Ordering::SeqCst) {
                // Scenario 0: simulate a background capture landing during the first attempt.
                0 if context.source_revision == 1 => {
                    let mut w = broker_writer.lock().unwrap();
                    w.apply_batch(&[
                        ExportEvent {
                            dataset_id: broker_binding.dataset_id.clone(),
                            generation: broker_binding.generation.clone(),
                            revision: 2,
                            change: TextChange::Put {
                                record: TextRecord::Snapshot(SnapshotText {
                                    screenshot_id: 99,
                                    captured_at_ms: Some(5_000),
                                    window_title: Some("captured mid-request".into()),
                                    process_name: Some("editor.exe".into()),
                                    status: "committed".into(),
                                    ..Default::default()
                                }),
                            },
                        },
                        ExportEvent {
                            dataset_id: broker_binding.dataset_id.clone(),
                            generation: broker_binding.generation.clone(),
                            revision: 2,
                            change: TextChange::Put {
                                record: TextRecord::Privacy(SensitiveFilterConfig::default()),
                            },
                        },
                    ])
                    .unwrap();
                    broker_rev.store(2, Ordering::SeqCst);
                    Err(BrokerError::Busy)
                }
                0 if context.source_revision == broker_rev.load(Ordering::SeqCst) => {
                    Ok(BrokerResponse::Ok)
                }
                0 => Err(BrokerError::Busy),
                // Scenario 1: persistent view churn -> must return HTTP 503, never 401.
                1 => Err(BrokerError::Busy),
                // Scenario 2: credential revoked mid-request -> must return HTTP 401.
                2 => Err(BrokerError::AccessDenied),
                // Scenario 3: authorization service unavailable -> HTTP 503, not 401.
                _ => Err(BrokerError::Unavailable),
            },
            _ => Err(BrokerError::InvalidRequest),
        });

        let state = test_reader_state(binding, key, repo, broker);
        let (port, server) = spawn_test_server(state).await;
        let query = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "get_snapshots_by_time_range",
                "arguments": {"start_ms": 0, "end_ms": 10_000}
            }
        });

        // Scenario 0: mid-request capture transparently retries at revision 2 and succeeds.
        let (status, body) = send_mcp_http(port, "valid-token", &query).await;
        assert_eq!(status, 200);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        let tool_text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(tool_text.contains("captured mid-request"), "{tool_text}");

        // Scenario 1: persistent Busy returns 503 AGENT_SYNC_INCOMPLETE, never 401.
        scenario.store(1, Ordering::SeqCst);
        let (status, body) = send_mcp_http(port, "valid-token", &query).await;
        assert_eq!(status, 503);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"]["code"], "AGENT_SYNC_INCOMPLETE");

        // Scenario 2: mid-request credential revocation fails closed with 401 (-32001).
        scenario.store(2, Ordering::SeqCst);
        let (status, body) = send_mcp_http(port, "valid-token", &query).await;
        assert_eq!(status, 401);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"]["code"], -32001);

        // Scenario 3: unavailable broker during AgentCheck returns 503, not 401.
        scenario.store(3, Ordering::SeqCst);
        let (status, _) = send_mcp_http(port, "valid-token", &query).await;
        assert_eq!(status, 503);

        server.abort();
    }
}
