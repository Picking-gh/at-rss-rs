use std::{
    sync::{
        atomic::{AtomicI64, Ordering},
        Mutex,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::config::ParsedDownloader;

/// A pooled downloader client. Created once per task reload, reused across all calls.
pub enum DownloaderClient {
    Aria2c {
        rpc_url: String,
        token_prefix: String,
        client: reqwest::Client,
        download_dir: Option<String>,
    },
    Transmission {
        rpc_url: String,
        session_id: Mutex<Option<String>>,
        auth: Option<(String, String)>,
        client: reqwest::Client,
        download_dir: Option<String>,
    },
    Qbittorrent {
        rpc_url: String,
        username: Option<String>,
        password: Option<String>,
        sid: Mutex<Option<String>>,
        client: reqwest::Client,
        download_dir: Option<String>,
    },
}

impl DownloaderClient {
    pub fn new(dl: &ParsedDownloader) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            // Downloader RPC connections are usually localhost/LAN; bypass
            // environment proxies unless explicitly configured otherwise.
            .no_proxy()
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build downloader HTTP client: {e}"))?;

        Ok(match dl.rpc_type.as_str() {
            "aria2c" => {
                let token_prefix = dl
                    .token
                    .as_ref()
                    .map(|t| format!("token:{t}"))
                    .unwrap_or_default();
                Self::Aria2c {
                    rpc_url: dl.rpc_url.clone(),
                    token_prefix,
                    client,
                    download_dir: dl.download_dir.clone(),
                }
            }
            "transmission" => {
                let auth = if dl.username.is_some() || dl.password.is_some() {
                    Some((
                        dl.username.clone().unwrap_or_default(),
                        dl.password.clone().unwrap_or_default(),
                    ))
                } else {
                    None
                };
                Self::Transmission {
                    rpc_url: dl.rpc_url.clone(),
                    session_id: Mutex::new(None),
                    auth,
                    client,
                    download_dir: dl.download_dir.clone(),
                }
            }
            "qbittorrent" => Self::Qbittorrent {
                rpc_url: dl.rpc_url.clone(),
                username: dl.username.clone().filter(|s| !s.is_empty()),
                password: dl.password.clone().filter(|s| !s.is_empty()),
                sid: Mutex::new(None),
                client,
                download_dir: dl.download_dir.clone(),
            },
            other => anyhow::bail!("unknown downloader type: {other}"),
        })
    }

    pub async fn add_torrent(&self, uri: &str) -> anyhow::Result<()> {
        match self {
            Self::Aria2c {
                rpc_url,
                token_prefix,
                client,
                download_dir,
            } => add_aria2c(client, rpc_url, token_prefix, download_dir, uri).await,
            Self::Transmission {
                rpc_url,
                session_id,
                auth,
                client,
                download_dir,
            } => add_transmission(client, rpc_url, session_id, auth, download_dir, uri).await,
            Self::Qbittorrent {
                rpc_url,
                username,
                password,
                sid,
                client,
                download_dir,
            } => add_qbittorrent(client, rpc_url, username, password, sid, download_dir, uri).await,
        }
    }

    /// Best-effort check whether any of `hashes` (v1 SHA1 info-hashes) is
    /// already present in this downloader. Used after an ambiguous add failure
    /// (e.g. timeout after the downloader accepted the request) before failing
    /// over or retrying.
    pub async fn has_torrent(&self, hashes: &[String]) -> bool {
        if hashes.is_empty() {
            return false;
        }
        let wanted: std::collections::HashSet<String> =
            hashes.iter().map(|h| h.to_ascii_lowercase()).collect();
        let result = match self {
            Self::Aria2c {
                rpc_url,
                token_prefix,
                client,
                ..
            } => aria2c_has_torrent(client, rpc_url, token_prefix, &wanted).await,
            Self::Transmission {
                rpc_url,
                session_id,
                auth,
                client,
                ..
            } => transmission_has_torrent(client, rpc_url, session_id, auth, &wanted).await,
            Self::Qbittorrent {
                rpc_url,
                username,
                password,
                sid,
                client,
                ..
            } => qbittorrent_has_torrent(client, rpc_url, username, password, sid, &wanted).await,
        };
        match result {
            Ok(found) => found,
            Err(e) => {
                debug!(%e, "failed to verify torrent presence in downloader");
                false
            }
        }
    }

    pub async fn cleanup(&self) {
        match self {
            Self::Aria2c {
                rpc_url,
                token_prefix,
                client,
                download_dir,
            } => {
                aria2c_cleanup(client, rpc_url, token_prefix, download_dir).await;
            }
            Self::Transmission {
                rpc_url,
                session_id,
                auth,
                client,
                download_dir,
            } => {
                transmission_cleanup(client, rpc_url, session_id, auth, download_dir).await;
            }
            Self::Qbittorrent {
                rpc_url,
                username,
                password,
                sid,
                client,
                download_dir,
            } => {
                qbittorrent_cleanup(client, rpc_url, username, password, sid, download_dir).await;
            }
        }
    }
}

fn aria2_items_contain_hash(
    items: &[serde_json::Value],
    wanted: &std::collections::HashSet<String>,
) -> bool {
    items.iter().any(|item| {
        item.get("infoHash")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|hash| wanted.contains(&hash.to_ascii_lowercase()))
    })
}

