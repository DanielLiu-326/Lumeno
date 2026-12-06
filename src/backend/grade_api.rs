//! Grade documents live in memory, one per open. A login can hold several
//! opens at once. Each open has its own `rev`. Node edits and the full-size
//! preview name that `rev`, and the `rev` must belong to this login.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::Extension;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Multipart, Path as AxumPath};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::album::helpers::{albums_root, read_album_meta, sanitize_album_name};

use crate::backend::album::decoder::{
    CpuImageDecoder, DecodeOptions, ImageDecoder, RawGradePixels, decode_raw_for_grade,
    format_from_path, is_raw_path,
};
use crate::backend::album::media::{is_image_path, resolve_photo_owner_root};
use crate::backend::common::{
    AppError, AppState, ConcurrencyLimiter, Ctx, Token, create_response, into_host_path_safely,
};
use crate::backend::i18n::{RequestLocale, tr};
use crate::executor::hub::TaskResources;
use crate::grade::{
    CameraColor, CancelFlag, Document, FieldKind, FieldSpec, Frame, GradeNode, NodePatch,
    OutputProfile, Rgba, affected, apply_node_params, apply_saved_document, auto_exposure_ev,
    bake_view, bake_view_frame, default_params, document_json, document_with_initial_ev,
    ensure_grade_lut, fields, frame_from_camera_rgb, frame_from_image, params_json,
    parse_camera_profile, read_grade_lut, render_cancellable, title_key, user_root_from_photo,
};

const SMALL_EDGE: u32 = crate::backend::constants::DETAIL_PREVIEW_SIZE;
/// How far scene metering may move away from a camera baseline, in stops. The
/// baseline is the camera maker's rendering intent, not a measurement of this
/// scene, so it is a prior rather than the final value.
const CAMERA_BASELINE_TRUST_EV: f32 = 1.0;
/// Opens kept across the process. A full-size frame can be hundreds of MB, so
/// idle sessions are dropped instead of being kept until the cap is hit.
const SESSION_CAP: usize = 16;
const SESSION_CAP_PER_TOKEN: usize = 4;
const SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

static REVS: AtomicU64 = AtomicU64::new(1);
static SESSIONS: LazyLock<Mutex<HashMap<u64, Arc<Mutex<GradeSession>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct PreviewImage {
    bytes: Bytes,
    content_type: &'static str,
}

struct GradeSession {
    token: String,
    rev: u64,
    last_used: std::time::Instant,
    /// Bumped on every parameter edit so an older full-size render is discarded.
    edit_gen: u64,
    doc: Document,
    path: std::path::PathBuf,
    /// Own photos and writable shares may write `{filename}.lumeno.json`. Read-only shares may not.
    writable: bool,
    raw: bool,
    /// JPEG/AVIF quality for tune-workspace previews. Export has its own setting.
    preview_quality: u8,
    /// SDR or HDR target for the tune workspace.
    preview_profile: OutputProfile,
    /// Whether this client reported HDR display support.
    hdr_preview: bool,
    /// Encoded previews kept until the browser fetches them by URL.
    preview_images: HashMap<String, PreviewImage>,
    /// Last encoded preview reused for geometry-only edits.
    last_preview: Option<PreviewImage>,
    last_preview_kind: Option<&'static str>,
    last_histogram: Option<Value>,
    last_view: Option<Value>,
    /// Runner-side cached source for manual previews, prepared once on open.
    remote_session: String,
    remote_ready: bool,
    remote_prepare_started: bool,
    remote_task: Option<uuid::Uuid>,
    /// LUT ids already delivered to the runner for this session.
    remote_luts: HashSet<String>,
    small: Option<Frame>,
    small_cache: HashMap<String, std::sync::Arc<Frame>>,
    /// Original working pixels. Filled by the full-size pass, not by the fast open.
    full: Arc<Mutex<Option<Frame>>>,
    full_cache: HashMap<String, std::sync::Arc<Frame>>,
    job_seq: u64,
    /// Renders still inside the pipeline. A newer request cancels these between nodes.
    inflight: Vec<Inflight>,
}

/// A full-size render leaves a running small preview alone. It stops a node edit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RenderKind {
    /// The fast preview of the document as opened, before a parameter edit.
    Preview,
    /// A node edit on the small frame.
    Incremental,
    Full,
}

#[derive(Clone)]
struct Inflight {
    id: u64,
    kind: RenderKind,
    cancel: Arc<CancelFlag>,
}

/// A small preview and a full-size render leave each other running. Every other pair stops the older one.
fn interrupts(running: RenderKind, incoming: RenderKind) -> bool {
    !matches!(
        (running, incoming),
        (RenderKind::Preview, RenderKind::Full) | (RenderKind::Full, RenderKind::Preview)
    )
}

impl GradeSession {
    fn claim(&mut self, kind: RenderKind) -> Inflight {
        for job in &self.inflight {
            if interrupts(job.kind, kind) {
                job.cancel.cancel();
            }
        }
        self.job_seq = self.job_seq.wrapping_add(1);
        let job = Inflight {
            id: self.job_seq,
            kind,
            cancel: Arc::new(CancelFlag::new()),
        };
        self.inflight.push(job.clone());
        job
    }

    fn finish_job(&mut self, id: u64) {
        self.inflight.retain(|job| job.id != id);
    }
}

#[derive(Debug, Deserialize)]
pub struct OpenBody {
    path: String,
    #[serde(default)]
    owner: Option<String>,
    /// Request a 10-bit PQ preview when the host has HDR display support.
    #[serde(default)]
    hdr_preview: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct NodeBody {
    id: String,
    enabled: bool,
    params: Value,
    rev: u64,
}

#[derive(Debug, Deserialize)]
pub struct FullBody {
    rev: u64,
}

/// Per-session state kept on a grade runner: decoded small frame plus the node
/// cache. The host sends the full document with each edit; only the affected
/// downstream nodes rerun, matching the local `GradeSession` behavior.
pub struct ManualPreviewSession {
    source: std::path::PathBuf,
    raw: bool,
    doc: Document,
    small: Frame,
    cache: HashMap<String, std::sync::Arc<Frame>>,
    full_rebuild: bool,
    quality: u8,
    hdr_preview: bool,
    last_used: std::time::Instant,
}

pub fn manual_preview_open(
    source: &std::path::Path,
    saved: Option<&Value>,
    quality: u8,
    hdr_preview: bool,
    cancel: &CancelFlag,
) -> Result<(ManualPreviewSession, Value), String> {
    use base64::Engine;
    let raw = is_raw_path(source);
    let LoadedFrame {
        frame,
        baseline_ev,
        camera,
        camera_raw,
    } = load_frame(source, raw, SMALL_EDGE)?;
    let metered_ev = if camera_raw {
        auto_exposure_ev(&frame, camera.as_ref().map(|color| color.to_working))
    } else {
        None
    };
    let initial_ev = initial_exposure_ev(baseline_ev, metered_ev);
    let camera_json = camera.as_ref().map(|camera| {
        json!({
            "name": camera.name,
            "to_working": camera.to_working,
        })
    });
    let mut doc = document_with_initial_ev(raw, initial_ev, camera);
    if let Some(saved) = saved.filter(|value| !value.is_null()) {
        apply_saved_document(&mut doc, saved)?;
    }
    ensure_doc_luts(&doc)?;
    let profile = preview_profile_for(&doc, hdr_preview);
    let dirty = doc.nodes.iter().map(|node| node.id.clone()).collect();
    let mut cache = HashMap::new();
    let rendered = render_cancellable(&doc, &frame, &mut cache, &dirty, cancel);
    if cancel.is_cancelled() {
        return Err("open cancelled".to_string());
    }
    let Some((bytes, content_type)) =
        preview_image(&rendered.preview, &rendered.frame, profile, quality)
    else {
        return Err("open preview encode failed".to_string());
    };
    let histogram = histogram_json(
        &rendered.frame,
        output_profile_for_doc(&doc).unwrap_or(profile),
    );
    let preview = json!({
        "raw": raw,
        "initial_ev": initial_ev,
        "camera": camera_json,
        "preview": base64::engine::general_purpose::STANDARD.encode(bytes),
        "content_type": content_type,
        "view": view_json(rendered.degrees, rendered.roi),
        "histogram": histogram,
    });
    Ok((
        ManualPreviewSession {
            source: source.to_path_buf(),
            raw,
            doc,
            small: frame,
            cache,
            full_rebuild: false,
            quality,
            hdr_preview,
            last_used: std::time::Instant::now(),
        },
        preview,
    ))
}

impl ManualPreviewSession {
    pub fn preview(
        &mut self,
        saved: Option<&Value>,
        node_id: Option<&str>,
        cancel: &CancelFlag,
    ) -> Result<Value, String> {
        use base64::Engine;
        self.last_used = std::time::Instant::now();
        if let Some(saved) = saved.filter(|value| !value.is_null()) {
            apply_saved_document(&mut self.doc, saved)?;
        }
        ensure_doc_luts(&self.doc)?;
        let dirty = if self.full_rebuild {
            self.doc.nodes.iter().map(|node| node.id.clone()).collect()
        } else {
            match node_id.filter(|id| !id.is_empty()) {
                Some(id) => affected(&self.doc, id),
                None => self.doc.nodes.iter().map(|node| node.id.clone()).collect(),
            }
        };
        let profile = preview_profile_for(&self.doc, self.hdr_preview);
        let rendered = render_cancellable(&self.doc, &self.small, &mut self.cache, &dirty, cancel);
        if cancel.is_cancelled() {
            return Err("preview cancelled".to_string());
        }
        self.full_rebuild = false;
        let Some((bytes, content_type)) =
            preview_image(&rendered.preview, &rendered.frame, profile, self.quality)
        else {
            return Err("preview encode failed".to_string());
        };
        Ok(json!({
            "preview": base64::engine::general_purpose::STANDARD.encode(bytes),
            "content_type": content_type,
            "view": view_json(rendered.degrees, rendered.roi),
            "histogram": histogram_json(
                &rendered.frame,
                output_profile_for_doc(&self.doc).unwrap_or(profile)
            ),
        }))
    }

