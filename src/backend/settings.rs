use axum::extract::ConnectInfo;
use axum::extract::Multipart;
use axum::http::header;
use axum::response::IntoResponse;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::accent::normalize_accent;
use super::album::helpers::{
    albums_root, is_user_visible_album_dir, read_album_meta, sanitize_album_name, write_album_meta,
};
use super::auth::Role;
use super::common::{AppError, AppState, RateLimiter, Token, create_response};
use super::constants::{USER_AVATAR_SIZE, USER_WALLPAPER_MAX_EDGE};
use super::i18n::{RequestLocale, SUPPORTED_LOCALES, normalize_locale, tr, trf};
use super::wallpaper::{
    WallpaperPrefs, WallpaperSource, is_safe_wallpaper_filename, wallpaper_filename_owner,
};

pub struct SettingsChange {
    pub changed_keys: Vec<String>,
    pub settings: Value,
}

pub type SettingsChangeHandler = dyn Fn(&SettingsChange) + Send + Sync;

pub struct SettingsManager {
    settings: Mutex<Value>,
    persist_path: PathBuf,
    change_handlers: StdMutex<Vec<Arc<SettingsChangeHandler>>>,
}

impl SettingsManager {
    pub fn new(persist_path: PathBuf) -> Self {
        let settings = if persist_path.exists() {
            std::fs::read_to_string(&persist_path)
                .ok()
                .and_then(|data| serde_json::from_str::<Value>(&data).ok())
                .unwrap_or_else(|| json!({}))
        } else {
            json!({})
        };
        Self {
            settings: Mutex::new(settings),
            persist_path,
            change_handlers: StdMutex::new(Vec::new()),
        }
    }

    pub fn register_change_handler<F>(&self, handler: F)
    where
        F: Fn(&SettingsChange) + Send + Sync + 'static,
    {
        self.change_handlers.lock().unwrap().push(Arc::new(handler));
    }

    pub async fn get_all(&self) -> Value {
        self.settings.lock().await.clone()
    }

    pub async fn set_value(&self, key: &str, value: Value) {
        let mut locked = self.settings.lock().await;
        let mut changed = false;
        if let Some(obj) = locked.as_object_mut() {
            changed = obj.get(key) != Some(&value);
            obj.insert(key.to_owned(), value);
        }
        self.save_to_disk(&locked);
        let settings = locked.clone();
        drop(locked);
        if changed {
            self.notify_change(vec![key.to_owned()], settings);
        }
    }

    pub async fn set_many(&self, updates: Value) {
        let mut locked = self.settings.lock().await;
        let mut changed_keys = Vec::new();
        if let (Some(target), Some(source)) = (locked.as_object_mut(), updates.as_object()) {
            for (k, v) in source {
                if target.get(k) != Some(v) {
                    changed_keys.push(k.clone());
                }
                target.insert(k.clone(), v.clone());
            }
        }
        self.save_to_disk(&locked);
        let settings = locked.clone();
        drop(locked);
        if !changed_keys.is_empty() {
            self.notify_change(changed_keys, settings);
        }
    }

    fn notify_change(&self, changed_keys: Vec<String>, settings: Value) {
        let handlers = self.change_handlers.lock().unwrap().clone();
        let change = SettingsChange {
            changed_keys,
            settings,
        };
        for handler in handlers {
            handler(&change);
        }
    }

    // ── Typed getters ────────────────────────────────────────────────────────

    /// Album / file-list page size when the client omits `limit` (default 100).
    pub async fn photos_per_page(&self) -> u32 {
        Self::photos_per_page_from(&*self.settings.lock().await)
    }

    pub fn photos_per_page_from(settings: &Value) -> u32 {
        settings
            .get("photos_per_page")
            .and_then(|v| v.as_u64())
            .map(|n| {
                (n as u32).clamp(
                    super::constants::PHOTOS_PER_PAGE_MIN,
                    super::constants::PHOTOS_PER_PAGE_MAX,
                )
            })
            .unwrap_or(super::constants::DEFAULT_PHOTOS_PER_PAGE)
    }

    /// Days after which cache files are deleted. 0 = GC disabled (default).
    pub async fn cache_retention_days(&self) -> u64 {
        self.settings
            .lock()
            .await
            .get("cache_retention_days")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    }