async fn aria2c_has_torrent(
    client: &reqwest::Client,
    rpc_url: &str,
    token_prefix: &str,
    wanted: &std::collections::HashSet<String>,
) -> anyhow::Result<bool> {
    let active: Vec<serde_json::Value> = aria2c_call(
        client,
        rpc_url,
        token_prefix,
        "aria2.tellActive",
        vec![serde_json::json!(["infoHash"])],
    )
    .await?;
    if aria2_items_contain_hash(&active, wanted) {
        return Ok(true);
    }

    for method in ["aria2.tellWaiting", "aria2.tellStopped"] {
        let mut offset = 0u32;
        loop {
            let items: Vec<serde_json::Value> = aria2c_call(
                client,
                rpc_url,
                token_prefix,
                method,
                vec![
                    serde_json::json!(offset),
                    serde_json::json!(1000),
                    serde_json::json!(["infoHash"]),
                ],
            )
            .await?;
            if aria2_items_contain_hash(&items, wanted) {
                return Ok(true);
            }
            let page_len = items.len();
            if page_len < 1000 {
                break;
            }
            offset = match offset.checked_add(page_len as u32) {
                Some(next) if next <= 1_000_000 => next,
                _ => break,
            };
        }
    }
    Ok(false)
}

async fn aria2c_cleanup(
    client: &reqwest::Client,
    rpc_url: &str,
    token_prefix: &str,
    download_dir: &Option<String>,
) {
    let Some(expected_dir) = download_dir.as_deref() else {
        let _: Result<serde_json::Value, _> = aria2c_call(
            client,
            rpc_url,
            token_prefix,
            "aria2.purgeDownloadResult",
            vec![],
        )
        .await;
        return;
    };

    // Collect matching GIDs first. Deleting while paginating shifts offsets and
    // would skip entries that move into earlier pages.
    let mut gids: Vec<String> = Vec::new();
    let mut offset = 0u32;
    loop {
        let items: Vec<serde_json::Value> = match aria2c_call(
            client,
            rpc_url,
            token_prefix,
            "aria2.tellStopped",
            vec![
                serde_json::json!(offset),
                serde_json::json!(1000),
                serde_json::json!(["gid", "dir"]),
            ],
        )
        .await
        {
            Ok(items) => items,
            Err(e) => {
                warn!("aria2c cleanup list failed: {e}");
                return;
            }
        };
        let page_len = items.len();
        for item in items {
            let dir = item.get("dir").and_then(serde_json::Value::as_str);
            if !path_matches(Some(expected_dir), dir) {
                continue;
            }
            if let Some(gid) = item.get("gid").and_then(serde_json::Value::as_str) {
                gids.push(gid.to_owned());
            }
        }
        if page_len < 1000 {
            break;
        }
        offset = match offset.checked_add(page_len as u32) {
            Some(next) if next <= 1_000_000 => next,
            _ => break,
        };
    }

    for gid in gids {
        let _: Result<serde_json::Value, _> = aria2c_call(
            client,
            rpc_url,
            token_prefix,
            "aria2.removeDownloadResult",
            vec![serde_json::json!(gid)],
        )
        .await;
    }
}

fn path_matches(configured: Option<&str>, actual: Option<&str>) -> bool {
    match configured {
        None => true,
        Some(expected) => actual
            .is_some_and(|value| value.trim_end_matches('/') == expected.trim_end_matches('/')),
    }
}

/// Formats a short, single-line suffix for HTTP error responses so downloader
/// error messages include the upstream body without flooding logs or allowing
/// control characters into log output.
fn http_error_body_suffix(body: &str) -> String {
    let sanitized: String = body
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = sanitized.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if trimmed.is_empty() {
        return String::new();
    }
    let mut snippet: String = trimmed.chars().take(200).collect();
    if trimmed.chars().count() > 200 {
        snippet.push('…');
    }
    format!(": {snippet}")
}