    pub fn cache_reset(&mut self) {
        self.cache.clear();
        self.full_rebuild = true;
    }

    pub fn last_used(&self) -> std::time::Instant {
        self.last_used
    }

    pub fn source(&self) -> &std::path::Path {
        &self.source
    }

    pub fn raw(&self) -> bool {
        self.raw
    }

    pub fn quality(&self) -> u8 {
        self.quality
    }
}

fn ensure_doc_luts(doc: &Document) -> Result<(), String> {
    for node in &doc.nodes {
        if node.id != "lut" || !node.enabled {
            continue;
        }
        let id = params_json(node)
            .get("lut")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !id.is_empty() && crate::grade::cube::lookup_lut(&id).is_none() {
            return Err("LUT resource was not installed on this renderer".to_string());
        }
    }
    Ok(())
}

async fn cancel_remote_task(cfg: &AppState, arc: &Arc<Mutex<GradeSession>>) {
    let id = {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        session.remote_task.take()
    };
    if let Some(id) = id {
        cfg.executors.cancel(id).await;
    }
}

fn start_remote_grade_prepare(cfg: Arc<AppState>, rev: u64, source: std::path::PathBuf) {
    tokio::spawn(async move {
        if !cfg
            .executors
            .should_offload(crate::executor::protocol::RunnerKind::Grade)
            .await
        {
            return;
        }
        let (session, quality, hdr_preview) = {
            let Some(arc) = SESSIONS
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .get(&rev)
                .cloned()
            else {
                return;
            };
            let mut guard = arc.lock().unwrap_or_else(|err| err.into_inner());
            if guard.remote_prepare_started {
                return;
            }
            guard.remote_prepare_started = true;
            (
                guard.remote_session.clone(),
                guard.preview_quality,
                guard.hdr_preview,
            )
        };
        let document = read_grade_sidecar(&source);
        let lut_resources = match grade_lut_resources(&source, document.as_ref()) {
            Ok(resources) => resources,
            Err(error) => {
                eprintln!("[executor] manual grade prepare cannot collect LUT: {error}");
                if let Some(arc) = SESSIONS
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .get(&rev)
                    .cloned()
                {
                    arc.lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .remote_prepare_started = false;
                }
                return;
            }
        };
        let luts = lut_resources.payload;
        let resources = lut_resources.task;
        let lut_ids: Vec<String> = luts
            .iter()
            .filter_map(|lut| lut.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        eprintln!(
            "[executor] preparing manual grade session={} source={}",
            session,
            source
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("photo")
        );
        let result = cfg
            .executors
            .submit_with_resources(
                crate::executor::protocol::RunnerKind::Grade,
                "grade.prepare".to_string(),
                json!({
                    "session": session,
                    "document": document,
                    "luts": luts,
                    "quality": quality,
                    "hdr_preview": hdr_preview,
                }),
                Some(source.clone()),
                resources,
            )
            .await;
        let Some(arc) = SESSIONS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&rev)
            .cloned()
        else {
            return;
        };
        let mut guard = arc.lock().unwrap_or_else(|err| err.into_inner());
        match result {
            Ok(_) => {
                guard.remote_ready = true;
                guard.remote_luts.extend(lut_ids);
                eprintln!("[executor] manual grade session ready session={session}");
            }
            Err(error) => {
                guard.remote_prepare_started = false;
                eprintln!("[executor] manual grade prepare failed session={session}: {error}");
            }
        }
    });
}

async fn try_remote_open(
    cfg: &Arc<AppState>,
    token: &str,
    locale: &str,
    raw: bool,
    writable: bool,
    source: &std::path::Path,
    preview_quality: u8,
    hdr_preview: bool,
) -> Result<Option<Json<Value>>, AppError> {
    if !cfg
        .executors
        .should_offload(crate::executor::protocol::RunnerKind::Grade)
        .await
    {
        return Ok(None);
    }
    let saved = read_grade_sidecar(source);
    let lut_resources = match grade_lut_resources(source, saved.as_ref()) {
        Ok(resources) => resources,
        Err(error) => {
            eprintln!("[executor] manual grade open cannot collect LUT: {error}");
            return Ok(None);
        }
    };
    let luts = lut_resources.payload;
    let resources = lut_resources.task;
    let lut_ids: HashSet<String> = luts
        .iter()
        .filter_map(|lut| lut.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let rev = REVS.fetch_add(1, Ordering::Relaxed);
    let session_id = format!("grade-{rev}");
    let payload = json!({
        "session": session_id,
        "document": saved,
        "luts": luts,
        "quality": preview_quality,
        "hdr_preview": hdr_preview,
        "manual_open": true,
    });
    eprintln!(
        "[executor] manual grade open session={} source={}",
        session_id,
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("photo")
    );
    let result = cfg
        .executors
        .submit_with_resources(
            crate::executor::protocol::RunnerKind::Grade,
            "grade.open".to_string(),
            payload,
            Some(source.to_path_buf()),
            resources,
        )
        .await;
    let value: Value = match result {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("[executor] manual grade open invalid result: {error}");
                return Ok(None);
            }
        },
        Err(error) => {
            eprintln!("[executor] manual grade open failed, falling back locally: {error}");
            return Ok(None);
        }
    };
    let initial_ev = value
        .get("initial_ev")
        .and_then(Value::as_f64)
        .map(|v| v as f32);
    let camera = value.get("camera").and_then(|camera| {
        let name = camera.get("name").and_then(Value::as_str)?.to_string();
        let values = camera.get("to_working")?.as_array()?;
        let mut matrix = [0.0f32; 9];
        for (index, slot) in matrix.iter_mut().enumerate() {
            *slot = values.get(index)?.as_f64()? as f32;
        }
        Some(CameraColor {
            name,
            to_working: matrix,
        })
    });
    let mut doc = document_with_initial_ev(raw, initial_ev, camera);
    if let Some(saved) = read_grade_sidecar(source).as_ref() {
        if apply_saved_document(&mut doc, saved).is_err() {
            return Ok(None);
        }
    }
    use base64::Engine;
    let Some(bytes) = value
        .get("preview")
        .and_then(Value::as_str)
        .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
    else {
        return Ok(None);
    };
    let content_type = match value.get("content_type").and_then(Value::as_str) {
        Some("image/avif") => "image/avif",
        _ => "image/jpeg",
    };
    let view = value.get("view").cloned().unwrap_or(Value::Null);
    let histogram = value.get("histogram").cloned().unwrap_or(Value::Null);
    let preview_profile = preview_profile_for(&doc, hdr_preview);
    let preview = PreviewImage {
        bytes: Bytes::from(bytes),
        content_type,
    };
    let mut session = GradeSession {
        token: token.to_string(),
        rev,
        last_used: std::time::Instant::now(),
        edit_gen: 1,
        doc,
        path: source.to_path_buf(),
        writable,
        raw,
        preview_quality,
        preview_profile,
        hdr_preview,
        preview_images: HashMap::new(),
        last_preview: Some(preview.clone()),
        last_preview_kind: Some("small"),
        last_histogram: Some(histogram.clone()),
        last_view: Some(view.clone()),
        remote_session: session_id,
        remote_ready: true,
        remote_prepare_started: true,
        remote_task: None,
        remote_luts: lut_ids,
        small: None,
        small_cache: HashMap::new(),
        full: Arc::new(Mutex::new(None)),
        full_cache: HashMap::new(),
        job_seq: 0,
        inflight: Vec::new(),
    };
    session
        .preview_images
        .insert(format!("{}:small", session.edit_gen), preview);
    let payload = json!({
        "rev": rev,
        "nodes": nodes_json(locale, &session.doc),
        "raw": raw,
        "writable": writable,
        "hdr_preview": preview_profile.is_hdr(),
        "executor": "remote",
    });
    let mut map = SESSIONS.lock().unwrap_or_else(|err| err.into_inner());
    map.insert(rev, Arc::new(Mutex::new(session)));
    evict_sessions(&mut map, rev, token);
    eprintln!("[executor] manual grade open completed session=grade-{rev} generation=1");
    Ok(Some(create_response(true, "", 0, Some(payload))))
}

pub async fn api_grade_open(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(body): Json<OpenBody>,
) -> Result<Json<Value>, AppError> {
    let locale = RequestLocale(ctx.locale.clone());
    let source =
        resolve_source(&locale, &ctx.token, &cfg, &body.path, body.owner.as_deref()).await?;
    let raw = format_from_path(source.as_path())
        .ok()
        .is_some_and(|format| format.is_camera_raw());
    let preview_quality = cfg.settings_manager.original_preview_quality().await;
    let hdr_preview =
        body.hdr_preview.unwrap_or(false) && crate::backend::album::heif_hdr::hdr_supported();
    let locale_code = ctx.locale.clone();
    let token_key = ctx.token.0.clone();
    let writable = grade_writable(
        &cfg,
        &ctx.token,
        body.owner.as_deref(),
        &body.path,
        locale.as_str(),
    )
    .await?;
    let remote_source = source.as_path().to_path_buf();
    if let Some(remote) = try_remote_open(
        &cfg,
        &ctx.token.0,
        locale.as_str(),
        raw,
        writable,
        source.as_path(),
        preview_quality,
        hdr_preview,
    )
    .await?
    {
        return Ok(remote);
    }
    let _permit = cfg.darktable_limiter.acquire().await;
    let opened = tokio::task::spawn_blocking(move || {
        let LoadedFrame {
            frame,
            baseline_ev,
            camera,
            camera_raw,
        } = load_frame(source.as_path(), raw, SMALL_EDGE)?;
        let metered_ev = if camera_raw {
            auto_exposure_ev(&frame, camera.as_ref().map(|color| color.to_working))
        } else {
            None
        };
        let initial_ev = initial_exposure_ev(baseline_ev, metered_ev);
        Ok(open_session(
            token_key,
            locale_code,
            raw,
            source,
            writable,
            frame,
            initial_ev,
            camera,
            preview_quality,
            hdr_preview,
        ))
    })
    .await
    .map_err(|error| AppError::Unknown(error.to_string()))?
    .map_err(AppError::BadRequest)?;
    if let Some(rev) = opened.get("rev").and_then(Value::as_u64) {
        start_remote_grade_prepare(Arc::clone(&cfg), rev, remote_source);
    }
    Ok(create_response(
        true,
        &tr(locale.as_str(), "response.ok"),
        0,
        Some(opened),
    ))
}

