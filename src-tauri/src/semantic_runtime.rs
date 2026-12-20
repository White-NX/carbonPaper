//! Desktop-side lifecycle and request routing for the isolated semantic ML worker.
//!
//! This state is intentionally separate from `MlRuntimeState`: semantic inference never
//! shares the OCR queue, process, watchdog, or failure domain.

use crate::background_policy::{
    self, CostKey, CostSample, ExecutionLease, ExecutionProfile, CPU_RATE_PERCENT,
};
use crate::background_resources::{process_usage, set_cpu_rate};
use crate::background_scheduler::BackgroundSchedulerState;
use crate::ml_protocol::{
    read_response, write_request, MlImageInput, MlProvider, MlRequest, MlResponse, MlSemanticModel,
    MlSemanticSession, MlSemanticTimings, ML_PROTOCOL_VERSION,
};
use crate::ml_protocol::{MlError, MlErrorKind};
use crate::resource_utils::{file_in_local_appdata, find_existing_file_in_resources};
use crate::semantic_models::{descriptor, expected_model_fingerprint};
use crate::task_error::TaskError;
use serde::Serialize;
use std::ffi::{OsStr, OsString};
use std::io::{BufReader, BufWriter};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{GetProcessIoCounters, IO_COUNTERS};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x00004000;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const CANCEL_GRACE: Duration = Duration::from_millis(500);
const EXTERNAL_HANDOFF_BUDGET: Duration = Duration::from_millis(500);
const COLD_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Use the same cooldown in the durable scheduler and staged consumers so
/// neither repeatedly leases a job whose model cannot yet be loaded.
pub(crate) fn model_retry_delay(reason: &str) -> Option<Duration> {
    matches!(reason, "waiting_for_memory" | "waiting_for_resident_model")
        .then_some(COLD_RETRY_DELAY)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestPhase {
    Prepare,
    Inference,
    Reclaim,
}

impl RequestPhase {
    fn unit_budget(self) -> Duration {
        match self {
            Self::Prepare => Duration::from_millis(background_policy::COLD_P95_MS as u64),
            Self::Inference => Duration::from_millis(background_policy::UNIT_P95_MS as u64),
            Self::Reclaim => UNLOAD_TIMEOUT,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Prepare => "cold_load",
            Self::Inference => "inference",
            Self::Reclaim => "reclaim",
        }
    }
}
/// Deadline for releasing the resident model. Short on purpose: the worker only
/// has to drop a session, and a background pass that has already finished its
/// work must not sit waiting on the cleanup.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// Queue waits keep the warm deadline. Once the request owns the worker, a
/// missing or evicted model may use the cold deadline, measured from the same
/// start time. Provider fallback never resets either clock.
#[derive(Clone, Copy)]
pub struct SemanticTimeouts {
    pub warm: Duration,
    pub cold: Duration,
}

impl SemanticTimeouts {
    fn deadline(self, started: Instant, resident: bool) -> Instant {
        started
            + if resident {
                self.warm
            } else {
                self.cold.max(self.warm)
            }
    }
}

impl From<Duration> for SemanticTimeouts {
    fn from(timeout: Duration) -> Self {
        Self {
            warm: timeout,
            cold: timeout,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SemanticRuntimeStatus {
    pub state: String,
    pub provider: String,
    pub worker_version: Option<String>,
    pub ort_version: Option<String>,
    pub runtime_path: Option<String>,
    pub loaded_model: Option<String>,
    pub resident_sessions: Vec<MlSemanticSession>,
    pub model_revision: Option<String>,
    pub model_fingerprint: Option<String>,
    pub restart_count: u64,
    pub success_count: u64,
    pub failure_count: u64,
    pub last_error_kind: Option<String>,
    pub last_error: Option<String>,
    pub last_elapsed_ms: Option<f64>,
    pub directml_disabled_for_session: bool,
    pub memory_recovery: bool,
    pub reclaiming: bool,
    pub last_reclaim_elapsed_ms: Option<f64>,
    /// Rust semantic retrieval health and local index backlog.
    pub backend: crate::semantic_query::SemanticBackendStatus,
    /// Chinese-CLIP retrieval, image-index, and ANN health.
    pub clip_backend: crate::clip_query::ClipBackendStatus,
    /// BGE classification embedding success, failure, and latency diagnostics.
    pub classification_backend: crate::classification_runtime::ClassificationBackendStatus,
}

const BACKEND_DIAGNOSTIC_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct CachedBackendDiagnostics {
    loaded_at: Instant,
    includes_vector_counts: bool,
    semantic: crate::semantic_query::SemanticBackendStatus,
    clip: crate::clip_query::ClipBackendStatus,
}

static BACKEND_DIAGNOSTIC_CACHE: OnceLock<tokio::sync::Mutex<Option<CachedBackendDiagnostics>>> =
    OnceLock::new();

#[derive(Debug)]
pub struct SemanticEmbeddingResult {
    pub model: MlSemanticModel,
    pub dimensions: usize,
    pub vectors: Vec<Vec<f32>>,
    pub timings: MlSemanticTimings,
}

#[derive(Debug)]
pub struct SemanticRerankResult {
    pub model: MlSemanticModel,
    pub scores: Vec<f32>,
    pub timings: MlSemanticTimings,
}

struct SemanticMlChild {
    provider: MlProvider,
    supported_models: Vec<MlSemanticModel>,
    child: Mutex<Child>,
    stdin: Mutex<BufWriter<ChildStdin>>,
    stdout: Mutex<BufReader<ChildStdout>>,
    request_lock: Mutex<()>,
    _job: SemanticJobHandle,
}

struct SemanticJobHandle(HANDLE);

struct PendingSemanticChild(Option<Child>);

impl PendingSemanticChild {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn child(&self) -> &Child {
        self.0
            .as_ref()
            .expect("pending semantic child is available")
    }

    fn child_mut(&mut self) -> &mut Child {
        self.0
            .as_mut()
            .expect("pending semantic child is available")
    }

    fn take(&mut self) -> Child {
        self.0.take().expect("pending semantic child is available")
    }
}

impl Drop for PendingSemanticChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SemanticJobHandle {
    fn drop(&mut self) {
        // SAFETY: this RAII wrapper exclusively owns a valid Job Object handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// SAFETY: Windows Job Object handles are kernel references and the wrapper owns the
// single CloseHandle call.
unsafe impl Send for SemanticJobHandle {}
// SAFETY: shared handle access does not expose mutable Rust memory.
unsafe impl Sync for SemanticJobHandle {}

impl SemanticMlChild {
    fn is_running(&self) -> bool {
        self.child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_wait()
            .is_ok_and(|status| status.is_none())
    }
    fn kill(&self) {
        let mut child = self.child.lock().unwrap_or_else(|error| error.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }

    fn request(&self, request: &MlRequest, body: &[u8]) -> Result<MlResponse, TaskError> {
        let _guard = self
            .request_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        {
            let mut stdin = self.stdin.lock().unwrap_or_else(|error| error.into_inner());
            write_request(&mut *stdin, request, body)?;
        }
        let mut stdout = self
            .stdout
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        read_response(&mut *stdout).map_err(Into::into)
    }

    fn cancel(&self, request_id: u64) -> Result<(), TaskError> {
        // Control writes deliberately bypass request_lock and stdout. The
        // worker's reader consumes them while the execution thread is in ORT.
        write_request(
            &mut *self.stdin.lock().unwrap_or_else(|e| e.into_inner()),
            &MlRequest::Cancel { request_id },
            &[],
        )
        .map_err(Into::into)
    }

    fn usage(&self) -> Option<crate::background_resources::ProcessUsage> {
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        process_usage(HANDLE(child.as_raw_handle()))
    }

    fn logical_read_bytes(&self) -> Option<u64> {
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let mut counters = IO_COUNTERS::default();
        // SAFETY: child retains its process handle, and counters is writable.
        unsafe { GetProcessIoCounters(HANDLE(child.as_raw_handle()), &mut counters) }.ok()?;
        Some(counters.ReadTransferCount)
    }
}

/// This guard lives inside the request gate, including the cancel grace period.
/// Foreground and capture-classification requests always see the restored cap.
struct RequestCpuBudget(Arc<SemanticMlChild>);
impl RequestCpuBudget {
    fn apply(process: Arc<SemanticMlChild>, percent: Option<u32>) -> Result<Self, TaskError> {
        if let Err(error) = set_cpu_rate(process._job.0, percent) {
            process.kill();
            return Err(if percent.is_some() {
                TaskError::Paused("cpu_budget_unavailable")
            } else {
                error.into()
            });
        }
        Ok(Self(process))
    }
}
impl Drop for RequestCpuBudget {
    fn drop(&mut self) {
        if set_cpu_rate(self.0._job.0, None).is_err() {
            // A worker with an unknown execution configuration cannot be
            // handed to a foreground request.
            self.0.kill();
        }
    }
}

struct InFlightSemanticRequest {
    process: Arc<SemanticMlChild>,
    completed: bool,
}

impl Drop for InFlightSemanticRequest {
    fn drop(&mut self) {
        // Shutdown can drop the async supervisor while its blocking pipe reader
        // is waiting. Stop that child before returning the slot to a successor.
        if !self.completed {
            self.process.kill();
        }
    }
}

#[derive(Clone)]
struct RequestWatch {
    deadline: Instant,
    lease: Option<Arc<ExecutionLease>>,
    capture_power: Option<Arc<crate::power::PowerState>>,
    reclaim: bool,
}
impl RequestWatch {
    fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            lease: background_policy::current_execution(),
            capture_power: crate::power::current_capture_power(),
            reclaim: false,
        }
    }

    fn reclamation(deadline: Instant) -> Self {
        Self {
            deadline,
            lease: None,
            capture_power: None,
            reclaim: true,
        }
    }

    fn bulk_background(&self) -> bool {
        self.lease.as_ref().is_some_and(|lease| {
            matches!(
                lease.profile,
                ExecutionProfile::Idle | ExecutionProfile::Background
            )
        })
    }

    fn check(&self, runtime: &SemanticRuntimeState) -> Result<(), TaskError> {
        self.check_with_external_handoff(runtime, false)
    }

    fn check_with_external_handoff(
        &self,
        runtime: &SemanticRuntimeState,
        finish_short_unit: bool,
    ) -> Result<(), TaskError> {
        if self.reclaim {
            if runtime.foreground_waiting() || runtime.priority_waiting.load(Ordering::SeqCst) > 0 {
                return Err(TaskError::Paused("foreground_request"));
            }
            if runtime.external_background_waiting() {
                return Err(TaskError::Paused("external_background_request"));
            }
        }
        if self
            .capture_power
            .as_ref()
            .is_some_and(|power| power.is_active())
        {
            return Err(TaskError::Paused("waiting_for_ac_power"));
        }
        if let Some(lease) = &self.lease {
            if runtime.foreground_waiting() {
                lease.revoke("foreground_request");
            }
            if !finish_short_unit && runtime.external_background_waiting() {
                lease.revoke("external_background_request");
            }
            lease.check()?;
        }
        if Instant::now() >= self.deadline {
            return Err(TaskError::worker(
                MlErrorKind::Timeout,
                "semantic request deadline reached",
            ));
        }
        Ok(())
    }
}

struct SemanticRuntimeInner {
    process: Option<Arc<SemanticMlChild>>,
    directml_supported_models: Option<Vec<MlSemanticModel>>,
    state: String,
    worker_version: Option<String>,
    ort_version: Option<String>,
    runtime_path: Option<String>,
    loaded_model: Option<MlSemanticModel>,
    resident_sessions: Vec<MlSemanticSession>,
    restart_count: u64,
    success_count: u64,
    failure_count: u64,
    last_error_kind: Option<String>,
    last_error: Option<String>,
    last_elapsed_ms: Option<f64>,
    directml_disabled_for_session: bool,
    last_used: Instant,
    cold_retry_after: Vec<(MlProvider, MlSemanticSession, Instant)>,
    last_reclaim_elapsed_ms: Option<f64>,
}

pub struct SemanticRuntimeState {
    inner: Mutex<SemanticRuntimeInner>,
    lifecycle_lock: Mutex<()>,
    request_gate: Arc<tokio::sync::Mutex<()>>,
    memory_recovery: Mutex<crate::semantic_metrics::MemoryRecovery>,
    memory_clock: Instant,
    reclaiming: AtomicBool,
    priority_waiting: AtomicUsize,
    next_request_id: AtomicU64,
    /// Foreground semantic requests currently queued for, or executing on, the
    /// worker. Read by background callers as the signal to stand down; see
    /// [`SemanticRuntimeState::foreground_lease`].
    foreground_waiting: AtomicUsize,
    /// Background requests outside the durable scheduler which are queued for,
    /// or executing on, the shared worker. BGE screenshot classification uses
    /// this to ask a long automatic model quantum to stop at its next request
    /// boundary without becoming a durable scheduler task itself.
    external_background_waiting: AtomicUsize,
}

struct PriorityRequestWaiter(Arc<SemanticRuntimeState>);

impl Drop for PriorityRequestWaiter {
    fn drop(&mut self) {
        self.0.priority_waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ReclamationGuard(Arc<SemanticRuntimeState>);

impl Drop for ReclamationGuard {
    fn drop(&mut self) {
        self.0.reclaiming.store(false, Ordering::SeqCst);
    }
}

impl Default for SemanticRuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

impl SemanticRuntimeState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SemanticRuntimeInner {
                process: None,
                directml_supported_models: None,
                state: "stopped".to_string(),
                worker_version: None,
                ort_version: None,
                runtime_path: None,
                loaded_model: None,
                resident_sessions: Vec::new(),
                restart_count: 0,
                success_count: 0,
                failure_count: 0,
                last_error_kind: None,
                last_error: None,
                last_elapsed_ms: None,
                directml_disabled_for_session: false,
                last_used: Instant::now(),
                cold_retry_after: Vec::new(),
                last_reclaim_elapsed_ms: None,
            }),
            lifecycle_lock: Mutex::new(()),
            request_gate: Arc::new(tokio::sync::Mutex::new(())),
            memory_recovery: Mutex::new(crate::semantic_metrics::MemoryRecovery::default()),
            memory_clock: Instant::now(),
            reclaiming: AtomicBool::new(false),
            priority_waiting: AtomicUsize::new(0),
            next_request_id: AtomicU64::new(1),
            foreground_waiting: AtomicUsize::new(0),
            external_background_waiting: AtomicUsize::new(0),
        }
    }

    /// Announce that a user-facing request wants the worker, for the whole of
    /// its queue-and-execute window.
    ///
    /// Ordinary input leaves B eligible, while a foreground model request must
    /// preempt either automatic profile. The request supervisor sends a scoped
    /// cancellation immediately and enforces its 500 ms termination grace.
    ///
    /// **Every pass that drives the worker observes this, including the two the
    /// user started.** The idle loops were the obvious readers, but a manual
    /// index run and a forced Smart Cluster drain are also long sequences of
    /// requests against a single slot, so interleaving a reranked query with
    /// either of them buys a model eviction per chunk rather than a share of
    /// the worker — [`BACKGROUND_PASS_GUARD`] is where that cost is stated.
    /// Automatic passes return to the scheduler; user-initiated passes wait and
    /// resume after the foreground request. Neither keeps submitting.
    pub fn foreground_lease(self: &Arc<Self>) -> ForegroundLease {
        self.foreground_waiting.fetch_add(1, Ordering::SeqCst);
        ForegroundLease {
            state: self.clone(),
        }
    }

    /// Whether a foreground request is queued or executing. Every pass that
    /// drives the worker checks this between units of work and stops submitting
    /// while it is true — the idle loops by ending, the user-initiated ones by
    /// waiting on [`FOREGROUND_POLL_INTERVAL`] until it clears.
    pub fn foreground_waiting(&self) -> bool {
        self.foreground_waiting.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn external_background_lease(self: &Arc<Self>) -> ExternalBackgroundLease {
        self.external_background_waiting
            .fetch_add(1, Ordering::SeqCst);
        ExternalBackgroundLease {
            state: self.clone(),
        }
    }

    pub(crate) fn external_background_waiting(&self) -> bool {
        self.external_background_waiting.load(Ordering::SeqCst) > 0
    }

    fn memory_now_ms(&self) -> u64 {
        self.memory_clock
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64
    }

    pub(crate) fn observe_memory(&self, memory: Option<crate::semantic_metrics::AvailableMemory>) {
        self.memory_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe(self.memory_now_ms(), memory);
    }

    fn defer_memory_recovery(&self) {
        self.memory_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .defer(self.memory_now_ms());
    }

    pub(crate) fn private_memory_bytes(&self) -> Option<u64> {
        let process = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process
            .clone()?;
        process.usage().map(|usage| usage.private_bytes)
    }

    pub(crate) fn resident_sessions(&self) -> Vec<MlSemanticSession> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resident_sessions
            .clone()
    }

    pub(crate) fn is_reclaiming(&self) -> bool {
        self.reclaiming.load(Ordering::SeqCst)
    }

    pub(crate) fn background_model_wait_reason(
        &self,
        session: MlSemanticSession,
    ) -> Option<&'static str> {
        let recovering = self
            .memory_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_active();
        if self.reclaiming.load(Ordering::SeqCst) {
            Some("semantic_worker_busy")
        } else if recovering && !self.resident_sessions().contains(&session) {
            Some("waiting_for_memory")
        } else {
            None
        }
    }

    fn priority_waiter(self: &Arc<Self>, watch: &RequestWatch) -> Option<PriorityRequestWaiter> {
        if watch.bulk_background() {
            return None;
        }
        self.priority_waiting.fetch_add(1, Ordering::SeqCst);
        Some(PriorityRequestWaiter(self.clone()))
    }

    pub async fn embed_text(
        self: &Arc<Self>,
        app: AppHandle,
        model: MlSemanticModel,
        texts: Vec<String>,
        timeout: impl Into<SemanticTimeouts>,
        prefer_directml: bool,
    ) -> Result<SemanticEmbeddingResult, TaskError> {
        let timeout = timeout.into();
        let request = MlRequest::EmbedText {
            request_id: self.next_request_id.fetch_add(1, Ordering::Relaxed),
            timeout_ms: duration_ms(timeout.warm),
            model,
            texts,
        };
        let response = self
            .send_with_fallback(app, request, Arc::new(Vec::new()), timeout, prefer_directml)
            .await?;
        match response {
            MlResponse::EmbeddingComplete {
                model: response_model,
                dimensions,
                vectors,
                timings,
                ..
            } if response_model == model => Ok(SemanticEmbeddingResult {
                model,
                dimensions,
                vectors,
                timings,
            }),
            other => Err(TaskError::worker(
                MlErrorKind::Protocol,
                format!("unexpected semantic embedding response: {other:?}"),
            )),
        }
    }

    pub async fn embed_image(
        self: &Arc<Self>,
        app: AppHandle,
        model: MlSemanticModel,
        images: Vec<MlImageInput>,
        body: Vec<u8>,
        timeout: Duration,
        prefer_directml: bool,
    ) -> Result<SemanticEmbeddingResult, TaskError> {
        let request = MlRequest::EmbedImage {
            request_id: self.next_request_id.fetch_add(1, Ordering::Relaxed),
            timeout_ms: duration_ms(timeout),
            model,
            images,
            body_len: body.len(),
        };
        let response = self
            .send_with_fallback(app, request, Arc::new(body), timeout, prefer_directml)
            .await?;
        match response {
            MlResponse::EmbeddingComplete {
                model: response_model,
                dimensions,
                vectors,
                timings,
                ..
            } if response_model == model => Ok(SemanticEmbeddingResult {
                model,
                dimensions,
                vectors,
                timings,
            }),
            other => Err(TaskError::worker(
                MlErrorKind::Protocol,
                format!("unexpected semantic image response: {other:?}"),
            )),
        }
    }

    pub async fn rerank(
        self: &Arc<Self>,
        app: AppHandle,
        query: String,
        documents: Vec<String>,
        timeout: Duration,
        prefer_directml: bool,
    ) -> Result<SemanticRerankResult, TaskError> {
        let model = MlSemanticModel::BgeRerankerV2M3;
        let request = MlRequest::Rerank {
            request_id: self.next_request_id.fetch_add(1, Ordering::Relaxed),
            timeout_ms: duration_ms(timeout),
            model,
            query,
            documents,
        };
        let response = self
            .send_with_fallback(app, request, Arc::new(Vec::new()), timeout, prefer_directml)
            .await?;
        match response {
            MlResponse::RerankComplete {
                model: response_model,
                scores,
                timings,
                ..
            } if response_model == model => Ok(SemanticRerankResult {
                model,
                scores,
                timings,
            }),
            other => Err(TaskError::worker(
                MlErrorKind::Protocol,
                format!("unexpected reranker response: {other:?}"),
            )),
        }
    }

    /// Release all resident sessions without stopping the worker process.
    /// Background reranking remains exclusive and unloads after a drain so
    /// its large cross-encoder does not remain allocated on an idle machine.
    ///
    /// A no-op when no worker is running or nothing is loaded — otherwise this
    /// would start a worker process for the sole purpose of telling it to
    /// release nothing.
    pub async fn unload_model(self: &Arc<Self>, app: AppHandle) -> Result<(), TaskError> {
        {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if inner.process.is_none() || inner.resident_sessions.is_empty() {
                return Ok(());
            }
        }
        let request = MlRequest::Unload {
            request_id: self.next_request_id.fetch_add(1, Ordering::Relaxed),
        };
        let deadline = Instant::now() + UNLOAD_TIMEOUT;
        let waiter = self.priority_waiter(&RequestWatch::new(deadline));
        let _request_guard =
            acquire_request_slot(&self.request_gate, deadline, request.request_id()).await?;
        drop(waiter);
        // No provider negotiation and no DirectML fallback: unloading is
        // whatever the running worker already is, and a worker that cannot be
        // reached has nothing resident to free anyway.
        let provider = {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            match inner.process.as_ref() {
                Some(process) => process.provider,
                None => return Ok(()),
            }
        };
        let response = self
            .send_once(&app, provider, request, Arc::new(Vec::new()), deadline)
            .await?;
        match response {
            MlResponse::Unloaded { .. } => {
                let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
                inner.loaded_model = None;
                inner.resident_sessions.clear();
                Ok(())
            }
            other => Err(TaskError::worker(
                MlErrorKind::Protocol,
                format!("unexpected unload response: {other:?}"),
            )),
        }
    }

    async fn send_with_fallback(
        self: &Arc<Self>,
        app: AppHandle,
        request: MlRequest,
        body: Arc<Vec<u8>>,
        timeout: impl Into<SemanticTimeouts>,
        prefer_directml: bool,
    ) -> Result<MlResponse, TaskError> {
        let timeout = timeout.into();
        let started = Instant::now();
        let mut watch = RequestWatch::new(started + timeout.warm);
        watch.check(self)?;
        background_policy::check_current()?;
        let waiter = self.priority_waiter(&watch);
        let _request_guard = acquire_request_slot(
            &self.request_gate,
            started + timeout.warm,
            request.request_id(),
        )
        .await?;
        drop(waiter);
        // Re-read game mode after waiting for the single request slot. A BGE
        // chunk can queue while another model is running, and suppression may
        // begin during that wait. Using the earlier value here could start a
        // fresh DirectML worker after game mode had already taken the GPU back.
        background_policy::check_current()?;
        watch.check(self)?;
        let prefer_directml = background_policy::current_execution().is_none()
            && directml_allowed_for_request(&app, prefer_directml);
        let model = request_model(&request);
        // Inspect residency while holding the request gate: checking before
        // queuing would race a background model switch or an unload.
        let resident = {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            let provider = route_provider(
                prefer_directml,
                inner.directml_disabled_for_session,
                model,
                inner.directml_supported_models.as_deref(),
            );
            request_session(&request)
                .is_some_and(|session| inner.resident_sessions.contains(&session))
                && inner.process.as_ref().is_some_and(|process| {
                    Some(process.provider) == provider && process.is_running()
                })
        };
        let deadline = timeout.deadline(started, resident);
        watch.deadline = deadline;
        tracing::debug!(
            request_id = request.request_id(),
            resident,
            queue_ms = started.elapsed().as_millis() as u64,
            budget_ms = deadline.duration_since(started).as_millis() as u64,
            "[ML:SEMANTIC] Request budget selected"
        );
        let mut provider = match self
            .select_provider(&app, prefer_directml, model, &watch)
            .await
        {
            Ok(provider) => provider,
            Err(error) if error.is_pause() => return Err(error),
            Err(error) => {
                if directml_allowed_for_request(&app, true) {
                    self.disable_directml_for_session(&error);
                    self.restart_process("directml_startup_fallback");
                } else {
                    self.stop_if_directml();
                }
                return self
                    .send_once(&app, MlProvider::Cpu, request, body, deadline)
                    .await;
            }
        };
        // Suppression can also arrive while a cold DirectML worker is starting.
        // Tear that worker down before submitting the request and continue on
        // CPU without treating an intentional game-mode transition as a broken
        // DirectML session.
        if provider == MlProvider::DirectMl && !directml_allowed_for_request(&app, true) {
            self.stop_if_directml();
            provider = MlProvider::Cpu;
        }
        let first = self
            .send_once(&app, provider, request.clone(), body.clone(), deadline)
            .await;
        if provider == MlProvider::DirectMl {
            if let Err(error) = &first {
                if should_fallback_from_directml(error) {
                    if directml_allowed_for_request(&app, true) {
                        self.disable_directml_for_session(error);
                        self.restart_process("directml_fallback");
                    } else {
                        self.stop_if_directml();
                    }
                    return self
                        .send_once(&app, MlProvider::Cpu, request, body, deadline)
                        .await;
                }
            }
        }
        first
    }

    async fn select_provider(
        self: &Arc<Self>,
        app: &AppHandle,
        prefer_directml: bool,
        model: Option<MlSemanticModel>,
        watch: &RequestWatch,
    ) -> Result<MlProvider, TaskError> {
        if let Some(provider) = self.cached_provider_for_request(prefer_directml, model) {
            return Ok(provider);
        }

        let state_for_start = self.clone();
        let app_for_start = app.clone();
        let startup_watch = watch.clone();
        tokio::task::spawn_blocking(move || {
            state_for_start.ensure_process_watched(
                &app_for_start,
                MlProvider::DirectMl,
                Some(&startup_watch),
            )
        })
        .await
        .map_err(|error| {
            TaskError::worker(
                MlErrorKind::WorkerStopped,
                format!("semantic startup task failed: {error}"),
            )
        })??;

        self.cached_provider_for_request(prefer_directml, model)
            .ok_or_else(|| {
                TaskError::worker(
                    MlErrorKind::Protocol,
                    "DirectML worker did not publish its supported model set",
                )
            })
    }

    fn cached_provider_for_request(
        &self,
        prefer_directml: bool,
        model: Option<MlSemanticModel>,
    ) -> Option<MlProvider> {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        route_provider(
            prefer_directml,
            inner.directml_disabled_for_session,
            model,
            inner.directml_supported_models.as_deref(),
        )
    }

    async fn send_once(
        self: &Arc<Self>,
        app: &AppHandle,
        provider: MlProvider,
        request: MlRequest,
        body: Arc<Vec<u8>>,
        deadline: Instant,
    ) -> Result<MlResponse, TaskError> {
        let request_id = request.request_id();
        let watch = RequestWatch::new(deadline);
        watch.check(self)?;
        let scheduler = app.try_state::<Arc<BackgroundSchedulerState>>();
        let cost_key = scheduler.as_ref().and_then(|scheduler| {
            let model = request_model(&request)?;
            let (operation, size, batch) = request_work_size(&request)?;
            scheduler.operation_key(
                operation,
                expected_model_fingerprint(model),
                size,
                &format!(
                    "cpu:spin0:batch={batch}:threads={}:opt={}:load={}",
                    std::env::var("CARBONPAPER_ONNX_INTRA_THREADS").unwrap_or_default(),
                    std::env::var("CARBONPAPER_ONNX_OPT_LEVEL").unwrap_or_default(),
                    std::env::var("CARBONPAPER_ONNX_LOAD_MODE").unwrap_or_default()
                ),
            )
        });
        if let Some(session) = request_session(&request) {
            let resident = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .resident_sessions
                .contains(&session);
            if !resident {
                self.check_cold_retry(provider, session, &watch)?;
                self.check_initial_model_memory(
                    session,
                    crate::semantic_metrics::available_memory(),
                )?;
            }
        }
        if let (Some(scheduler), Some(key)) = (&scheduler, &cost_key) {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let cold = !request_session(&request)
                .is_some_and(|session| inner.resident_sessions.contains(&session))
                || inner
                    .process
                    .as_ref()
                    .is_none_or(|p| p.provider != provider);
            drop(inner);
            scheduler.admit_operation(key, cold, false)?;
        }
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return Err(TaskError::worker(
                MlErrorKind::Timeout,
                format!("semantic request {request_id} has no remaining budget for {provider:?}"),
            ));
        }
        let state_for_start = self.clone();
        let app_for_start = app.clone();
        let startup_watch = watch.clone();
        let process = tokio::task::spawn_blocking(move || {
            state_for_start.ensure_process_watched(&app_for_start, provider, Some(&startup_watch))
        })
        .await
        .map_err(|error| {
            TaskError::worker(
                MlErrorKind::WorkerStopped,
                format!("semantic startup task failed: {error}"),
            )
        })??;
        watch.check(self)?;
        let _cpu_budget = RequestCpuBudget::apply(
            process.clone(),
            watch.lease.as_ref().map(|_| CPU_RATE_PERCENT),
        )?;
        let request_model = request_model(&request);
        let request_session = request_session(&request);
        if let Some(model) = request_model {
            if !process.supported_models.contains(&model) {
                return Err(TaskError::worker(
                    MlErrorKind::ProviderUnavailable,
                    format!(
                        "{provider:?} worker does not support {}",
                        descriptor(model).model_id
                    ),
                ));
            }
        }
        let mut preparation = None;
        if let Some(session) = request_session {
            let resident = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .resident_sessions
                .contains(&session);
            if !resident {
                self.check_cold_retry(provider, session, &watch)?;
                let cold_key = cost_key.as_ref().map(CostKey::cold);
                let prepare = MlRequest::PrepareSemantic {
                    request_id: self.next_request_id.fetch_add(1, Ordering::Relaxed),
                    timeout_ms: duration_ms(deadline.saturating_duration_since(Instant::now())),
                    session,
                    allow_recent_eviction: watch
                        .lease
                        .as_ref()
                        .is_none_or(|lease| lease.profile == ExecutionProfile::Manual),
                };
                let response = self
                    .exchange_request(
                        scheduler.as_ref().map(|scheduler| scheduler.inner()),
                        process.clone(),
                        prepare,
                        Arc::new(Vec::new()),
                        &watch,
                        cold_key.as_ref(),
                        RequestPhase::Prepare,
                    )
                    .await?;
                if let MlResponse::SemanticPrepared { timings, .. } = response {
                    preparation = Some(timings);
                }
                self.clear_cold_retry(provider, session);
                // A waiting higher-priority request may take the now-warm
                // worker before this task starts its inference quantum.
                watch.check(self)?;
                if let Some(lease) = &watch.lease {
                    if lease.profile == ExecutionProfile::Background {
                        lease.limit_unit(Some(RequestPhase::Inference.unit_budget()));
                    }
                }
                if let (Some(scheduler), Some(key)) = (&scheduler, &cost_key) {
                    scheduler.admit_operation(key, false, false)?;
                }
            }
        }
        let mut response = self
            .exchange_request(
                scheduler.as_ref().map(|scheduler| scheduler.inner()),
                process,
                request,
                body,
                &watch,
                cost_key.as_ref(),
                RequestPhase::Inference,
            )
            .await?;
        if let Some(preparation) = preparation {
            add_preparation_timings(&mut response, &preparation);
        }
        Ok(response)
    }

    async fn exchange_request(
        self: &Arc<Self>,
        scheduler: Option<&Arc<BackgroundSchedulerState>>,
        process: Arc<SemanticMlChild>,
        mut request: MlRequest,
        body: Arc<Vec<u8>>,
        watch: &RequestWatch,
        cost_key: Option<&CostKey>,
        phase: RequestPhase,
    ) -> Result<MlResponse, TaskError> {
        watch.check(self)?;
        if let Some(lease) = &watch.lease {
            if lease.profile == ExecutionProfile::Background {
                lease.limit_unit(Some(phase.unit_budget()));
            }
        }
        let request_id = request.request_id();
        let provider = process.provider;
        let request_model = request_model(&request);
        let request_session = request_session(&request);
        let remaining = watch.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TaskError::worker(
                MlErrorKind::Timeout,
                format!("semantic request {request_id} has no remaining budget for {provider:?}"),
            ));
        }
        // The worker sees the remaining budget, not the caller's original timeout,
        // so a fallback retry cannot restart the clock.
        set_request_timeout(&mut request, remaining);
        let expected = expected_response(&request);
        let started = Instant::now();
        let process_for_request = process.clone();
        let usage_before = process.usage();
        let read_before = (phase == RequestPhase::Prepare)
            .then(|| process.logical_read_bytes())
            .flatten();
        if phase == RequestPhase::Prepare {
            let memory = crate::semantic_metrics::available_memory();
            tracing::info!(request_id, session = ?request_session, provider = ?provider,
                task = watch.lease.as_ref().map_or("unscheduled", |lease| lease.task.as_str()),
                profile = ?watch.lease.as_ref().map(|lease| lease.profile),
                available_physical_bytes = ?memory.map(|memory| memory.physical_bytes),
                available_commit_bytes = ?memory.map(|memory| memory.commit_bytes),
                resident_sessions = ?self.resident_sessions(),
                "[ML:SEMANTIC] Cold model preparation started");
        }
        let mut memory_progress = background_policy::AdditionalMemoryBudget::default();
        memory_progress.begin(usage_before.map(|usage| usage.private_bytes));
        if let (Some(scheduler), Some(lease)) = (&scheduler, &watch.lease) {
            scheduler.begin_operation_memory(lease, usage_before.map(|usage| usage.private_bytes));
        }
        let mut in_flight = InFlightSemanticRequest {
            process: process.clone(),
            completed: false,
        };
        let mut task =
            tokio::task::spawn_blocking(move || process_for_request.request(&request, &body));
        let mut peak_private = usage_before.map_or(0, |u| u.private_bytes);
        let mut cancellation: Option<(Instant, TaskError)> = None;
        let mut probe = tokio::time::interval(Duration::from_millis(25));
        let response = loop {
            tokio::select! {
                result = &mut task => {
                    break result.map_err(|e| TaskError::worker(MlErrorKind::WorkerStopped, format!("semantic request task failed: {e}")))?;
                }
                _ = probe.tick() => {
                    if let Some(usage) = process.usage() {
                        peak_private = peak_private.max(usage.peak_since(usage_before));
                        memory_progress.observe(Some(usage.private_bytes));
                        memory_progress.observe_peak(usage.peak_since(usage_before));
                        if let (Some(scheduler), Some(lease)) = (&scheduler, &watch.lease) {
                            scheduler.observe_operation_memory(lease, Some(usage.private_bytes));
                        }
                    }
                    if cancellation.is_none() {
                        let overrun = watch.lease.as_ref().is_some_and(|lease| lease.profile == ExecutionProfile::Background)
                            && started.elapsed() > phase.unit_budget() + Duration::from_millis(500);
                        let finish_short_unit = phase == RequestPhase::Inference && started.elapsed() < EXTERNAL_HANDOFF_BUDGET;
                        let error = watch.check_with_external_handoff(self, finish_short_unit).err().or_else(|| overrun.then(|| {
                            if let (Some(scheduler), Some(key)) = (&scheduler, cost_key) { scheduler.revoke_cost(key); }
                            if let Some(lease) = &watch.lease { lease.revoke("cost_overrun"); }
                            TaskError::Paused("cost_overrun")
                        }));
                        if let Some(error) = error {
                            if matches!(error, TaskError::Paused("cost_overrun")) {
                                if let (Some(scheduler), Some(key)) = (&scheduler, cost_key) { scheduler.revoke_cost(key); }
                            }
                            cancellation = Some((Instant::now(), error));
                            let target = process.clone();
                            tokio::task::spawn_blocking(move || { let _ = target.cancel(request_id); });
                        }
                    }
                    if cancellation.as_ref().is_some_and(|(at, _)| at.elapsed() >= CANCEL_GRACE) {
                        process.kill();
                        self.clear_cancelled_process(&process);
                        if phase == RequestPhase::Prepare {
                            if let Some(session) = request_session {
                                self.defer_cold_retry(provider, session);
                            }
                        } else if phase == RequestPhase::Reclaim {
                            self.defer_memory_recovery();
                        }
                        tracing::info!(request_id, phase = phase.label(), "[ML:SEMANTIC] Cancel grace expired; worker stopped");
                        // Drain the exact request's reader before releasing the
                        // slot. Late cancellation never owns a later request.
                        let _ = (&mut task).await;
                        break Err(cancellation.as_ref().unwrap().1.clone());
                    }
                }
            }
        };
        in_flight.completed = true;
        if let Some(usage) = process.usage() {
            peak_private = peak_private.max(usage.peak_since(usage_before));
            memory_progress.observe(Some(usage.private_bytes));
            memory_progress.observe_peak(usage.peak_since(usage_before));
        }
        // Even a cancelled request may have loaded or evicted a session.
        // Publish the exact worker's response before returning cancellation.
        if let Ok(response) = &response {
            if response_request_id(response) == Some(request_id) {
                self.record_residency(&process, request_session, response);
            }
        } else {
            self.clear_residency(&process);
        }
        if phase == RequestPhase::Prepare {
            let logical_read_bytes = process
                .logical_read_bytes()
                .zip(read_before)
                .map(|(after, before)| after.saturating_sub(before));
            tracing::info!(request_id, session = ?request_session, provider = ?provider,
                elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                logical_read_bytes = ?logical_read_bytes,
                resident_sessions = ?self.resident_sessions(),
                cancelled = cancellation.is_some(),
                outcome = match &response {
                    Ok(MlResponse::Error { .. }) => "worker_error",
                    Ok(_) => "completed",
                    Err(_) => "transport_error",
                },
                "[ML:SEMANTIC] Cold model preparation finished");
        }
        if let Some((_, error)) = cancellation {
            return Err(error);
        }
        watch.check_with_external_handoff(self, phase == RequestPhase::Inference)?;
        if let (Some(scheduler), Some(key), Some(lease), Ok(response)) =
            (&scheduler, cost_key, &watch.lease, &response)
        {
            if let Some(timings) = semantic_timings(response) {
                lease.account_cpu(timings.cpu_ms);
                let sample = CostSample {
                    elapsed_ms: (timings.request_total_ms - timings.model_load_ms).max(0.001),
                    cpu_ms: (timings.cpu_ms - timings.model_load_cpu_ms).max(0.0),
                    peak_private_bytes: peak_private,
                    additional_peak_bytes: memory_progress.peak_allocated_bytes(),
                    cpu_rate_percent: CPU_RATE_PERCENT,
                };
                let sample = if phase == RequestPhase::Prepare {
                    CostSample {
                        elapsed_ms: timings.request_total_ms.max(0.001),
                        cpu_ms: timings.cpu_ms,
                        ..sample
                    }
                } else {
                    sample
                };
                scheduler.record_cost(key.clone(), sample, lease.profile);
            }
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        match response {
            Ok(MlResponse::Error {
                request_id: response_id,
                kind,
                message,
                ..
            }) if response_id == request_id => {
                let error = semantic_worker_error(&kind, message.clone());
                if phase == RequestPhase::Prepare
                    && matches!(error, TaskError::Paused("waiting_for_memory"))
                {
                    if let Some(session) = request_session {
                        self.defer_cold_retry(provider, session);
                    }
                }
                if !error.is_pause() {
                    self.record_failure(&kind, &message, elapsed_ms);
                }
                Err(error)
            }
            Ok(response)
                if response_matches_request(expected, request_id, request_model, &response) =>
            {
                if phase == RequestPhase::Inference {
                    self.record_success(elapsed_ms);
                }
                Ok(response)
            }
            Ok(response) => {
                let error = TaskError::worker(
                    MlErrorKind::Protocol,
                    format!("unexpected semantic response for request {request_id}: {response:?}"),
                );
                self.record_failure("protocol", error.message(), elapsed_ms);
                self.restart_process("protocol_mismatch");
                Err(error)
            }
            Err(error) => {
                let (kind, message) = (error.code(), error.message());
                self.record_failure(kind, message, elapsed_ms);
                if request_failure_requires_restart(error.worker_kind()) {
                    self.restart_process("request_failure");
                }
                Err(error)
            }
        }
    }

    fn check_cold_retry(
        &self,
        provider: MlProvider,
        session: MlSemanticSession,
        watch: &RequestWatch,
    ) -> Result<(), TaskError> {
        if watch.bulk_background() {
            self.observe_memory(crate::semantic_metrics::available_memory());
            if self
                .memory_recovery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_active()
            {
                return Err(TaskError::Paused("waiting_for_memory"));
            }
        }
        if watch.capture_power.is_some()
            || watch
                .lease
                .as_ref()
                .is_some_and(|lease| lease.profile != ExecutionProfile::Manual)
        {
            let now = Instant::now();
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.cold_retry_after.retain(|(_, _, until)| *until > now);
            if inner
                .cold_retry_after
                .iter()
                .any(|(p, s, _)| *p == provider && *s == session)
            {
                return Err(TaskError::Paused("waiting_for_resident_model"));
            }
        }
        Ok(())
    }

    fn check_initial_model_memory(
        &self,
        session: MlSemanticSession,
        available: Option<crate::semantic_metrics::AvailableMemory>,
    ) -> Result<(), TaskError> {
        // An existing worker can selectively free cold sessions before loading.
        // With no resident models, avoid even spawning a worker that lacks
        // cold-start headroom; unknown telemetry also defers automatic work.
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resident_sessions
            .is_empty()
            && !available.is_some_and(|memory| {
                memory.admits(crate::semantic_models::estimated_cold_peak(session))
            })
        {
            return Err(TaskError::Paused("waiting_for_memory"));
        }
        Ok(())
    }

    fn defer_cold_retry(&self, provider: MlProvider, session: MlSemanticSession) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cold_retry_after
            .retain(|(p, s, until)| (*p != provider || *s != session) && *until > Instant::now());
        inner
            .cold_retry_after
            .push((provider, session, Instant::now() + COLD_RETRY_DELAY));
    }

    fn clear_cold_retry(&self, provider: MlProvider, session: MlSemanticSession) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cold_retry_after
            .retain(|(p, s, _)| *p != provider || *s != session);
    }

    pub fn status(&self) -> SemanticRuntimeStatus {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let exited = inner.process.as_ref().and_then(|process| {
            let mut child = process
                .child
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match child.try_wait() {
                Ok(Some(status)) => Some(format!("semantic ML worker exited with {status}")),
                Ok(None) => None,
                Err(error) => Some(format!("failed to query semantic ML worker: {error}")),
            }
        });
        if let Some(error) = exited {
            inner.process = None;
            inner.loaded_model = None;
            inner.resident_sessions.clear();
            inner.state = "failed".to_string();
            inner.failure_count += 1;
            inner.last_error_kind = Some("worker_stopped".to_string());
            inner.last_error = Some(truncate_error(&error));
        }
        let provider = inner
            .process
            .as_ref()
            .map(|process| match process.provider {
                MlProvider::Cpu => "cpu",
                MlProvider::DirectMl => "directml",
            })
            .unwrap_or("none");
        let loaded_descriptor = inner.loaded_model.map(descriptor);
        SemanticRuntimeStatus {
            state: inner.state.clone(),
            provider: provider.to_string(),
            worker_version: inner.worker_version.clone(),
            ort_version: inner.ort_version.clone(),
            runtime_path: inner.runtime_path.clone(),
            loaded_model: loaded_descriptor.map(|model| model.model_id.to_string()),
            resident_sessions: inner.resident_sessions.clone(),
            model_revision: loaded_descriptor.map(|model| model.revision.to_string()),
            model_fingerprint: inner
                .loaded_model
                .map(expected_model_fingerprint)
                .map(str::to_string),
            restart_count: inner.restart_count,
            success_count: inner.success_count,
            failure_count: inner.failure_count,
            last_error_kind: inner.last_error_kind.clone(),
            last_error: inner.last_error.clone(),
            last_elapsed_ms: inner.last_elapsed_ms,
            directml_disabled_for_session: inner.directml_disabled_for_session,
            memory_recovery: self
                .memory_recovery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_active(),
            reclaiming: self.reclaiming.load(Ordering::SeqCst),
            last_reclaim_elapsed_ms: inner.last_reclaim_elapsed_ms,
            backend: crate::semantic_query::backend_status(None),
            clip_backend: crate::clip_query::backend_status(None, None),
            classification_backend: crate::classification_runtime::backend_status(),
        }
    }

    pub fn stop(&self) {
        let _guard = self
            .lifecycle_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.stop_locked();
    }

    /// Stop a resident DirectML worker when game mode takes the GPU back.
    /// CPU workers are left alone because suppression targets GPU contention,
    /// and killing a CPU worker would only add an avoidable cold start later.
    pub fn stop_if_directml(&self) -> bool {
        let _lifecycle_guard = self
            .lifecycle_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let is_directml = self
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .process
            .as_ref()
            .map(|process| process.provider == MlProvider::DirectMl)
            .unwrap_or(false);
        if is_directml {
            self.stop_locked();
        }
        is_directml
    }

    fn stop_locked(&self) {
        let process = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            inner.state = "stopping".to_string();
            inner.loaded_model = None;
            inner.resident_sessions.clear();
            inner.process.take()
        };
        if let Some(process) = process {
            process.kill();
        }
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .state = "stopped".to_string();
    }

    fn ensure_process_watched(
        &self,
        app: &AppHandle,
        requested_provider: MlProvider,
        watch: Option<&RequestWatch>,
    ) -> Result<Arc<SemanticMlChild>, TaskError> {
        if let Some(watch) = watch {
            watch.check(self)?;
        }
        let _guard = self
            .lifecycle_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // This is the last provider decision before a process can be reused or
        // spawned. Keeping it inside the lifecycle lock closes the remaining
        // gap between the async request-level check and worker startup.
        if let Some(watch) = watch {
            watch.check(self)?;
        }
        let provider = if requested_provider == MlProvider::DirectMl
            && !directml_allowed_for_request(app, true)
        {
            MlProvider::Cpu
        } else {
            requested_provider
        };
        {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(process) = &inner.process {
                if process.provider == provider && process.is_running() {
                    return Ok(process.clone());
                }
            }
        }
        self.stop_locked();
        self.start_process(app, provider, watch)
    }

    fn start_process(
        &self,
        app: &AppHandle,
        provider: MlProvider,
        watch: Option<&RequestWatch>,
    ) -> Result<Arc<SemanticMlChild>, TaskError> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .state = "starting".to_string();
        let result = self.start_process_inner(app, provider, watch);
        if let Err(error) = &result {
            if error.is_pause() {
                self.inner.lock().unwrap_or_else(|e| e.into_inner()).state = "stopped".into();
                return result;
            }
            let (kind, message) = (error.code(), error.message());
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|failure| failure.into_inner());
            inner.process = None;
            inner.loaded_model = None;
            inner.resident_sessions.clear();
            inner.state = "failed".to_string();
            inner.failure_count += 1;
            inner.last_error_kind = Some(kind.to_string());
            inner.last_error = Some(truncate_error(message));
        }
        result
    }

    fn start_process_inner(
        &self,
        app: &AppHandle,
        provider: MlProvider,
        watch: Option<&RequestWatch>,
    ) -> Result<Arc<SemanticMlChild>, TaskError> {
        let executable = resolve_semantic_executable(app)?;
        let ort_dylib = resolve_ort_dylib(app, &executable)?;
        let runtime_dir = ort_dylib.parent().ok_or_else(|| {
            TaskError::worker(
                MlErrorKind::ProviderUnavailable,
                "ONNX Runtime DLL has no parent directory",
            )
        })?;
        let runtime_path =
            prepend_runtime_search_path(runtime_dir, std::env::var_os("PATH").as_deref())?;
        let appdata = file_in_local_appdata().ok_or_else(|| {
            TaskError::worker(
                MlErrorKind::ModelMissing,
                "local app data directory is unavailable",
            )
        })?;
        let models_root = appdata.join("models");
        let onnx_models_root = appdata.join("models-onnx");
        let mut command = Command::new(&executable);
        command
            .arg("--models-root")
            .arg(&models_root)
            .arg("--onnx-models-root")
            .arg(&onnx_models_root)
            .arg("--ort-dylib")
            .arg(&ort_dylib)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        command.env("PATH", runtime_path);
        if provider == MlProvider::DirectMl {
            command.arg("--directml");
            if let Ok(device_id) = std::env::var("CARBONPAPER_DML_DEVICE_ID") {
                command.arg("--dml-device-id").arg(device_id);
            }
        }
        tracing::info!(
            "[ML:SEMANTIC:SUPERVISOR] starting path={} runtime={} provider={provider:?}",
            executable.display(),
            ort_dylib.display()
        );
        let child = command.spawn().map_err(|error| {
            TaskError::worker(
                MlErrorKind::WorkerStopped,
                format!("failed to start semantic worker: {error}"),
            )
        })?;
        let mut pending = PendingSemanticChild::new(child);
        let job = assign_kill_on_close_job(pending.child())?;
        if watch.is_some_and(|w| w.lease.is_some()) {
            set_cpu_rate(job.0, Some(CPU_RATE_PERCENT))?;
        }
        let stdin = pending.child_mut().stdin.take().ok_or_else(|| {
            TaskError::worker(
                MlErrorKind::WorkerStopped,
                "semantic worker stdin unavailable",
            )
        })?;
        let stdout = pending.child_mut().stdout.take().ok_or_else(|| {
            TaskError::worker(
                MlErrorKind::WorkerStopped,
                "semantic worker stdout unavailable",
            )
        })?;
        if let Some(stderr) = pending.child_mut().stderr.take() {
            std::thread::Builder::new()
                .name("carbonpaper-semantic-log".to_string())
                .spawn(move || {
                    use std::io::BufRead;
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        tracing::info!("[ML:SEMANTIC:WORKER] {line}");
                    }
                })
                .map_err(|error| {
                    TaskError::worker(
                        MlErrorKind::WorkerStopped,
                        format!("failed to start log reader: {error}"),
                    )
                })?;
        }

        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("carbonpaper-semantic-handshake".to_string())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let ready = read_response(&mut reader);
                let _ = sender.send((ready, reader));
            })
            .map_err(|error| {
                TaskError::worker(
                    MlErrorKind::WorkerStopped,
                    format!("failed to start handshake: {error}"),
                )
            })?;
        let started = Instant::now();
        let (ready, stdout) = loop {
            if let Some(watch) = watch {
                watch.check(self)?;
            }
            if started.elapsed() >= STARTUP_TIMEOUT {
                return Err(TaskError::worker(
                    MlErrorKind::Timeout,
                    "semantic worker startup timed out",
                ));
            }
            match receiver.recv_timeout(Duration::from_millis(25)) {
                Ok(ready) => break ready,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => {
                    return Err(TaskError::worker(
                        MlErrorKind::WorkerStopped,
                        "semantic handshake disconnected",
                    ))
                }
            }
        };
        match ready {
            Ok(MlResponse::SemanticReady {
                protocol_version,
                worker_version,
                ort_version,
                provider: ready_provider,
                supported_models,
            }) if protocol_version == ML_PROTOCOL_VERSION && ready_provider == provider => {
                let child = pending.take();
                let process = Arc::new(SemanticMlChild {
                    provider,
                    supported_models: supported_models.clone(),
                    child: Mutex::new(child),
                    stdin: Mutex::new(BufWriter::new(stdin)),
                    stdout: Mutex::new(stdout),
                    request_lock: Mutex::new(()),
                    _job: job,
                });
                let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
                inner.process = Some(process.clone());
                if provider == MlProvider::DirectMl {
                    inner.directml_supported_models = Some(supported_models);
                }
                inner.state = "ready".to_string();
                inner.worker_version = Some(worker_version);
                inner.ort_version = Some(ort_version);
                inner.runtime_path = Some(ort_dylib.display().to_string());
                inner.loaded_model = None;
                inner.resident_sessions.clear();
                inner.last_error_kind = None;
                inner.last_error = None;
                Ok(process)
            }
            Ok(response) => Err(TaskError::worker(
                MlErrorKind::Protocol,
                format!("invalid semantic worker handshake: {response:?}"),
            )),
            Err(error) => Err(TaskError::worker(
                MlErrorKind::WorkerStopped,
                format!("semantic worker startup failed: {error}"),
            )),
        }
    }

    fn record_residency(
        &self,
        process: &Arc<SemanticMlChild>,
        requested: Option<MlSemanticSession>,
        response: &MlResponse,
    ) {
        let Some(sessions) = response_residency(response, requested) else {
            return;
        };
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if !inner
            .process
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, process))
        {
            return;
        }
        inner.loaded_model = match response {
            MlResponse::EmbeddingComplete { model, .. }
            | MlResponse::TokenizationComplete { model, .. }
            | MlResponse::RerankComplete { model, .. } => Some(*model),
            MlResponse::SemanticPrepared { session, .. } => Some(session.model()),
            MlResponse::SemanticStatus { loaded_model, .. } => *loaded_model,
            MlResponse::Error { .. } => requested
                .filter(|session| sessions.contains(session))
                .map(MlSemanticSession::model)
                .or_else(|| {
                    inner
                        .loaded_model
                        .filter(|model| sessions.iter().any(|session| session.model() == *model))
                }),
            _ => None,
        };
        inner.resident_sessions = sessions;
        if requested.is_some_and(|session| inner.resident_sessions.contains(&session)) {
            inner.last_used = Instant::now();
        }
    }

    fn clear_residency(&self, process: &Arc<SemanticMlChild>) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if inner
            .process
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, process))
        {
            inner.loaded_model = None;
            inner.resident_sessions.clear();
        }
    }

    fn record_success(&self, elapsed_ms: f64) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.state = "ready".to_string();
        inner.success_count += 1;
        inner.last_error_kind = None;
        inner.last_error = None;
        inner.last_elapsed_ms = Some(elapsed_ms);
        inner.last_used = Instant::now();
    }

    fn clear_cancelled_process(&self, target: &Arc<SemanticMlChild>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .process
            .as_ref()
            .is_some_and(|process| Arc::ptr_eq(process, target))
        {
            inner.process = None;
            inner.loaded_model = None;
            inner.resident_sessions.clear();
            inner.state = "stopped".into();
        }
    }

    pub async fn reclaim_idle_model(self: &Arc<Self>, memory_pressure: bool) {
        if self.foreground_waiting()
            || self.external_background_waiting()
            || self.priority_waiting.load(Ordering::SeqCst) > 0
        {
            return;
        }
        let process = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let large_idle = inner
                .resident_sessions
                .contains(&MlSemanticSession::BgeRerankerV2M3)
                && inner.last_used.elapsed() >= Duration::from_secs(300);
            if inner.resident_sessions.is_empty() || (!memory_pressure && !large_idle) {
                return;
            }
            inner.process.clone()
        };
        let Some(process) = process else {
            return;
        };
        // Reclamation never queues behind active inference. The worker drops
        // least-recently-used sessions against fresh RAM readings and reports
        // exactly what remains; ordinary idle periods keep common models.
        let Ok(request_guard) = self.request_gate.clone().try_lock_owned() else {
            return;
        };
        if !self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &process))
        {
            return;
        }
        if memory_pressure {
            self.defer_memory_recovery();
        }
        self.reclaiming.store(true, Ordering::SeqCst);
        let state = self.clone();
        // Cleanup owns its request slot and reader, but never holds up the
        // scheduler loop. Priority waiters revoke it with the usual 500 ms grace;
        // ordinary ORT destruction has its own, longer deadline.
        tokio::spawn(async move {
            let _request_guard = request_guard;
            let _reclamation = ReclamationGuard(state.clone());
            let started = Instant::now();
            let watch = RequestWatch::reclamation(started + UNLOAD_TIMEOUT);
            let request = MlRequest::ReclaimSemantic {
                request_id: state.next_request_id.fetch_add(1, Ordering::Relaxed),
            };
            let result = state
                .exchange_request(
                    None,
                    process,
                    request,
                    Arc::new(Vec::new()),
                    &watch,
                    None,
                    RequestPhase::Reclaim,
                )
                .await;
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_reclaim_elapsed_ms = Some(elapsed_ms);
            tracing::info!(elapsed_ms, memory_pressure, remaining_sessions = ?state.resident_sessions(),
                outcome = if result.is_ok() { "completed" } else { "interrupted" },
                "[ML:SEMANTIC] Model reclamation finished");
        });
    }

    fn record_failure(&self, kind: &str, message: &str, elapsed_ms: f64) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.state = "degraded".to_string();
        inner.failure_count += 1;
        inner.last_error_kind = Some(kind.to_string());
        inner.last_error = Some(truncate_error(message));
        inner.last_elapsed_ms = Some(elapsed_ms);
    }

    fn disable_directml_for_session(&self, error: &TaskError) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|failure| failure.into_inner());
        inner.directml_disabled_for_session = true;
        inner.last_error_kind = Some("provider_unavailable".to_string());
        inner.last_error = Some(truncate_error(&error.to_string()));
    }

    fn restart_process(&self, reason: &str) {
        let _guard = self
            .lifecycle_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let process = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            inner.restart_count += 1;
            inner.state = "restarting".to_string();
            inner.loaded_model = None;
            inner.resident_sessions.clear();
            inner.process.take()
        };
        if let Some(process) = process {
            tracing::warn!("[ML:SEMANTIC:WATCHDOG] stopping worker reason={reason}");
            process.kill();
        }
    }

    /// Restart the shared semantic worker before a user-initiated retry.
    ///
    /// A model-load or transport hiccup is often recoverable once the child
    /// process is recreated. The caller owns the retry budget; this method only
    /// resets the worker and records the restart for diagnostics.
    pub(crate) fn restart_for_manual_retry(&self) {
        self.restart_process("manual_index_retry");
    }

    fn clear_process(&self, kind: &str, message: &str) {
        let _guard = self
            .lifecycle_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.restart_count += 1;
        inner.process = None;
        inner.loaded_model = None;
        inner.resident_sessions.clear();
        inner.state = "degraded".to_string();
        inner.last_error_kind = Some(kind.to_string());
        inner.last_error = Some(truncate_error(message));
    }
}

