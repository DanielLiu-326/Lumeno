use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

use crate::executor::hub::ExecutorHub;
use crate::executor::protocol::{
    ExecutorView, PairRequest, PairStatus, PollRequest, PriorityUpdate, ProgressRequest,
    RemoveRequest, RenameRequest, RunnerKind, TrustRequest,
};

use super::common::{AppError, AppState, Ctx, create_response};

const RESULT_LIMIT: usize = 1024 * 1024 * 1024;

fn peer_ip(headers: &HeaderMap) -> String {
    for name in ["x-forwarded-for", "x-real-ip"] {
        if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
            let first = value.split(',').next().unwrap_or("").trim();
            if !first.is_empty() {
                return first.to_string();
            }
        }
    }
    String::new()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn hub(cfg: &AppState) -> &Arc<ExecutorHub> {
    &cfg.executors
}

#[derive(Deserialize)]
pub struct PairStatusQuery {
    code: String,
    kind: RunnerKind,
}

#[derive(Deserialize)]
pub struct RunnerQuery {
    fingerprint: String,
}

pub async fn api_executor_pair(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<PairRequest>,
) -> Result<Json<PairStatus>, AppError> {
    hub(&cfg)
        .pair(request, &peer_ip(&headers))
        .await
        .map(Json)
        .map_err(AppError::BadRequest)
}

pub async fn api_executor_pair_status(
    Extension(cfg): Extension<Arc<AppState>>,
    Path(fingerprint): Path<String>,
    Query(query): Query<PairStatusQuery>,
) -> Result<Json<PairStatus>, AppError> {
    hub(&cfg)
        .pair_status(&fingerprint, query.kind, &query.code)
        .await
        .map(Json)
        .map_err(AppError::BadRequest)
}

pub async fn api_executor_poll(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<PollRequest>,
) -> Result<Response, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    let assignment = hub(&cfg)
        .poll(
            &request.fingerprint,
            token,
            &request,
            std::time::Duration::from_secs(25),
        )
        .await
        .map_err(|_| AppError::unauthorized("en"))?;
    match assignment {
        Some(assignment) => Ok(Json(assignment).into_response()),
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

pub async fn api_executor_heartbeat(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Json(request): Json<ProgressRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    hub(&cfg)
        .heartbeat(&request.fingerprint, token, id)
        .await
        .map_err(AppError::BadRequest)?;
    Ok(create_response(true, "", 0, None))
}

pub async fn api_executor_task_input(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<RunnerQuery>,
) -> Result<Response, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    let path = hub(&cfg)
        .task_input(&query.fingerprint, token, id)
        .await
        .map_err(AppError::BadRequest)?;
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| AppError::Unknown(format!("open executor input: {error}")))?;
    let len = file
        .metadata()
        .await
        .map_err(|error| AppError::Unknown(format!("stat executor input: {error}")))?
        .len();
    let mut response = Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(file)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        header::HeaderValue::from_str(&len.to_string())
            .map_err(|error| AppError::Unknown(error.to_string()))?,
    );
    Ok(response)
}

pub async fn api_executor_task_lut(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, lut)): Path<(uuid::Uuid, String)>,
    Query(query): Query<RunnerQuery>,
) -> Result<Response, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    let root = hub(&cfg)
        .task_lut(&query.fingerprint, token, id, &lut)
        .await
        .map_err(|_| AppError::unauthorized("en"))?;
    let bytes = crate::grade::read_grade_lut(&root, &lut)
        .map_err(|_| AppError::NotFound("LUT not found".to_string()))?;
    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

pub async fn api_executor_cancel(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<RunnerQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    let cancelled = hub(&cfg)
        .is_cancelled(&query.fingerprint, token, id)
        .await
        .map_err(|_| AppError::unauthorized("en"))?;
    Ok(Json(serde_json::json!({ "cancel": cancelled })))
}

pub async fn api_executor_result(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<RunnerQuery>,
    body: Body,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    let bytes = to_bytes(body, RESULT_LIMIT)
        .await
        .map_err(|error| AppError::BadRequest(error.to_string()))?;
    hub(&cfg)
        .complete(&query.fingerprint, token, id, bytes.to_vec())
        .await
        .map_err(AppError::BadRequest)?;
    Ok(create_response(true, "", 0, None))
}

pub async fn api_executor_fail(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<RunnerQuery>,
    Json(request): Json<ProgressRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    hub(&cfg)
        .fail(&query.fingerprint, token, id, request.message)
        .await
        .map_err(AppError::BadRequest)?;
    Ok(create_response(true, "", 0, None))
}

pub async fn api_executor_progress(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(_id): Path<uuid::Uuid>,
    Json(request): Json<ProgressRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    let _ = hub(&cfg)
        .authorize(&request.fingerprint, token)
        .await
        .map_err(|_| AppError::unauthorized("en"))?;
    Ok(create_response(true, "", 0, None))
}

