//! Batch-capable ONNX semantic inference used only by the isolated ML worker.

use crate::ml_protocol::{MlError, MlErrorKind};
use crate::ml_protocol::{MlImageInput, MlProvider, MlSemanticModel, MlSemanticSession};
use crate::semantic_cancellation::RequestControl;
use crate::semantic_models::{
    estimated_cold_peak, read_model_cancellable, resolve_semantic_model_cancellable,
    ResolvedSemanticModel, SemanticPooling, SUPPORTED_SEMANTIC_MODELS,
};
use crate::semantic_session_cache::SessionCache;
use image::RgbImage;
use ort::{
    environment::Environment,
    ep,
    session::{builder::GraphOptimizationLevel, RunOptions, Session},
    value::Tensor,
};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokenizers::{
    EncodeInput, PaddingDirection, PaddingParams, PaddingStrategy, Tokenizer, TruncationParams,
};

#[derive(Debug)]
pub struct SemanticInference<T> {
    pub value: T,
    pub model_load_ms: f64,
    pub model_load_cpu_ms: f64,
    pub preprocess_ms: f64,
    pub inference_ms: f64,
}

#[derive(Debug)]
pub struct SemanticTokenization {
    pub batch: usize,
    pub sequence: usize,
    pub input_ids: Vec<i64>,
    pub attention_mask: Vec<i64>,
    pub token_type_ids: Vec<i64>,
}

pub struct SemanticEngine {
    environment: Environment,
    provider: MlProvider,
    dml_device_id: i32,
    models_root: PathBuf,
    onnx_models_root: PathBuf,
    sessions: SessionCache<LoadedModel>,
    request_control: Option<Arc<RequestControl>>,
}

struct LoadedModel {
    resolved: ResolvedSemanticModel,
    tokenizer: Tokenizer,
    session: Session,
    clip_preprocessor: Option<ClipPreprocessor>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClipPreprocessorConfig {
    size: serde_json::Value,
    image_mean: Vec<f32>,
    image_std: Vec<f32>,
    rescale_factor: f32,
}

#[derive(Debug, Clone)]
struct ClipPreprocessor {
    width: u32,
    height: u32,
    mean: [f32; 3],
    std: [f32; 3],
    rescale_factor: f32,
}

struct TokenizedBatch {
    batch: usize,
    sequence: usize,
    input_ids: Vec<i64>,
    attention_mask: Vec<i64>,
    token_type_ids: Vec<i64>,
}

impl SemanticEngine {
    pub fn new(
        environment: Environment,
        provider: MlProvider,
        dml_device_id: i32,
        models_root: PathBuf,
        onnx_models_root: PathBuf,
    ) -> Self {
        Self {
            environment,
            provider,
            dml_device_id,
            models_root,
            onnx_models_root,
            sessions: SessionCache::default(),
            request_control: None,
        }
    }

    pub fn supported_models(&self) -> Vec<MlSemanticModel> {
        SUPPORTED_SEMANTIC_MODELS
            .iter()
            .copied()
            .filter(|model| provider_supports_model(self.provider, *model))
            .collect()
    }

    pub fn provider(&self) -> MlProvider {
        self.provider
    }

    pub fn loaded_model(&self) -> Option<&ResolvedSemanticModel> {
        self.sessions.active().map(|loaded| &loaded.resolved)
    }

    pub fn resident_sessions(&self) -> Vec<MlSemanticSession> {
        self.sessions.resident_sessions()
    }

    pub fn unload(&mut self) {
        self.sessions.clear();
    }

    pub fn reclaim_sessions(&mut self) {
        self.sessions.reclaim(
            Instant::now(),
            None,
            crate::semantic_metrics::available_memory,
        );
    }

    pub fn prepare_session(
        &mut self,
        kind: MlSemanticSession,
        allow_recent_eviction: bool,
    ) -> Result<SemanticInference<()>, MlError> {
        let (model_load_ms, model_load_cpu_ms) =
            self.ensure_loaded_with_policy(kind, allow_recent_eviction)?;
        self.check_request()?;
        Ok(SemanticInference {
            value: (),
            model_load_ms,
            model_load_cpu_ms,
            preprocess_ms: 0.0,
            inference_ms: 0.0,
        })
    }

    pub fn begin_request(&mut self, control: Arc<RequestControl>) {
        self.request_control = Some(control);
    }

    pub fn end_request(&mut self) {
        // Loaded tokenizers have no input-dependent cache. Release the previous
        // request's cancellation/run-options state while retaining weights.
        self.request_control = None;
    }
    fn check_request(&self) -> Result<(), MlError> {
        self.request_control.as_ref().map_or(Ok(()), |c| c.check())
    }
    pub fn request_error(&self, error: MlError) -> MlError {
        self.check_request().err().unwrap_or(error)
    }
    fn run_options(&self) -> Result<Arc<RunOptions>, MlError> {
        self.request_control.as_ref().map_or_else(
            || {
                RunOptions::new()
                    .map(Arc::new)
                    .map_err(|e| MlError::new(MlErrorKind::Inference, e.to_string()))
            },
            |c| c.run_options(),
        )
    }