impl Drop for SemanticRuntimeState {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Held for the length of one foreground semantic request. See
/// [`SemanticRuntimeState::foreground_lease`].
///
/// A guard rather than a pair of calls because the foreground paths return
/// early on a dozen different errors, and a leaked count would stop background
/// work for the rest of the process's life.
pub struct ForegroundLease {
    state: Arc<SemanticRuntimeState>,
}

pub(crate) struct ExternalBackgroundLease {
    state: Arc<SemanticRuntimeState>,
}

impl Drop for ExternalBackgroundLease {
    fn drop(&mut self) {
        self.state
            .external_background_waiting
            .fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for ForegroundLease {
    fn drop(&mut self) {
        self.state.foreground_waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How often a pass that stood aside for a foreground request re-checks whether
/// it may resume.
///
/// A tick is one atomic load, so a short interval costs nothing measurable, and
/// what it buys is that the worker goes back to work promptly once the query
/// releases its lease instead of sitting idle for the rest of a poll window.
/// Deliberately far shorter than any request this arbitrates between: the
/// shortest of them, a MiniLM query encode, is a 0.50 s load plus 2 ms of
/// inference.
pub const FOREGROUND_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Serializes every background pass that drives the semantic worker.
///
/// The worker executes one request at a time. Common sessions share a bounded
/// cache, while the large cross-encoder remains exclusive. Model replacement
/// rereads pinned files, verifies SHA-256 and builds an ONNX session; serialized
/// requests and resident-task preference keep this cost out of ordinary turns.
///
/// Every individual background model request therefore claims this before
/// touching the worker: MiniLM capture indexing, CLIP image indexing, BGE
/// automatic classification, and Smart Cluster scoring (MiniLM anchors followed
/// by the cross-encoder). A task may retain its durable scheduler admission for
/// a longer affinity quantum, but it releases this guard between requests so
/// foreground work and external background work can enter at a safe boundary.
pub static BACKGROUND_PASS_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Wait for exclusive use of the single semantic worker, inside the caller's own
/// deadline.
///
/// Background capture indexing and foreground search share this worker, and the
/// background batch runs on a far more generous budget than a user query does.
/// An unbounded wait here would therefore let a 5 s search hang for the length
/// of a background batch before its own budget started counting.
///
/// Losing the wait is deliberately not recorded as a worker failure and does not
/// restart anything: the worker is healthy, it is busy. The caller sees a
/// `timeout` error and decides what to do with it.
async fn acquire_request_slot(
    gate: &tokio::sync::Mutex<()>,
    deadline: Instant,
    request_id: u64,
) -> Result<tokio::sync::MutexGuard<'_, ()>, TaskError> {
    let capture_power = crate::power::current_capture_power();
    let poll_policy = capture_power.is_some() || background_policy::current_execution().is_some();
    acquire_request_slot_checked(gate, deadline, request_id, poll_policy, || {
        if capture_power
            .as_ref()
            .is_some_and(|power| power.is_active())
        {
            return Err(TaskError::Paused("waiting_for_ac_power"));
        }
        background_policy::check_current()
    })
    .await
}

async fn acquire_request_slot_checked(
    gate: &tokio::sync::Mutex<()>,
    deadline: Instant,
    request_id: u64,
    poll_policy: bool,
    check_policy: impl Fn() -> Result<(), TaskError>,
) -> Result<tokio::sync::MutexGuard<'_, ()>, TaskError> {
    let wait = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), gate.lock());
    tokio::pin!(wait);
    let result = loop {
        check_policy()?;
        tokio::select! {
            result = &mut wait => {
                // A power change at the deadline is a deferral, not a worker
                // failure. It must not spend the classification retry budget.
                check_policy()?;
                break result;
            },
            _ = tokio::time::sleep(Duration::from_millis(25)), if poll_policy => {}
        }
    };
    result.map_err(|_| {
        TaskError::worker(
            MlErrorKind::Timeout,
            format!(
                "semantic request {request_id} gave up waiting for the semantic worker \
                 to finish another request"
            ),
        )
    })
}

fn request_model(request: &MlRequest) -> Option<MlSemanticModel> {
    match request {
        MlRequest::EmbedText { model, .. }
        | MlRequest::EmbedImage { model, .. }
        | MlRequest::InspectTokenization { model, .. }
        | MlRequest::Rerank { model, .. } => Some(*model),
        MlRequest::PrepareSemantic { session, .. } => Some(session.model()),
        MlRequest::Unload { .. } => None,
        _ => None,
    }
}

fn semantic_worker_error(kind: &str, message: String) -> TaskError {
    let error = MlError::from_response(kind, message);
    if error.kind == MlErrorKind::MemoryPressure {
        TaskError::Paused("waiting_for_memory")
    } else {
        TaskError::from(error)
    }
}

fn request_session(request: &MlRequest) -> Option<MlSemanticSession> {
    match request {
        MlRequest::EmbedImage {
            model: MlSemanticModel::ChineseClip,
            ..
        } => Some(MlSemanticSession::ChineseClipImage),
        MlRequest::EmbedText { model, .. }
        | MlRequest::InspectTokenization { model, .. }
        | MlRequest::Rerank { model, .. } => Some(MlSemanticSession::for_text(*model)),
        MlRequest::PrepareSemantic { session, .. } => Some(*session),
        _ => None,
    }
}

fn response_residency(
    response: &MlResponse,
    requested: Option<MlSemanticSession>,
) -> Option<Vec<MlSemanticSession>> {
    match response {
        MlResponse::EmbeddingComplete {
            resident_sessions, ..
        }
        | MlResponse::SemanticPrepared {
            resident_sessions, ..
        }
        | MlResponse::TokenizationComplete {
            resident_sessions, ..
        }
        | MlResponse::RerankComplete {
            resident_sessions, ..
        } => {
            // Older workers omit the additive field and retain one model.
            Some(if resident_sessions.is_empty() {
                requested.into_iter().collect()
            } else {
                resident_sessions.clone()
            })
        }
        MlResponse::SemanticStatus {
            resident_sessions, ..
        }
        | MlResponse::Error {
            resident_sessions, ..
        } => Some(resident_sessions.clone()),
        MlResponse::Unloaded { .. } => Some(Vec::new()),
        _ => None,
    }
}

fn request_work_size(request: &MlRequest) -> Option<(&'static str, u64, usize)> {
    match request {
        MlRequest::EmbedText { texts, .. } => Some((
            "embed_text",
            texts.iter().map(|t| t.len() as u64).sum(),
            texts.len(),
        )),
        MlRequest::EmbedImage { images, .. } => Some((
            "embed_image",
            images
                .iter()
                .map(|i| u64::from(i.width) * u64::from(i.height))
                .sum(),
            images.len(),
        )),
        MlRequest::Rerank {
            query, documents, ..
        } => Some((
            "rerank",
            documents
                .iter()
                .map(|d| (d.len() + query.len()) as u64)
                .sum(),
            documents.len(),
        )),
        _ => None,
    }
}

fn semantic_timings(response: &MlResponse) -> Option<&MlSemanticTimings> {
    match response {
        MlResponse::EmbeddingComplete { timings, .. }
        | MlResponse::SemanticPrepared { timings, .. }
        | MlResponse::RerankComplete { timings, .. } => Some(timings),
        _ => None,
    }
}

fn add_preparation_timings(response: &mut MlResponse, preparation: &MlSemanticTimings) {
    let timings = match response {
        MlResponse::EmbeddingComplete { timings, .. }
        | MlResponse::RerankComplete { timings, .. } => timings,
        _ => return,
    };
    timings.model_load_ms += preparation.model_load_ms;
    timings.model_load_cpu_ms += preparation.model_load_cpu_ms;
    timings.cpu_ms += preparation.cpu_ms;
    timings.request_total_ms += preparation.request_total_ms;
}

fn set_request_timeout(request: &mut MlRequest, timeout: Duration) {
    match request {
        MlRequest::Ocr { timeout_ms, .. }
        | MlRequest::PrepareSemantic { timeout_ms, .. }
        | MlRequest::EmbedText { timeout_ms, .. }
        | MlRequest::EmbedImage { timeout_ms, .. }
        | MlRequest::Rerank { timeout_ms, .. } => *timeout_ms = duration_ms(timeout),
        MlRequest::Cancel { .. }
        | MlRequest::Ping { .. }
        | MlRequest::InspectTokenization { .. }
        | MlRequest::SemanticStatus { .. }
        | MlRequest::ReclaimSemantic { .. }
        | MlRequest::Unload { .. }
        | MlRequest::Shutdown { .. } => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedResponse {
    Pong,
    Ocr,
    Embedding,
    Tokenization,
    Rerank,
    Prepared(MlSemanticSession),
    Status,
    Unloaded,
    ShuttingDown,
}

fn expected_response(request: &MlRequest) -> ExpectedResponse {
    match request {
        MlRequest::Cancel { .. } => unreachable!("control requests have no response frame"),
        MlRequest::Ping { .. } => ExpectedResponse::Pong,
        MlRequest::Ocr { .. } => ExpectedResponse::Ocr,
        MlRequest::EmbedText { .. } | MlRequest::EmbedImage { .. } => ExpectedResponse::Embedding,
        MlRequest::InspectTokenization { .. } => ExpectedResponse::Tokenization,
        MlRequest::Rerank { .. } => ExpectedResponse::Rerank,
        MlRequest::SemanticStatus { .. } => ExpectedResponse::Status,
        MlRequest::ReclaimSemantic { .. } => ExpectedResponse::Status,
        MlRequest::PrepareSemantic { session, .. } => ExpectedResponse::Prepared(*session),
        MlRequest::Unload { .. } => ExpectedResponse::Unloaded,
        MlRequest::Shutdown { .. } => ExpectedResponse::ShuttingDown,
    }
}

/// A response only counts as a success when its id, variant, and model all match
/// the request; anything else is a protocol violation even if the id lines up.
fn response_matches_request(
    expected: ExpectedResponse,
    request_id: u64,
    model: Option<MlSemanticModel>,
    response: &MlResponse,
) -> bool {
    if response_request_id(response) != Some(request_id) {
        return false;
    }
    match (expected, response) {
        (
            ExpectedResponse::Prepared(session),
            MlResponse::SemanticPrepared {
                session: actual, ..
            },
        ) => session == *actual,
        (ExpectedResponse::Pong, MlResponse::Pong { .. })
        | (ExpectedResponse::Ocr, MlResponse::OcrComplete { .. })
        | (ExpectedResponse::Status, MlResponse::SemanticStatus { .. })
        | (ExpectedResponse::Unloaded, MlResponse::Unloaded { .. })
        | (ExpectedResponse::ShuttingDown, MlResponse::ShuttingDown { .. }) => true,
        (ExpectedResponse::Embedding, MlResponse::EmbeddingComplete { model: actual, .. })
        | (
            ExpectedResponse::Tokenization,
            MlResponse::TokenizationComplete { model: actual, .. },
        )
        | (ExpectedResponse::Rerank, MlResponse::RerankComplete { model: actual, .. }) => {
            Some(*actual) == model
        }
        _ => false,
    }
}

fn route_provider(
    prefer_directml: bool,
    directml_disabled_for_session: bool,
    model: Option<MlSemanticModel>,
    directml_supported_models: Option<&[MlSemanticModel]>,
) -> Option<MlProvider> {
    if !prefer_directml || directml_disabled_for_session {
        return Some(MlProvider::Cpu);
    }
    let Some(model) = model else {
        return Some(MlProvider::DirectMl);
    };
    directml_supported_models.map(|supported_models| {
        if supported_models.contains(&model) {
            MlProvider::DirectMl
        } else {
            MlProvider::Cpu
        }
    })
}

fn directml_allowed_for_request(app: &AppHandle, requested: bool) -> bool {
    requested
        && app
            .state::<crate::monitor::MonitorState>()
            .allows_directml(true)
}

fn response_request_id(response: &MlResponse) -> Option<u64> {
    match response {
        MlResponse::Pong { request_id }
        | MlResponse::OcrComplete { request_id, .. }
        | MlResponse::EmbeddingComplete { request_id, .. }
        | MlResponse::TokenizationComplete { request_id, .. }
        | MlResponse::RerankComplete { request_id, .. }
        | MlResponse::SemanticStatus { request_id, .. }
        | MlResponse::SemanticPrepared { request_id, .. }
        | MlResponse::Unloaded { request_id }
        | MlResponse::Error { request_id, .. }
        | MlResponse::ShuttingDown { request_id } => Some(*request_id),
        MlResponse::Ready { .. } | MlResponse::SemanticReady { .. } => None,
    }
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().clamp(1, u64::MAX as u128) as u64
}

fn should_fallback_from_directml(error: &TaskError) -> bool {
    error.is_transient_worker_failure()
}

pub(crate) fn is_transient_worker_failure(error: &TaskError) -> bool {
    error.is_transient_worker_failure()
}

pub(crate) fn is_deterministic_worker_failure(error: &TaskError) -> bool {
    error.is_deterministic_worker_failure()
}

fn request_failure_requires_restart(kind: Option<MlErrorKind>) -> bool {
    !matches!(
        kind,
        Some(MlErrorKind::InvalidRequest | MlErrorKind::LimitExceeded | MlErrorKind::Cancelled)
    )
}

fn truncate_error(error: &str) -> String {
    error.chars().take(500).collect()
}

fn prepend_runtime_search_path(
    runtime_dir: &Path,
    inherited_path: Option<&OsStr>,
) -> Result<OsString, TaskError> {
    let mut paths = vec![runtime_dir.to_path_buf()];
    if let Some(inherited_path) = inherited_path {
        paths.extend(std::env::split_paths(inherited_path));
    }
    std::env::join_paths(paths).map_err(|error| {
        TaskError::worker(
            MlErrorKind::ProviderUnavailable,
            format!("failed to construct semantic runtime DLL search path: {error}"),
        )
    })
}

fn resolve_semantic_executable(app: &AppHandle) -> Result<PathBuf, TaskError> {
    if let Some(path) = crate::app_bound::protected_resource("carbonpaper-semantic-worker.exe")? {
        return Ok(path);
    }
    if let Some(path) = find_existing_file_in_resources(app, "carbonpaper-semantic-worker.exe") {
        return Ok(path);
    }
    if let Ok(current) = std::env::current_exe() {
        if let Some(directory) = current.parent() {
            let sibling = directory.join("carbonpaper-semantic-worker.exe");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }
    let debug = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("semantic-worker")
        .join("target")
        .join("debug")
        .join("carbonpaper-semantic-worker.exe");
    if debug.is_file() {
        return Ok(debug);
    }
    Err(TaskError::worker(
        MlErrorKind::WorkerMissing,
        "carbonpaper-semantic-worker.exe was not found",
    ))
}

fn resolve_ort_dylib(app: &AppHandle, executable: &std::path::Path) -> Result<PathBuf, TaskError> {
    if let Some(path) = crate::app_bound::protected_resource("onnxruntime/1.24.2/onnxruntime.dll")?
    {
        crate::app_bound::protected_resource(
            "onnxruntime/1.24.2/onnxruntime_providers_shared.dll",
        )?;
        crate::app_bound::protected_resource("onnxruntime/1.24.2/DirectML.dll")?;
        return Ok(path);
    }
    let mut candidates = Vec::new();
    if let Ok(path) = std::env::var("CARBONPAPER_ORT_DYLIB_PATH") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(directory) = executable.parent() {
        candidates.push(directory.join("onnxruntime.dll"));
    }
    if let Some(path) = find_existing_file_in_resources(app, "onnxruntime/1.24.2/onnxruntime.dll") {
        candidates.push(path);
    }
    if let Some(appdata) = file_in_local_appdata() {
        candidates.push(
            appdata
                .join("models-onnx")
                .join("runtime")
                .join("1.24.2")
                .join("onnxruntime.dll"),
        );
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            TaskError::worker(
                MlErrorKind::ProviderUnavailable,
                "pinned ONNX Runtime 1.24.2 DLL was not found",
            )
        })
}

fn assign_kill_on_close_job(child: &Child) -> Result<SemanticJobHandle, TaskError> {
    // SAFETY: all Windows handles are checked before use and ownership is transferred to
    // `SemanticJobHandle` only after successful assignment.
    unsafe {
        let job = CreateJobObjectW(None, None).map_err(|error| {
            TaskError::worker(
                MlErrorKind::WorkerStopped,
                format!("failed to create Job Object: {error}"),
            )
        })?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Err(error) = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            let _ = CloseHandle(job);
            return Err(TaskError::worker(
                MlErrorKind::WorkerStopped,
                format!("failed to configure Job Object: {error}"),
            ));
        }
        let process_handle = HANDLE(child.as_raw_handle() as *mut _);
        if let Err(error) = AssignProcessToJobObject(job, process_handle) {
            let _ = CloseHandle(job);
            return Err(TaskError::worker(
                MlErrorKind::WorkerStopped,
                format!("failed to assign semantic worker to Job Object: {error}"),
            ));
        }
        Ok(SemanticJobHandle(job))
    }
}

#[tauri::command]
pub async fn get_ml_semantic_status(
    state: tauri::State<'_, Arc<SemanticRuntimeState>>,
    _monitor: tauri::State<'_, crate::monitor::MonitorState>,
    storage: tauri::State<'_, Arc<crate::storage::StorageState>>,
    index_run: tauri::State<'_, Arc<crate::minilm_index::SemanticIndexRunState>>,
    clip_run: tauri::State<'_, Arc<crate::clip_index::ClipIndexRunState>>,
    clip_ann: tauri::State<'_, Arc<crate::clip_ann::ClipAnnState>>,
    refresh_diagnostics: Option<bool>,
) -> Result<SemanticRuntimeStatus, String> {
    let mut status = state.status();
    status.classification_backend = crate::classification_runtime::backend_status();
    // Read before the blocking call below, so a run that finishes while the
    // ledger read is queued behind the database mutex is not reported as still
    // going. Erring towards "finished" is the safe direction: the settings
    // dialog re-enables its button, and a button pressed against a run that is
    // in fact still going is refused by the pass guard with a reason.
    let run_active = index_run.is_running();
    let clip_run_active = clip_run.is_running();
    // Filled here rather than in `status()` because the local index count needs
    // the database, and the internal callers of `status()` are on paths that
    // must not touch it. `async` plus `spawn_blocking` is deliberate: the count
    // takes the process-wide, non-reentrant database mutex, and every other
    // command in this codebase that touches storage keeps that wait off the
    // thread dispatching IPC. A synchronous command here would freeze the UI
    // for as long as a vacuum or a migration page holds the lock.
    let include_vector_counts = refresh_diagnostics.unwrap_or(false);
    let requested_at = Instant::now();
    let cache = BACKEND_DIAGNOSTIC_CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut cache_guard = cache.lock().await;
    if let Some(cached) = cache_guard.as_ref() {
        let satisfies_request = cached.includes_vector_counts || !include_vector_counts;
        let completed_after_request = cached.loaded_at >= requested_at;
        let fresh = cached.loaded_at.elapsed() < BACKEND_DIAGNOSTIC_CACHE_TTL;
        if satisfies_request && (completed_after_request || (!include_vector_counts && fresh)) {
            status.backend = cached.semantic.clone();
            status.backend.index_run_active = run_active;
            status.clip_backend = cached.clip.clone();
            status.clip_backend.index_run_active = clip_run_active;
            return Ok(status);
        }
    }

    let storage = storage.inner().clone();
    let clip_ann = clip_ann.inner().clone();
    let (semantic_backend, clip_backend) = tokio::task::spawn_blocking(move || {
        if include_vector_counts {
            (
                crate::semantic_query::backend_status(Some(storage.as_ref())),
                crate::clip_query::backend_status(Some(storage.as_ref()), Some(clip_ann.as_ref())),
            )
        } else {
            (
                crate::semantic_query::backend_status_without_vector_count(Some(storage.as_ref())),
                crate::clip_query::backend_status_without_vector_count(
                    Some(storage.as_ref()),
                    Some(clip_ann.as_ref()),
                ),
            )
        }
    })
    .await
    .map_err(|error| format!("Failed to read semantic backend status: {error}"))?;
    *cache_guard = Some(CachedBackendDiagnostics {
        loaded_at: Instant::now(),
        includes_vector_counts: include_vector_counts,
        semantic: semantic_backend.clone(),
        clip: clip_backend.clone(),
    });
    status.backend = semantic_backend;
    status.backend.index_run_active = run_active;
    status.clip_backend = clip_backend;
    status.clip_backend.index_run_active = clip_run_active;
    Ok(status)
}

/// One authoritative view for settings and search, including scheduler waits.
#[derive(Debug, Clone, Serialize)]
pub struct IndexTaskProgress {
    #[serde(flatten)]
    pub progress: crate::index_progress::IndexRunProgress,
    pub phase: &'static str,
    pub retry_at_ms: Option<i64>,
}

impl IndexTaskProgress {
    fn resolve(
        progress: crate::index_progress::IndexRunProgress,
        task: Option<&crate::storage::BackgroundTaskState>,
        read_wait_reason: Option<&'static str>,
    ) -> Self {
        let phase = if progress.running {
            if progress.stopping {
                "stopping"
            } else {
                "running"
            }
        } else if task.is_some_and(|row| row.manual_in_flight && row.status == "running") {
            "running"
        } else if task.is_some_and(|row| row.manual_pending) {
            if let Some(reason) = read_wait_reason {
                reason
            } else if task.is_some_and(|row| row.status == "retry_wait") {
                "retry_wait"
            } else {
                "queued"
            }
        } else if task.is_some_and(|row| row.status == "failed") {
            "failed"
        } else {
            "idle"
        };
        Self {
            progress,
            phase,
            retry_at_ms: task
                .filter(|_| phase == "retry_wait")
                .map(|row| row.next_attempt_at_ms),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BackgroundIndexProgress {
    pub semantic: IndexTaskProgress,
    pub clip: IndexTaskProgress,
    pub recap: crate::ai::recap::RecapIndexProgress,
    pub ann: crate::clip_ann::AnnBuildProgress,
    pub storage_compaction: crate::storage::StorageCompactionProgress,
}

/// Read indexing and cached database-optimization progress together.
/// Recap counts come from the existing authorized corpus scan; this poll only
/// reconciles scheduling state and never decrypts or loads the recap corpus.
///
/// Deliberately *not* session-guarded, for the same reason
/// [`crate::clip_index::clip_index_stop_now`] is not: a CLIP backfill of a full
/// history runs for hours, so outliving a session lock is its ordinary case, and
/// a status read that went blank exactly when the run was longest would hide the
/// thing it exists to explain. It returns counters and no user data.
#[tauri::command]
pub async fn get_background_index_progress(
    app: AppHandle,
    storage: tauri::State<'_, Arc<crate::storage::StorageState>>,
    index_run: tauri::State<'_, Arc<crate::minilm_index::SemanticIndexRunState>>,
    clip_run: tauri::State<'_, Arc<crate::clip_index::ClipIndexRunState>>,
    recap_run: tauri::State<'_, crate::ai::recap::RecapSearchRuntime>,
    ann_run: tauri::State<'_, Arc<crate::clip_ann::ClipAnnState>>,
) -> Result<BackgroundIndexProgress, String> {
    let recap_revision = recap_run.progress().run.revision;
    let read_storage = storage.inner().clone();
    let tasks = tokio::task::spawn_blocking(move || read_storage.background_scheduler_tasks())
        .await
        .map_err(|error| format!("Failed to read index task state: {error}"))??;
    let read_wait_reason = storage.silent_read_wait_reason();
    let recap_task = tasks
        .iter()
        .find(|row| row.task_kind == crate::background_scheduler::TASK_RECAP_INDEX);
    let recap = recap_run.sync_scheduler_progress(&app, recap_task, recap_revision);
    Ok(BackgroundIndexProgress {
        recap,
        storage_compaction: storage.storage_compaction_progress(),
        ann: ann_run.build_progress(
            tasks
                .iter()
                .find(|row| row.task_kind == crate::background_scheduler::TASK_ANN_BUILD),
            read_wait_reason,
        ),
        semantic: IndexTaskProgress::resolve(
            index_run.progress(),
            tasks
                .iter()
                .find(|row| row.task_kind == crate::background_scheduler::TASK_SEMANTIC_INDEX),
            read_wait_reason,
        ),
        clip: IndexTaskProgress::resolve(
            clip_run.progress(),
            tasks
                .iter()
                .find(|row| row.task_kind == crate::background_scheduler::TASK_CLIP_INDEX),
            read_wait_reason,
        ),
    })
}

#[cfg(test)]
mod tests;
