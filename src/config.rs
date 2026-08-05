use std::{collections::HashMap, fmt, path::Path};

use serde::{Deserialize, Serialize};

use crate::zhconv;

// ── YAML config structs ────────────────────────────────────────────

/// Top-level mapping: task name → task config
pub type Config = HashMap<String, TaskConfig>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskConfig {
    pub downloaders: Vec<DownloaderConfig>,
    #[serde(default)]
    pub feeds: OneOrManyStrings,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<FilterConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracter: Option<ExtracterConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
}

/// Accepts either a single feed URL string or an array of feed URL strings.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
#[derive(Default)]
pub struct OneOrManyStrings(pub Vec<String>);

impl<'de> Deserialize<'de> for OneOrManyStrings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = OneOrManyStrings;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a string or a list of strings")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OneOrManyStrings(vec![v.to_owned()]))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut urls = Vec::new();
                while let Some(url) = seq.next_element::<String>()? {
                    urls.push(url);
                }
                Ok(OneOrManyStrings(urls))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloaderConfig {
    #[serde(rename = "type")]
    pub downloader_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(rename = "rpcPath", skip_serializing_if = "Option::is_none")]
    pub rpc_path: Option<String>,
    #[serde(rename = "useHttps", skip_serializing_if = "Option::is_none")]
    pub use_https: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(rename = "autoCleanUp", skip_serializing_if = "Option::is_none")]
    pub auto_clean_up: Option<bool>,
    #[serde(rename = "downloadDir", skip_serializing_if = "Option::is_none")]
    pub download_dir: Option<String>,
}

/// Mask credentials when serializing for API responses.
impl DownloaderConfig {
    pub fn mask_credentials(&self) -> Self {
        let mut masked = self.clone();
        if masked.token.is_some() {
            masked.token = Some("******".into());
        }
        if masked.username.is_some() {
            masked.username = Some("******".into());
        }
        if masked.password.is_some() {
            masked.password = Some("******".into());
        }
        masked
    }
}