    pub fn embed_text(
        &mut self,
        model: MlSemanticModel,
        texts: &[String],
    ) -> Result<SemanticInference<Vec<Vec<f32>>>, MlError> {
        if model == MlSemanticModel::BgeRerankerV2M3 {
            return Err(MlError::new(
                MlErrorKind::InvalidRequest,
                "reranker does not expose text embeddings",
            ));
        }
        let options = self.run_options()?;
        let (model_load_ms, model_load_cpu_ms) =
            self.ensure_loaded(MlSemanticSession::for_text(model))?;
        let loaded = self
            .sessions
            .active_mut()
            .expect("semantic model is loaded");

        let preprocess_started = Instant::now();
        let tokens = tokenize_texts(&mut loaded.tokenizer, loaded.resolved.descriptor, texts)?;
        if let Some(control) = &self.request_control {
            control.check()?;
        }
        let preprocess_ms = elapsed_ms(preprocess_started);
        let inference_started = Instant::now();
        let vectors = if model == MlSemanticModel::ChineseClip {
            run_clip_text(loaded, &tokens, &options)?
        } else {
            run_transformer_embedding(loaded, &tokens, &options)?
        };
        let inference_ms = elapsed_ms(inference_started);
        Ok(SemanticInference {
            value: vectors,
            model_load_ms,
            model_load_cpu_ms,
            preprocess_ms,
            inference_ms,
        })
    }

    pub fn embed_image(
        &mut self,
        model: MlSemanticModel,
        images: &[MlImageInput],
        body: &[u8],
    ) -> Result<SemanticInference<Vec<Vec<f32>>>, MlError> {
        if model != MlSemanticModel::ChineseClip {
            return Err(MlError::new(
                MlErrorKind::InvalidRequest,
                "only Chinese-CLIP accepts image embeddings",
            ));
        }
        let options = self.run_options()?;
        let (model_load_ms, model_load_cpu_ms) =
            self.ensure_loaded(MlSemanticSession::ChineseClipImage)?;
        let loaded = self
            .sessions
            .active_mut()
            .expect("semantic model is loaded");
        let preprocessor = loaded.clip_preprocessor.clone().ok_or_else(|| {
            MlError::new(
                MlErrorKind::ModelMismatch,
                "CLIP preprocessor is unavailable",
            )
        })?;

        let preprocess_started = Instant::now();
        let pixels = preprocess_clip_images(&preprocessor, images, body)?;
        if let Some(control) = &self.request_control {
            control.check()?;
        }
        let preprocess_ms = elapsed_ms(preprocess_started);
        let inference_started = Instant::now();
        let vectors = run_clip_image(loaded, images.len(), &preprocessor, pixels, &options)?;
        let inference_ms = elapsed_ms(inference_started);
        Ok(SemanticInference {
            value: vectors,
            model_load_ms,
            model_load_cpu_ms,
            preprocess_ms,
            inference_ms,
        })
    }

    pub fn rerank(
        &mut self,
        model: MlSemanticModel,
        query: &str,
        documents: &[String],
    ) -> Result<SemanticInference<Vec<f32>>, MlError> {
        if model != MlSemanticModel::BgeRerankerV2M3 {
            return Err(MlError::new(
                MlErrorKind::InvalidRequest,
                "selected model is not a reranker",
            ));
        }
        let options = self.run_options()?;
        let (model_load_ms, model_load_cpu_ms) =
            self.ensure_loaded(MlSemanticSession::BgeRerankerV2M3)?;
        let loaded = self
            .sessions
            .active_mut()
            .expect("semantic model is loaded");

        let preprocess_started = Instant::now();
        let tokens = tokenize_pairs(
            &mut loaded.tokenizer,
            loaded.resolved.descriptor,
            query,
            documents,
        )?;
        let preprocess_ms = elapsed_ms(preprocess_started);
        let inference_started = Instant::now();
        if let Some(control) = &self.request_control {
            control.check()?;
        }
        let scores = run_reranker(loaded, &tokens, &options)?;
        let inference_ms = elapsed_ms(inference_started);
        Ok(SemanticInference {
            value: scores,
            model_load_ms,
            model_load_cpu_ms,
            preprocess_ms,
            inference_ms,
        })
    }

    pub fn inspect_tokenization(
        &mut self,
        model: MlSemanticModel,
        texts: &[String],
        text_pairs: Option<&[String]>,
    ) -> Result<SemanticTokenization, MlError> {
        self.ensure_loaded(MlSemanticSession::for_text(model))?;
        let loaded = self
            .sessions
            .active_mut()
            .expect("semantic model is loaded");
        let tokens = match text_pairs {
            Some(pairs) => tokenize_pair_lists(
                &mut loaded.tokenizer,
                loaded.resolved.descriptor,
                texts,
                pairs,
            )?,
            None => tokenize_texts(&mut loaded.tokenizer, loaded.resolved.descriptor, texts)?,
        };
        Ok(SemanticTokenization {
            batch: tokens.batch,
            sequence: tokens.sequence,
            input_ids: tokens.input_ids,
            attention_mask: tokens.attention_mask,
            token_type_ids: tokens.token_type_ids,
        })
    }

    fn ensure_loaded(&mut self, kind: MlSemanticSession) -> Result<(f64, f64), MlError> {
        self.ensure_loaded_with_policy(kind, true)
    }