    pub fn thumbnail_concurrency_from(settings: &Value) -> usize {
        settings
            .get("thumbnail_concurrency")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).max(1).min(32))
            .unwrap_or(3)
    }

    pub fn thumbnail_format_from(settings: &Value) -> String {
        let value = settings
            .get("thumbnail_format")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or("avif");
        match value {
            "avif" | "jpeg" | "webp" => value.to_string(),
            _ => "avif".to_string(),
        }
    }

    pub async fn thumbnail_format(&self) -> String {
        Self::thumbnail_format_from(&*self.settings.lock().await)
    }

    pub fn thumbnail_quality_from(settings: &Value) -> u8 {
        settings
            .get("thumbnail_quality")
            .and_then(|v| v.as_u64())
            .map(|n| (n as u8).clamp(1, 100))
            .unwrap_or(85)
    }

    pub async fn thumbnail_quality(&self) -> u8 {
        Self::thumbnail_quality_from(&*self.settings.lock().await)
    }

    /// Quality used when a full-size (size=0) image has to be re-encoded.
    /// Ordinary originals are streamed untouched and do not use this value.
    pub fn original_preview_quality_from(settings: &Value) -> u8 {
        settings
            .get("original_preview_quality")
            .and_then(|v| v.as_u64())
            .map(|n| (n as u8).clamp(1, 100))
            .unwrap_or(98)
    }

    pub async fn original_preview_quality(&self) -> u8 {
        Self::original_preview_quality_from(&*self.settings.lock().await)
    }

    pub fn darktable_concurrency_from(settings: &Value) -> usize {
        settings
            .get("darktable_concurrency")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).max(1).min(32))
            .unwrap_or(1)
    }

    pub async fn ai_enabled(&self) -> bool {
        self.settings
            .lock()
            .await
            .get("ai_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub async fn ai_provider(&self) -> String {
        Self::ai_provider_from(&*self.settings.lock().await)
    }

    pub fn ai_provider_from(settings: &Value) -> String {
        match settings
            .get("ai_provider")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or("local")
        {
            "remote" => "remote".to_string(),
            _ => "local".to_string(),
        }
    }

    pub async fn ai_batch_size(&self) -> usize {
        Self::ai_batch_size_from(&*self.settings.lock().await)
    }

    pub fn ai_batch_size_from(settings: &Value) -> usize {
        settings
            .get("ai_batch_size")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, 256))
            .unwrap_or(64)
    }

    /// Default AI CPU worker threads: available logical cores minus one (at least 1).
    pub fn default_ai_cpu_threads() -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .saturating_sub(1)
            .max(1)
    }

    pub async fn ai_cpu_threads(&self) -> usize {
        Self::ai_cpu_threads_from(&*self.settings.lock().await)
    }

    pub fn ai_cpu_threads_from(settings: &Value) -> usize {
        settings
            .get("ai_cpu_threads")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, 64))
            .unwrap_or_else(Self::default_ai_cpu_threads)
    }

    pub async fn ai_similarity_threshold(&self) -> f32 {
        Self::ai_similarity_threshold_from(&*self.settings.lock().await)
    }

    pub fn ai_similarity_threshold_from(settings: &Value) -> f32 {
        settings
            .get("ai_similarity_threshold")
            .and_then(|v| v.as_f64())
            .map(|n| (n as f32).clamp(0.0, 1.0))
            .unwrap_or(0.35)
    }

    pub async fn ai_remote_url(&self) -> Option<String> {
        Self::remote_ai_url_from(self, &*self.settings.lock().await)
    }

    pub fn ai_concurrency_from(settings: &Value) -> usize {
        settings
            .get("ai_concurrency")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).max(1).min(16))
            .unwrap_or(1)
    }

    pub fn remote_ai_url_from(&self, settings: &Value) -> Option<String> {
        settings
            .get("ai_remote_url")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    }

    pub async fn background_thumbnail_generation(&self) -> bool {
        Self::background_thumbnail_generation_from(&*self.settings.lock().await)
    }

    pub fn background_thumbnail_generation_from(settings: &Value) -> bool {
        settings
            .get("thumbnail_generation_mode")
            .and_then(|value| value.as_str())
            == Some("background")
    }

    pub async fn thumbnail_scan_interval(&self) -> std::time::Duration {
        Self::thumbnail_scan_interval_from(&*self.settings.lock().await)
    }

    pub fn thumbnail_scan_interval_from(settings: &Value) -> std::time::Duration {
        let hours = match settings
            .get("thumbnail_scan_interval")
            .and_then(|value| value.as_str())
        {
            Some("12h") => 12,
            Some("3d") => 3 * 24,
            Some("7d") => 7 * 24,
            _ => 24,
        };
        std::time::Duration::from_secs(hours * 60 * 60)
    }

    /// Whether public user registration is allowed (default false).
    pub async fn allow_registration(&self) -> bool {
        self.settings
            .lock()
            .await
            .get("allow_registration")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    fn public_view(settings: &Value) -> Value {
        json!({
            "photos_per_page": Self::photos_per_page_from(settings),
            "allow_registration": settings
                .get("allow_registration")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        })
    }

    /// Caller holds the settings lock: snapshot order and write order match, so a
    /// straggling write cannot resurrect an older settings file.
    fn save_to_disk(&self, settings: &Value) {
        match serde_json::to_vec_pretty(settings) {
            Ok(data) => {
                if let Err(error) =
                    crate::backend::common::write_file_atomic(&self.persist_path, &data)
                {
                    eprintln!("failed to persist settings: {error}");
                }
            }
            // Never replace a good file with an empty one.
            Err(error) => eprintln!("failed to serialize settings: {error}"),
        }
    }

    pub fn clamp_ai_settings(settings: &mut Value) {
        let Some(obj) = settings.as_object_mut() else {
            return;
        };
        if let Some(value) = obj.get_mut("ai_concurrency") {
            if let Some(n) = value.as_u64() {
                *value = json!((n as usize).clamp(1, 16));
            }
        }
        if let Some(value) = obj.get_mut("ai_batch_size") {
            if let Some(n) = value.as_u64() {
                *value = json!((n as usize).clamp(1, 256));
            }
        }
        if let Some(value) = obj.get_mut("ai_cpu_threads") {
            if let Some(n) = value.as_u64() {
                *value = json!((n as usize).clamp(1, 64));
            }
        }
        if let Some(value) = obj.get_mut("ai_similarity_threshold") {
            if let Some(n) = value.as_f64() {
                *value = json!((n as f32).clamp(0.0, 1.0));
            }
        }
        if let Some(value) = obj.get_mut("ai_provider") {
            if let Some(raw) = value.as_str() {
                *value = json!(match raw.trim().to_ascii_lowercase().as_str() {
                    "remote" => "remote",
                    _ => "local",
                });
            }
        }
        if let Some(value) = obj.get_mut("ai_remote_url") {
            if let Some(raw) = value.as_str() {
                *value = json!(raw.trim());
            }
        }
        if let Some(value) = obj.get_mut("photos_per_page") {
            if let Some(n) = value.as_u64() {
                *value = json!((n as u32).clamp(
                    super::constants::PHOTOS_PER_PAGE_MIN,
                    super::constants::PHOTOS_PER_PAGE_MAX,
                ));
            }
        }
        if let Some(value) = obj.get_mut("ai_fallback_interim") {
            if let Some(flag) = value.as_bool() {
                *value = json!(flag);
            } else {
                *value = json!(false);
            }
        }
    }
}