struct RemoteTaskGuard {
    hub: Arc<crate::executor::hub::ExecutorHub>,
    id: uuid::Uuid,
    armed: bool,
}

impl RemoteTaskGuard {
    fn new(hub: Arc<crate::executor::hub::ExecutorHub>, id: uuid::Uuid) -> Self {
        Self {
            hub,
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RemoteTaskGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let hub = Arc::clone(&self.hub);
        let id = self.id;
        handle.spawn(async move {
            hub.cancel(id).await;
        });
    }
}

async fn try_remote_initial_preview(
    cfg: &Arc<AppState>,
    token: &Token,
    rev: u64,
) -> Result<Option<Json<Value>>, AppError> {
    let arc = match lock_session(token.0.as_str(), rev) {
        Ok(arc) => arc,
        Err(_) => return Ok(None),
    };
    // Opening returns before the source upload finishes. Give an in-flight
    // prepare task a short window so the first visible preview can still be
    // rendered by the runner; if it cannot, the local path below is unchanged.
    let prepare_started = {
        let session = arc.lock().unwrap_or_else(|err| err.into_inner());
        session.remote_prepare_started || session.remote_ready
    };
    if !prepare_started {
        return Ok(None);
    }
    for _ in 0..100 {
        let ready = {
            let session = arc.lock().unwrap_or_else(|err| err.into_inner());
            session.remote_ready
        };
        if ready {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (session_id, document, generation, quality, source) = {
        let session = arc.lock().unwrap_or_else(|err| err.into_inner());
        if !session.remote_ready {
            return Ok(None);
        }
        if session.last_preview_kind == Some("small")
            && session
                .preview_images
                .contains_key(&format!("{}:small", session.edit_gen))
            && let (Some(view), Some(histogram)) =
                (session.last_view.clone(), session.last_histogram.clone())
        {
            let generation = session.edit_gen;
            let hdr = session.preview_profile.is_hdr();
            return Ok(Some(create_response(
                true,
                "",
                0,
                Some(json!({
                    "rev": rev,
                    "preview": format!("/api/grade/image/{rev}/{generation}/small"),
                    "view": view,
                    "hdr_preview": hdr,
                    "histogram": histogram,
                    "executor": "remote",
                })),
            )));
        }
        (
            session.remote_session.clone(),
            document_json(&session.doc),
            session.edit_gen,
            session.preview_quality,
            session.path.clone(),
        )
    };
    let payload = json!({
        "session": session_id,
        "document": document,
        "max_edge": SMALL_EDGE,
        "quality": quality,
        "manual_preview": true,
    });
    eprintln!(
        "[executor] manual grade initial preview session={} source={}",
        session_id,
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("photo")
    );
    let pending = cfg
        .executors
        .start_task(
            crate::executor::protocol::RunnerKind::Grade,
            "grade.preview".to_string(),
            payload,
            None,
        )
        .await;
    let pending = match pending {
        Ok(pending) => pending,
        Err(error) => {
            eprintln!("[executor] manual preview could not start: {error}");
            return Ok(None);
        }
    };
    let task_id = pending.id;
    let mut guard = RemoteTaskGuard::new(Arc::clone(&cfg.executors), task_id);
    {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        session.remote_task = Some(task_id);
    }
    let result = pending.wait().await;
    guard.disarm();
    {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        if session.remote_task == Some(task_id) {
            session.remote_task = None;
        }
    }
    let value: Value = match result {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("[executor] initial preview invalid result: {error}");
                return Ok(None);
            }
        },
        Err(error) => {
            eprintln!("[executor] initial preview failed, falling back locally: {error}");
            if error == "task cancelled" {
                return Ok(Some(create_response(
                    true,
                    "",
                    0,
                    Some(json!({ "rev": rev, "superseded": true })),
                )));
            }
            return Ok(None);
        }
    };
    use base64::Engine;
    let Some(bytes) = value
        .get("preview")
        .and_then(Value::as_str)
        .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
    else {
        return Ok(None);
    };
    let content_type = match value.get("content_type").and_then(Value::as_str) {
        Some("image/avif") => "image/avif",
        _ => "image/jpeg",
    };
    let view = value.get("view").cloned().unwrap_or(Value::Null);
    let histogram = value.get("histogram").cloned().unwrap_or(Value::Null);
    let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
    if session.edit_gen != generation || session.rev != rev {
        return Ok(Some(create_response(
            true,
            "",
            0,
            Some(json!({ "rev": rev, "superseded": true })),
        )));
    }
    let key = format!("{generation}:small");
    let generation_prefix = format!("{generation}:");
    session
        .preview_images
        .retain(|key, _| key.starts_with(&generation_prefix));
    let preview = PreviewImage {
        bytes: Bytes::from(bytes),
        content_type,
    };
    session.preview_images.insert(key, preview.clone());
    session.last_preview = Some(preview);
    session.last_preview_kind = Some("small");
    session.last_histogram = Some(histogram.clone());
    session.last_view = Some(view.clone());
    eprintln!(
        "[executor] manual grade initial preview completed session={} generation={}",
        session_id, generation
    );
    Ok(Some(create_response(
        true,
        "",
        0,
        Some(json!({
            "rev": rev,
            "preview": format!("/api/grade/image/{rev}/{generation}/small"),
            "view": view,
            "hdr_preview": session.preview_profile.is_hdr(),
            "histogram": histogram,
            "executor": "remote",
        })),
    )))
}

pub async fn api_grade_preview(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(body): Json<FullBody>,
) -> Result<Json<Value>, AppError> {
    if let Some(remote) = try_remote_initial_preview(&cfg, &ctx.token, body.rev).await? {
        return Ok(remote);
    }
    let token_key = ctx.token.0.clone();
    let locale_code = ctx.locale.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_preview(token_key, body.rev))
        .await
        .map_err(|error| AppError::Unknown(error.to_string()))?;
    render_claimed(cfg, &locale_code, prepared).await
}

async fn try_remote_patch(
    cfg: &Arc<AppState>,
    token: &Token,
    body: &NodeBody,
    locale: &str,
) -> Result<Option<Json<Value>>, AppError> {
    let arc = match lock_session(token.0.as_str(), body.rev) {
        Ok(arc) => arc,
        Err(_) => return Ok(None),
    };
    let (session_id, document, generation, quality, source, prepare_started) = {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        if !session.remote_ready {
            let started = session.remote_prepare_started;
            drop(session);
            if !started {
                start_remote_grade_prepare(
                    Arc::clone(cfg),
                    body.rev,
                    match lock_session(token.0.as_str(), body.rev) {
                        Ok(arc) => arc
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .path
                            .clone(),
                        Err(_) => return Ok(None),
                    },
                );
            }
            return Ok(None);
        }
        if apply_node_params(
            &mut session.doc,
            &NodePatch {
                id: body.id.clone(),
                enabled: body.enabled,
                params: body.params.clone(),
            },
        )
        .is_err()
        {
            return Ok(None);
        }
        let dirty = affected(&session.doc, &body.id);
        for id in &dirty {
            session.full_cache.remove(id);
        }
        // The remote frame is authoritative now; a later local fallback must
        // rebuild rather than reuse the pre-remote cache.
        session.small_cache.clear();
        session.preview_profile = preview_profile_for(&session.doc, session.hdr_preview);
        session.edit_gen = session.edit_gen.wrapping_add(1);
        let job = session.claim(RenderKind::Incremental);
        session.finish_job(job.id);
        (
            session.remote_session.clone(),
            document_json(&session.doc),
            session.edit_gen,
            session.preview_quality,
            session.path.clone(),
            true,
        )
    };
    let _ = prepare_started;
    cancel_remote_task(cfg, &arc).await;
    let lut_resources = match grade_lut_resources(&source, Some(&document)) {
        Ok(resources) => resources,
        Err(error) => {
            eprintln!("[executor] manual preview cannot collect LUT: {error}");
            return Ok(None);
        }
    };
    let all_luts = lut_resources.payload;
    let all_resources = lut_resources.task;
    let pending_luts = {
        let session = arc.lock().unwrap_or_else(|err| err.into_inner());
        all_luts
            .into_iter()
            .filter(|lut| {
                lut.get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !session.remote_luts.contains(id))
            })
            .collect::<Vec<_>>()
    };
    let sent_luts: Vec<String> = pending_luts
        .iter()
        .filter_map(|lut| lut.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let resources = if pending_luts.is_empty() {
        None
    } else {
        all_resources
    };
    let payload = json!({
        "session": session_id,
        "document": document,
        "luts": pending_luts,
        "max_edge": SMALL_EDGE,
        "quality": quality,
        "node": body.id,
        "manual_preview": true,
    });
    eprintln!(
        "[executor] manual grade preview session={} source={}",
        session_id,
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("photo")
    );
    cancel_remote_task(cfg, &arc).await;
    let pending = cfg
        .executors
        .start_task_with_resources(
            crate::executor::protocol::RunnerKind::Grade,
            "grade.preview".to_string(),
            payload,
            None,
            resources,
        )
        .await;
    let pending = match pending {
        Ok(pending) => pending,
        Err(error) => {
            eprintln!("[executor] manual preview could not start: {error}");
            return Ok(None);
        }
    };
    let task_id = pending.id;
    let mut guard = RemoteTaskGuard::new(Arc::clone(&cfg.executors), task_id);
    {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        session.remote_task = Some(task_id);
    }
    let result = pending.wait().await;
    guard.disarm();
    {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        if session.remote_task == Some(task_id) {
            session.remote_task = None;
        }
    }
    let value: Value = match result {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("[executor] manual preview invalid result: {error}");
                return Ok(None);
            }
        },
        Err(error) => {
            eprintln!("[executor] manual preview failed, falling back locally: {error}");
            if error == "task cancelled" {
                return Ok(Some(create_response(
                    true,
                    "",
                    0,
                    Some(json!({ "rev": body.rev, "superseded": true })),
                )));
            }
            let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
            session.remote_ready = false;
            session.remote_prepare_started = false;
            session.remote_luts.clear();
            return Ok(None);
        }
    };
    use base64::Engine;
    let Some(bytes) = value
        .get("preview")
        .and_then(Value::as_str)
        .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
    else {
        eprintln!("[executor] manual preview result has no image");
        return Ok(None);
    };
    let content_type = match value.get("content_type").and_then(Value::as_str) {
        Some("image/avif") => "image/avif",
        _ => "image/jpeg",
    };
    let view = value.get("view").cloned().unwrap_or(Value::Null);
    let histogram = value.get("histogram").cloned().unwrap_or(Value::Null);
    let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
    if session.edit_gen != generation || session.rev != body.rev {
        return Ok(Some(create_response(
            true,
            "",
            0,
            Some(json!({ "rev": body.rev, "superseded": true })),
        )));
    }
    if session.writable {
        let _ = write_grade_sidecar(&session.path, &session.doc);
    }
    session.remote_luts.extend(sent_luts);
    let key = format!("{generation}:small");
    let generation_prefix = format!("{generation}:");
    session
        .preview_images
        .retain(|key, _| key.starts_with(&generation_prefix));
    let preview = PreviewImage {
        bytes: Bytes::from(bytes),
        content_type,
    };
    session.preview_images.insert(key, preview.clone());
    session.last_preview = Some(preview);
    session.last_preview_kind = Some("small");
    session.last_histogram = Some(histogram.clone());
    session.last_view = Some(view.clone());
    let node = session
        .doc
        .nodes
        .iter()
        .find(|node| node.id == body.id)
        .map(|node| node_json(locale, node))
        .unwrap_or(Value::Null);
    eprintln!(
        "[executor] manual grade preview completed session={} generation={}",
        session_id, generation
    );
    Ok(Some(create_response(
        true,
        "",
        0,
        Some(json!({
            "rev": body.rev,
            "node": node,
            "preview": format!("/api/grade/image/{}/{}/small", body.rev, generation),
            "view": view,
            "hdr_preview": session.preview_profile.is_hdr(),
            "histogram": histogram,
            "executor": "remote",
        })),
    )))
}