    fn ensure_loaded_with_policy(
        &mut self,
        kind: MlSemanticSession,
        allow_recent_eviction: bool,
    ) -> Result<(f64, f64), MlError> {
        self.check_request()?;
        let model = kind.model();
        if !provider_supports_model(self.provider, model) {
            return Err(MlError::new(
                MlErrorKind::ProviderUnavailable,
                format!(
                    "DirectML parity is not approved for {}; retry with CPU",
                    descriptor_label(model)
                ),
            ));
        }
        if self.sessions.contains(kind) {
            self.sessions.reclaim(
                Instant::now(),
                Some(kind),
                crate::semantic_metrics::available_memory,
            );
            if self.sessions.prepare(kind, Instant::now(), false) {
                return Ok((0.0, 0.0));
            }
        }
        if !self.sessions.make_room_for_load(
            Instant::now(),
            estimated_cold_peak(kind),
            allow_recent_eviction,
            crate::semantic_metrics::available_memory,
        ) {
            return Err(MlError::new(
                MlErrorKind::MemoryPressure,
                "waiting_for_memory",
            ));
        }
        self.sessions.prepare(kind, Instant::now(), false);
        let started = Instant::now();
        let cpu_started = crate::semantic_metrics::cpu_ms();
        let mut resolved = resolve_semantic_model_cancellable(
            model,
            &self.models_root,
            &self.onnx_models_root,
            || self.check_request(),
        )?;
        self.check_request()?;
        if kind == MlSemanticSession::ChineseClipText {
            resolved.model_path =
                crate::clip_text_model::prepare_cancellable(&resolved, || self.check_request())?;
            self.check_request()?;
        }
        let tokenizer = load_tokenizer(&resolved)?;
        self.check_request()?;
        let clip_preprocessor = (kind == MlSemanticSession::ChineseClipImage)
            .then_some(resolved.preprocessor_path.as_deref())
            .flatten()
            .map(load_clip_preprocessor)
            .transpose()?;
        let session = load_session(
            &self.environment,
            &resolved,
            self.provider,
            self.dml_device_id,
            || self.check_request(),
        )?;
        validate_session_layout(&session, &resolved, kind)?;
        self.sessions.insert(
            kind,
            LoadedModel {
                resolved,
                tokenizer,
                session,
                clip_preprocessor,
            },
            Instant::now(),
        );
        // A valid session survives cancellation during ORT initialization.
        // The originating request still rejects every task result, while its
        // terminal response reports the session that the worker actually has.
        self.check_request()?;
        Ok((
            elapsed_ms(started),
            crate::semantic_metrics::cpu_ms() - cpu_started,
        ))
    }
}

fn provider_supports_model(provider: MlProvider, model: MlSemanticModel) -> bool {
    provider == MlProvider::Cpu
        || !matches!(
            model,
            MlSemanticModel::MinilmL12 | MlSemanticModel::BgeRerankerV2M3
        )
}

fn descriptor_label(model: MlSemanticModel) -> &'static str {
    crate::semantic_models::descriptor(model).model_id
}

fn load_tokenizer(resolved: &ResolvedSemanticModel) -> Result<Tokenizer, MlError> {
    let mut tokenizer = Tokenizer::from_file(&resolved.tokenizer_path).map_err(|error| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            format!(
                "failed to load tokenizer {}: {error}",
                resolved.tokenizer_path.display()
            ),
        )
    })?;
    // Long-lived model sessions must not retain input strings in BPE/Unigram
    // caches. Configure this once at load time, not by cloning models per run.
    if matches!(
        tokenizer.get_model(),
        tokenizers::models::ModelWrapper::BPE(_) | tokenizers::models::ModelWrapper::Unigram(_)
    ) {
        let mut model = tokenizer.get_model().clone();
        model.resize_cache(0);
        tokenizer.with_model(model);
    }
    tokenizer.with_padding(None);
    tokenizer.with_truncation(None).map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to reset tokenizer truncation: {error}"),
        )
    })?;
    Ok(tokenizer)
}

fn configure_tokenizer(
    tokenizer: &mut Tokenizer,
    descriptor: &crate::semantic_models::SemanticModelDescriptor,
) -> Result<(), MlError> {
    let pad_id = tokenizer.token_to_id(descriptor.pad_token).unwrap_or(0);
    tokenizer.with_padding(Some(PaddingParams {
        strategy: PaddingStrategy::BatchLongest,
        direction: PaddingDirection::Right,
        pad_to_multiple_of: None,
        pad_id,
        pad_type_id: 0,
        pad_token: descriptor.pad_token.to_string(),
    }));
    tokenizer
        .with_truncation(descriptor.max_length.map(|max_length| TruncationParams {
            max_length,
            ..Default::default()
        }))
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("tokenizer truncation configuration failed: {error}"),
            )
        })?;
    Ok(())
}

fn tokenize_texts(
    tokenizer: &mut Tokenizer,
    descriptor: &crate::semantic_models::SemanticModelDescriptor,
    texts: &[String],
) -> Result<TokenizedBatch, MlError> {
    configure_tokenizer(tokenizer, descriptor)?;
    let encodings = tokenizer
        .encode_batch(texts.to_vec(), true)
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("semantic tokenization failed: {error}"),
            )
        })?;
    tokenized_batch(encodings)
}

fn tokenize_pairs(
    tokenizer: &mut Tokenizer,
    descriptor: &crate::semantic_models::SemanticModelDescriptor,
    query: &str,
    documents: &[String],
) -> Result<TokenizedBatch, MlError> {
    configure_tokenizer(tokenizer, descriptor)?;
    let inputs = documents
        .iter()
        .map(|document| EncodeInput::Dual(query.to_string().into(), document.clone().into()))
        .collect::<Vec<_>>();
    let encodings = tokenizer.encode_batch(inputs, true).map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("reranker pair tokenization failed: {error}"),
        )
    })?;
    tokenized_batch(encodings)
}

