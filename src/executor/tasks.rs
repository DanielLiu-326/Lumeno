//! Shared task handlers used by both runner executables. These only compose
//! existing grade/AI code; the pipeline and inference implementations stay in
//! their original modules.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use image::GenericImageView;
use serde_json::{Value, json};

use crate::backend::ai::{AiInferenceProvider, DetectedFace, LocalBurnProvider};
use crate::backend::common::ConcurrencyLimiter;
use crate::backend::grade_api::{
    ManualPreviewSession, manual_preview_open, render_grade_export_with_saved,
};
use crate::executor::protocol::TaskAssignment;
use crate::executor::runner::TaskExecutor;

fn encode_url(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

pub struct GradeTaskExecutor {
    limiter: Arc<ConcurrencyLimiter>,
    cache_dir: PathBuf,
    sessions: Mutex<HashMap<String, ManualPreviewSession>>,
}

impl GradeTaskExecutor {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            limiter: ConcurrencyLimiter::with_limit(1),
            cache_dir: cache_dir.into(),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn store_session(&self, session: &str, prepared: ManualPreviewSession) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|err| err.into_inner());
        if !sessions.contains_key(session) && sessions.len() >= 16 {
            if let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, value)| value.last_used())
                .map(|(key, _)| key.clone())
            {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(session.to_string(), prepared);
    }

    async fn install_luts(
        &self,
        task: &TaskAssignment,
        context: &crate::executor::runner::TaskContext<'_>,
    ) -> Result<(), String> {
        let Some(luts) = task.payload.get("luts").and_then(Value::as_array) else {
            return Ok(());
        };
        if luts.is_empty() {
            return Ok(());
        }
        let http = reqwest::Client::new();
        for lut in luts {
            let id = lut
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing LUT id".to_string())?;
            if crate::grade::cube::lookup_lut(id).is_some() {
                continue;
            }
            let url = format!(
                "{}/api/executors/tasks/{}/resources/lut/{}?fingerprint={}",
                context.server,
                task.id,
                encode_url(id),
                encode_url(context.fingerprint)
            );
            eprintln!("[grade] pulling LUT {id}");
            let response = http
                .get(&url)
                .bearer_auth(context.token)
                .send()
                .await
                .map_err(|error| format!("pull LUT: {error}"))?;
            if !response.status().is_success() {
                return Err(format!("pull LUT: HTTP {}", response.status()));
            }
            let bytes = response
                .bytes()
                .await
                .map_err(|error| format!("read LUT: {error}"))?;
            crate::grade::install_grade_lut(id, &bytes)
                .map_err(|error| format!("install LUT: {error}"))?;
        }
        Ok(())
    }

    async fn cache_source(&self, session: &str, input: &Path) -> Result<PathBuf, String> {
        if session.is_empty()
            || !session
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        {
            return Err("invalid grade session id".to_string());
        }
        let name = input
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("source");
        let safe: String = name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        tokio::fs::create_dir_all(&self.cache_dir)
            .await
            .map_err(|error| format!("create grade cache: {error}"))?;
        let target = self.cache_dir.join(format!("{session}-{safe}"));
        tokio::fs::copy(input, &target)
            .await
            .map_err(|error| format!("cache grade source: {error}"))?;
        Ok(target)
    }
}

#[async_trait]
impl TaskExecutor for GradeTaskExecutor {
    fn capabilities(&self) -> Vec<String> {
        let mut capabilities = vec![
            "grade.render".to_string(),
            "grade.open".to_string(),
            "grade.preview".to_string(),
            "grade.raster".to_string(),
        ];
        if crate::backend::album::heif_hdr::hdr_supported() {
            capabilities.push("grade.hdr".to_string());
        }
        capabilities
    }

    fn models_root(&self) -> Option<&Path> {
        None
    }