async fn transmission_has_torrent(
    client: &reqwest::Client,
    rpc_url: &str,
    session_id: &Mutex<Option<String>>,
    auth: &Option<(String, String)>,
    wanted: &std::collections::HashSet<String>,
) -> anyhow::Result<bool> {
    let args = serde_json::json!({"fields": ["hashString"]});
    let result = tr_call(client, rpc_url, session_id, auth, "torrent-get", &args).await?;
    Ok(result
        .get("torrents")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|torrents| {
            torrents.iter().any(|torrent| {
                torrent
                    .get("hashString")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|hash| wanted.contains(&hash.to_ascii_lowercase()))
            })
        }))
}

fn qbt_torrent_matches(
    torrent: &QbtTorrentInfo,
    wanted: &std::collections::HashSet<String>,
) -> bool {
    let hash = torrent.hash.to_ascii_lowercase();
    if wanted.contains(&hash) {
        return true;
    }
    if let Some(v1) = &torrent.infohash_v1 {
        if wanted.contains(&v1.to_ascii_lowercase()) {
            return true;
        }
    }
    false
}

async fn qbittorrent_has_torrent(
    client: &reqwest::Client,
    rpc_url: &str,
    username: &Option<String>,
    password: &Option<String>,
    sid: &Mutex<Option<String>>,
    wanted: &std::collections::HashSet<String>,
) -> anyhow::Result<bool> {
    qbittorrent_ensure_login(client, rpc_url, username, password, sid).await?;
    let list = qbt_torrents_info(client, rpc_url, username, password, sid).await?;
    Ok(list
        .iter()
        .any(|torrent| qbt_torrent_matches(torrent, wanted)))
}

// ── Aria2c JSON-RPC ─────────────────────────────────────────────────

#[derive(Serialize)]
struct Aria2Request {
    jsonrpc: &'static str,
    id: &'static str,
    method: String,
    params: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Aria2Response {
    result: Option<serde_json::Value>,
    error: Option<Aria2Error>,
}

#[derive(Deserialize)]
struct Aria2Error {
    message: String,
}

async fn aria2c_call<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    rpc_url: &str,
    token_prefix: &str,
    method: &str,
    params: Vec<serde_json::Value>,
) -> anyhow::Result<T> {
    let mut all_params = Vec::new();
    if !token_prefix.is_empty() {
        all_params.push(serde_json::Value::String(token_prefix.into()));
    }
    all_params.extend(params);

    let req = Aria2Request {
        jsonrpc: "2.0",
        id: "qat-rss",
        method: method.into(),
        params: all_params,
    };

    let resp = client
        .post(rpc_url)
        .json(&req)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("aria2c request ({method}): {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        if let Ok(parsed) = serde_json::from_str::<Aria2Response>(&body) {
            if let Some(err) = parsed.error {
                return Err(anyhow::anyhow!(
                    "aria2c ({method}) status {status}: {}",
                    err.message
                ));
            }
        }
        return Err(anyhow::anyhow!("aria2c ({method}) status {status}"));
    }

    let body: Aria2Response = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("aria2c response ({method}) decode: {e}"))?;

    aria2_result(method, body)
}

fn aria2_result<T: serde::de::DeserializeOwned>(
    method: &str,
    body: Aria2Response,
) -> anyhow::Result<T> {
    if let Some(err) = body.error {
        return Err(anyhow::anyhow!(
            "aria2c error ({}): {}",
            method,
            err.message
        ));
    }
    let result = body
        .result
        .filter(|v| !v.is_null())
        .ok_or_else(|| anyhow::anyhow!("aria2c response ({method}) missing result"))?;
    serde_json::from_value(result)
        .map_err(|e| anyhow::anyhow!("aria2c response ({method}) parse: {e}"))
}

async fn add_aria2c(
    client: &reqwest::Client,
    rpc_url: &str,
    token_prefix: &str,
    download_dir: &Option<String>,
    uri: &str,
) -> anyhow::Result<()> {
    let mut options = serde_json::Map::new();
    if let Some(ref dir) = download_dir {
        options.insert("dir".into(), serde_json::Value::String(dir.clone()));
    }
    aria2c_call::<serde_json::Value>(
        client,
        rpc_url,
        token_prefix,
        "aria2.addUri",
        vec![serde_json::json![[uri]], serde_json::Value::Object(options)],
    )
    .await?;
    Ok(())
}

// ── Transmission JSON-RPC ───────────────────────────────────────────

#[derive(Serialize)]
struct TrRequest<T: Serialize> {
    method: String,
    arguments: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    tag: Option<i64>,
}