fn tokenize_pair_lists(
    tokenizer: &mut Tokenizer,
    descriptor: &crate::semantic_models::SemanticModelDescriptor,
    texts: &[String],
    text_pairs: &[String],
) -> Result<TokenizedBatch, MlError> {
    configure_tokenizer(tokenizer, descriptor)?;
    let inputs = texts
        .iter()
        .zip(text_pairs)
        .map(|(text, pair)| EncodeInput::Dual(text.clone().into(), pair.clone().into()))
        .collect::<Vec<_>>();
    let encodings = tokenizer.encode_batch(inputs, true).map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("pair tokenization failed: {error}"),
        )
    })?;
    tokenized_batch(encodings)
}

fn tokenized_batch(encodings: Vec<tokenizers::Encoding>) -> Result<TokenizedBatch, MlError> {
    let batch = encodings.len();
    let sequence = encodings
        .first()
        .map(tokenizers::Encoding::len)
        .ok_or_else(|| {
            MlError::new(
                MlErrorKind::InvalidRequest,
                "tokenizer produced an empty batch",
            )
        })?;
    if sequence == 0 || encodings.iter().any(|encoding| encoding.len() != sequence) {
        return Err(MlError::new(
            MlErrorKind::ModelMismatch,
            "tokenizer did not return a padded rectangular batch",
        ));
    }
    let mut input_ids = Vec::with_capacity(batch * sequence);
    let mut attention_mask = Vec::with_capacity(batch * sequence);
    let mut token_type_ids = Vec::with_capacity(batch * sequence);
    for encoding in encodings {
        input_ids.extend(encoding.get_ids().iter().map(|value| i64::from(*value)));
        attention_mask.extend(
            encoding
                .get_attention_mask()
                .iter()
                .map(|value| i64::from(*value)),
        );
        token_type_ids.extend(
            encoding
                .get_type_ids()
                .iter()
                .map(|value| i64::from(*value)),
        );
    }
    Ok(TokenizedBatch {
        batch,
        sequence,
        input_ids,
        attention_mask,
        token_type_ids,
    })
}

/// Upper bound on intra-op threads, however many cores the machine has.
///
/// Half the cores is the share; this is the ceiling on that share. Past eight
/// threads the cross-encoder's scaling has flattened well below linear, so the
/// extra cores buy little and the pass would be taking a visible fraction of a
/// large machine for a background job.
const MAX_INTRA_THREADS: usize = 8;

/// How many CPU threads one ONNX session may use inside a single operator.
///
/// This was pinned at 1 until the reranker cutover was measured, and 1 turned
/// out to be the most expensive constant in the Smart Cluster path. On a
/// 16-core machine, one realistic 325-token cross-encoder document costs
/// 1.25 s at one thread, 0.55 s at four, and 0.31 s at eight. The scoring pass
/// is idle-gated, so the cores it is declining to use are cores nobody wants.
///
/// Faster is also *quieter*, which is the part that matters more than
/// throughput. A background rerank request cannot be interrupted once
/// submitted, so its duration is exactly how long a foreground NL query can be
/// stuck behind it (`rerank.rs::BACKGROUND_RERANK_CHUNK`). Halving the
/// inference time halves that worst-case wait.
///
/// Half the cores rather than all of them: the idle signal `idle.rs` publishes
/// is refreshed every 10 s, so a pass can still be running for a few seconds
/// after the user comes back, and what they must not walk into is a machine
/// with every core busy. `available_parallelism` failing is not worth an error
/// — one thread is the old behavior and always works.
fn intra_threads() -> usize {
    if let Ok(raw) = std::env::var("CARBONPAPER_ONNX_INTRA_THREADS") {
        if let Ok(threads) = raw.trim().parse::<usize>() {
            if threads >= 1 {
                return threads;
            }
        }
    }
    let cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    threads_for_cores(cores)
}

/// The share itself, separated from where the core count comes from so it can
/// be checked without an environment variable or a real machine.
fn threads_for_cores(cores: usize) -> usize {
    (cores / 2).clamp(1, MAX_INTRA_THREADS)
}

