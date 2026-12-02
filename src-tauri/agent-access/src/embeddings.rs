//! Query text only. Requests can never select EmbedImage or an input file.
use crate::ml_protocol::{
    MlRequest, MlResponse, MlSemanticModel, MAX_ML_HEADER_BYTES, ML_PROTOCOL_VERSION,
};
use std::{
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;

pub struct QueryModels {
    runtime_root: PathBuf,
    models_root: PathBuf,
    onnx_models_root: PathBuf,
    available: bool,
    worker: Mutex<Option<QueryWorker>>,
}

struct QueryWorker {
    _child: Child,
    input: ChildStdin,
    output: ChildStdout,
    next_request_id: u64,
    last_used: Instant,
}

impl QueryModels {
    pub fn new(
        runtime_root: PathBuf,
        models_root: PathBuf,
        onnx_models_root: PathBuf,
        available: bool,
    ) -> Self {
        Self {
            runtime_root,
            models_root,
            onnx_models_root,
            available,
            worker: Mutex::new(None),
        }
    }

    pub fn evict_idle(&self, idle: Duration) {
        if let Ok(mut worker) = self.worker.try_lock() {
            if worker
                .as_ref()
                .is_some_and(|w| w.last_used.elapsed() >= idle)
            {
                *worker = None;
            }
        }
    }

    pub async fn embed_clip(&self, text: String) -> Result<(String, String, Vec<f32>), String> {
        self.embed(MlSemanticModel::ChineseClip, text).await
    }
    pub async fn embed_minilm(&self, text: String) -> Result<(String, String, Vec<f32>), String> {
        let (id, _, vector) = self.embed(MlSemanticModel::MinilmL12, text).await?;
        Ok((
            id,
            crate::semantic_models::MINILM_VECTOR_SPACE_REVISION.into(),
            vector,
        ))
    }
    async fn embed(
        &self,
        model: MlSemanticModel,
        text: String,
    ) -> Result<(String, String, Vec<f32>), String> {
        if !self.available {
            return Err("AGENT_INDEX_UNAVAILABLE: Query runtime is unavailable".into());
        }
        let vector = tokio::time::timeout(Duration::from_secs(75), self.query(model, &text))
            .await
            .map_err(|_| "AGENT_INDEX_UNAVAILABLE: Query timed out")??
            .ok_or("AGENT_INDEX_UNAVAILABLE: Query model is unavailable")?;
        let descriptor = crate::semantic_models::descriptor(model);
        Ok((
            descriptor.model_id.into(),
            descriptor.revision.into(),
            vector,
        ))
    }

    async fn query(&self, model: MlSemanticModel, text: &str) -> Result<Option<Vec<f32>>, String> {
        let mut slot = self.worker.lock().await;
        // The local worker owns a request in flight. Cancellation drops it
        // rather than leaving an unread response for the next request.
        if let Some(mut worker) = slot.take() {
            if let Ok(response) = worker.embed(model, text).await {
                *slot = Some(worker);
                return Ok(response);
            }
        }
        let mut worker = self.start_worker().await?;
        let response = worker.embed(model, text).await?;
        *slot = Some(worker);
        Ok(response)
    }

    async fn start_worker(&self) -> Result<QueryWorker, String> {
        let mut command =
            tokio::process::Command::new(self.runtime_root.join("carbonpaper-semantic-worker.exe"));
        command
            .args(["--models-root"])
            .arg(&self.models_root)
            .arg("--onnx-models-root")
            .arg(&self.onnx_models_root)
            .arg("--ort-dylib")
            .arg(self.runtime_root.join("onnxruntime/1.24.2/onnxruntime.dll"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = command
            .spawn()
            .map_err(|_| "AGENT_INDEX_UNAVAILABLE: Query runtime is unavailable")?;
        let input = child.stdin.take().ok_or("AGENT_INDEX_UNAVAILABLE")?;
        let mut output = child.stdout.take().ok_or("AGENT_INDEX_UNAVAILABLE")?;
        match read(&mut output).await? {
            MlResponse::SemanticReady {
                protocol_version, ..
            } if protocol_version == ML_PROTOCOL_VERSION => {}
            _ => return Err("AGENT_INDEX_UNAVAILABLE: Query runtime version mismatch".into()),
        }
        Ok(QueryWorker {
            _child: child,
            input,
            output,
            next_request_id: 1,
            last_used: Instant::now(),
        })
    }
}

impl QueryWorker {
    async fn embed(
        &mut self,
        model: MlSemanticModel,
        text: &str,
    ) -> Result<Option<Vec<f32>>, String> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let request = MlRequest::EmbedText {
            request_id,
            timeout_ms: 60000,
            model,
            texts: vec![text.to_owned()],
        };
        let mut bytes = Vec::new();
        crate::ml_protocol::write_request(&mut bytes, &request, &[])
            .map_err(|_| "AGENT_INDEX_UNAVAILABLE")?;
        self.input
            .write_all(&bytes)
            .await
            .map_err(|_| "AGENT_INDEX_UNAVAILABLE")?;
        let response = read(&mut self.output).await?;
        self.last_used = Instant::now();
        match response {
            MlResponse::EmbeddingComplete {
                request_id: id,
                model: returned_model,
                mut vectors,
                ..
            } if id == request_id && returned_model == model && vectors.len() == 1 => {
                Ok(vectors.pop())
            }
            MlResponse::Error { request_id: id, .. } if id == request_id => Ok(None),
            _ => Err("AGENT_INDEX_UNAVAILABLE: Query runtime returned an invalid response".into()),
        }
    }
}
async fn read(output: &mut tokio::process::ChildStdout) -> Result<MlResponse, String> {
    let len = output
        .read_u32_le()
        .await
        .map_err(|_| "AGENT_INDEX_UNAVAILABLE")? as usize;
    if len == 0 || len > MAX_ML_HEADER_BYTES {
        return Err("AGENT_INDEX_UNAVAILABLE".into());
    }
    let mut bytes = vec![0; len];
    output
        .read_exact(&mut bytes)
        .await
        .map_err(|_| "AGENT_INDEX_UNAVAILABLE")?;
    serde_json::from_slice(&bytes).map_err(|_| "AGENT_INDEX_UNAVAILABLE".into())
}