// ── API: Get settings ────────────────────────────────────────────────────────

pub async fn api_settings_get(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
) -> Result<Json<Value>, AppError> {
    let Some(session) = cfg.get_session_info(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    let settings = cfg.settings_manager.get_all().await;
    let body = if session.role == Role::Admin {
        settings
    } else {
        SettingsManager::public_view(&settings)
    };
    let message = tr(locale.as_str(), "response.ok");
    Ok(create_response(true, &message, 0, Some(body)))
}

// ── API: Update settings (admin only) ────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct UpdateSettingsPayload {
    settings: Value,
}

pub async fn api_settings_update(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(payload): Json<UpdateSettingsPayload>,
) -> Result<Json<Value>, AppError> {
    let _session = cfg
        .require_admin(&token, locale.as_str(), "error.admin_only_settings")
        .await?;
    let mut settings = payload.settings;
    SettingsManager::clamp_ai_settings(&mut settings);
    if let Err(error) = super::ai::validate_ai_settings_update(&settings) {
        return Err(AppError::BadRequest(trf(
            locale.as_str(),
            "error.bad_request",
            &[("value", error)],
        )));
    }
    cfg.settings_manager.set_many(settings).await;
    let settings = cfg.settings_manager.get_all().await;
    let message = tr(locale.as_str(), "response.settings_saved");
    Ok(create_response(true, &message, 0, Some(settings)))
}

pub async fn api_thumbnail_scan_now(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
) -> Result<Json<Value>, AppError> {
    let _session = cfg
        .require_admin(&token, locale.as_str(), "error.admin_only_settings")
        .await?;
    super::album::queue_background_thumbnail_tasks(&cfg).await;
    Ok(create_response(
        true,
        &tr(locale.as_str(), "response.thumbnail_scan_started"),
        0,
        None,
    ))
}

#[derive(Debug, Deserialize)]
pub struct UpdatePreferencesPayload {
    locale: String,
    #[serde(default)]
    wallpaper: Option<WallpaperPrefs>,
    #[serde(default)]
    accent: Option<String>,
    #[serde(default)]
    video_encode_order: Option<Vec<String>>,
}

pub async fn api_preferences_get(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
) -> Result<Json<Value>, AppError> {
    let Some(username) = cfg.get_username(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    let user_locale = cfg.user_manager.get_locale(&username).await;
    let wallpaper = cfg.user_manager.get_wallpaper(&username).await;
    let accent = cfg.user_manager.get_accent(&username).await;
    let video_encode_order = cfg.user_manager.get_video_encode_order(&username).await;
    let message = tr(&user_locale, "response.ok");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({
            "locale": user_locale,
            "wallpaper": wallpaper,
            "accent": accent,
            "video_encode_order": video_encode_order,
            "supported_locales": SUPPORTED_LOCALES,
        })),
    ))
}

pub async fn api_preferences_update(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(payload): Json<UpdatePreferencesPayload>,
) -> Result<Json<Value>, AppError> {
    let Some(username) = cfg.get_username(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    let next_locale = normalize_locale(&payload.locale);
    if !cfg.user_manager.set_locale(&username, &next_locale).await {
        return Err(AppError::unauthorized(locale.as_str()));
    }
    let wallpaper = if let Some(next) = payload.wallpaper {
        let previous = cfg.user_manager.get_wallpaper(&username).await;
        let next = next.normalize();
        if !cfg
            .user_manager
            .set_wallpaper(&username, next.clone())
            .await
        {
            return Err(AppError::unauthorized(locale.as_str()));
        }
        delete_unused_wallpaper_files(&cfg, &previous, &next).await;
        next
    } else {
        cfg.user_manager.get_wallpaper(&username).await
    };
    let accent = if let Some(next) = payload.accent {
        let next = normalize_accent(&next);
        if !cfg.user_manager.set_accent(&username, &next).await {
            return Err(AppError::unauthorized(locale.as_str()));
        }
        next
    } else {
        cfg.user_manager.get_accent(&username).await
    };
    let video_encode_order = if let Some(next) = payload.video_encode_order {
        if !cfg
            .user_manager
            .set_video_encode_order(&username, &next)
            .await
        {
            return Err(AppError::unauthorized(locale.as_str()));
        }
        cfg.user_manager.get_video_encode_order(&username).await
    } else {
        cfg.user_manager.get_video_encode_order(&username).await
    };
    let message = tr(&next_locale, "response.preferences_saved");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({
            "locale": next_locale,
            "wallpaper": wallpaper,
            "accent": accent,
            "video_encode_order": video_encode_order,
            "supported_locales": SUPPORTED_LOCALES,
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct UpdatePasswordPayload {
    current_password: String,
    new_password: String,
}

pub async fn api_password_update(
    locale: RequestLocale,
    token: Token,
    headers: axum::http::HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(rate_limiter): Extension<RateLimiter>,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(payload): Json<UpdatePasswordPayload>,
) -> Result<Json<Value>, AppError> {
    let Some(username) = cfg.get_username(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    let client_ip = RateLimiter::client_ip(&headers, addr, cfg.trust_proxy_headers);
    rate_limiter
        .check_for_key(client_ip, &format!("password:{username}"), locale.as_str())
        .await?;
    let result = update_password_inner(&locale, &token, &cfg, &payload).await;
    if result.is_err() {
        rate_limiter
            .record_failure_for(client_ip, &format!("password:{username}"))
            .await;
    }
    result
}

async fn update_password_inner(
    locale: &RequestLocale,
    token: &Token,
    cfg: &Arc<AppState>,
    payload: &UpdatePasswordPayload,
) -> Result<Json<Value>, AppError> {
    let Some(username) = cfg.get_username(token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };

    if !super::auth::password_is_acceptable(&payload.new_password) {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.password_too_short",
        )));
    }
    let current_password = cfg.prehash_passphrase(&payload.current_password);
    let new_password = cfg.prehash_passphrase(&payload.new_password);

    cfg.user_manager
        .update_passphrase(&username, &current_password, &new_password, locale.as_str())
        .await?;
    cfg.session_manager
        .remove_other_sessions_for_user(&username, token.0.as_str())
        .await;

    let message = tr(locale.as_str(), "response.password_updated");
    Ok(create_response(true, &message, 0, None))
}

#[derive(Debug, Deserialize)]
pub struct UpdateMemberPayload {
    username: String,
    #[serde(default)]
    role: Option<Role>,
    #[serde(default)]
    locale: Option<String>,
}

pub async fn api_admin_users_get(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
) -> Result<Json<Value>, AppError> {
    let session = cfg
        .require_admin(
            &token,
            locale.as_str(),
            "error.admin_only_member_management",
        )
        .await?;

    let users = cfg.user_manager.list_users().await;
    let message = tr(locale.as_str(), "response.ok");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({ "users": users })),
    ))
}