fn load_session(
    environment: &Environment,
    resolved: &ResolvedSemanticModel,
    provider: MlProvider,
    dml_device_id: i32,
    check: impl Fn() -> Result<(), MlError>,
) -> Result<Session, MlError> {
    check()?;
    let default_optimization = if resolved.descriptor.model == MlSemanticModel::BgeRerankerV2M3 {
        GraphOptimizationLevel::All
    } else {
        GraphOptimizationLevel::Level1
    };
    let optimization = match std::env::var("CARBONPAPER_ONNX_OPT_LEVEL")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "disable" => GraphOptimizationLevel::Disable,
        "basic" | "level1" => GraphOptimizationLevel::Level1,
        "extended" | "level2" => GraphOptimizationLevel::Level2,
        "layout" | "level3" => GraphOptimizationLevel::Level3,
        "all" => GraphOptimizationLevel::All,
        _ => default_optimization,
    };
    let providers = match provider {
        MlProvider::Cpu => vec![ep::CPU::default().with_arena_allocator(false).build()],
        MlProvider::DirectMl => vec![
            ep::DirectML::default()
                .with_device_id(dml_device_id)
                .build()
                .error_on_failure(),
            ep::CPU::default().with_arena_allocator(false).build(),
        ],
    };
    let builder = Session::builder(environment).map_err(|error| {
        MlError::new(
            MlErrorKind::ProviderUnavailable,
            format!("failed to create ONNX session: {error}"),
        )
    })?;
    let builder = builder
        .with_optimization_level(optimization)
        .map_err(|error| {
            MlError::new(
                MlErrorKind::ProviderUnavailable,
                format!("failed to set optimization: {error}"),
            )
        })?;
    let builder = builder
        .with_intra_threads(intra_threads())
        .map_err(|error| {
            MlError::new(
                MlErrorKind::ProviderUnavailable,
                format!("failed to set intra threads: {error}"),
            )
        })?;
    let builder = builder.with_inter_threads(1).map_err(|error| {
        MlError::new(
            MlErrorKind::ProviderUnavailable,
            format!("failed to set inter threads: {error}"),
        )
    })?;
    let builder = builder.with_parallel_execution(false).map_err(|error| {
        MlError::new(
            MlErrorKind::ProviderUnavailable,
            format!("failed to set execution mode: {error}"),
        )
    })?;
    let builder = builder.with_memory_pattern(false).map_err(|error| {
        MlError::new(
            MlErrorKind::ProviderUnavailable,
            format!("failed to set memory pattern: {error}"),
        )
    })?;
    // Completed requests must release CPU before their job cap is restored.
    let mut builder = builder;
    for config_entry in [
        "session.intra_op.allow_spinning",
        "session.inter_op.allow_spinning",
    ] {
        builder = builder
            .with_config_entry(config_entry, "0")
            .map_err(|error| {
                MlError::new(
                    MlErrorKind::ProviderUnavailable,
                    format!("failed to disable pool spinning: {error}"),
                )
            })?;
    }
    let builder = builder
        .with_config_entry("session.use_device_allocator_for_initializers", "0")
        .map_err(|error| {
            MlError::new(
                MlErrorKind::ProviderUnavailable,
                format!("failed to set allocator policy: {error}"),
            )
        })?;
    let mut builder = builder
        .with_execution_providers(providers)
        .map_err(|error| {
            MlError::new(
                MlErrorKind::ProviderUnavailable,
                format!("failed to configure ONNX provider: {error}"),
            )
        })?;

    let load_mode = std::env::var("CARBONPAPER_ONNX_LOAD_MODE")
        .unwrap_or_else(|_| "buffer".to_string())
        .to_ascii_lowercase();
    if load_mode == "path" {
        check()?;
        builder
            .commit_from_file(&resolved.model_path)
            .map_err(|error| {
                MlError::new(
                    MlErrorKind::Inference,
                    format!("failed to load ONNX model from path: {error}"),
                )
            })
    } else {
        let bytes = read_model_cancellable(&resolved.model_path, &check)?;
        check()?;
        builder.commit_from_memory(&bytes).map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("failed to load ONNX model from memory: {error}"),
            )
        })
    }
}

fn validate_session_layout(
    session: &Session,
    resolved: &ResolvedSemanticModel,
    kind: MlSemanticSession,
) -> Result<(), MlError> {
    let mut actual_inputs = session
        .inputs()
        .iter()
        .map(|outlet| outlet.name().to_string())
        .collect::<Vec<_>>();
    let input_names: &[&str] = if kind == MlSemanticSession::ChineseClipText {
        &["input_ids", "attention_mask"]
    } else {
        resolved.descriptor.input_names
    };
    let mut expected_inputs = input_names
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>();
    actual_inputs.sort();
    expected_inputs.sort();
    if actual_inputs != expected_inputs {
        return Err(MlError::new(
            MlErrorKind::ModelMismatch,
            format!(
                "ONNX inputs for {} differ: expected={expected_inputs:?}, actual={actual_inputs:?}",
                resolved.descriptor.model_id
            ),
        ));
    }

    let actual_outputs = session
        .outputs()
        .iter()
        .map(|outlet| outlet.name().to_string())
        .collect::<Vec<_>>();
    let output_names: &[&str] = if kind == MlSemanticSession::ChineseClipText {
        &["text_embeds"]
    } else {
        resolved.descriptor.output_names
    };
    for expected in output_names {
        if !actual_outputs.iter().any(|actual| actual == expected) {
            return Err(MlError::new(
                MlErrorKind::ModelMismatch,
                format!(
                    "ONNX output {expected} is missing for {}: actual={actual_outputs:?}",
                    resolved.descriptor.model_id
                ),
            ));
        }
    }
    Ok(())
}