pub async fn api_grade_node(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(body): Json<NodeBody>,
) -> Result<Json<Value>, AppError> {
    let Some(_) = cfg.get_session_and_root(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    if let Some(remote) = try_remote_patch(&cfg, &token, &body, locale.as_str()).await? {
        return Ok(remote);
    }
    let locale_code = locale.as_str().to_string();
    let token_key = token.0.clone();
    let locale_for_job = locale_code.clone();
    let body = body;
    let prepared =
        tokio::task::spawn_blocking(move || prepare_patch(token_key, locale_for_job, body))
            .await
            .map_err(|error| AppError::Unknown(error.to_string()))?;
    render_claimed(cfg, &locale_code, prepared).await
}

/// Remote full-size preview for the manual grade workspace. Small interactive
/// previews stay local; the expensive full render is dispatched to a grade
/// runner and decoded back into the same preview URL contract.
async fn try_remote_full(
    cfg: &AppState,
    token: &Token,
    rev: u64,
) -> Result<Option<Json<Value>>, AppError> {
    let arc = match lock_session(token.0.as_str(), rev) {
        Ok(arc) => arc,
        Err(_) => return Ok(None),
    };
    let (source, doc, generation, histogram, view, preview_profile) = {
        let session = arc.lock().unwrap_or_else(|err| err.into_inner());
        let Some(histogram) = session.last_histogram.clone() else {
            return Ok(None);
        };
        let Some(view) = session.last_view.clone() else {
            return Ok(None);
        };
        (
            session.path.clone(),
            document_json(&session.doc),
            session.edit_gen,
            histogram,
            view,
            session.preview_profile,
        )
    };
    if !cfg
        .executors
        .should_offload(crate::executor::protocol::RunnerKind::Grade)
        .await
    {
        return Ok(None);
    }
    let local = cfg
        .executors
        .local_priority(crate::executor::protocol::RunnerKind::Grade)
        .await;
    let remote = cfg
        .executors
        .best_remote_priority(crate::executor::protocol::RunnerKind::Grade)
        .await;
    eprintln!(
        "[executor] manual grade full checks source={} local_priority={} remote_priority={:?}",
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("photo"),
        local,
        remote
    );
    let hdr = preview_profile.is_hdr();
    let lut_resources = match grade_lut_resources(&source, Some(&doc)) {
        Ok(resources) => resources,
        Err(error) => {
            eprintln!("[executor] manual full cannot collect LUT: {error}");
            return Ok(None);
        }
    };
    let luts = lut_resources.payload;
    let resources = lut_resources.task;
    let payload = json!({
        "format": if hdr { "avif" } else { "jpg" },
        "quality": 92,
        "max_width": 0,
        "document": doc,
        "luts": luts,
        "manual_preview": true,
    });
    cancel_remote_task(cfg, &arc).await;
    let pending = match cfg
        .executors
        .start_task_with_resources(
            crate::executor::protocol::RunnerKind::Grade,
            "grade.render".to_string(),
            payload,
            Some(source.clone()),
            resources,
        )
        .await
    {
        Ok(pending) => pending,
        Err(error) => {
            eprintln!("[executor] manual full could not start: {error}");
            return Ok(None);
        }
    };
    let task_id = pending.id;
    let mut guard = RemoteTaskGuard::new(Arc::clone(&cfg.executors), task_id);
    {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        session.remote_task = Some(task_id);
    }
    let result = pending.wait().await;
    guard.disarm();
    {
        let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
        if session.remote_task == Some(task_id) {
            session.remote_task = None;
        }
    }
    let bytes = match result {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("[executor] manual full failed, falling back locally: {error}");
            if error == "task cancelled" {
                return Ok(Some(create_response(
                    true,
                    "",
                    0,
                    Some(json!({ "rev": rev, "superseded": true })),
                )));
            }
            return Ok(None);
        }
    };
    let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
    if session.edit_gen != generation || session.rev != rev {
        return Ok(None);
    }
    let generation_prefix = format!("{generation}:");
    session
        .preview_images
        .retain(|key, _| key.starts_with(&generation_prefix));
    session.preview_images.insert(
        format!("{generation}:full"),
        PreviewImage {
            bytes: Bytes::from(bytes),
            content_type: if hdr { "image/avif" } else { "image/jpeg" },
        },
    );
    eprintln!(
        "[executor] manual grade full completed source={} generation={}",
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("photo"),
        generation
    );
    Ok(Some(create_response(
        true,
        "",
        0,
        Some(json!({
            "rev": rev,
            "preview": format!("/api/grade/image/{rev}/{generation}/full"),
            "view": view,
            "hdr_preview": hdr,
            "histogram": histogram,
            "executor": "remote",
        })),
    )))
}

pub async fn api_grade_full(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(body): Json<FullBody>,
) -> Result<Json<Value>, AppError> {
    if let Some(remote) = try_remote_full(&cfg, &ctx.token, body.rev).await? {
        return Ok(remote);
    }
    let token_key = ctx.token.0.clone();
    let locale_code = ctx.locale.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_full(token_key, body.rev))
        .await
        .map_err(|error| AppError::Unknown(error.to_string()))?;
    render_claimed(cfg, &locale_code, prepared).await
}

pub async fn api_grade_profile(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    mut multipart: Multipart,
) -> Result<Json<Value>, AppError> {
    let mut rev = None;
    let mut file_name = String::new();
    let mut bytes = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::BadRequest(error.to_string()))?
    {
        match field.name() {
            Some("rev") => {
                let text = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                rev = text.parse().ok();
            }
            Some("file") => {
                file_name = field.file_name().unwrap_or("profile").to_string();
                let data = field
                    .bytes()
                    .await
                    .map_err(|error| AppError::BadRequest(error.to_string()))?;
                if data.len() > 1024 * 1024 {
                    return Err(grade_error(ctx.locale.as_str(), "profile-invalid".into()));
                }
                bytes = Some(data);
            }
            _ => {}
        }
    }
    let Some(rev) = rev else {
        return Err(grade_error(ctx.locale.as_str(), "stale".into()));
    };
    let Some(bytes) = bytes else {
        return Err(grade_error(ctx.locale.as_str(), "profile-invalid".into()));
    };
    let locale_code = ctx.locale.clone();
    let token_key = ctx.token.0.clone();
    let locale_for_job = locale_code.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_profile(&token_key, &locale_for_job, rev, &bytes, &file_name)
    })
    .await
    .map_err(|error| AppError::Unknown(error.to_string()))?;
    render_claimed(cfg, &locale_code, prepared).await
}