pub async fn api_admin_users_update(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(payload): Json<UpdateMemberPayload>,
) -> Result<Json<Value>, AppError> {
    let session = cfg
        .require_admin(
            &token,
            locale.as_str(),
            "error.admin_only_member_management",
        )
        .await?;

    let target_username = payload.username.trim().to_owned();
    if !cfg.user_manager.user_exists(&target_username).await {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.member_not_found",
            &[("username", target_username.clone())],
        )));
    }

    if target_username == session.username
        && matches!(payload.role, Some(role) if role != Role::Admin)
    {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.cannot_change_own_role",
        )));
    }

    if matches!(payload.role, Some(Role::User))
        && cfg.user_manager.get_role(&target_username).await == Role::Admin
        && cfg.user_manager.admin_count().await <= 1
    {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.cannot_remove_last_admin",
        )));
    }

    let previous_role = cfg.user_manager.get_role(&target_username).await;
    let next_locale = payload.locale.as_deref().map(normalize_locale);
    let updated_user = cfg
        .user_manager
        .update_user(&target_username, payload.role, next_locale.as_deref())
        .await
        .ok_or_else(|| {
            AppError::NotFound(trf(
                locale.as_str(),
                "error.member_not_found",
                &[("username", target_username.clone())],
            ))
        })?;

    if payload.role.is_some() && updated_user.role != previous_role {
        cfg.session_manager
            .remove_sessions_for_user(&target_username)
            .await;
    }

    let message = tr(locale.as_str(), "response.member_updated");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({ "user": updated_user })),
    ))
}

// ── API: Delete member (admin only) ──────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct DeleteMemberPayload {
    username: String,
}

pub async fn api_admin_users_delete(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(payload): Json<DeleteMemberPayload>,
) -> Result<Json<Value>, AppError> {
    let session = cfg
        .require_admin(
            &token,
            locale.as_str(),
            "error.admin_only_member_management",
        )
        .await?;

    let target = payload.username.trim().to_owned();
    if target == session.username {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.cannot_delete_self",
        )));
    }
    if !cfg.user_manager.user_exists(&target).await {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.member_not_found",
            &[("username", target.clone())],
        )));
    }
    if cfg.user_manager.get_role(&target).await == Role::Admin
        && cfg.user_manager.admin_count().await <= 1
    {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.cannot_remove_last_admin",
        )));
    }

    // Fetch avatar and wallpaper before deleting user
    let avatar = cfg.user_manager.get_avatar(&target).await;
    let wallpaper = cfg.user_manager.get_wallpaper(&target).await;

    // Revoke every reference before the account disappears. Quarantine keeps
    // the originals recoverable by an operator but outside the user namespace.
    remove_album_shares_for_user(&cfg, &target).await?;
    remove_webdav_shares_for_user(&cfg, &target).await?;
    quarantine_user_data(&cfg, &target).await?;

    cfg.user_manager.delete_user(&target).await;
    cfg.session_manager.remove_sessions_for_user(&target).await;

    if let Err(error) = cfg.ai_service.store().purge_owner(&target) {
        eprintln!("failed to purge ai index for deleted user {target}: {error}");
    }
    crate::backend::album::purge_owner_thumbnail_cache(cfg.data_path.as_path(), &target);

    // Delete avatar file if present
    if let Some(avatar) = avatar {
        let avatar_path = cfg.data_path.join(AVATAR_DIR).join(&avatar);
        let _ = tokio::fs::remove_file(&avatar_path).await;
    }
    for file in wallpaper.image_files() {
        let path = cfg.data_path.join(WALLPAPER_DIR).join(&file);
        let _ = tokio::fs::remove_file(&path).await;
    }

    let message = trf(
        locale.as_str(),
        "response.member_deleted",
        &[("username", target)],
    );
    Ok(create_response(true, &message, 0, None))
}

// ── API: Admin reset member password ─────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ResetPasswordPayload {
    username: String,
    new_password: String,
}

pub async fn api_admin_reset_password(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(payload): Json<ResetPasswordPayload>,
) -> Result<Json<Value>, AppError> {
    let session = cfg
        .require_admin(
            &token,
            locale.as_str(),
            "error.admin_only_member_management",
        )
        .await?;

    let target = payload.username.trim().to_owned();
    if !cfg.user_manager.user_exists(&target).await {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.member_not_found",
            &[("username", target.clone())],
        )));
    }

    if !super::auth::password_is_acceptable(&payload.new_password) {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.password_too_short",
        )));
    }
    let new_password = cfg.prehash_passphrase(&payload.new_password);
    cfg.user_manager
        .reset_passphrase(&target, &new_password, locale.as_str())
        .await?;

    // Invalidate all sessions for the target user
    cfg.session_manager.remove_sessions_for_user(&target).await;

    let message = trf(
        locale.as_str(),
        "response.member_password_reset",
        &[("username", target)],
    );
    Ok(create_response(true, &message, 0, None))
}