    async fn execute(
        &self,
        task: &TaskAssignment,
        input: &Path,
        cancel: &crate::cancel::CancelFlag,
        context: &crate::executor::runner::TaskContext<'_>,
    ) -> Result<Vec<u8>, String> {
        match task.task_type.as_str() {
            "grade.open" => {
                self.install_luts(task, context).await?;
                let session = task
                    .payload
                    .get("session")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing grade session".to_string())?;
                let source = self.cache_source(session, input).await?;
                let saved = task.payload.get("document").cloned();
                let quality = task
                    .payload
                    .get("quality")
                    .and_then(Value::as_u64)
                    .unwrap_or(90) as u8;
                let hdr_preview = task
                    .payload
                    .get("hdr_preview")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let (prepared, opened) = manual_preview_open(
                    &source,
                    saved.as_ref(),
                    quality.clamp(1, 100),
                    hdr_preview,
                    cancel,
                )?;
                self.store_session(session, prepared);
                serde_json::to_vec(&opened).map_err(|error| error.to_string())
            }
            "grade.prepare" => {
                self.install_luts(task, context).await?;
                let session = task
                    .payload
                    .get("session")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing grade session".to_string())?;
                let source = self.cache_source(session, input).await?;
                let saved = task.payload.get("document").cloned();
                let quality = task
                    .payload
                    .get("quality")
                    .and_then(Value::as_u64)
                    .unwrap_or(90) as u8;
                let hdr_preview = task
                    .payload
                    .get("hdr_preview")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let (prepared, _) = manual_preview_open(
                    &source,
                    saved.as_ref(),
                    quality.clamp(1, 100),
                    hdr_preview,
                    cancel,
                )?;
                self.store_session(session, prepared);
                Ok(
                    serde_json::to_vec(&json!({ "ok": true }))
                        .map_err(|error| error.to_string())?,
                )
            }
            "grade.preview" => {
                self.install_luts(task, context).await?;
                let session = task
                    .payload
                    .get("session")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing grade session".to_string())?;
                let node_id = task.payload.get("node").and_then(Value::as_str);
                let saved = task.payload.get("document").cloned();
                let mut sessions = self.sessions.lock().unwrap_or_else(|err| err.into_inner());
                let prepared = sessions
                    .get_mut(session)
                    .ok_or_else(|| "grade session is not cached on this runner".to_string())?;
                let rendered = prepared.preview(saved.as_ref(), node_id, cancel);
                if rendered.is_err() || cancel.is_cancelled() {
                    // A canceled or failed render can leave the incremental
                    // cache with a partially updated node; rebuild next time.
                    prepared.cache_reset();
                }
                let rendered = rendered?;
                serde_json::to_vec(&rendered).map_err(|error| error.to_string())
            }
            "grade.render" => {
                self.install_luts(task, context).await?;
                let format = task
                    .payload
                    .get("format")
                    .and_then(Value::as_str)
                    .unwrap_or("jpg");
                let quality = task
                    .payload
                    .get("quality")
                    .and_then(Value::as_u64)
                    .unwrap_or(95) as u32;
                let max_width = task
                    .payload
                    .get("max_width")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let document = task.payload.get("document").cloned();
                render_grade_export_with_saved(
                    &self.limiter,
                    input,
                    format,
                    quality,
                    max_width,
                    document,
                )
                .await
                .map_err(|error| error.to_string())
            }
            other => Err(format!("unsupported grade task: {other}")),
        }
    }
}

pub struct AiTaskExecutor {
    provider: std::sync::RwLock<Arc<dyn AiInferenceProvider>>,
    models_root: PathBuf,
    batch_size: usize,
}

impl AiTaskExecutor {
    pub fn new(models_root: &Path, batch_size: usize) -> Self {
        Self {
            provider: std::sync::RwLock::new(Arc::new(LocalBurnProvider::with_options(
                models_root.to_path_buf(),
                batch_size,
                false,
            ))),
            models_root: models_root.to_path_buf(),
            batch_size,
        }
    }

    fn reload(&self) {
        let provider: Arc<dyn AiInferenceProvider> = Arc::new(LocalBurnProvider::with_options(
            self.models_root.clone(),
            self.batch_size,
            false,
        ));
        *self
            .provider
            .write()
            .unwrap_or_else(|error| error.into_inner()) = provider;
    }
}