fn prepare_profile(
    token: &str,
    locale: &str,
    rev: u64,
    bytes: &[u8],
    file_name: &str,
) -> Result<Prepared, String> {
    let parsed =
        parse_camera_profile(bytes, file_name).map_err(|_| "profile-invalid".to_string())?;
    let (enabled, mut params) = {
        let arc = lock_session(token, rev)?;
        let guard = arc.lock().unwrap_or_else(|err| err.into_inner());
        let node = guard
            .doc
            .nodes
            .iter()
            .find(|node| node.id == "input-color-profile")
            .ok_or_else(|| "profile-not-camera".to_string())?;
        let params = params_json(node);
        if params.get("camera").and_then(Value::as_bool) != Some(true) {
            return Err("profile-not-camera".into());
        }
        (node.enabled, params)
    };
    params["source"] = json!("imported");
    params["imported_name"] = json!(parsed.name);
    params["imported"] = json!(parsed.to_working);
    prepare_patch(
        token.to_string(),
        locale.to_string(),
        NodeBody {
            id: "input-color-profile".into(),
            enabled,
            params,
            rev,
        },
    )
}

fn open_session(
    token: String,
    locale: String,
    raw: bool,
    path: std::path::PathBuf,
    writable: bool,
    source: Frame,
    initial_ev: Option<f32>,
    camera: Option<CameraColor>,
    preview_quality: u8,
    hdr_preview: bool,
) -> Value {
    let mut doc = document_with_initial_ev(raw, initial_ev, camera);
    if let Some(saved) = read_grade_sidecar(&path) {
        let _ = apply_saved_document(&mut doc, &saved);
    }
    let preview_profile = preview_profile_for(&doc, hdr_preview);
    let rev = REVS.fetch_add(1, Ordering::Relaxed);
    let payload = json!({
        "rev": rev,
        "nodes": nodes_json(&locale, &doc),
        "raw": raw,
        "writable": writable,
        "hdr_preview": preview_profile.is_hdr(),
    });
    let session = GradeSession {
        last_used: std::time::Instant::now(),
        token,
        rev,
        edit_gen: 1,
        doc,
        path,
        writable,
        raw,
        preview_quality,
        preview_profile,
        hdr_preview,
        preview_images: HashMap::new(),
        last_preview: None,
        last_preview_kind: None,
        last_histogram: None,
        last_view: None,
        remote_session: format!("grade-{rev}"),
        remote_ready: false,
        remote_prepare_started: false,
        remote_task: None,
        remote_luts: HashSet::new(),
        small: Some(source.duplicate()),
        small_cache: HashMap::new(),
        full: Arc::new(Mutex::new(None)),
        full_cache: HashMap::new(),
        job_seq: 0,
        inflight: Vec::new(),
    };
    let token_for_eviction = session.token.clone();
    let mut map = SESSIONS.lock().unwrap_or_else(|err| err.into_inner());
    map.insert(rev, Arc::new(Mutex::new(session)));
    evict_sessions(&mut map, rev, &token_for_eviction);
    payload
}

/// Drop idle opens, then the oldest ones belonging to the same login, then the
/// least recently used across all logins. Never the open that triggered this.
fn evict_sessions(map: &mut HashMap<u64, Arc<Mutex<GradeSession>>>, keep: u64, token: &str) {
    let now = std::time::Instant::now();
    let expired: Vec<u64> = map
        .iter()
        .filter(|(rev, session)| {
            **rev != keep
                && session
                    .lock()
                    .map(|session| now.duration_since(session.last_used) > SESSION_TTL)
                    .unwrap_or(false)
        })
        .map(|(rev, _)| *rev)
        .collect();
    for rev in expired {
        map.remove(&rev);
    }

    let mut own: Vec<(u64, std::time::Instant)> = map
        .iter()
        .filter_map(|(rev, session)| {
            let session = session.lock().ok()?;
            if session.token == token && *rev != keep {
                Some((*rev, session.last_used))
            } else {
                None
            }
        })
        .collect();
    own.sort_by_key(|(_, last_used)| *last_used);
    while own.len() >= SESSION_CAP_PER_TOKEN {
        let (rev, _) = own.remove(0);
        map.remove(&rev);
    }

    while map.len() > SESSION_CAP {
        let victim = map
            .iter()
            .filter(|(rev, _)| **rev != keep)
            .filter_map(|(rev, session)| {
                session.lock().ok().map(|session| (*rev, session.last_used))
            })
            .min_by_key(|(_, last_used)| *last_used)
            .map(|(rev, _)| rev);
        let Some(rev) = victim else {
            break;
        };
        map.remove(&rev);
    }
}

fn lock_session(token: &str, rev: u64) -> Result<Arc<Mutex<GradeSession>>, String> {
    let map = SESSIONS.lock().unwrap_or_else(|err| err.into_inner());
    let arc = map
        .get(&rev)
        .cloned()
        .ok_or_else(|| "not-open".to_string())?;
    drop(map);
    let mut guard = arc.lock().unwrap_or_else(|err| err.into_inner());
    if guard.token != token {
        return Err("not-open".into());
    }
    guard.last_used = std::time::Instant::now();
    drop(guard);
    Ok(arc)
}

/// Claimed before the darktable permit, so a newer request can stop the one that still holds it.
struct Prepared {
    arc: Arc<Mutex<GradeSession>>,
    job: Inflight,
    rev: u64,
    generation: u64,
    doc: Document,
    source: Option<Frame>,
    cache: HashMap<String, std::sync::Arc<Frame>>,
    dirty: HashSet<String>,
    kind: RenderKind,
    locale: String,
    node_id: Option<String>,
    full_path: Option<std::path::PathBuf>,
    full_raw: bool,
    full_slot: Option<Arc<Mutex<Option<Frame>>>>,
    geometry_only: bool,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let mut session = self.arc.lock().unwrap_or_else(|err| err.into_inner());
        session.finish_job(self.job.id);
    }
}

fn small_frame(session: &mut GradeSession) -> Result<Frame, String> {
    if let Some(frame) = &session.small {
        return Ok(frame.duplicate());
    }
    let loaded = load_frame(&session.path, session.raw, SMALL_EDGE)?;
    session.small = Some(loaded.frame.duplicate());
    Ok(loaded.frame)
}

fn prepare_preview(token: String, rev: u64) -> Result<Prepared, String> {
    let arc = lock_session(&token, rev)?;
    let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
    let job = session.claim(RenderKind::Preview);
    let doc = session.doc.clone();
    let prepared = Prepared {
        rev: session.rev,
        generation: session.edit_gen,
        source: Some(small_frame(&mut session)?),
        cache: HashMap::new(),
        dirty: doc.nodes.iter().map(|node| node.id.clone()).collect(),
        kind: RenderKind::Preview,
        locale: String::new(),
        node_id: None,
        full_path: None,
        full_raw: false,
        full_slot: None,
        geometry_only: false,
        doc,
        arc: Arc::clone(&arc),
        job,
    };
    drop(session);
    Ok(prepared)
}

fn prepare_patch(token: String, locale: String, body: NodeBody) -> Result<Prepared, String> {
    let arc = lock_session(&token, body.rev)?;
    let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
    apply_node_params(
        &mut session.doc,
        &NodePatch {
            id: body.id.clone(),
            enabled: body.enabled,
            params: body.params,
        },
    )?;
    session.edit_gen = session.edit_gen.wrapping_add(1);
    let dirty = affected(&session.doc, &body.id);
    for id in &dirty {
        session.full_cache.remove(id);
    }
    let geometry_only = dirty
        .iter()
        .all(|id| id == "export" || id == "rotate" || id == "crop")
        && dirty.iter().any(|id| id == "rotate" || id == "crop");
    let job = session.claim(RenderKind::Incremental);
    let prepared = Prepared {
        rev: session.rev,
        generation: session.edit_gen,
        geometry_only,
        doc: session.doc.clone(),
        source: Some(small_frame(&mut session)?),
        cache: session.small_cache.clone(),
        dirty,
        kind: RenderKind::Incremental,
        locale,
        node_id: Some(body.id),
        full_path: None,
        full_raw: false,
        full_slot: None,
        arc: Arc::clone(&arc),
        job,
    };
    drop(session);
    Ok(prepared)
}

fn prepare_full(token: String, rev: u64) -> Result<Prepared, String> {
    let arc = lock_session(&token, rev)?;
    let mut session = arc.lock().unwrap_or_else(|err| err.into_inner());
    let job = session.claim(RenderKind::Full);
    let prepared = Prepared {
        rev: session.rev,
        generation: session.edit_gen,
        doc: session.doc.clone(),
        source: None,
        cache: session.full_cache.clone(),
        dirty: HashSet::new(),
        kind: RenderKind::Full,
        locale: String::new(),
        node_id: None,
        full_path: Some(session.path.clone()),
        full_raw: session.raw,
        full_slot: Some(Arc::clone(&session.full)),
        geometry_only: false,
        arc: Arc::clone(&arc),
        job,
    };
    drop(session);
    Ok(prepared)
}

async fn render_claimed(
    cfg: Arc<AppState>,
    locale: &str,
    prepared: Result<Prepared, String>,
) -> Result<Json<Value>, AppError> {
    let prepared = prepared.map_err(|error| grade_error(locale, error))?;
    let _permit = cfg.darktable_limiter.acquire().await;
    let rendered = tokio::task::spawn_blocking(move || execute_prepared(prepared))
        .await
        .map_err(|error| AppError::Unknown(error.to_string()))?
        .map_err(|error| grade_error(locale, error))?;
    Ok(create_response(
        true,
        &tr(locale, "response.ok"),
        0,
        Some(rendered),
    ))
}

