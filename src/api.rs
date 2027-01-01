use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};

use crate::config::{self, Config, DownloaderConfig};

// ── Shared state ────────────────────────────────────────────────────

#[derive(Clone)]
pub struct ApiState {
    pub config_path: PathBuf,
    pub config_lock: Arc<Mutex<()>>,
    pub api_token: Option<String>,
}

// ── Router ──────────────────────────────────────────────────────────

pub fn build_router(state: ApiState, web_ui_dir: Option<PathBuf>) -> Router {
    let api = Router::new()
        .route("/api/tasks", get(list_tasks).post(create_task))
        .route(
            "/api/tasks/{name}",
            get(get_task).put(update_task).delete(delete_task),
        );

    if let Some(ui_dir) = web_ui_dir {
        // Serve static files + SPA fallback
        let spa_state = SpaState { ui_dir };
        let spa = Router::new().fallback(serve_spa).with_state(spa_state);

        spa.merge(api)
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ))
            .with_state(state)
    } else {
        Router::new()
            .route(
                "/",
                get(|| async { "qat-rss API is running. No Web UI configured.\n" }),
            )
            .merge(api)
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ))
            .with_state(state)
    }
}

#[derive(Clone)]
struct SpaState {
    ui_dir: PathBuf,
}

fn should_spa_fallback(clean_path: &str) -> bool {
    if clean_path.is_empty() || clean_path == "assets" || clean_path.starts_with("assets/") {
        return false;
    }
    let last_segment = clean_path.rsplit('/').next().unwrap_or(clean_path);
    !last_segment.contains('.')
}

/// Serve static files from the web UI directory, with SPA fallback to index.html.
async fn serve_spa(State(spa): State<SpaState>, uri: Uri, _req: Request<Body>) -> Response {
    if uri.path().starts_with("/api") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path_str = uri.path().trim_start_matches('/');
    // Prevent directory traversal (treat backslash as a separator too).
    let clean = path_str
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "..")
        .collect::<Vec<_>>()
        .join("/");
    let file_path = if clean.is_empty() {
        spa.ui_dir.join("index.html")
    } else {
        spa.ui_dir.join(&clean)
    };

    // Try to read the file
    if let Ok(content) = tokio::fs::read(&file_path).await {
        let ct = mime_type(&file_path);
        return Response::builder()
            .header("content-type", ct)
            .body(Body::from(content))
            .expect("static content-type header should never fail");
    }

    if !should_spa_fallback(&clean) {
        return StatusCode::NOT_FOUND.into_response();
    }

    // SPA fallback: serve index.html only for extension-less page routes
    let index = spa.ui_dir.join("index.html");
    if let Ok(content) = tokio::fs::read(&index).await {
        return Response::builder()
            .header("content-type", "text/html; charset=utf-8")
            .body(Body::from(content))
            .expect("static content-type header should never fail");
    }

    StatusCode::NOT_FOUND.into_response()
}