#[derive(Deserialize)]
struct TrResponse {
    result: String,
    arguments: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct TrTorrentAdd {
    filename: String,
    #[serde(rename = "download-dir", skip_serializing_if = "Option::is_none")]
    download_dir: Option<String>,
}

#[derive(Serialize)]
struct TrTorrentGet {
    fields: Vec<&'static str>,
}

#[derive(Deserialize)]
struct TrTorrentList {
    torrents: Vec<TrTorrentInfo>,
}

#[derive(Deserialize)]
struct TrTorrentInfo {
    id: i64,
    status: i64,
    #[serde(rename = "isFinished")]
    is_finished: bool,
    #[serde(rename = "percentDone")]
    percent_done: f64,
    #[serde(default, rename = "downloadDir")]
    download_dir: Option<String>,
}

#[derive(Serialize)]
struct TrTorrentRemove {
    ids: Vec<i64>,
    #[serde(rename = "delete-local-data")]
    delete_local_data: bool,
}

static TR_TAG: AtomicI64 = AtomicI64::new(1);

async fn tr_call<T: Serialize>(
    client: &reqwest::Client,
    rpc_url: &str,
    session_id: &Mutex<Option<String>>,
    auth: &Option<(String, String)>,
    method: &str,
    args: &T,
) -> anyhow::Result<serde_json::Value> {
    // At most 2 attempts: first without session-id (or with cached one),
    // second with refreshed session-id on 409. Prevents infinite recursion.
    for attempt in 0u8..2 {
        let tag = TR_TAG.fetch_add(1, Ordering::Relaxed);
        let body = TrRequest {
            method: method.into(),
            arguments: args,
            tag: Some(tag),
        };

        let mut req = client.post(rpc_url).json(&body);
        if let Some((user, pass)) = auth {
            req = req.basic_auth(user, Some(pass));
        }
        let sid = session_id.lock().unwrap().clone();
        if let Some(ref sid) = sid {
            req = req.header("X-Transmission-Session-Id", sid.as_str());
        }

        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("transmission request ({method}): {e}"))?;

        // Session-id renewal: 409 means we need a new session (attempt 0 only)
        if resp.status() == reqwest::StatusCode::CONFLICT && attempt == 0 {
            if let Some(new_sid) = resp
                .headers()
                .get("X-Transmission-Session-Id")
                .and_then(|v| v.to_str().ok())
            {
                *session_id.lock().unwrap() = Some(new_sid.to_owned());
                continue;
            }
            return Err(anyhow::anyhow!("transmission 409 without session-id"));
        }

        let status = resp.status();
        let body_bytes = resp
            .bytes()
            .await
            .map_err(|e| anyhow::anyhow!("transmission response ({method}) read: {e}"))?;

        if !status.is_success() {
            let body_text = String::from_utf8_lossy(&body_bytes);
            let suffix = http_error_body_suffix(&body_text);
            return Err(anyhow::anyhow!(
                "transmission ({method}) status {status}{suffix}"
            ));
        }

        let resp: TrResponse = serde_json::from_slice(&body_bytes)
            .map_err(|e| anyhow::anyhow!("transmission ({method}) decode: {e}"))?;

        if resp.result != "success" {
            return Err(anyhow::anyhow!(
                "transmission error ({method}): {}",
                resp.result
            ));
        }

        return Ok(resp.arguments.unwrap_or(serde_json::Value::Null));
    }

    Err(anyhow::anyhow!(
        "transmission ({method}): too many 409 retries"
    ))
}

async fn add_transmission(
    client: &reqwest::Client,
    rpc_url: &str,
    session_id: &Mutex<Option<String>>,
    auth: &Option<(String, String)>,
    download_dir: &Option<String>,
    uri: &str,
) -> anyhow::Result<()> {
    tr_call(
        client,
        rpc_url,
        session_id,
        auth,
        "torrent-add",
        &TrTorrentAdd {
            filename: uri.to_owned(),
            download_dir: download_dir.clone(),
        },
    )
    .await?;
    Ok(())
}

async fn transmission_cleanup(
    client: &reqwest::Client,
    rpc_url: &str,
    session_id: &Mutex<Option<String>>,
    auth: &Option<(String, String)>,
    download_dir: &Option<String>,
) {
    let args = TrTorrentGet {
        fields: vec!["id", "status", "isFinished", "percentDone", "downloadDir"],
    };
    let result = match tr_call(client, rpc_url, session_id, auth, "torrent-get", &args).await {
        Ok(v) => v,
        Err(e) => {
            warn!("transmission cleanup list failed: {e}");
            return;
        }
    };
    let list: TrTorrentList = match serde_json::from_value(result) {
        Ok(l) => l,
        Err(e) => {
            warn!("transmission cleanup parse failed: {e}");
            return;
        }
    };
    let to_remove: Vec<i64> = list
        .torrents
        .iter()
        .filter(|t| {
            (t.is_finished || t.percent_done >= 1.0)
                && t.status == 0
                && path_matches(download_dir.as_deref(), t.download_dir.as_deref())
        })
        .map(|t| t.id)
        .collect();

    if to_remove.is_empty() {
        debug!("transmission cleanup: nothing to remove");
        return;
    }
    match tr_call(
        client,
        rpc_url,
        session_id,
        auth,
        "torrent-remove",
        &TrTorrentRemove {
            ids: to_remove.clone(),
            delete_local_data: false,
        },
    )
    .await
    {
        Ok(_) => debug!(count = to_remove.len(), "transmission cleanup done"),
        Err(e) => warn!("transmission cleanup remove failed: {e}"),
    }
}