#[async_trait]
impl TaskExecutor for AiTaskExecutor {
    fn capabilities(&self) -> Vec<String> {
        let provider = self
            .provider
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let capabilities = provider.capabilities();
        let mut out = Vec::new();
        if capabilities.text_search {
            out.push("ai.embed_texts".to_string());
        }
        if capabilities.image_search {
            out.push("ai.embed_images".to_string());
        }
        if capabilities.faces {
            out.push("ai.detect_faces".to_string());
        }
        out
    }

    fn models_root(&self) -> Option<&Path> {
        Some(&self.models_root)
    }

    fn model_revision(&self) -> Option<String> {
        self.provider
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .model_revision()
    }

    async fn after_pair(
        &self,
        http: &reqwest::Client,
        server: &str,
        fingerprint: &str,
        token: &str,
    ) -> Result<(), String> {
        let changed = crate::executor::models::sync_models(
            http,
            server,
            fingerprint,
            token,
            &self.models_root,
        )
        .await?;
        if changed {
            self.reload();
            let provider = self
                .provider
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let health = provider.health().await;
            if !health.healthy {
                return Err(health
                    .reason
                    .unwrap_or_else(|| "downloaded models are not healthy".to_string()));
            }
            eprintln!("[ai] models reloaded from {}", self.models_root.display());
        }
        Ok(())
    }

    async fn execute(
        &self,
        task: &TaskAssignment,
        input: &Path,
        _cancel: &crate::cancel::CancelFlag,
        _context: &crate::executor::runner::TaskContext<'_>,
    ) -> Result<Vec<u8>, String> {
        match task.task_type.as_str() {
            "ai.embed_texts" => {
                let texts: Vec<String> = task
                    .payload
                    .get("texts")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .map(|value| value.as_str().unwrap_or_default().to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let provider = self
                    .provider
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let results = provider
                    .embed_texts(&texts)
                    .await
                    .map_err(|error| format!("AI text embedding failed: {error}"))?;
                Ok(serde_json::to_vec(&json!({
                    "items": results.into_iter().map(|result| match result {
                        Ok(embedding) => json!({ "embedding": embedding }),
                        Err(error) => json!({ "error": { "code": error.code, "message": error.message } }),
                    }).collect::<Vec<_>>()
                })).map_err(|error| error.to_string())?)
            }
            "ai.embed_images" => {
                let image =
                    image::open(input).map_err(|error| format!("decode task image: {error}"))?;
                let provider = self
                    .provider
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let results = provider
                    .embed_images(&[image])
                    .await
                    .map_err(|error| format!("AI image embedding failed: {error}"))?;
                Ok(serde_json::to_vec(&json!({
                    "items": results.into_iter().map(|result| match result {
                        Ok(embedding) => json!({ "embedding": embedding }),
                        Err(error) => json!({ "error": { "code": error.code, "message": error.message } }),
                    }).collect::<Vec<_>>()
                })).map_err(|error| error.to_string())?)
            }
            "ai.detect_faces" => {
                let image =
                    image::open(input).map_err(|error| format!("decode task image: {error}"))?;
                let (width, height) = image.dimensions();
                let provider = self
                    .provider
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let results = provider
                    .detect_and_embed_faces(&[image])
                    .await
                    .map_err(|error| format!("AI face detection failed: {error}"))?;
                let items: Vec<Value> = results
                    .into_iter()
                    .map(|result| match result {
                        Ok(faces) => json!({
                            "width": width,
                            "height": height,
                            "faces": faces.iter().map(face_json).collect::<Vec<_>>(),
                        }),
                        Err(error) => {
                            json!({ "error": { "code": error.code, "message": error.message } })
                        }
                    })
                    .collect();
                Ok(serde_json::to_vec(&json!({ "items": items }))
                    .map_err(|error| error.to_string())?)
            }
            other => Err(format!("unsupported AI task: {other}")),
        }
    }
}

fn face_json(face: &DetectedFace) -> Value {
    json!({
        "box_xywh": face.box_xywh,
        "landmarks": face.landmarks,
        "detection_score": face.detection_score,
        "quality_score": face.quality_score,
        "embedding": face.embedding,
    })
}