async fn grade_writable(
    cfg: &AppState,
    token: &Token,
    owner: Option<&str>,
    path: &str,
    locale: &str,
) -> Result<bool, AppError> {
    let Some((username, _)) = cfg.get_session_and_root(token).await else {
        return Err(AppError::unauthorized(locale));
    };
    let Some(owner) = owner.filter(|name| *name != username) else {
        return Ok(true);
    };
    let Some(owner) = crate::backend::identity::Owner::new(owner) else {
        return Ok(false);
    };
    if !cfg.user_manager.user_exists(owner.as_str()).await {
        return Ok(false);
    }
    let path = path.trim_start_matches('/');
    let Some(album) = path
        .strip_prefix("albums/")
        .and_then(|rest| rest.split('/').next())
        .and_then(sanitize_album_name)
    else {
        return Ok(false);
    };
    let album_dir = albums_root(&cfg.user_root_path(owner.as_str())).join(album);
    let meta = read_album_meta(&album_dir).await;
    Ok(meta
        .shares
        .iter()
        .any(|share| share.username == username && share.can_write))
}

/// `{photo.ext}.lumeno.json` beside the original. The original and any XMP stay untouched.
fn grade_sidecar(photo: &std::path::Path) -> Option<std::path::PathBuf> {
    let name = photo.file_name()?.to_str()?;
    if name.is_empty() || name.contains('\0') {
        return None;
    }
    let sidecar = photo.with_file_name(format!("{name}.lumeno.json"));
    if sidecar.parent() != photo.parent() {
        return None;
    }
    Some(sidecar)
}

/// Collect LUT ids and the task-scoped resource root. The renderer pulls the
/// cube itself from the authenticated task resource endpoint; only ids travel
/// in the task payload.
pub(crate) struct GradeLutResources {
    pub payload: Vec<Value>,
    pub task: Option<TaskResources>,
}

pub(crate) fn grade_lut_resources(
    photo: &std::path::Path,
    document: Option<&Value>,
) -> Result<GradeLutResources, String> {
    let Some(document) = document else {
        return Ok(GradeLutResources {
            payload: Vec::new(),
            task: None,
        });
    };
    let Some(nodes) = document.get("nodes").and_then(Value::as_array) else {
        return Ok(GradeLutResources {
            payload: Vec::new(),
            task: None,
        });
    };
    let Some(node) = nodes.iter().find(|node| {
        node.get("id").and_then(Value::as_str) == Some("lut")
            && node.get("enabled").and_then(Value::as_bool).unwrap_or(true)
    }) else {
        return Ok(GradeLutResources {
            payload: Vec::new(),
            task: None,
        });
    };
    let Some(id) = node
        .get("params")
        .and_then(|params| params.get("lut"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Ok(GradeLutResources {
            payload: Vec::new(),
            task: None,
        });
    };
    let root = user_root_from_photo(photo).ok_or_else(|| "LUT user root not found".to_string())?;
    // Fail before dispatching if the cube disappeared from the library.
    read_grade_lut(&root, id).map_err(|error| error.to_string())?;
    let mut luts = HashSet::new();
    luts.insert(id.to_string());
    Ok(GradeLutResources {
        payload: vec![json!({ "id": id })],
        task: Some(TaskResources { root, luts }),
    })
}

pub(crate) fn read_grade_sidecar(photo: &std::path::Path) -> Option<Value> {
    let path = grade_sidecar(photo)?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_grade_sidecar(photo: &std::path::Path, doc: &Document) -> Result<(), ()> {
    let path = grade_sidecar(photo).ok_or(())?;
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(());
        }
    }
    let bytes = serde_json::to_vec_pretty(&document_json(doc)).map_err(|_| ())?;
    let file_name = path.file_name().and_then(|name| name.to_str()).ok_or(())?;
    let tmp = path.with_file_name(format!(".{file_name}.tmp"));
    std::fs::write(&tmp, &bytes).map_err(|_| ())?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(());
    }
    Ok(())
}

fn bind_lut(arc: &Arc<Mutex<GradeSession>>, doc: &Document) -> Result<(), String> {
    let photo = {
        let session = arc.lock().unwrap_or_else(|err| err.into_inner());
        session.path.clone()
    };
    bind_lut_for_photo(&photo, doc)
}

/// Ensure the LUT cube referenced by the document is loaded for this photo's user root.
fn bind_lut_for_photo(photo: &std::path::Path, doc: &Document) -> Result<(), String> {
    let Some(node) = doc
        .nodes
        .iter()
        .find(|node| node.id == "lut" && node.enabled)
    else {
        return Ok(());
    };
    let params = params_json(node);
    let id = params.get("lut").and_then(Value::as_str).unwrap_or("");
    let strength = params
        .get("strength")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    if id.is_empty() || strength <= 0.0 {
        return Ok(());
    }
    let Some(root) = user_root_from_photo(photo) else {
        return Ok(());
    };
    ensure_grade_lut(&root, id).map_err(|error| error.to_string())
}

fn execute_prepared(mut prepared: Prepared) -> Result<Value, String> {
    if prepared.kind == RenderKind::Full {
        let slot = prepared
            .full_slot
            .clone()
            .ok_or_else(|| "not-open".to_string())?;
        let path = prepared
            .full_path
            .clone()
            .ok_or_else(|| "not-open".to_string())?;
        {
            let mut guard = slot.lock().unwrap_or_else(|err| err.into_inner());
            if guard.is_none() {
                *guard = Some(load_frame(path.as_path(), prepared.full_raw, 0)?.frame);
            }
        }
        if prepared.job.cancel.is_cancelled() {
            return Ok(json!({ "rev": prepared.rev, "superseded": true }));
        }
        prepared.source = slot
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(Frame::duplicate);
    }
    if prepared.job.cancel.is_cancelled() {
        return Ok(json!({ "rev": prepared.rev, "superseded": true }));
    }
    let source = prepared
        .source
        .take()
        .ok_or_else(|| "not-open".to_string())?;
    bind_lut(&prepared.arc, &prepared.doc)?;
    let rendered = render_cancellable(
        &prepared.doc,
        &source,
        &mut prepared.cache,
        &prepared.dirty,
        &prepared.job.cancel,
    );
    let kind = prepared.kind;
    let geometry_only = prepared.geometry_only;
    let preview_kind = if kind == RenderKind::Full {
        "full"
    } else {
        "small"
    };
    let generation = prepared.generation;
    let rev = prepared.rev;
    let locale = prepared.locale.clone();
    let node_id = prepared.node_id.clone();
    let cancel = Arc::clone(&prepared.job.cancel);
    let cache = std::mem::take(&mut prepared.cache);
    let mut session = prepared.arc.lock().unwrap_or_else(|err| err.into_inner());
    let cancelled = cancel.is_cancelled();
    let stale = session.edit_gen != generation;
    if cancelled || stale {
        return Ok(json!({ "rev": rev, "superseded": true }));
    }
    if session.writable {
        let _ = write_grade_sidecar(&session.path, &session.doc);
    }
    let quality = session.preview_quality;
    let preview_profile = preview_profile_for(&session.doc, session.hdr_preview);
    session.preview_profile = preview_profile;
    let histogram_profile = output_profile_for_doc(&session.doc).unwrap_or(preview_profile);
    let histogram = histogram_json(&rendered.frame, histogram_profile);
    let cached_preview = if geometry_only && session.last_preview_kind == Some(preview_kind) {
        session.last_preview.clone()
    } else {
        None
    };
    let (bytes, content_type) = if let Some(preview) = cached_preview {
        (preview.bytes, preview.content_type)
    } else {
        let Some((bytes, content_type)) =
            preview_image(&rendered.preview, &rendered.frame, preview_profile, quality)
        else {
            return Err("grade preview encode failed".to_string());
        };
        let preview = PreviewImage {
            bytes: Bytes::from(bytes),
            content_type,
        };
        session.last_preview = Some(preview.clone());
        session.last_preview_kind = Some(preview_kind);
        (preview.bytes, preview.content_type)
    };
    let generation = session.edit_gen;
    let generation_prefix = format!("{generation}:");
    session
        .preview_images
        .retain(|key, _| key.starts_with(&generation_prefix));
    session.preview_images.insert(
        format!("{generation}:{preview_kind}"),
        PreviewImage {
            bytes: Bytes::from(bytes),
            content_type,
        },
    );
    let preview = format!(
        "/api/grade/image/{}/{}/{}",
        session.rev, generation, preview_kind
    );
    let view = view_json(rendered.degrees, rendered.roi);
    session.last_histogram = Some(histogram.clone());
    session.last_view = Some(view.clone());
    if kind == RenderKind::Full {
        session.full_cache = cache;
        return Ok(json!({
            "rev": session.rev,
            "preview": preview,
            "view": view,
            "hdr_preview": preview_profile.is_hdr(),
            "histogram": histogram,
        }));
    }
    session.small_cache = cache;
    if let Some(id) = node_id.as_deref() {
        let node = session
            .doc
            .nodes
            .iter()
            .find(|node| node.id == id)
            .ok_or_else(|| format!("unknown node {id}"))?;
        let node = node_json(&locale, node);
        return Ok(json!({
            "rev": session.rev,
            "node": node,
            "preview": preview,
            "view": view,
            "hdr_preview": preview_profile.is_hdr(),
            "histogram": histogram,
        }));
    }
    Ok(json!({
        "rev": session.rev,
        "preview": preview,
        "view": view,
        "hdr_preview": preview_profile.is_hdr(),
        "histogram": histogram,
    }))
}

/// Display-referred RGB histogram. HDR data gets four stops of headroom above
/// the 203-nit reference white; the host draws the reference line at
/// `reference_white / max_value`.
fn histogram_json(frame: &Frame, profile: OutputProfile) -> Value {
    let viewed = bake_view_frame(frame);
    let width = viewed.width as usize;
    let height = viewed.height as usize;
    let rgb = viewed.rgb();
    let max_value = if profile.is_hdr() { 4.0 } else { 1.0 };
    let mut channels = [vec![0u32; 256], vec![0u32; 256], vec![0u32; 256]];
    let total = width.saturating_mul(height);
    if total > 0 && rgb.len() >= total * 3 {
        let step = (total / 200_000).max(1);
        for pixel in (0..total).step_by(step) {
            let base = pixel * 3;
            for channel in 0..3 {
                let value = (rgb[base + channel] / max_value).clamp(0.0, 1.0);
                let bin = (value * 255.0).round() as usize;
                channels[channel][bin] += 1;
            }
        }
    }
    json!({
        "bins": 256,
        "max_value": max_value,
        "reference_white": 1.0,
        "hdr": profile.is_hdr(),
        "channels": channels,
    })
}