fn mime_type(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

// ── Auth middleware ─────────────────────────────────────────────────

async fn auth_middleware(
    State(state): State<ApiState>,
    headers: HeaderMap,
    request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    if request.uri().path().starts_with("/api") {
        if let Some(token) = &state.api_token {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "));

            if auth.is_none() {
                return Ok((
                    StatusCode::UNAUTHORIZED,
                    "Unauthorized: Missing or invalid Authorization header",
                )
                    .into_response());
            }
            if !auth.is_some_and(|a| constant_time_eq(a.as_bytes(), token.as_bytes())) {
                return Ok(
                    (StatusCode::UNAUTHORIZED, "Unauthorized: Invalid token").into_response()
                );
            }
        }
    }
    Ok(next.run(request).await)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

// ── Handlers ────────────────────────────────────────────────────────

async fn list_tasks(State(state): State<ApiState>) -> Result<Json<Config>, AppError> {
    let _lock = state.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let config = config::read_config_raw(&state.config_path)?;

    let safe: Config = config
        .into_iter()
        .map(|(name, mut tc)| {
            tc.downloaders = tc
                .downloaders
                .into_iter()
                .map(|d| d.mask_credentials())
                .collect();
            (name, tc)
        })
        .collect();

    Ok(Json(safe))
}

fn is_preserve_credential(s: Option<&str>) -> bool {
    s.is_none() || s == Some("******")
}

fn merge_one_downloader(dl: &mut DownloaderConfig, existing: &DownloaderConfig) {
    if is_preserve_credential(dl.token.as_deref()) {
        dl.token = existing.token.clone();
    }
    if dl.downloader_type.eq_ignore_ascii_case("transmission")
        || dl.downloader_type.eq_ignore_ascii_case("qbittorrent")
    {
        if is_preserve_credential(dl.username.as_deref()) {
            dl.username = existing.username.clone();
        }
        if is_preserve_credential(dl.password.as_deref()) {
            dl.password = existing.password.clone();
        }
    }
}

fn normalize_downloader_credentials(dl: &mut DownloaderConfig) {
    if dl.downloader_type.eq_ignore_ascii_case("aria2c") {
        dl.username = None;
        dl.password = None;
    } else {
        dl.token = None;
    }
    for field in [&mut dl.token, &mut dl.username, &mut dl.password] {
        if field
            .as_deref()
            .is_some_and(|s| s.is_empty() || s == "******")
        {
            *field = None;
        }
    }
}

fn downloader_endpoint_key(dl: &DownloaderConfig) -> Option<(String, String)> {
    config::parse_downloader(dl)
        .ok()
        .map(|parsed| (parsed.rpc_type, parsed.rpc_url))
}

/// Match incoming downloaders to existing ones to preserve masked credentials.
///
/// 1. Exact normalized endpoint matches (type, scheme, host, port and rpcPath)
///    survive reordering.
/// 2. Same array position with same type handles editing host/port/rpcPath.
/// 3. A unique remaining existing downloader of the same type handles
///    single-downloader endpoint edits.
fn merge_downloader_credentials(incoming: &mut [DownloaderConfig], existing: &[DownloaderConfig]) {
    let mut used = vec![false; existing.len()];
    let mut matched = vec![false; incoming.len()];

    // Pass 1: exact normalized endpoint matches.
    for (i, dl) in incoming.iter_mut().enumerate() {
        let incoming_key = downloader_endpoint_key(dl);
        let found = existing.iter().enumerate().position(|(j, ed)| {
            if used[j] || !ed.downloader_type.eq_ignore_ascii_case(&dl.downloader_type) {
                return false;
            }
            match (&incoming_key, downloader_endpoint_key(ed)) {
                (Some(a), Some(b)) => a == &b,
                _ => ed.host == dl.host && ed.port == dl.port,
            }
        });
        if let Some(j) = found {
            used[j] = true;
            matched[i] = true;
            merge_one_downloader(dl, &existing[j]);
        }
    }

    // Pass 2: same slot + same type.
    for (i, dl) in incoming.iter_mut().enumerate() {
        if matched[i] {
            continue;
        }
        if let Some(ed) = existing.get(i) {
            if !used[i] && ed.downloader_type.eq_ignore_ascii_case(&dl.downloader_type) {
                used[i] = true;
                matched[i] = true;
                merge_one_downloader(dl, ed);
            }
        }
    }

    // Pass 3: unique remaining existing downloader of the same type.
    for (i, dl) in incoming.iter_mut().enumerate() {
        if matched[i] {
            continue;
        }
        let candidates: Vec<usize> = existing
            .iter()
            .enumerate()
            .filter(|(j, ed)| {
                !used[*j] && ed.downloader_type.eq_ignore_ascii_case(&dl.downloader_type)
            })
            .map(|(j, _)| j)
            .collect();
        if candidates.len() == 1 {
            let j = candidates[0];
            used[j] = true;
            merge_one_downloader(dl, &existing[j]);
        }
    }
}

const KNOWN_TASK_FIELDS: [&str; 5] = ["downloaders", "feeds", "filter", "extracter", "interval"];

/// Preserve unknown top-level fields from an existing task YAML mapping when
/// replacing it with a serialized TaskConfig (future/Go-compat fields).
fn preserve_unknown_task_fields(
    existing: &serde_yaml_ng::Value,
    incoming: &mut serde_yaml_ng::Value,
) {
    let (Some(existing_map), Some(incoming_map)) =
        (existing.as_mapping(), incoming.as_mapping_mut())
    else {
        return;
    };
    for (key, value) in existing_map {
        let Some(name) = key.as_str() else {
            continue;
        };
        if KNOWN_TASK_FIELDS.contains(&name) {
            continue;
        }
        if !incoming_map.contains_key(key) {
            incoming_map.insert(key.clone(), value.clone());
        }
    }
}

#[derive(serde::Deserialize)]
struct CreateTaskRequest {
    name: String,
    config: crate::config::TaskConfig,
}

async fn create_task(
    State(state): State<ApiState>,
    Json(mut req): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<crate::config::TaskConfig>), AppError> {
    let name = req.name.trim().to_owned();
    if name.is_empty() {
        return Err(AppError::bad_request("Task name cannot be empty"));
    }
    for dl in req.config.downloaders.iter_mut() {
        normalize_downloader_credentials(dl);
    }
    config::validate_task_config(&name, &req.config)
        .map_err(|e| AppError::bad_request(format!("{e:#}")))?;

    let _lock = state.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = config::read_config_values(&state.config_path)?;

    if config.contains_key(&name) {
        return Err(AppError::conflict(format!(
            "task with name '{name}' already exists"
        )));
    }

    let value = serde_yaml_ng::to_value(&req.config)
        .map_err(|e| AppError::bad_request(format!("failed to serialize task config: {e}")))?;
    config.insert(name, value);
    config::write_config_values(&state.config_path, &config)?;
    // reload is triggered by the file watcher (debounce=5s, first tick immediate)

    Ok((StatusCode::CREATED, Json(req.config.mask_credentials())))
}

async fn get_task(
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Result<Json<crate::config::TaskConfig>, AppError> {
    let _lock = state.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let config = config::read_config_raw(&state.config_path)?;

    match config.get(&name) {
        Some(tc) => Ok(Json(tc.clone().mask_credentials())),
        None => Err(AppError::not_found(format!("Task '{name}' not found"))),
    }
}

async fn update_task(
    State(state): State<ApiState>,
    Path(name): Path<String>,
    Json(mut incoming): Json<crate::config::TaskConfig>,
) -> Result<Json<crate::config::TaskConfig>, AppError> {
    config::validate_task_config(&name, &incoming)
        .map_err(|e| AppError::bad_request(format!("{e:#}")))?;

    let _lock = state.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = config::read_config_values(&state.config_path)?;

    let existing_value = config
        .get(&name)
        .ok_or_else(|| AppError::not_found(format!("Task '{name}' not found")))?;
    // Preserve credentials from existing downloaders when the task is
    // structurally valid. An invalid existing task can still be replaced.
    let existing_downloaders =
        serde_yaml_ng::from_value::<crate::config::TaskConfig>(existing_value.clone())
            .map(|tc| tc.downloaders)
            .unwrap_or_default();

    merge_downloader_credentials(&mut incoming.downloaders, &existing_downloaders);
    for dl in incoming.downloaders.iter_mut() {
        normalize_downloader_credentials(dl);
    }

    let mut value = serde_yaml_ng::to_value(&incoming)
        .map_err(|e| AppError::bad_request(format!("failed to serialize task config: {e}")))?;
    preserve_unknown_task_fields(existing_value, &mut value);
    config.insert(name.clone(), value);
    config::write_config_values(&state.config_path, &config)?;
    // reload is triggered by the file watcher

    Ok(Json(incoming.mask_credentials()))
}

async fn delete_task(
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Result<String, AppError> {
    let _lock = state.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = config::read_config_values(&state.config_path)?;

    if config.shift_remove(&name).is_none() {
        return Err(AppError::not_found(format!("Task '{name}' not found")));
    }

    config::write_config_values(&state.config_path, &config)?;
    // reload is triggered by the file watcher

    Ok(format!("Task '{name}' deleted successfully"))
}

// ── Error type ──────────────────────────────────────────────────────

struct AppError {
    message: String,
    status: StatusCode,
}

impl AppError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            status: StatusCode::BAD_REQUEST,
        }
    }
    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            status: StatusCode::NOT_FOUND,
        }
    }
    fn conflict(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            status: StatusCode::CONFLICT,
        }
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        Self {
            message: format!("{e:#}"),
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.status, self.message).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl(
        kind: &str,
        host: Option<&str>,
        port: Option<u16>,
        secret: Option<&str>,
    ) -> DownloaderConfig {
        DownloaderConfig {
            downloader_type: kind.into(),
            host: host.map(str::to_owned),
            port,
            rpc_path: None,
            use_https: None,
            token: if kind.eq_ignore_ascii_case("aria2c") {
                secret.map(str::to_owned)
            } else {
                None
            },
            username: if kind.eq_ignore_ascii_case("aria2c") {
                None
            } else {
                secret.map(str::to_owned)
            },
            password: None,
            auto_clean_up: None,
            download_dir: None,
        }
    }

    #[test]
    fn normalizes_empty_and_mask_credentials() {
        let mut aria = dl("aria2c", None, None, Some("******"));
        aria.username = Some("ignored".into());
        aria.password = Some(String::new());
        normalize_downloader_credentials(&mut aria);
        assert_eq!(aria.token, None);
        assert_eq!(aria.username, None);
        assert_eq!(aria.password, None);

        let mut transmission = dl("transmission", None, None, Some("******"));
        transmission.username = Some("".into());
        transmission.password = Some("******".into());
        normalize_downloader_credentials(&mut transmission);
        assert_eq!(transmission.token, None);
        assert_eq!(transmission.username, None);
        assert_eq!(transmission.password, None);
    }

    #[test]
    fn preserves_credentials_when_host_or_port_changes() {
        let existing = vec![dl("aria2c", Some("old.local"), Some(6800), Some("secret"))];
        let mut incoming = vec![dl("aria2c", Some("new.local"), Some(6801), None)];
        merge_downloader_credentials(&mut incoming, &existing);
        assert_eq!(incoming[0].token.as_deref(), Some("secret"));
    }

    #[test]
    fn preserves_credentials_when_same_host_uses_different_rpc_paths() {
        let mut first = dl("aria2c", Some("nas"), Some(6800), Some("secret-a"));
        first.rpc_path = Some("/jsonrpc-a".into());
        let mut second = dl("aria2c", Some("nas"), Some(6800), Some("secret-b"));
        second.rpc_path = Some("/jsonrpc-b".into());
        let existing = vec![first, second];

        let mut incoming_first = dl("aria2c", Some("nas"), Some(6800), None);
        incoming_first.rpc_path = Some("/jsonrpc-b".into());
        let mut incoming_second = dl("aria2c", Some("nas"), Some(6800), None);
        incoming_second.rpc_path = Some("/jsonrpc-a".into());
        let mut incoming = vec![incoming_first, incoming_second];

        merge_downloader_credentials(&mut incoming, &existing);
        assert_eq!(incoming[0].token.as_deref(), Some("secret-b"));
        assert_eq!(incoming[1].token.as_deref(), Some("secret-a"));
    }

    #[test]
    fn preserves_distinct_credentials_for_duplicate_endpoints() {
        let existing = vec![
            dl("transmission", Some("nas"), Some(9091), Some("user1")),
            dl("transmission", Some("nas"), Some(9091), Some("user2")),
        ];
        let mut incoming = vec![
            dl("transmission", Some("nas"), Some(9091), None),
            dl("transmission", Some("nas"), Some(9091), None),
        ];
        merge_downloader_credentials(&mut incoming, &existing);
        assert_eq!(incoming[0].username.as_deref(), Some("user1"));
        assert_eq!(incoming[1].username.as_deref(), Some("user2"));
    }

    #[test]
    fn preserves_unknown_task_fields_on_update() {
        let existing: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("customField: 42\nfeeds: [old]\n").unwrap();
        let mut incoming: serde_yaml_ng::Value = serde_yaml_ng::from_str("feeds: [new]\n").unwrap();
        preserve_unknown_task_fields(&existing, &mut incoming);
        let map = incoming.as_mapping().unwrap();
        assert_eq!(
            map.get(serde_yaml_ng::Value::String("customField".into()))
                .and_then(|v| v.as_u64()),
            Some(42)
        );
        assert_eq!(
            map.get(serde_yaml_ng::Value::String("feeds".into()))
                .and_then(|v| v.as_sequence())
                .and_then(|seq| seq.first())
                .and_then(|v| v.as_str()),
            Some("new")
        );
    }

    #[test]
    fn constant_time_eq_matches_only_identical_bytes() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secre"));
    }

    #[test]
    fn spa_fallback_only_for_page_routes() {
        assert!(should_spa_fallback("tasks/foo"));
        assert!(!should_spa_fallback("assets/index-old.js"));
        assert!(!should_spa_fallback("favicon.ico"));
        assert!(!should_spa_fallback("assets"));
    }
}