pub async fn api_executor_hello(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<PollRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    hub(&cfg)
        .authorize(&request.fingerprint, token)
        .await
        .map_err(|_| AppError::unauthorized("en"))?;
    Ok(create_response(true, "", 0, None))
}

fn model_file_names(root: &std::path::Path) -> Result<std::collections::BTreeSet<String>, String> {
    let raw = std::fs::read_to_string(root.join("manifest.json"))
        .map_err(|error| format!("read model manifest: {error}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| format!("parse model manifest: {error}"))?;
    let mut files = std::collections::BTreeSet::new();
    files.insert("manifest.json".to_string());
    let path = |value: &serde_json::Value| {
        value.as_str().map(str::to_string).filter(|name| {
            !name.is_empty()
                && !name.contains('/')
                && !name.contains('\\')
                && !name.contains("..")
                && name != "manifest.json"
        })
    };
    for part in ["image_text", "face_detector", "face_embedder"] {
        if let Some(name) = value
            .get(part)
            .and_then(|part| part.get("file"))
            .and_then(path)
        {
            files.insert(name);
        }
    }
    if let Some(name) = value
        .get("tokenizer")
        .and_then(|part| part.get("file"))
        .and_then(path)
    {
        files.insert(name);
    }
    if let Some(name) = value
        .get("image_text")
        .and_then(|part| part.get("extras"))
        .and_then(|extras| extras.get("text_file"))
        .and_then(path)
    {
        files.insert(name);
    }
    Ok(files)
}

pub async fn api_executor_model_manifest(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<RunnerQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    hub(&cfg)
        .authorize(&query.fingerprint, token)
        .await
        .map_err(|_| AppError::unauthorized("en"))?;
    let path = cfg.ai_service.models_root().join("manifest.json");
    let raw = tokio::fs::read_to_string(&path)
        .await
        .map_err(|_| AppError::NotFound("model manifest not found".to_string()))?;
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| AppError::Unknown(error.to_string()))?;
    Ok(Json(value))
}

pub async fn api_executor_model_file(
    Extension(cfg): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<RunnerQuery>,
) -> Result<Response, AppError> {
    let token = bearer(&headers).ok_or_else(|| AppError::unauthorized("en"))?;
    hub(&cfg)
        .authorize(&query.fingerprint, token)
        .await
        .map_err(|_| AppError::unauthorized("en"))?;
    let root = cfg.ai_service.models_root();
    let allowed = model_file_names(root).map_err(AppError::Unknown)?;
    if !allowed.contains(&name) {
        return Err(AppError::NotFound("model file not found".to_string()));
    }
    let path = root.join(&name);
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| AppError::NotFound("model file not found".to_string()))?;
    let len = file
        .metadata()
        .await
        .map_err(|error| AppError::Unknown(error.to_string()))?
        .len();
    let mut response = Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(file)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        header::HeaderValue::from_str(&len.to_string())
            .map_err(|error| AppError::Unknown(error.to_string()))?,
    );
    Ok(response)
}

pub async fn api_admin_executors(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, AppError> {
    ctx.session
        .require_admin(&ctx.locale, "error.admin_only_settings")?;
    let runners: Vec<ExecutorView> = hub(&cfg).list().await;
    let local_grade = hub(&cfg)
        .local_priority(crate::executor::protocol::RunnerKind::Grade)
        .await;
    let local_ai = hub(&cfg)
        .local_priority(crate::executor::protocol::RunnerKind::Ai)
        .await;
    Ok(ctx.ok(
        "response.success",
        Some(json!({
            "runners": runners,
            "local": { "grade": local_grade, "ai": local_ai },
        })),
    ))
}

pub async fn api_admin_executor_trust(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(request): Json<TrustRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    ctx.session
        .require_admin(&ctx.locale, "error.admin_only_settings")?;
    hub(&cfg)
        .trust(&request.fingerprint)
        .await
        .map_err(AppError::BadRequest)?;
    Ok(create_response(true, "", 0, None))
}

pub async fn api_admin_executor_rename(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(request): Json<RenameRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    ctx.session
        .require_admin(&ctx.locale, "error.admin_only_settings")?;
    hub(&cfg)
        .rename(&request.fingerprint, &request.name)
        .await
        .map_err(AppError::BadRequest)?;
    Ok(create_response(true, "", 0, None))
}

pub async fn api_admin_executor_remove(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(request): Json<RemoveRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    ctx.session
        .require_admin(&ctx.locale, "error.admin_only_settings")?;
    hub(&cfg)
        .remove(&request.fingerprint)
        .await
        .map_err(AppError::BadRequest)?;
    Ok(create_response(true, "", 0, None))
}

pub async fn api_admin_executor_priorities(
    ctx: Ctx,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(update): Json<PriorityUpdate>,
) -> Result<Json<serde_json::Value>, AppError> {
    ctx.session
        .require_admin(&ctx.locale, "error.admin_only_settings")?;
    hub(&cfg)
        .update_priorities(update)
        .await
        .map_err(AppError::BadRequest)?;
    Ok(create_response(true, "", 0, None))
}