// ── qBittorrent Web API ────────────────────────────────────────────

fn qbt_response_failed(body: &str) -> bool {
    let trimmed = body.trim();
    trimmed.eq_ignore_ascii_case("fails.") || trimmed.eq_ignore_ascii_case("fails")
}

/// Login to qBittorrent and store the SID cookie.
/// If login fails due to 403 (already logged in/IP ban), we proceed without
/// a SID; the subsequent request will fail and surface the real error.
async fn qbittorrent_ensure_login(
    client: &reqwest::Client,
    rpc_url: &str,
    username: &Option<String>,
    password: &Option<String>,
    sid: &Mutex<Option<String>>,
) -> anyhow::Result<()> {
    // If we already have a cached SID, assume it's valid
    if sid.lock().unwrap().is_some() {
        return Ok(());
    }

    let (user, pass) = match (username.as_deref(), password.as_deref()) {
        (None, None) => {
            // No credentials: qBittorrent may allow unauthenticated access on localhost.
            // We still try to proceed without a SID.
            return Ok(());
        }
        (u, p) => (u.unwrap_or(""), p.unwrap_or("")),
    };

    let base = rpc_url.trim_end_matches('/');
    let login_url = format!("{base}/api/v2/auth/login");
    let resp = client
        .post(&login_url)
        .form(&[("username", user), ("password", pass)])
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("qbittorrent login request: {e}"))?;

    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN {
        // User may already be logged in (IP ban or session limit).
        // Try requests without a SID; a real failure will be reported by the caller.
        warn!("qbittorrent login returned 403 (IP/subnet banned or already logged in), proceeding without SID");
        return Ok(());
    }

    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let suffix = http_error_body_suffix(&body);
        return Err(anyhow::anyhow!(
            "qbittorrent login failed with status {status}{suffix}"
        ));
    }

    let cookie_headers: Vec<String> = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|s| s.to_owned())
        .collect();
    let body = resp
        .text()
        .await
        .map_err(|e| anyhow::anyhow!("qbittorrent login response read: {e}"))?;

    if qbt_response_failed(&body) {
        return Err(anyhow::anyhow!("qbittorrent login failed: {}", body.trim()));
    }

    let mut found_sid = None;
    for cookie_str in &cookie_headers {
        for part in cookie_str.split(';') {
            let part = part.trim_start();
            if let Some(sid_val) = part.strip_prefix("SID=") {
                if !sid_val.is_empty() {
                    found_sid = Some(sid_val.to_owned());
                    break;
                }
            }
        }
        if found_sid.is_some() {
            break;
        }
    }

    if let Some(sid_val) = found_sid {
        *sid.lock().unwrap() = Some(sid_val);
        debug!("qbittorrent login successful");
    } else {
        warn!("qbittorrent login succeeded but no SID cookie was returned");
    }

    Ok(())
}

async fn check_qbt_response(resp: reqwest::Response, action: &str) -> anyhow::Result<()> {
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| anyhow::anyhow!("qbittorrent {action} response read: {e}"))?;
    if !status.is_success() {
        let suffix = http_error_body_suffix(&body);
        return Err(anyhow::anyhow!(
            "qbittorrent {action} failed with status {status}{suffix}"
        ));
    }
    if qbt_response_failed(&body) {
        return Err(anyhow::anyhow!(
            "qbittorrent {action} failed: {}",
            body.trim()
        ));
    }
    Ok(())
}

async fn add_qbittorrent(
    client: &reqwest::Client,
    rpc_url: &str,
    username: &Option<String>,
    password: &Option<String>,
    sid: &Mutex<Option<String>>,
    download_dir: &Option<String>,
    uri: &str,
) -> anyhow::Result<()> {
    qbittorrent_ensure_login(client, rpc_url, username, password, sid).await?;

    let base = rpc_url.trim_end_matches('/');
    let add_url = format!("{base}/api/v2/torrents/add");
    let mut form: Vec<(&str, &str)> = vec![("urls", uri)];
    let dl_dir_str;
    if let Some(ref dir) = download_dir {
        dl_dir_str = dir.clone();
        form.push(("savepath", &dl_dir_str));
    }

    let make_req = || {
        let mut req = client.post(&add_url).form(&form);
        if let Some(ref s) = *sid.lock().unwrap() {
            req = req.header("Cookie", format!("SID={s}"));
        }
        req
    };

    let resp = make_req()
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("qbittorrent add torrent request: {e}"))?;

    if resp.status() == reqwest::StatusCode::FORBIDDEN {
        // Session may have expired, clear SID and retry once
        *sid.lock().unwrap() = None;
        qbittorrent_ensure_login(client, rpc_url, username, password, sid).await?;
        let retry_resp = make_req()
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("qbittorrent add torrent retry: {e}"))?;
        check_qbt_response(retry_resp, "add torrent").await
    } else {
        check_qbt_response(resp, "add torrent").await
    }
}