// ── Avatar constants ─────────────────────────────────────────────────────────

const AVATAR_DIR: &str = "config/avatars";
const WALLPAPER_DIR: &str = "config/wallpapers";

// ── API: Upload avatar ───────────────────────────────────────────────────────

pub async fn api_avatar_upload(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    mut multipart: Multipart,
) -> Result<Json<Value>, AppError> {
    let Some(username) = cfg.get_username(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };

    let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("{e}")))?
    else {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.no_files_upload",
        )));
    };

    let data = field
        .bytes()
        .await
        .map_err(|e| AppError::BadRequest(format!("{e}")))?;

    if data.is_empty() {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.no_files_upload",
        )));
    }

    let avatars_dir = cfg.data_path.join(AVATAR_DIR);
    tokio::fs::create_dir_all(&avatars_dir)
        .await
        .map_err(|e| AppError::Unknown(format!("create avatar dir failed: {e}")))?;

    // Delete old avatar file if present
    if let Some(old_avatar) = cfg.user_manager.get_avatar(&username).await {
        let old_path = avatars_dir.join(&old_avatar);
        let _ = tokio::fs::remove_file(&old_path).await;
    }

    let filename = format!("{}.webp", Uuid::new_v4());
    let output_path = avatars_dir.join(&filename);

    let output_blocking = output_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let img = image::load_from_memory(&data).map_err(|e| format!("open image failed: {e}"))?;
        let thumb = img.thumbnail(USER_AVATAR_SIZE, USER_AVATAR_SIZE);
        thumb
            .save_with_format(&output_blocking, image::ImageFormat::WebP)
            .map_err(|e| format!("save webp avatar failed: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::Unknown(format!("avatar task join failed: {e}")))?
    .map_err(AppError::Unknown)?;

    cfg.user_manager
        .set_avatar(&username, Some(&filename))
        .await;

    let message = tr(locale.as_str(), "response.avatar_updated");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({ "avatar": filename })),
    ))
}

// ── API: Serve avatar ────────────────────────────────────────────────────────

pub async fn api_avatar_get(
    locale: RequestLocale,
    _token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    axum::extract::Path(filename): axum::extract::Path<String>,
) -> Result<impl IntoResponse, AppError> {
    // Validate filename: must be a simple UUID.webp, no path traversal
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err(AppError::BadRequest(trf(
            locale.as_str(),
            "error.bad_request",
            &[("value", filename.clone())],
        )));
    }

    if !cfg.user_manager.is_current_avatar(&filename).await {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.resource_not_found",
            &[("value", filename.clone())],
        )));
    }

    let avatars_dir = cfg.data_path.join(AVATAR_DIR);
    let file_path = avatars_dir.join(&filename);

    if !file_path.exists() {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.resource_not_found",
            &[("value", filename.clone())],
        )));
    }

    let data = tokio::fs::read(&file_path)
        .await
        .map_err(|e| AppError::Unknown(format!("read avatar failed: {e}")))?;

    Ok((
        [
            (header::CONTENT_TYPE, "image/webp"),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        data,
    ))
}

async fn delete_unused_wallpaper_files(
    cfg: &AppState,
    previous: &WallpaperPrefs,
    next: &WallpaperPrefs,
) {
    let keep = next.image_files();
    let dir = cfg.data_path.join(WALLPAPER_DIR);
    for file in previous.image_files() {
        if keep.iter().any(|kept| kept == &file) {
            continue;
        }
        let _ = tokio::fs::remove_file(dir.join(&file)).await;
    }
}

// ── API: Upload wallpaper ────────────────────────────────────────────────────

pub async fn api_wallpaper_upload(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    mut multipart: Multipart,
) -> Result<Json<Value>, AppError> {
    let Some(username) = cfg.get_username(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };

    let mut file_data: Option<Vec<u8>> = None;
    let mut slot = "source".to_owned();
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("{e}")))?
    {
        let name = field.name().unwrap_or("").to_owned();
        if name == "slot" {
            slot = field
                .text()
                .await
                .map_err(|e| AppError::BadRequest(format!("{e}")))?;
            continue;
        }
        let data = field
            .bytes()
            .await
            .map_err(|e| AppError::BadRequest(format!("{e}")))?;
        if !data.is_empty() {
            file_data = Some(data.to_vec());
        }
    }

    let Some(data) = file_data else {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.no_files_upload",
        )));
    };

    let slot = if slot.trim() == "dark_source" {
        "dark_source"
    } else {
        "source"
    };

    let wallpapers_dir = cfg.data_path.join(WALLPAPER_DIR);
    tokio::fs::create_dir_all(&wallpapers_dir)
        .await
        .map_err(|e| AppError::Unknown(format!("create wallpaper dir failed: {e}")))?;

    let filename = format!("{}_{}.webp", username, Uuid::new_v4());
    let output_path = wallpapers_dir.join(&filename);
    let output_blocking = output_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let img = image::load_from_memory(&data).map_err(|e| format!("open image failed: {e}"))?;
        let sized = img.thumbnail(USER_WALLPAPER_MAX_EDGE, USER_WALLPAPER_MAX_EDGE);
        sized
            .save_with_format(&output_blocking, image::ImageFormat::WebP)
            .map_err(|e| format!("save webp wallpaper failed: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::Unknown(format!("wallpaper task join failed: {e}")))?
    .map_err(AppError::Unknown)?;

    let previous = cfg.user_manager.get_wallpaper(&username).await;
    let next = previous
        .clone()
        .with_slot(slot, WallpaperSource::image(&filename));
    if !cfg
        .user_manager
        .set_wallpaper(&username, next.clone())
        .await
    {
        let _ = tokio::fs::remove_file(&output_path).await;
        return Err(AppError::unauthorized(locale.as_str()));
    }
    delete_unused_wallpaper_files(&cfg, &previous, &next).await;

    let message = tr(locale.as_str(), "response.wallpaper_updated");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({
            "file": filename,
            "slot": slot,
            "wallpaper": next,
        })),
    ))
}