impl TaskConfig {
    /// Return a copy with all downloader credentials masked.
    pub fn mask_credentials(&self) -> Self {
        let mut masked = self.clone();
        masked.downloaders = self
            .downloaders
            .iter()
            .map(|d| d.mask_credentials())
            .collect();
        masked
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtracterConfig {
    pub tag: String,
    pub pattern: String,
}

// ── Internal parsed config ──────────────────────────────────────────

/// Full downloader configuration after parsing defaults and building the RPC URL.
#[derive(Debug, Clone)]
pub struct ParsedDownloader {
    pub rpc_type: String, // "aria2c", "transmission", or "qbittorrent"
    pub rpc_url: String,
    pub token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub auto_clean_up: bool,
    pub download_dir: Option<String>,
}

/// Pre-split filter keywords for O(1) evaluation (no split/trim per entry).
#[derive(Debug, Clone)]
pub struct ParsedFilterConfig {
    pub include: Vec<Vec<String>>,
    pub exclude: Vec<Vec<String>>,
}

/// A fully parsed task ready to be run.
#[derive(Debug, Clone)]
pub struct ParsedTask {
    pub name: String,
    pub feeds: Vec<String>,
    pub downloaders: Vec<ParsedDownloader>,
    pub filter: Option<ParsedFilterConfig>,
    pub extracter: Option<ExtracterConfig>,
    pub interval_secs: u64,
}

// ── Defaults ────────────────────────────────────────────────────────

const DEFAULT_ARIA2C_HOST: &str = "localhost";
const DEFAULT_ARIA2C_PORT: u16 = 6800;
const DEFAULT_ARIA2C_RPC_PATH: &str = "/jsonrpc";
const DEFAULT_TRANSMISSION_HOST: &str = "localhost";
const DEFAULT_TRANSMISSION_PORT: u16 = 9091;
const DEFAULT_TRANSMISSION_RPC_PATH: &str = "/transmission/rpc";
const DEFAULT_QBITTORRENT_HOST: &str = "localhost";
const DEFAULT_QBITTORRENT_PORT: u16 = 8080;
const DEFAULT_FETCH_INTERVAL_MIN: u64 = 10;

// ── Loading & parsing ───────────────────────────────────────────────

/// Load the YAML config file and parse into a list of `ParsedTask`s.
pub fn load_config(path: &Path, cli_interval_min: u64) -> anyhow::Result<Vec<ParsedTask>> {
    let yaml = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("failed to read config {}: {}", path.display(), e))?;

    let raw: Config = serde_yaml::from_str(&yaml)
        .map_err(|e| anyhow::anyhow!("failed to parse config: {}", e))?;

    if raw.is_empty() {
        return Ok(Vec::new());
    }

    let mut tasks = Vec::with_capacity(raw.len());
    for (name, tc) in raw {
        if tc.downloaders.is_empty() {
            anyhow::bail!("task {name:?}: must specify at least one downloader");
        }
        if tc.feeds.0.is_empty() {
            anyhow::bail!("task {name:?}: must specify at least one feed");
        }
        let parsed = parse_task(name, tc, cli_interval_min)?;
        tasks.push(parsed);
    }
    Ok(tasks)
}

fn parse_task(name: String, tc: TaskConfig, cli_interval_min: u64) -> anyhow::Result<ParsedTask> {
    let interval_min = tc.interval.unwrap_or(0);
    let interval_min = if interval_min > 0 {
        interval_min
    } else if cli_interval_min > 0 {
        cli_interval_min
    } else {
        DEFAULT_FETCH_INTERVAL_MIN
    };

    let downloaders: Vec<_> = tc
        .downloaders
        .into_iter()
        .map(|d| parse_downloader(&d))
        .collect::<anyhow::Result<_>>()
        .map_err(|e| anyhow::anyhow!("task {name:?}: {e}"))?;

    // Normalize filter keywords: lowercase + traditional→simplified, pre-split groups
    let filter = tc.filter.map(|f| ParsedFilterConfig {
        include: split_filter_keywords(&f.include),
        exclude: split_filter_keywords(&f.exclude),
    });

    Ok(ParsedTask {
        name,
        feeds: tc.feeds.0,
        downloaders,
        filter,
        extracter: tc.extracter,
        interval_secs: interval_min * 60,
    })
}

fn parse_downloader(dl: &DownloaderConfig) -> anyhow::Result<ParsedDownloader> {
    let rpc_type = dl.downloader_type.to_lowercase();
    if rpc_type != "aria2c" && rpc_type != "transmission" && rpc_type != "qbittorrent" {
        anyhow::bail!("unknown downloader type: {}", dl.downloader_type);
    }

    let host = dl
        .host
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(match rpc_type.as_str() {
            "qbittorrent" => DEFAULT_QBITTORRENT_HOST,
            "transmission" => DEFAULT_TRANSMISSION_HOST,
            _ => DEFAULT_ARIA2C_HOST,
        });

    let port = dl.port.unwrap_or(match rpc_type.as_str() {
        "qbittorrent" => DEFAULT_QBITTORRENT_PORT,
        "transmission" => DEFAULT_TRANSMISSION_PORT,
        _ => DEFAULT_ARIA2C_PORT,
    });

    let rpc_path = dl
        .rpc_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(match rpc_type.as_str() {
            "transmission" => DEFAULT_TRANSMISSION_RPC_PATH,
            "aria2c" => DEFAULT_ARIA2C_RPC_PATH,
            _ => "",
        });

    let rpc_path = if rpc_path.is_empty() || rpc_path.starts_with('/') {
        rpc_path.to_owned()
    } else {
        format!("/{rpc_path}")
    };

    let scheme = if dl.use_https.unwrap_or(false) {
        "https"
    } else {
        "http"
    };
    let rpc_url = format!("{scheme}://{host}:{port}{rpc_path}");

    Ok(ParsedDownloader {
        rpc_type,
        rpc_url,
        token: dl.token.clone().filter(|s| !s.is_empty()),
        username: dl.username.clone().filter(|s| !s.is_empty()),
        password: dl.password.clone().filter(|s| !s.is_empty()),
        auto_clean_up: dl.auto_clean_up.unwrap_or(false),
        download_dir: dl.download_dir.clone().filter(|s| !s.is_empty()),
    })
}

// ── YAML read/write with lock ───────────────────────────────────────

/// Read raw YAML config into a `Config` map.
pub fn read_config_raw(path: &Path) -> anyhow::Result<Config> {
    let yaml = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("failed to read config: {}", e))?;
    serde_yaml::from_str(&yaml).map_err(|e| anyhow::anyhow!("failed to parse config: {}", e))
}

/// Normalize and pre-split keyword groups (comma-separated strings → Vec<Vec<String>>).
/// Each group is t2s + lowered + split + trimmed. Done once at parse time to avoid
/// repeated split/trim on every feed entry evaluation.
fn split_filter_keywords(groups: &[String]) -> Vec<Vec<String>> {
    groups
        .iter()
        .map(|kw| {
            zhconv::normalize(kw)
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .collect()
}

/// Write a `Config` map back to the YAML file atomically (tmp + rename).
pub fn write_config_raw(path: &Path, config: &Config) -> anyhow::Result<()> {
    let yaml = serde_yaml::to_string(config)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &yaml)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