fn view_json(degrees: f32, roi: [f32; 4]) -> Value {
    json!({
        "degrees": degrees,
        "roi": { "x": roi[0], "y": roi[1], "w": roi[2], "h": roi[3] }
    })
}

/// Pick the EV a newly opened document starts with. A camera baseline is a
/// prior: metering may correct it by at most one stop. Without a baseline the
/// scene measurement stands alone; without either, exposure is left at 0.
fn initial_exposure_ev(baseline: Option<f32>, metered: Option<f32>) -> Option<f32> {
    let ev = match (baseline, metered) {
        (Some(base), Some(metered)) => metered.clamp(
            base - CAMERA_BASELINE_TRUST_EV,
            base + CAMERA_BASELINE_TRUST_EV,
        ),
        (Some(base), None) => base,
        (None, Some(metered)) => metered,
        (None, None) => return None,
    };
    Some((ev.clamp(-5.0, 5.0) * 100.0).round() / 100.0)
}

/// One decoded source frame plus what the host may use to seed exposure.
struct LoadedFrame {
    frame: Frame,
    baseline_ev: Option<f32>,
    camera: Option<CameraColor>,
    /// True only for linear camera RGB. Raster files and the embedded JPEG
    /// preview that LibRaw returns for Nikon HE/HE* are never metered.
    camera_raw: bool,
}

fn load_frame(path: &std::path::Path, raw: bool, max_edge: u32) -> Result<LoadedFrame, String> {
    if raw {
        return match decode_raw_for_grade(path).map_err(|error| error.message)? {
            RawGradePixels::Camera {
                width,
                height,
                samples,
                baseline_ev,
                to_working,
                camera_name,
            } => Ok(LoadedFrame {
                frame: frame_from_camera_rgb(width, height, samples, max_edge),
                baseline_ev,
                camera: Some(CameraColor {
                    name: camera_name,
                    to_working,
                }),
                camera_raw: true,
            }),
            RawGradePixels::Srgb(image) => Ok(LoadedFrame {
                frame: frame_from_image(&image, max_edge),
                baseline_ev: None,
                camera: None,
                camera_raw: false,
            }),
        };
    }
    let format = format_from_path(path).map_err(|error| error.message)?;
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let image = CpuImageDecoder
        .decode_bytes(
            &bytes,
            DecodeOptions {
                format: Some(format),
                max_edge: 0,
                ..DecodeOptions::new()
            },
        )
        .map_err(|error| error.message)?;
    Ok(LoadedFrame {
        frame: frame_from_image(&image, max_edge),
        baseline_ev: None,
        camera: None,
        camera_raw: false,
    })
}

fn preview_profile_for(doc: &Document, hdr_capable: bool) -> OutputProfile {
    if !hdr_capable {
        return OutputProfile::SdrSrgb;
    }
    output_profile_for_doc(doc).unwrap_or(OutputProfile::SdrSrgb)
}

fn output_profile_for_doc(doc: &Document) -> Result<OutputProfile, String> {
    let node = doc
        .nodes
        .iter()
        .find(|node| node.id == "export")
        .ok_or_else(|| "export node is missing".to_string())?;
    let params = params_json(node);
    let space = params
        .get("color_space")
        .and_then(Value::as_str)
        .unwrap_or("srgb");
    let transfer = params
        .get("transfer")
        .and_then(Value::as_str)
        .unwrap_or("srgb");
    crate::grade::output_profile_from_selection(space, transfer)
        .ok_or_else(|| "unsupported export output profile".to_string())
}

/// Render the Lumeno grade document (or the default pipeline when the photo has none) to an
/// encoded image, full size unless `max_width` is set. The original and XMP stay untouched.
pub async fn render_grade_export(
    limiter: &Arc<ConcurrencyLimiter>,
    source: &std::path::Path,
    out_ext: &str,
    quality: u32,
    max_width: u32,
) -> Result<Vec<u8>, AppError> {
    let saved = read_grade_sidecar(source);
    render_grade_export_with_saved(limiter, source, out_ext, quality, max_width, saved).await
}

/// Same renderer, but the caller supplies the serialized grade document. Used
/// by remote runners, which receive the document in the task payload and do not
/// have the photo's sidecar on disk.
pub async fn render_grade_export_with_saved(
    limiter: &Arc<ConcurrencyLimiter>,
    source: &std::path::Path,
    out_ext: &str,
    quality: u32,
    max_width: u32,
    saved: Option<Value>,
) -> Result<Vec<u8>, AppError> {
    let max_width = max_width.min(16_384);
    let raw = format_from_path(source)
        .ok()
        .is_some_and(|format| format.is_camera_raw());
    let source = source.to_path_buf();
    let out_ext = out_ext.to_string();
    let _permit = limiter.acquire().await;
    tokio::task::spawn_blocking(move || {
        let LoadedFrame {
            frame,
            baseline_ev,
            camera,
            camera_raw,
        } = load_frame(&source, raw, 0).map_err(|error| AppError::Unknown(error))?;
        let metered_ev = if camera_raw {
            auto_exposure_ev(&frame, camera.as_ref().map(|color| color.to_working))
        } else {
            None
        };
        let initial_ev = initial_exposure_ev(baseline_ev, metered_ev);
        let mut doc = document_with_initial_ev(raw, initial_ev, camera);
        if let Some(saved) = saved.as_ref() {
            let _ = apply_saved_document(&mut doc, saved);
        }
        let output = output_profile_for_doc(&doc).map_err(AppError::Unknown)?;
        bind_lut_for_photo(&source, &doc).map_err(AppError::Unknown)?;
        let dirty: HashSet<String> = doc.nodes.iter().map(|node| node.id.clone()).collect();
        let mut cache = HashMap::new();
        let cancel = CancelFlag::new();
        let rendered = render_cancellable(&doc, &frame, &mut cache, &dirty, &cancel);
        if output.is_hdr() {
            let Some(transfer) = output.hdr_transfer() else {
                unreachable!("is_hdr implies a transfer");
            };
            let codec = match out_ext.as_str() {
                "avif" => crate::backend::album::heif_hdr::HdrCodec::Av1,
                "heif" | "heic" => crate::backend::album::heif_hdr::HdrCodec::Hevc,
                _ => {
                    return Err(AppError::BadRequest(
                        "HDR export is only available as AVIF or HEIF".to_string(),
                    ));
                }
            };
            let output_frame = crate::grade::resize_frame_to_max_width(
                &crate::grade::bake_view_frame(&rendered.frame),
                max_width,
            );
            return crate::backend::album::heif_hdr::encode_hdr(
                output_frame.width,
                output_frame.height,
                output_frame.rgb(),
                transfer,
                output.reference_white_nits(),
                quality.clamp(1, 100) as u8,
                codec,
            )
            .map_err(AppError::Unknown);
        }
        let preview = bake_view(&rendered.preview, rendered.degrees, rendered.roi);
        encode_rgba(&preview, &out_ext, quality, max_width)
            .map_err(|error| AppError::Unknown(error))
    })
    .await
    .map_err(|error| AppError::Unknown(error.to_string()))?
}

fn encode_rgba(
    rgba: &Rgba,
    out_ext: &str,
    quality: u32,
    max_width: u32,
) -> Result<Vec<u8>, String> {
    let mut img = image::RgbaImage::from_raw(rgba.width, rgba.height, rgba.pixels.clone())
        .ok_or_else(|| "grade export produced an empty image".to_string())?;
    if max_width > 0 && img.width() > max_width {
        let scale = max_width as f32 / img.width() as f32;
        let height = ((img.height() as f32) * scale).round().max(1.0) as u32;
        img = image::imageops::resize(
            &img,
            max_width,
            height,
            image::imageops::FilterType::Triangle,
        );
    }
    let mut bytes = Vec::new();
    match out_ext {
        "jpg" | "jpeg" => {
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut bytes,
                quality.clamp(1, 100) as u8,
            );
            encoder
                .encode_image(&img)
                .map_err(|error| error.to_string())?;
        }
        "png" => {
            image::DynamicImage::ImageRgba8(img)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .map_err(|error| error.to_string())?;
        }
        "webp" => {
            image::DynamicImage::ImageRgba8(img)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::WebP,
                )
                .map_err(|error| error.to_string())?;
        }
        "avif" => {
            bytes = crate::backend::album::media::encode_avif(
                &image::DynamicImage::ImageRgba8(img),
                quality.clamp(1, 100) as u8,
            )?;
        }
        "heif" | "heic" => {
            bytes = crate::backend::album::media::encode_heif(
                &image::DynamicImage::ImageRgba8(img),
                quality.clamp(1, 100) as u8,
            )?;
        }
        "tiff" | "tif" => {
            image::DynamicImage::ImageRgba8(img)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Tiff,
                )
                .map_err(|error| error.to_string())?;
        }
        other => return Err(format!("unsupported grade export format {other}")),
    }
    Ok(bytes)
}

fn nodes_json(locale: &str, doc: &Document) -> Vec<Value> {
    doc.nodes
        .iter()
        .map(|node| node_json(locale, node))
        .collect()
}

fn node_json(locale: &str, node: &GradeNode) -> Value {
    json!({
        "id": node.id,
        "enabled": node.enabled,
        "always_on": node.always_on(),
        "title": tr(locale, title_key(&node.id)),
        "params": params_json(node),
        "defaults": default_params(node),
        "fields": fields(node)
            .iter()
            .map(|field| field_json(locale, field))
            .collect::<Vec<_>>(),
    })
}