// ── API: Serve wallpaper ─────────────────────────────────────────────────────

pub async fn api_wallpaper_get(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    axum::extract::Path(filename): axum::extract::Path<String>,
) -> Result<impl IntoResponse, AppError> {
    if !is_safe_wallpaper_filename(&filename) {
        return Err(AppError::BadRequest(trf(
            locale.as_str(),
            "error.bad_request",
            &[("value", filename.clone())],
        )));
    }

    let Some(username) = cfg.get_username(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    if wallpaper_filename_owner(&filename) != Some(username.as_str()) {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.resource_not_found",
            &[("value", filename.clone())],
        )));
    }
    let wallpaper = cfg.user_manager.get_wallpaper(&username).await;
    if !wallpaper.image_files().iter().any(|file| file == &filename) {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.resource_not_found",
            &[("value", filename.clone())],
        )));
    }

    let file_path = cfg.data_path.join(WALLPAPER_DIR).join(&filename);
    if !file_path.exists() {
        return Err(AppError::NotFound(trf(
            locale.as_str(),
            "error.resource_not_found",
            &[("value", filename.clone())],
        )));
    }

    let data = tokio::fs::read(&file_path)
        .await
        .map_err(|e| AppError::Unknown(format!("read wallpaper failed: {e}")))?;

    Ok((
        [
            (header::CONTENT_TYPE, "image/webp"),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        data,
    ))
}

// ── WebDAV share management ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebdavShare {
    pub username: String,
    pub path: String,
    pub readonly: bool,
    #[serde(default)]
    pub anonymous: bool,
}

static WEBDAV_SHARES_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Remove a deleted account from every album's share list. The data root is
/// quarantined separately; this closes re-registration and stale-permission
/// windows before the account record disappears.
async fn remove_album_shares_for_user(cfg: &AppState, username: &str) -> Result<(), AppError> {
    let _guard = crate::backend::album::helpers::ALBUM_META_LOCK.lock().await;
    for owner in cfg.user_manager.list_usernames().await {
        if owner == username {
            continue;
        }
        let root = cfg.data_path.join(&owner);
        let albums = albums_root(&root);
        let Ok(mut entries) = tokio::fs::read_dir(&albums).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let is_dir = entry
                .file_type()
                .await
                .map(|kind| kind.is_dir())
                .unwrap_or(false);
            if !is_dir {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().to_string();
            if !is_user_visible_album_dir(&dir_name) || sanitize_album_name(&dir_name).is_none() {
                continue;
            }
            let album_dir = entry.path();
            let mut meta = read_album_meta(album_dir.as_path()).await;
            let before = meta.shares.len();
            meta.shares.retain(|share| share.username != username);
            if meta.shares.len() != before {
                write_album_meta(album_dir.as_path(), &meta).await?;
            }
        }
    }
    Ok(())
}

/// Move a deleted account's home under `data/.deleted/` instead of deleting
/// originals. The app no longer treats it as a user home, so the same username
/// cannot recover it by registering again.
async fn quarantine_user_data(cfg: &AppState, username: &str) -> Result<(), AppError> {
    let root = cfg.data_path.join(username);
    if !tokio::fs::try_exists(&root).await.unwrap_or(false) {
        return Ok(());
    }
    let trash = cfg.data_path.join(".deleted");
    tokio::fs::create_dir_all(&trash)
        .await
        .map_err(|error| AppError::Unknown(format!("create deleted-user quarantine: {error}")))?;
    let target = trash.join(format!("{username}-{}", Uuid::new_v4()));
    tokio::fs::rename(&root, &target)
        .await
        .map_err(|error| AppError::Unknown(format!("quarantine deleted user data: {error}")))?;
    Ok(())
}

/// Remove album grants for usernames that no longer exist. This is the
/// startup counterpart to the deletion cleanup and also repairs shares left by
/// older releases.
pub(crate) async fn purge_orphaned_album_shares(cfg: &AppState) -> Result<(), AppError> {
    let active: std::collections::HashSet<String> = cfg
        .user_manager
        .list_usernames()
        .await
        .into_iter()
        .collect();
    let _guard = crate::backend::album::helpers::ALBUM_META_LOCK.lock().await;
    for owner in &active {
        let albums = albums_root(&cfg.data_path.join(owner));
        let Ok(mut entries) = tokio::fs::read_dir(&albums).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let is_dir = entry
                .file_type()
                .await
                .map(|kind| kind.is_dir())
                .unwrap_or(false);
            if !is_dir {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().to_string();
            if !is_user_visible_album_dir(&dir_name) || sanitize_album_name(&dir_name).is_none() {
                continue;
            }
            let album_dir = entry.path();
            let mut meta = read_album_meta(album_dir.as_path()).await;
            let before = meta.shares.len();
            meta.shares.retain(|share| active.contains(&share.username));
            if meta.shares.len() != before {
                write_album_meta(album_dir.as_path(), &meta).await?;
            }
        }
    }
    Ok(())
}

/// Drop WebDAV grants whose owner no longer exists. Older versions kept these
/// after member deletion; an anonymous grant would otherwise remain readable
/// forever at its original URL.
pub(crate) async fn purge_orphaned_webdav_shares(cfg: &AppState) -> Result<(), AppError> {
    let _guard = WEBDAV_SHARES_LOCK.lock().await;
    let users = cfg.user_manager.list_usernames().await;
    let mut shares = load_webdav_shares(&cfg.data_path).await;
    let before = shares.len();
    shares.retain(|share| users.iter().any(|user| user == &share.username));
    if shares.len() != before {
        save_webdav_shares(&cfg.data_path, &shares).await?;
    }
    Ok(())
}