#[derive(Debug, Deserialize)]
struct QbtTorrentInfo {
    /// Torrent ID returned by qBittorrent.
    hash: String,
    /// v1 infohash exposed by newer qBittorrent versions (useful for hybrid
    /// torrents whose `hash` field may be a different identifier).
    #[serde(default)]
    infohash_v1: Option<String>,
    state: String,
    progress: f64,
    #[serde(default, rename = "save_path")]
    save_path: Option<String>,
}

async fn qbt_torrents_info(
    client: &reqwest::Client,
    rpc_url: &str,
    username: &Option<String>,
    password: &Option<String>,
    sid: &Mutex<Option<String>>,
) -> anyhow::Result<Vec<QbtTorrentInfo>> {
    let info_url = format!("{}/api/v2/torrents/info", rpc_url.trim_end_matches('/'));
    for attempt in 0u8..2 {
        let mut req = client.get(&info_url);
        if let Some(ref s) = *sid.lock().unwrap() {
            req = req.header("Cookie", format!("SID={s}"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("qbittorrent cleanup info request: {e}"))?;
        if resp.status() == reqwest::StatusCode::FORBIDDEN && attempt == 0 {
            *sid.lock().unwrap() = None;
            qbittorrent_ensure_login(client, rpc_url, username, password, sid).await?;
            continue;
        }
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let suffix = http_error_body_suffix(&body);
            return Err(anyhow::anyhow!(
                "qbittorrent cleanup info failed with status {status}{suffix}"
            ));
        }
        return resp
            .json::<Vec<QbtTorrentInfo>>()
            .await
            .map_err(|e| anyhow::anyhow!("qbittorrent cleanup parse failed: {e}"));
    }
    Err(anyhow::anyhow!(
        "qbittorrent cleanup info: too many auth retries"
    ))
}

async fn qbt_delete_torrents(
    client: &reqwest::Client,
    rpc_url: &str,
    username: &Option<String>,
    password: &Option<String>,
    sid: &Mutex<Option<String>>,
    hashes: &str,
) -> anyhow::Result<()> {
    let delete_url = format!("{}/api/v2/torrents/delete", rpc_url.trim_end_matches('/'));
    for attempt in 0u8..2 {
        let mut req = client
            .post(&delete_url)
            .form(&[("hashes", hashes), ("deleteFiles", "false")]);
        if let Some(ref s) = *sid.lock().unwrap() {
            req = req.header("Cookie", format!("SID={s}"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("qbittorrent cleanup delete request: {e}"))?;
        if resp.status() == reqwest::StatusCode::FORBIDDEN && attempt == 0 {
            *sid.lock().unwrap() = None;
            qbittorrent_ensure_login(client, rpc_url, username, password, sid).await?;
            continue;
        }
        check_qbt_response(resp, "cleanup delete").await?;
        return Ok(());
    }
    Err(anyhow::anyhow!(
        "qbittorrent cleanup delete: too many auth retries"
    ))
}

/// Only completed torrents that are stopped/paused are eligible for cleanup.
/// Actively seeding states (`uploading`, `stalledUP`, `queuedUP`, etc.) are
/// kept, matching Transmission's stopped-only cleanup semantics.
fn qbt_should_cleanup(progress: f64, state: &str) -> bool {
    let stopped = state.eq_ignore_ascii_case("pausedUP")
        || state.eq_ignore_ascii_case("pausedDL")
        || state.eq_ignore_ascii_case("stoppedUP")
        || state.eq_ignore_ascii_case("stoppedDL");
    let finished = progress >= 1.0 || state.ends_with("UP") || state.ends_with("up");
    stopped && finished
}

async fn qbittorrent_cleanup(
    client: &reqwest::Client,
    rpc_url: &str,
    username: &Option<String>,
    password: &Option<String>,
    sid: &Mutex<Option<String>>,
    download_dir: &Option<String>,
) {
    if let Err(e) = qbittorrent_ensure_login(client, rpc_url, username, password, sid).await {
        warn!("qbittorrent cleanup login failed: {e}");
        return;
    }

    let list = match qbt_torrents_info(client, rpc_url, username, password, sid).await {
        Ok(l) => l,
        Err(e) => {
            warn!("{e}");
            return;
        }
    };

    let completed: Vec<&str> = list
        .iter()
        .filter(|t| {
            qbt_should_cleanup(t.progress, &t.state)
                && path_matches(download_dir.as_deref(), t.save_path.as_deref())
        })
        .map(|t| t.hash.as_str())
        .collect();

    if completed.is_empty() {
        debug!("qbittorrent cleanup: nothing to remove");
        return;
    }

    let hashes = completed.join("|");
    match qbt_delete_torrents(client, rpc_url, username, password, sid, &hashes).await {
        Ok(()) => debug!(count = completed.len(), "qbittorrent cleanup done"),
        Err(e) => warn!("{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct FakeAriaState {
        items: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        removed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn fake_aria_cleanup(
        axum::extract::State(state): axum::extract::State<FakeAriaState>,
        axum::Json(req): axum::Json<serde_json::Value>,
    ) -> axum::Json<serde_json::Value> {
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req
            .get("params")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        match method {
            "aria2.tellStopped" => {
                let offset = params.first().and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let limit = params.get(1).and_then(|v| v.as_u64()).unwrap_or(1000) as usize;
                let items = state.items.lock().unwrap();
                let page: Vec<serde_json::Value> = items
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|(gid, dir)| serde_json::json!({"gid": gid, "dir": dir}))
                    .collect();
                axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "qat-rss",
                    "result": page
                }))
            }
            "aria2.removeDownloadResult" => {
                let Some(gid) = params.first().and_then(|v| v.as_str()) else {
                    return axum::Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": "qat-rss",
                        "error": {"message": "missing gid"}
                    }));
                };
                let before = state.items.lock().unwrap().len();
                state.items.lock().unwrap().retain(|(id, _)| id != gid);
                if state.items.lock().unwrap().len() != before {
                    state
                        .removed
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "qat-rss",
                    "result": "OK"
                }))
            }
            _ => axum::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": "qat-rss",
                "error": {"message": "unexpected method"}
            })),
        }
    }

    #[tokio::test]
    async fn aria2_cleanup_deletes_all_matching_items_across_pages() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let mut items: Vec<(String, String)> = Vec::new();
        for i in 0..1005 {
            items.push((format!("g{i}"), "/match".into()));
        }
        for i in 0..5 {
            items.push((format!("other{i}"), "/other".into()));
        }
        let state = FakeAriaState {
            items: Arc::new(std::sync::Mutex::new(items)),
            removed: Arc::new(AtomicUsize::new(0)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route("/jsonrpc", axum::routing::post(fake_aria_cleanup))
            .with_state(state.clone());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        crate::install_crypto_provider();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        aria2c_cleanup(
            &client,
            &format!("http://{addr}/jsonrpc"),
            "",
            &Some("/match".into()),
        )
        .await;

        assert_eq!(state.removed.load(Ordering::SeqCst), 1005);
        let remaining = state.items.lock().unwrap();
        assert_eq!(remaining.len(), 5);
        assert!(remaining.iter().all(|(_, dir)| dir == "/other"));
        handle.abort();
    }

    #[test]
    fn qbt_cleanup_only_removes_stopped_completed_torrents() {
        assert!(qbt_should_cleanup(1.0, "pausedUP"));
        assert!(qbt_should_cleanup(1.0, "stoppedUP"));
        assert!(qbt_should_cleanup(1.0, "pausedDL"));
        assert!(qbt_should_cleanup(1.0, "stoppedDL"));
        assert!(!qbt_should_cleanup(0.5, "pausedDL"));
        assert!(!qbt_should_cleanup(0.5, "uploading"));
        assert!(!qbt_should_cleanup(1.0, "uploading"));
        assert!(!qbt_should_cleanup(1.0, "stalledUP"));
        assert!(!qbt_should_cleanup(0.5, "downloading"));
        assert!(!qbt_should_cleanup(1.0, "checkingUP"));
    }

    #[test]
    fn qbt_presence_matches_v1_hash_fields() {
        let wanted: std::collections::HashSet<String> =
            ["c9b681348eb206d6e3a35fe8d4e98ab6e27412a5".to_owned()]
                .into_iter()
                .collect();
        let by_hash = QbtTorrentInfo {
            hash: "c9b681348eb206d6e3a35fe8d4e98ab6e27412a5".into(),
            infohash_v1: None,
            state: "stalledUP".into(),
            progress: 1.0,
            save_path: None,
        };
        assert!(qbt_torrent_matches(&by_hash, &wanted));

        let by_infohash_v1 = QbtTorrentInfo {
            hash: "8503fc6f4fa31aaf608bd4a04e250f13f8908124".into(),
            infohash_v1: Some("c9b681348eb206d6e3a35fe8d4e98ab6e27412a5".into()),
            state: "stalledUP".into(),
            progress: 1.0,
            save_path: None,
        };
        assert!(qbt_torrent_matches(&by_infohash_v1, &wanted));
        assert!(!qbt_torrent_matches(
            &by_hash,
            &["ffffffffffffffffffffffffffffffffffffffff".to_owned()]
                .into_iter()
                .collect()
        ));
    }

    #[test]
    fn cleanup_path_scope_matches_configured_download_dir() {
        assert!(path_matches(None, Some("/downloads")));
        assert!(path_matches(Some("/downloads"), Some("/downloads/")));
        assert!(!path_matches(Some("/downloads"), Some("/other")));
        assert!(!path_matches(Some("/downloads"), None));
    }

    #[test]
    fn aria2_missing_result_is_an_error() {
        let body = Aria2Response {
            result: None,
            error: None,
        };
        let err = aria2_result::<serde_json::Value>("aria2.addUri", body).unwrap_err();
        assert!(err.to_string().contains("missing result"));
    }

    #[test]
    fn aria2_null_result_is_an_error() {
        let body = Aria2Response {
            result: Some(serde_json::Value::Null),
            error: None,
        };
        let err = aria2_result::<serde_json::Value>("aria2.addUri", body).unwrap_err();
        assert!(err.to_string().contains("missing result"));
    }

    #[test]
    fn aria2_result_deserializes_payload() {
        let body = Aria2Response {
            result: Some(serde_json::json!("2089b05ecca3d829")),
            error: None,
        };
        let gid: String = aria2_result("aria2.addUri", body).unwrap();
        assert_eq!(gid, "2089b05ecca3d829");
    }

    #[tokio::test]
    async fn aria2_http_error_includes_jsonrpc_message() {
        async fn unauthorized() -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
            (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "qat-rss",
                    "error": {"code": 1, "message": "Unauthorized"}
                })),
            )
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/jsonrpc", axum::routing::post(unauthorized));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        crate::install_crypto_provider();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = aria2c_call::<serde_json::Value>(
            &client,
            &format!("http://{addr}/jsonrpc"),
            "",
            "aria2.tellStopped",
            vec![],
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("400 Bad Request"), "{msg}");
        assert!(msg.contains("Unauthorized"), "{msg}");
        handle.abort();
    }

    #[test]
    fn http_error_body_suffix_sanitizes_and_truncates() {
        assert_eq!(http_error_body_suffix("  \n\t "), "");
        assert_eq!(
            http_error_body_suffix("\u{feff}Invalid\ncredentials\r\n"),
            ": Invalid credentials"
        );
        let long = "x".repeat(250);
        let suffix = http_error_body_suffix(&long);
        assert!(suffix.starts_with(": x"));
        assert!(suffix.ends_with('…'));
        assert_eq!(suffix.chars().count(), 2 + 200 + 1);
    }

    #[tokio::test]
    async fn transmission_http_error_includes_response_body() {
        async fn unauthorized() -> (axum::http::StatusCode, &'static str) {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                "Invalid username or password",
            )
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/rpc", axum::routing::post(unauthorized));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        crate::install_crypto_provider();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = tr_call::<serde_json::Value>(
            &client,
            &format!("http://{addr}/rpc"),
            &Mutex::new(None),
            &None,
            "torrent-get",
            &serde_json::json!({}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("401 Unauthorized"), "{err}");
        assert!(err.contains("Invalid username or password"), "{err}");
        handle.abort();
    }

    #[tokio::test]
    async fn qbittorrent_http_errors_include_response_body() {
        async fn info_error() -> (axum::http::StatusCode, &'static str) {
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "disk full")
        }
        async fn add_error() -> (axum::http::StatusCode, &'static str) {
            (axum::http::StatusCode::FORBIDDEN, "Forbidden")
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route("/api/v2/torrents/info", axum::routing::get(info_error))
            .route("/api/v2/torrents/add", axum::routing::post(add_error));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        crate::install_crypto_provider();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");
        let info_err = qbt_torrents_info(&client, &base, &None, &None, &Mutex::new(None))
            .await
            .unwrap_err()
            .to_string();
        assert!(info_err.contains("500 Internal Server Error"), "{info_err}");
        assert!(info_err.contains("disk full"), "{info_err}");

        let resp = client
            .post(format!("{base}/api/v2/torrents/add"))
            .send()
            .await
            .unwrap();
        let add_err = check_qbt_response(resp, "add torrent")
            .await
            .unwrap_err()
            .to_string();
        assert!(add_err.contains("403 Forbidden"), "{add_err}");
        assert!(add_err.contains("Forbidden"), "{add_err}");
        handle.abort();
    }
}