fn run_transformer_embedding(
    loaded: &mut LoadedModel,
    tokens: &TokenizedBatch,
    options: &RunOptions,
) -> Result<Vec<Vec<f32>>, MlError> {
    let input_ids = Tensor::from_array(([tokens.batch, tokens.sequence], tokens.input_ids.clone()))
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("failed to build input_ids: {error}"),
            )
        })?;
    let attention_mask = Tensor::from_array((
        [tokens.batch, tokens.sequence],
        tokens.attention_mask.clone(),
    ))
    .map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to build attention_mask: {error}"),
        )
    })?;
    let token_type_ids = Tensor::from_array((
        [tokens.batch, tokens.sequence],
        tokens.token_type_ids.clone(),
    ))
    .map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to build token_type_ids: {error}"),
        )
    })?;
    let outputs = loaded
        .session
        .run_with_options(
            ort::inputs![
                "input_ids" => input_ids,
                "attention_mask" => attention_mask,
                "token_type_ids" => token_type_ids,
            ],
            options,
        )
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("transformer ONNX run failed: {error}"),
            )
        })?;
    let output = outputs.get("last_hidden_state").ok_or_else(|| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            "last_hidden_state output is missing",
        )
    })?;
    let (shape, values) = output.try_extract_tensor::<f32>().map_err(|error| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            format!("invalid transformer output: {error}"),
        )
    })?;
    if shape.len() != 3 || shape[0] as usize != tokens.batch || shape[1] as usize != tokens.sequence
    {
        return Err(MlError::new(
            MlErrorKind::ModelMismatch,
            format!("unexpected transformer output shape {shape}"),
        ));
    }
    let dimensions = shape[2] as usize;
    if loaded.resolved.descriptor.dimensions != Some(dimensions) {
        return Err(MlError::new(
            MlErrorKind::ModelMismatch,
            format!(
                "embedding dimensions differ: expected={:?}, actual={dimensions}",
                loaded.resolved.descriptor.dimensions
            ),
        ));
    }
    let mut vectors = match loaded.resolved.descriptor.pooling {
        SemanticPooling::AttentionMaskMean => mean_pool(
            values,
            &tokens.attention_mask,
            tokens.batch,
            tokens.sequence,
            dimensions,
        ),
        SemanticPooling::Cls => cls_pool(values, tokens.batch, tokens.sequence, dimensions),
        other => {
            return Err(MlError::new(
                MlErrorKind::ModelMismatch,
                format!("unsupported transformer pooling {other:?}"),
            ))
        }
    };
    if loaded.resolved.descriptor.l2_normalize {
        normalize_vectors(&mut vectors);
    }
    Ok(vectors)
}

fn run_clip_text(
    loaded: &mut LoadedModel,
    tokens: &TokenizedBatch,
    options: &RunOptions,
) -> Result<Vec<Vec<f32>>, MlError> {
    let input_ids = Tensor::from_array(([tokens.batch, tokens.sequence], tokens.input_ids.clone()))
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("failed to build CLIP input_ids: {error}"),
            )
        })?;
    let attention_mask = Tensor::from_array((
        [tokens.batch, tokens.sequence],
        tokens.attention_mask.clone(),
    ))
    .map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to build CLIP attention_mask: {error}"),
        )
    })?;
    let outputs = loaded
        .session
        .run_with_options(
            ort::inputs![
                "attention_mask" => attention_mask,
                "input_ids" => input_ids,
            ],
            options,
        )
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("CLIP text ONNX run failed: {error}"),
            )
        })?;
    extract_matrix(
        &outputs,
        "text_embeds",
        tokens.batch,
        loaded.resolved.descriptor.dimensions,
        true,
    )
}

fn run_clip_image(
    loaded: &mut LoadedModel,
    batch: usize,
    preprocessor: &ClipPreprocessor,
    pixels: Vec<f32>,
    options: &RunOptions,
) -> Result<Vec<Vec<f32>>, MlError> {
    let input_ids = Tensor::from_array(([batch, 1], vec![0i64; batch])).map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to build CLIP placeholder ids: {error}"),
        )
    })?;
    let attention_mask = Tensor::from_array(([batch, 1], vec![0i64; batch])).map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to build CLIP placeholder attention mask: {error}"),
        )
    })?;
    let pixels = Tensor::from_array((
        [
            batch,
            3,
            preprocessor.height as usize,
            preprocessor.width as usize,
        ],
        pixels,
    ))
    .map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to build CLIP pixels: {error}"),
        )
    })?;
    let outputs = loaded
        .session
        .run_with_options(
            ort::inputs![
                "attention_mask" => attention_mask,
                "input_ids" => input_ids,
                "pixel_values" => pixels,
            ],
            options,
        )
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("CLIP image ONNX run failed: {error}"),
            )
        })?;
    extract_matrix(
        &outputs,
        "image_embeds",
        batch,
        loaded.resolved.descriptor.dimensions,
        true,
    )
}

fn run_reranker(
    loaded: &mut LoadedModel,
    tokens: &TokenizedBatch,
    options: &RunOptions,
) -> Result<Vec<f32>, MlError> {
    let input_ids = Tensor::from_array(([tokens.batch, tokens.sequence], tokens.input_ids.clone()))
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("failed to build reranker input_ids: {error}"),
            )
        })?;
    let attention_mask = Tensor::from_array((
        [tokens.batch, tokens.sequence],
        tokens.attention_mask.clone(),
    ))
    .map_err(|error| {
        MlError::new(
            MlErrorKind::Inference,
            format!("failed to build reranker attention_mask: {error}"),
        )
    })?;
    let outputs = loaded
        .session
        .run_with_options(
            ort::inputs![
                "input_ids" => input_ids,
                "attention_mask" => attention_mask,
            ],
            options,
        )
        .map_err(|error| {
            MlError::new(
                MlErrorKind::Inference,
                format!("reranker ONNX run failed: {error}"),
            )
        })?;
    let output = outputs
        .get("logits")
        .ok_or_else(|| MlError::new(MlErrorKind::ModelMismatch, "logits output is missing"))?;
    let (shape, values) = output.try_extract_tensor::<f32>().map_err(|error| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            format!("invalid reranker output: {error}"),
        )
    })?;
    if values.len() != tokens.batch {
        return Err(MlError::new(
            MlErrorKind::ModelMismatch,
            format!(
                "reranker output shape {shape} has {} values for batch {}",
                values.len(),
                tokens.batch
            ),
        ));
    }
    Ok(values.to_vec())
}