/// The grade library only emits `grade.*` keys; numeric/unit displays (e.g.
/// `72px`) pass through untouched.
fn grade_text(locale: &str, text: &str) -> String {
    if text.starts_with("grade.") {
        tr(locale, text).to_string()
    } else {
        text.to_string()
    }
}

fn field_json(locale: &str, field: &FieldSpec) -> Value {
    let options = if field.kind == FieldKind::Choice {
        let labels: Vec<&str> = field
            .choices
            .split('|')
            .filter(|item| !item.is_empty())
            .collect();
        let wires: Vec<&str> = field
            .wires
            .split('|')
            .filter(|item| !item.is_empty())
            .collect();
        labels
            .into_iter()
            .zip(wires)
            .map(|(label, value)| json!({ "label": grade_text(locale, label), "value": value }))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    json!({
        "key": field.key,
        "label": grade_text(locale, &field.label),
        "kind": field.kind.as_str(),
        "value": field.value,
        "min": field.min,
        "max": field.max,
        "display": grade_text(locale, &field.display),
        "options": options,
    })
}

fn preview_image(
    rgba: &Rgba,
    frame: &Frame,
    profile: OutputProfile,
    quality: u8,
) -> Option<(Vec<u8>, &'static str)> {
    if profile.is_hdr() {
        let transfer = profile.hdr_transfer()?;
        let bytes = crate::backend::album::heif_hdr::encode_avif_hdr(
            frame.width,
            frame.height,
            frame.rgb(),
            transfer,
            profile.reference_white_nits(),
            quality.clamp(1, 100),
        )
        .ok()?;
        return Some((bytes, "image/avif"));
    }
    let image = image::RgbaImage::from_raw(rgba.width, rgba.height, rgba.pixels.clone())?;
    let dynamic = image::DynamicImage::ImageRgba8(image);
    // AVIF is the preferred preview container. If the local libheif build has
    // no AV1 encoder, keep the workspace usable with a JPEG fallback.
    if let Ok(bytes) =
        crate::backend::album::media::encode_avif(&dynamic, quality.clamp(1, 100) as u8)
    {
        return Some((bytes, "image/avif"));
    }
    let rgb = dynamic.to_rgb8();
    let mut bytes = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality.clamp(1, 100) as u8);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    Some((bytes, "image/jpeg"))
}

pub async fn api_grade_preview_image(
    locale: RequestLocale,
    token: Token,
    AxumPath((rev, generation, kind)): AxumPath<(u64, u64, String)>,
) -> Result<Response<Body>, AppError> {
    let session = lock_session(&token.0, rev)
        .map_err(|_| AppError::NotFound(tr(locale.as_str(), "error.grade_preview_not_found")))?;
    let image = {
        let guard = session.lock().unwrap_or_else(|err| err.into_inner());
        guard
            .preview_images
            .get(&format!("{generation}:{kind}"))
            .cloned()
    };
    let Some(image) = image else {
        return Err(AppError::NotFound(tr(
            locale.as_str(),
            "error.grade_preview_not_found",
        )));
    };
    let mut response = Response::new(Body::from(image.bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(image.content_type),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

#[derive(Debug, Deserialize)]
pub struct CloseBody {
    rev: u64,
}

pub async fn api_grade_close(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(body): Json<CloseBody>,
) -> Result<Json<Value>, AppError> {
    let token = ctx.token.0.clone();
    let mut sessions = SESSIONS.lock().unwrap_or_else(|err| err.into_inner());
    let Some(session) = sessions.get(&body.rev).cloned() else {
        return Ok(create_response(
            true,
            &tr(ctx.locale.as_str(), "response.ok"),
            0,
            None,
        ));
    };
    {
        let guard = session.lock().unwrap_or_else(|err| err.into_inner());
        if guard.token != token {
            return Err(AppError::NotFound(tr(
                ctx.locale.as_str(),
                "error.grade_preview_not_found",
            )));
        }
    }
    sessions.remove(&body.rev);
    drop(sessions);
    let task = session
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .remote_task
        .take();
    if let Some(task) = task {
        let hub = Arc::clone(&cfg.executors);
        tokio::spawn(async move {
            hub.cancel(task).await;
        });
    }
    Ok(create_response(
        true,
        &tr(ctx.locale.as_str(), "response.ok"),
        0,
        None,
    ))
}

async fn resolve_source(
    locale: &RequestLocale,
    token: &Token,
    cfg: &AppState,
    path: &str,
    owner: Option<&str>,
) -> Result<std::path::PathBuf, AppError> {
    let Some((username, root)) = cfg.get_session_and_root(token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    let root = resolve_photo_owner_root(cfg, &username, root, owner, path, locale.as_str()).await?;
    let full = into_host_path_safely(root.as_path(), path)?;
    if !full.is_file() {
        return Err(AppError::NotFound(tr(
            locale.as_str(),
            "error.resource_not_found",
        )));
    }
    if !is_image_path(full.as_path()) {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.not_previewable_image",
        )));
    }
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::{RenderKind, grade_sidecar, initial_exposure_ev, interrupts};

    #[test]
    fn a_camera_baseline_holds_when_metering_is_missing() {
        assert_eq!(initial_exposure_ev(Some(0.4), None), Some(0.4));
    }

    #[test]
    fn metering_stays_within_one_stop_of_the_camera_baseline() {
        assert_eq!(initial_exposure_ev(Some(0.4), Some(3.0)), Some(1.4));
        assert_eq!(initial_exposure_ev(Some(0.4), Some(-3.0)), Some(-0.6));
        assert_eq!(initial_exposure_ev(Some(0.4), Some(0.9)), Some(0.9));
    }

    #[test]
    fn metering_alone_is_used_without_a_camera_baseline() {
        assert_eq!(initial_exposure_ev(None, Some(-1.2)), Some(-1.2));
    }

    #[test]
    fn no_baseline_and_no_metering_leaves_no_initial_ev() {
        assert_eq!(initial_exposure_ev(None, None), None);
    }

    #[test]
    fn a_dng_zero_baseline_is_not_treated_as_missing() {
        assert_eq!(initial_exposure_ev(Some(0.0), Some(0.4)), Some(0.4));
        assert_eq!(initial_exposure_ev(Some(0.0), None), Some(0.0));
    }
    #[test]
    fn full_render_spares_only_the_small_preview() {
        assert!(!interrupts(RenderKind::Preview, RenderKind::Full));
        assert!(interrupts(RenderKind::Incremental, RenderKind::Full));
        assert!(interrupts(RenderKind::Preview, RenderKind::Incremental));
        assert!(interrupts(RenderKind::Incremental, RenderKind::Incremental));
        assert!(interrupts(RenderKind::Full, RenderKind::Incremental));
        assert!(!interrupts(RenderKind::Full, RenderKind::Preview));
        assert!(interrupts(RenderKind::Preview, RenderKind::Preview));
        assert!(interrupts(RenderKind::Full, RenderKind::Full));
    }

    #[test]
    fn grade_sidecar_keeps_the_original_name() {
        let photo = std::path::Path::new("/library/albums/trips/IMG_1.RAF");
        let sidecar = grade_sidecar(photo).unwrap();
        assert_eq!(
            sidecar.file_name().and_then(|name| name.to_str()),
            Some("IMG_1.RAF.lumeno.json")
        );
        assert_eq!(sidecar.parent(), photo.parent());
    }
}

fn grade_error(locale: &str, error: String) -> AppError {
    let (reason, key) = match error.as_str() {
        "not-open" => ("not-open", "error.grade_not_open"),
        "stale" => ("stale", "error.grade_stale"),
        "profile-invalid" => ("profile-invalid", "error.grade_profile_invalid"),
        "profile-not-camera" => ("profile-not-camera", "error.grade_profile_not_camera"),
        "always-on" => ("always-on", "error.grade_always_on"),
        other => return AppError::BadRequest(other.to_string()),
    };
    AppError::GradeRejected {
        message: tr(locale, key),
        reason,
    }
}

#[cfg(test)]
mod locale_tests {
    use crate::backend::i18n::tr;
    use crate::grade::{
        CameraColor, FieldKind, default_document, document_with_camera, fields, title_key,
    };

    /// The grade library only emits `grade.*` keys; every one of them must exist
    /// in the locale files, or the UI shows the raw key.
    #[test]
    fn every_grade_key_the_library_emits_is_translated() {
        let camera = CameraColor {
            name: "Test Camera".to_string(),
            to_working: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        };
        let documents = [
            default_document(false),
            default_document(true),
            document_with_camera(true, 0.0, Some(camera)),
        ];

        let mut keys = Vec::new();
        for doc in &documents {
            for node in &doc.nodes {
                keys.push(title_key(&node.id).to_string());
                for field in fields(node) {
                    keys.push(field.label.clone());
                    if field.display.starts_with("grade.") {
                        keys.push(field.display.clone());
                    }
                    if field.kind == FieldKind::Choice {
                        keys.extend(
                            field
                                .choices
                                .split('|')
                                .filter(|item| !item.is_empty())
                                .map(str::to_string),
                        );
                    }
                }
            }
        }
        keys.push(title_key("no-such-node").to_string());

        // Symbols are data, not copy: they read the same in both languages.
        const NEUTRAL_LABELS: &[&str] = &["X", "Y", "R", "G", "B", "Omega", "Epsilon"];
        for key in &keys {
            if NEUTRAL_LABELS.contains(&key.as_str()) {
                continue;
            }
            assert!(key.starts_with("grade."), "not a grade key: {key}");
            assert_ne!(
                tr("en", key),
                format!("en.{key}"),
                "missing English translation for {key}"
            );
            assert_ne!(
                tr("zh", key),
                format!("zh.{key}"),
                "missing Chinese translation for {key}"
            );
        }
    }
}
