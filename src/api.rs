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

use crate::config::{self, Config};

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

/// Serve static files from the web UI directory, with SPA fallback to index.html.
async fn serve_spa(State(spa): State<SpaState>, uri: Uri, _req: Request<Body>) -> Response {
    let path_str = uri.path().trim_start_matches('/');
    let file_path = if path_str.is_empty() {
        spa.ui_dir.join("index.html")
    } else {
        // Prevent directory traversal
        let clean = path_str
            .split('/')
            .filter(|s| !s.is_empty() && *s != "..")
            .collect::<Vec<_>>()
            .join("/");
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

    // SPA fallback: serve index.html for any non-file path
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
            if auth != Some(token.as_str()) {
                return Ok(
                    (StatusCode::UNAUTHORIZED, "Unauthorized: Invalid token").into_response()
                );
            }
        }
    }
    Ok(next.run(request).await)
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

#[derive(serde::Deserialize)]
struct CreateTaskRequest {
    name: String,
    config: crate::config::TaskConfig,
}

async fn create_task(
    State(state): State<ApiState>,
    Json(req): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<crate::config::TaskConfig>), AppError> {
    let name = req.name.trim().to_owned();
    if name.is_empty() {
        return Err(AppError::bad_request("Task name cannot be empty"));
    }
    config::validate_task_config(&name, &req.config)
        .map_err(|e| AppError::bad_request(format!("{e:#}")))?;

    let _lock = state.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = config::read_config_raw(&state.config_path)?;

    if config.contains_key(&name) {
        return Err(AppError::conflict(format!(
            "task with name '{name}' already exists"
        )));
    }

    config.insert(name, req.config.clone());
    config::write_config_raw(&state.config_path, &config)?;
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
    let mut config = config::read_config_raw(&state.config_path)?;

    let existing = config
        .get(&name)
        .ok_or_else(|| AppError::not_found(format!("Task '{name}' not found")))?;

    // Preserve credentials from existing config when incoming values are empty.
    // Match by (type, host, port) instead of array index to survive reordering.
    // None or "******" = preserve existing. Empty string = clear credential.
    fn is_preserve(s: Option<&str>) -> bool {
        s.is_none() || s == Some("******")
    }
    for dl in incoming.downloaders.iter_mut() {
        let existing_dl = existing.downloaders.iter().find(|ed| {
            ed.downloader_type.eq_ignore_ascii_case(&dl.downloader_type)
                && ed.host == dl.host
                && ed.port == dl.port
        });
        if let Some(existing_dl) = existing_dl {
            if is_preserve(dl.token.as_deref()) {
                dl.token = existing_dl.token.clone();
            }
            if dl.downloader_type.eq_ignore_ascii_case("transmission")
                || dl.downloader_type.eq_ignore_ascii_case("qbittorrent")
            {
                if is_preserve(dl.username.as_deref()) {
                    dl.username = existing_dl.username.clone();
                }
                if is_preserve(dl.password.as_deref()) {
                    dl.password = existing_dl.password.clone();
                }
            }
        }

        // Normalize credentials for this downloader type and turn empty strings
        // or leftover masks into None so they aren't persisted or re-masked.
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

    config.insert(name.clone(), incoming.clone());
    config::write_config_raw(&state.config_path, &config)?;
    // reload is triggered by the file watcher

    Ok(Json(incoming.mask_credentials()))
}

async fn delete_task(
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Result<String, AppError> {
    let _lock = state.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = config::read_config_raw(&state.config_path)?;

    if config.shift_remove(&name).is_none() {
        return Err(AppError::not_found(format!("Task '{name}' not found")));
    }

    config::write_config_raw(&state.config_path, &config)?;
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