fn extract_matrix(
    outputs: &ort::session::SessionOutputs<'_>,
    output_name: &str,
    batch: usize,
    expected_dimensions: Option<usize>,
    normalize: bool,
) -> Result<Vec<Vec<f32>>, MlError> {
    let output = outputs.get(output_name).ok_or_else(|| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            format!("{output_name} output is missing"),
        )
    })?;
    let (shape, values) = output.try_extract_tensor::<f32>().map_err(|error| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            format!("invalid {output_name} output: {error}"),
        )
    })?;
    if shape.len() != 2 || shape[0] as usize != batch {
        return Err(MlError::new(
            MlErrorKind::ModelMismatch,
            format!("unexpected {output_name} shape {shape}"),
        ));
    }
    let dimensions = shape[1] as usize;
    if expected_dimensions != Some(dimensions) {
        return Err(MlError::new(
            MlErrorKind::ModelMismatch,
            format!(
            "{output_name} dimensions differ: expected={expected_dimensions:?}, actual={dimensions}"
        ),
        ));
    }
    let mut vectors = values
        .chunks_exact(dimensions)
        .map(|row| row.to_vec())
        .collect::<Vec<_>>();
    if normalize {
        normalize_vectors(&mut vectors);
    }
    Ok(vectors)
}

fn mean_pool(
    values: &[f32],
    attention_mask: &[i64],
    batch: usize,
    sequence: usize,
    dimensions: usize,
) -> Vec<Vec<f32>> {
    let mut vectors = vec![vec![0f32; dimensions]; batch];
    for row in 0..batch {
        let masks = (0..sequence)
            .map(|token| attention_mask[row * sequence + token] as f32)
            .collect::<Vec<_>>();
        let count = numpy_pairwise_sum(&masks);
        let denominator = count.max(1e-9);
        for dimension in 0..dimensions {
            let column = (0..sequence)
                .map(|token| {
                    let base = (row * sequence + token) * dimensions;
                    values[base + dimension] * masks[token]
                })
                .collect::<Vec<_>>();
            vectors[row][dimension] = numpy_pairwise_sum(&column) / denominator;
        }
    }
    vectors
}

/// Mirrors NumPy's float32 pairwise reduction order (`PW_BLOCKSIZE = 128`).
/// Numeric parity matters here because MiniLM's mean pooling is part of the shipped
/// Python behavior contract, not an implementation detail that may drift freely.
fn numpy_pairwise_sum(values: &[f32]) -> f32 {
    const BLOCK: usize = 128;
    match values.len() {
        0 => -0.0,
        1..=7 => values.iter().copied().fold(-0.0, |sum, value| sum + value),
        len if len <= BLOCK => {
            let mut accumulators = [0f32; 8];
            accumulators.copy_from_slice(&values[..8]);
            let mut index = 8usize;
            while index + 7 < len {
                for lane in 0..8 {
                    accumulators[lane] += values[index + lane];
                }
                index += 8;
            }
            let mut sum = ((accumulators[0] + accumulators[1])
                + (accumulators[2] + accumulators[3]))
                + ((accumulators[4] + accumulators[5]) + (accumulators[6] + accumulators[7]));
            while index < len {
                sum += values[index];
                index += 1;
            }
            sum
        }
        len => {
            let mut midpoint = len / 2;
            midpoint -= midpoint % 8;
            numpy_pairwise_sum(&values[..midpoint]) + numpy_pairwise_sum(&values[midpoint..])
        }
    }
}

fn cls_pool(values: &[f32], batch: usize, sequence: usize, dimensions: usize) -> Vec<Vec<f32>> {
    (0..batch)
        .map(|row| {
            let start = row * sequence * dimensions;
            values[start..start + dimensions].to_vec()
        })
        .collect()
}

fn normalize_vectors(vectors: &mut [Vec<f32>]) {
    for vector in vectors {
        let norm = vector
            .iter()
            .map(|value| value * value)
            .sum::<f32>()
            .sqrt()
            .max(1e-9);
        for value in vector {
            *value /= norm;
        }
    }
}

fn load_clip_preprocessor(path: &Path) -> Result<ClipPreprocessor, MlError> {
    let config: ClipPreprocessorConfig =
        serde_json::from_slice(&fs::read(path).map_err(|error| {
            MlError::new(
                MlErrorKind::ModelMissing,
                format!("failed to read {}: {error}", path.display()),
            )
        })?)
        .map_err(|error| {
            MlError::new(
                MlErrorKind::ModelMismatch,
                format!("invalid {}: {error}", path.display()),
            )
        })?;
    // Shared with the capture path so the two cannot disagree about the size
    // they resize to; see `clip_preprocess.rs`.
    let (width, height) = crate::clip_preprocess::target_size_from_size_value(&config.size)
        .ok_or_else(|| MlError::new(MlErrorKind::ModelMismatch, "CLIP image size is missing"))?;
    let mean: [f32; 3] = config.image_mean.try_into().map_err(|_| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            "CLIP image_mean must have 3 values",
        )
    })?;
    let std: [f32; 3] = config.image_std.try_into().map_err(|_| {
        MlError::new(
            MlErrorKind::ModelMismatch,
            "CLIP image_std must have 3 values",
        )
    })?;
    Ok(ClipPreprocessor {
        width,
        height,
        mean,
        std,
        rescale_factor: config.rescale_factor,
    })
}