async fn remove_webdav_shares_for_user(cfg: &AppState, username: &str) -> Result<(), AppError> {
    let _guard = WEBDAV_SHARES_LOCK.lock().await;
    let mut shares = load_webdav_shares(&cfg.data_path).await;
    let before = shares.len();
    shares.retain(|share| share.username != username);
    if shares.len() != before {
        save_webdav_shares(&cfg.data_path, &shares).await?;
    }
    Ok(())
}

fn webdav_shares_path(data_path: &std::path::Path) -> PathBuf {
    data_path.join("webdav_shares.json")
}

async fn load_webdav_shares(data_path: &std::path::Path) -> Vec<WebdavShare> {
    let path = webdav_shares_path(data_path);
    let Ok(raw) = tokio::fs::read_to_string(&path).await else {
        return vec![];
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub(crate) async fn webdav_share_count(data_path: &std::path::Path) -> usize {
    load_webdav_shares(data_path).await.len()
}

async fn save_webdav_shares(
    data_path: &std::path::Path,
    shares: &[WebdavShare],
) -> Result<(), AppError> {
    let json_path = webdav_shares_path(data_path);
    let content = serde_json::to_vec_pretty(shares)
        .map_err(|e| AppError::Unknown(format!("serialize webdav shares: {e}")))?;
    tokio::task::spawn_blocking(move || {
        crate::backend::common::write_file_atomic(&json_path, &content)
    })
    .await
    .map_err(|e| AppError::Unknown(format!("webdav shares task failed: {e}")))?
    .map_err(|e| AppError::Unknown(format!("write webdav shares json: {e}")))?;
    Ok(())
}

pub async fn api_webdav_shares_get(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
) -> Result<Json<Value>, AppError> {
    let Some(session) = cfg.get_session_info(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    let username = &session.username;

    let all_shares = load_webdav_shares(&cfg.data_path).await;
    let user_shares: Vec<&WebdavShare> = all_shares
        .iter()
        .filter(|s| s.username == *username)
        .collect();

    let message = tr(locale.as_str(), "response.ok");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({
            "shares": user_shares,
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct WebdavSharePayload {
    action: String,
    path: String,
    #[serde(default = "default_true")]
    readonly: bool,
    #[serde(default)]
    anonymous: bool,
}

fn default_true() -> bool {
    true
}

pub async fn api_webdav_shares_update(
    locale: RequestLocale,
    token: Token,
    Extension(cfg): Extension<Arc<AppState>>,
    Json(payload): Json<WebdavSharePayload>,
) -> Result<Json<Value>, AppError> {
    let Some(session) = cfg.get_session_info(&token).await else {
        return Err(AppError::unauthorized(locale.as_str()));
    };
    let username = session.username.clone();

    let clean_path = payload.path.trim().trim_matches('/').to_string();
    if clean_path.is_empty() || clean_path.contains("..") {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.invalid_path",
        )));
    }
    let target = cfg.data_path.join(&username).join(&clean_path);
    if !target.is_dir() {
        return Err(AppError::BadRequest(tr(
            locale.as_str(),
            "error.invalid_path",
        )));
    }

    let _guard = WEBDAV_SHARES_LOCK.lock().await;
    let mut shares = load_webdav_shares(&cfg.data_path).await;

    match payload.action.as_str() {
        "add" => {
            shares.retain(|s| !(s.username == username && s.path == clean_path));
            shares.push(WebdavShare {
                username: username.clone(),
                path: clean_path,
                readonly: payload.readonly,
                anonymous: payload.anonymous,
            });
        }
        "remove" => {
            shares.retain(|s| !(s.username == username && s.path == clean_path));
        }
        _ => {
            return Err(AppError::BadRequest("invalid action".into()));
        }
    }

    save_webdav_shares(&cfg.data_path, &shares).await?;

    let user_shares: Vec<&WebdavShare> =
        shares.iter().filter(|s| s.username == *username).collect();

    let message = tr(locale.as_str(), "response.settings_saved");
    Ok(create_response(
        true,
        &message,
        0,
        Some(json!({ "shares": user_shares })),
    ))
}

/// WebDAV request handler — serves `/dav/{username}/{path}` using dav-server
/// with HTTP Basic Auth. Each request is authenticated against the user store.
pub async fn api_webdav_handler(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(rate_limiter): Extension<RateLimiter>,
    Extension(cfg): Extension<Arc<AppState>>,
    req: axum::extract::Request,
) -> axum::response::Response<dav_server::body::Body> {
    use axum::http::StatusCode;
    use base64::Engine;
    use dav_server::{DavHandler, fakels::FakeLs, localfs::LocalFs};

    let unauthorized = || {
        axum::http::Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("WWW-Authenticate", "Basic realm=\"Album WebDAV\"")
            .body(dav_server::body::Body::empty())
            .unwrap()
    };

    let not_found = || {
        axum::http::Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(dav_server::body::Body::empty())
            .unwrap()
    };

    let forbidden = || {
        axum::http::Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(dav_server::body::Body::empty())
            .unwrap()
    };

    let too_many = || {
        axum::http::Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header("Retry-After", "60")
            .body(dav_server::body::Body::empty())
            .unwrap()
    };

    // Read-only shares must not reach the filesystem at all for these. Compared as
    // text because the `http` crate has no constants for WebDAV methods.
    let method = req.method().as_str().to_ascii_uppercase();
    let mutating = !matches!(
        method.as_str(),
        "GET" | "HEAD" | "OPTIONS" | "PROPFIND" | "REPORT"
    );

    // Extract Basic Auth credentials
    let auth_header = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let credentials = if let Some(encoded) = auth_header.strip_prefix("Basic ") {
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|s| {
                let mut parts = s.splitn(2, ':');
                let user = parts.next()?.to_string();
                let pass = parts.next()?.to_string();
                Some((user, pass))
            })
    } else {
        None
    };

    // Parse /dav/{username}/{share_path}/... from URI
    let uri_path = req.uri().path().to_string();
    // dav-server decodes and joins request paths; refuse traversal segments before
    // it gets a chance to step outside the share root.
    if uri_path.split('/').any(is_dot_segment) {
        return not_found();
    }
    let stripped = uri_path.trim_start_matches("/dav/");
    let segments: Vec<&str> = stripped.splitn(2, '/').collect();
    let target_user = segments.first().unwrap_or(&"");
    if target_user.is_empty() {
        return not_found();
    }

    // Load shares & find the matching one
    let shares = load_webdav_shares(&cfg.data_path).await;
    let rest = segments.get(1).unwrap_or(&"");

    // Find the longest matching share path prefix
    let matched_share = shares
        .iter()
        .filter(|s| s.username == *target_user)
        .filter(|s| {
            rest.starts_with(&s.path)
                && (rest.len() == s.path.len() || rest.as_bytes().get(s.path.len()) == Some(&b'/'))
        })
        .max_by_key(|s| s.path.len());

    let Some(share) = matched_share else {
        return not_found();
    };

    // Authenticate. Anonymous shares are read-only: writes always need credentials,
    // and the password check is rate limited on failure so `/dav` cannot be used to
    // spray guesses (argon2 is deliberately expensive).
    let authenticated = match &credentials {
        Some((user, pass)) => {
            let client_ip = RateLimiter::client_ip(req.headers(), addr, cfg.trust_proxy_headers);
            if rate_limiter.is_limited_for(client_ip, target_user).await {
                return too_many();
            }
            // A wrong username fails without touching argon2 but still counts, so
            // it cannot be used to probe accounts.
            let ok = if *user == *target_user {
                let prehashed = cfg.prehash_passphrase(pass);
                cfg.user_manager.login(user, &prehashed).await
            } else {
                false
            };
            if !ok {
                let client_ip =
                    RateLimiter::client_ip(req.headers(), addr, cfg.trust_proxy_headers);
                rate_limiter
                    .record_failure_for(client_ip, target_user)
                    .await;
            }
            ok
        }
        None => false,
    };

    match webdav_access(mutating, share.anonymous, share.readonly, authenticated) {
        WebDavAccess::Allow => {}
        WebDavAccess::Unauthorized => return unauthorized(),
        WebDavAccess::Forbidden => return forbidden(),
    }

    // Build the LocalFs root at the share's directory. Shares are re-validated here
    // because `webdav_shares.json` is just a file on disk.
    let user_root = cfg.data_path.join(&share.username);
    let Ok(fs_root) = super::common::into_host_path_safely(&user_root, &share.path) else {
        return not_found();
    };
    if !fs_root.is_dir() {
        return not_found();
    }

    let dav = DavHandler::builder()
        .filesystem(LocalFs::new(&fs_root, false, false, false))
        .locksystem(FakeLs::new())
        .strip_prefix(&format!("/dav/{}/{}", share.username, share.path))
        .build_handler();

    dav.handle(req).await
}

#[derive(Debug, PartialEq, Eq)]
enum WebDavAccess {
    Allow,
    Unauthorized,
    Forbidden,
}

/// Who may do what on a share.
///
/// * anonymous access only ever grants reads;
/// * a read-only share refuses every mutating method for everyone;
/// * an unauthenticated write asks for credentials first (401) instead of
///   revealing whether the share would have allowed it.
fn webdav_access(
    mutating: bool,
    anonymous_allowed: bool,
    readonly: bool,
    authenticated: bool,
) -> WebDavAccess {
    if !authenticated && (!anonymous_allowed || mutating) {
        return WebDavAccess::Unauthorized;
    }
    if mutating && readonly {
        return WebDavAccess::Forbidden;
    }
    WebDavAccess::Allow
}

/// `.`, `..`, and encoded spellings that decode into a path separator.
///
/// A decoded segment can never legitimately contain `/`, `\` or NUL, so treating
/// those as traversal refuses `%2e%2e%2fetc` before dav-server joins paths.
fn is_dot_segment(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    let decoded = percent_encoding::percent_decode_str(segment)
        .decode_utf8_lossy()
        .to_string();
    decoded == "." || decoded == ".." || decoded.contains(['/', '\\', '\0'])
}

#[cfg(test)]
mod webdav_path_tests {
    use super::is_dot_segment;

    #[test]
    fn refuses_dot_and_encoded_separator_segments() {
        for bad in [
            "..",
            ".",
            "%2e%2e",
            "%2E%2E",
            "%2e%2e%2fetc",
            "a%2fb",
            "a%5cb",
            "a%00b",
        ] {
            assert!(is_dot_segment(bad), "accepted {bad:?}");
        }
        for ok in ["", "a.jpg", "100%", "%20space"] {
            assert!(!is_dot_segment(ok), "rejected {ok:?}");
        }
    }
}

#[cfg(test)]
mod webdav_access_tests {
    use super::{WebDavAccess, webdav_access};

    #[test]
    fn read_only_shares_refuse_writes_for_everyone() {
        assert_eq!(webdav_access(false, false, true, true), WebDavAccess::Allow);
        assert_eq!(
            webdav_access(true, false, true, true),
            WebDavAccess::Forbidden
        );
        assert_eq!(
            webdav_access(true, true, true, false),
            WebDavAccess::Unauthorized
        );
    }

    #[test]
    fn anonymous_never_counts_as_a_writer() {
        assert_eq!(
            webdav_access(false, true, false, false),
            WebDavAccess::Allow
        );
        assert_eq!(
            webdav_access(true, true, false, false),
            WebDavAccess::Unauthorized
        );
        assert_eq!(webdav_access(true, true, false, true), WebDavAccess::Allow);
    }

    #[test]
    fn authenticated_writes_need_a_writable_non_anonymous_contract() {
        assert_eq!(webdav_access(true, false, false, true), WebDavAccess::Allow);
        assert_eq!(
            webdav_access(true, false, false, false),
            WebDavAccess::Unauthorized
        );
    }
}
