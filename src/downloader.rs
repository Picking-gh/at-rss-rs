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
}

impl DownloaderClient {
    pub fn new(dl: &ParsedDownloader) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("failed to build HTTP client (TLS backend unavailable?)");

        match dl.rpc_type.as_str() {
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
                let auth = match (&dl.username, &dl.password) {
                    (Some(u), Some(p)) if !u.is_empty() || !p.is_empty() => {
                        Some((u.clone(), p.clone()))
                    }
                    _ => None,
                };
                Self::Transmission {
                    rpc_url: dl.rpc_url.clone(),
                    session_id: Mutex::new(None),
                    auth,
                    client,
                    download_dir: dl.download_dir.clone(),
                }
            }
            _ => panic!("unknown downloader type: {}", dl.rpc_type),
        }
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
        }
    }

    pub async fn cleanup(&self) {
        match self {
            Self::Aria2c {
                rpc_url,
                token_prefix,
                client,
                ..
            } => {
                let _: Result<serde_json::Value, _> = aria2c_call(
                    client,
                    rpc_url,
                    token_prefix,
                    "aria2.purgeDownloadResult",
                    vec![],
                )
                .await;
            }
            Self::Transmission {
                rpc_url,
                session_id,
                auth,
                client,
                ..
            } => {
                transmission_cleanup(client, rpc_url, session_id, auth).await;
            }
        }
    }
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
        id: "at-rss",
        method: method.into(),
        params: all_params,
    };

    let resp = client
        .post(rpc_url)
        .json(&req)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("aria2c request ({method}): {e}"))?;

    let body: Aria2Response = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("aria2c response ({method}) decode: {e}"))?;

    if let Some(err) = body.error {
        return Err(anyhow::anyhow!(
            "aria2c error ({}): {}",
            method,
            err.message
        ));
    }

    serde_json::from_value(body.result.unwrap_or(serde_json::Value::Null))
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
            return Err(anyhow::anyhow!("transmission ({method}) status {status}"));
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
) {
    let args = TrTorrentGet {
        fields: vec!["id", "status", "isFinished", "percentDone"],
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
        .filter(|t| (t.is_finished || t.percent_done >= 1.0) && t.status == 0)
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