fn preprocess_clip_images(
    config: &ClipPreprocessor,
    images: &[MlImageInput],
    body: &[u8],
) -> Result<Vec<f32>, MlError> {
    let plane = config.width as usize * config.height as usize;
    let mut output = Vec::with_capacity(images.len() * plane * 3);
    for input in images {
        let end = input.offset.checked_add(input.body_len).ok_or_else(|| {
            MlError::new(MlErrorKind::InvalidRequest, "CLIP image offset overflow")
        })?;
        let raw = body.get(input.offset..end).ok_or_else(|| {
            MlError::new(MlErrorKind::InvalidRequest, "CLIP image body is truncated")
        })?;
        let image =
            RgbImage::from_raw(input.width, input.height, raw.to_vec()).ok_or_else(|| {
                MlError::new(
                    MlErrorKind::InvalidRequest,
                    format!(
                        "failed to construct RGB image {}x{}",
                        input.width, input.height
                    ),
                )
            })?;
        // Shared with the capture path, which pre-resizes a screenshot to this
        // same size while its plaintext is still in memory. A pre-resized image
        // arrives here already at the target and passes through unchanged.
        let resized =
            crate::clip_preprocess::pillow_bicubic_resize_rgb(&image, config.width, config.height);
        for channel in 0..3usize {
            for pixel in resized.pixels() {
                let value = f32::from(pixel[channel]) * config.rescale_factor;
                output.push((value - config.mean[channel]) / config.std[channel]);
            }
        }
    }
    Ok(output)
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_background_pass_takes_half_the_machine_at_most() {
        // The pass is idle-gated, so unused cores are cores nobody wants; but
        // the idle signal is up to 10 s stale (`idle.rs`), so a user who comes
        // back must not walk into every core busy. Half, capped.
        assert_eq!(threads_for_cores(16), 8);
        assert_eq!(threads_for_cores(8), 4);
        assert_eq!(threads_for_cores(4), 2);
        // Past the cap the extra cores buy little and cost visibility.
        assert_eq!(threads_for_cores(64), MAX_INTRA_THREADS);
        // Never zero: `with_intra_threads(0)` would hand ONNX Runtime a value
        // it reads as "pick for me", which is the whole machine.
        assert_eq!(threads_for_cores(1), 1);
        assert_eq!(threads_for_cores(2), 1);
        assert_eq!(threads_for_cores(0), 1);
    }

    #[test]
    fn directml_only_advertises_models_that_pass_the_parity_gate() {
        assert!(provider_supports_model(
            MlProvider::DirectMl,
            MlSemanticModel::ChineseClip
        ));
        assert!(provider_supports_model(
            MlProvider::DirectMl,
            MlSemanticModel::BgeSmallZh
        ));
        assert!(!provider_supports_model(
            MlProvider::DirectMl,
            MlSemanticModel::MinilmL12
        ));
        assert!(!provider_supports_model(
            MlProvider::DirectMl,
            MlSemanticModel::BgeRerankerV2M3
        ));
    }

    #[test]
    fn pooling_and_normalization_match_contract_shape() {
        let values = vec![1.0, 3.0, 5.0, 7.0, 9.0, 11.0];
        let mask = vec![1, 1, 0];
        let mut pooled = mean_pool(&values, &mask, 1, 3, 2);
        assert_eq!(pooled, vec![vec![3.0, 5.0]]);
        normalize_vectors(&mut pooled);
        let norm = pooled[0].iter().map(|value| value * value).sum::<f32>();
        assert!((norm - 1.0).abs() < 1e-6);
    }

    #[test]
    fn float32_reduction_matches_independent_numpy_fixtures() {
        #[derive(serde::Deserialize)]
        struct Case {
            name: String,
            input_bits: Vec<u32>,
            sum_bits: u32,
        }
        #[derive(serde::Deserialize)]
        struct Fixture {
            cases: Vec<Case>,
        }
        let fixture: Fixture =
            serde_json::from_str(include_str!("fixtures/numpy-sum.json")).unwrap();
        for case in fixture.cases {
            let input: Vec<f32> = case.input_bits.into_iter().map(f32::from_bits).collect();
            assert_eq!(
                numpy_pairwise_sum(&input),
                f32::from_bits(case.sum_bits),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn clip_preprocess_is_chw_and_normalized() {
        let config = ClipPreprocessor {
            width: 1,
            height: 1,
            mean: [0.0; 3],
            std: [1.0; 3],
            rescale_factor: 1.0 / 255.0,
        };
        let images = vec![MlImageInput {
            width: 1,
            height: 1,
            stride: 3,
            offset: 0,
            body_len: 3,
        }];
        let output = preprocess_clip_images(&config, &images, &[255, 128, 0]).unwrap();
        assert_eq!(output, vec![1.0, 128.0 / 255.0, 0.0]);
    }
}
