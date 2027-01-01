use std::{fmt, path::Path};

use serde::{Deserialize, Serialize};
use tracing::error;

use crate::zhconv;

// ── YAML config structs ────────────────────────────────────────────

/// Top-level mapping: task name → task config.
/// IndexMap preserves the user's task order across API writes.
pub type Config = indexmap::IndexMap<String, TaskConfig>;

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
        if masked.token.as_deref().is_some_and(|s| !s.is_empty()) {
            masked.token = Some("******".into());
        }
        if masked.username.as_deref().is_some_and(|s| !s.is_empty()) {
            masked.username = Some("******".into());
        }
        if masked.password.as_deref().is_some_and(|s| !s.is_empty()) {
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtracterConfig {
    pub tag: String,
    pub pattern: String,
}

/// Extracter with its regex compiled once at config-parse time.
#[derive(Debug, Clone)]
pub struct CompiledExtracter {
    pub tag: String,
    pub pattern: String,
    pub re: regex::Regex,
}

impl CompiledExtracter {
    pub fn new(tag: &str, pattern: &str) -> anyhow::Result<Self> {
        let re = regex::Regex::new(pattern)
            .map_err(|e| anyhow::anyhow!("invalid extracter pattern: {e}"))?;
        Ok(Self {
            tag: tag.to_lowercase(),
            pattern: pattern.to_owned(),
            re,
        })
    }
}

impl PartialEq for CompiledExtracter {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.pattern == other.pattern
    }
}

impl Eq for CompiledExtracter {}

// ── Internal parsed config ──────────────────────────────────────────

/// Full downloader configuration after parsing defaults and building the RPC URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDownloader {
    pub rpc_type: String, // "aria2c", "transmission", or "qbittorrent"
    pub rpc_url: String,
    pub token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub auto_clean_up: bool,
    pub download_dir: Option<String>,
}

/// Include filter state. `include: []` and `include: [""]` have
/// intentionally different meanings and must not collapse into the same
/// representation after keyword normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncludeFilter {
    /// No include restriction: download everything not excluded.
    All,
    /// Explicit pause: download nothing.
    None,
    /// One or more AND-groups; match if any group matches.
    Groups(Vec<Vec<String>>),
}

/// Pre-split filter keywords for O(1) evaluation (no split/trim per entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFilterConfig {
    pub include: IncludeFilter,
    pub exclude: Vec<Vec<String>>,
}

/// A fully parsed task ready to be run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTask {
    pub name: String,
    pub feeds: Vec<String>,
    pub downloaders: Vec<ParsedDownloader>,
    pub filter: Option<ParsedFilterConfig>,
    pub extracter: Option<CompiledExtracter>,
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

    if yaml.trim().is_empty() {
        return Ok(Vec::new());
    }

    // Parse the top-level map as raw values first so a structural/type error
    // in one task does not prevent the remaining valid tasks from loading.
    let raw: indexmap::IndexMap<String, serde_yaml_ng::Value> = serde_yaml_ng::from_str(&yaml)
        .map_err(|e| anyhow::anyhow!("failed to parse config: {}", e))?;

    if raw.is_empty() {
        return Ok(Vec::new());
    }

    let mut tasks = Vec::with_capacity(raw.len());
    for (name, value) in raw {
        let tc: TaskConfig = match serde_yaml_ng::from_value(value) {
            Ok(tc) => tc,
            Err(e) => {
                error!(task = %name, %e, "skipping structurally invalid task in config");
                continue;
            }
        };
        match parse_task(name.clone(), tc, cli_interval_min) {
            Ok(parsed) => tasks.push(parsed),
            Err(e) => {
                error!(task = %name, %e, "skipping invalid task in config");
            }
        }
    }
    Ok(tasks)
}

/// Validate a task configuration without running it.
pub fn validate_task_config(name: &str, tc: &TaskConfig) -> anyhow::Result<()> {
    parse_task(name.to_owned(), tc.clone(), 0).map(|_| ())
}

fn parse_task(name: String, tc: TaskConfig, cli_interval_min: u64) -> anyhow::Result<ParsedTask> {
    if tc.downloaders.is_empty() {
        anyhow::bail!("task {name:?}: must specify at least one downloader");
    }
    if tc.feeds.0.is_empty() {
        anyhow::bail!("task {name:?}: must specify at least one feed");
    }
    for feed in &tc.feeds.0 {
        let parsed = url::Url::parse(feed)
            .map_err(|e| anyhow::anyhow!("task {name:?}: invalid feed URL {feed:?}: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            anyhow::bail!("task {name:?}: feed URL must be an absolute http/https URL: {feed:?}");
        }
    }
    let extracter = match &tc.extracter {
        Some(ext) => {
            let tag = ext.tag.to_lowercase();
            if !matches!(
                tag.as_str(),
                "title" | "link" | "description" | "enclosure" | "guid"
            ) {
                anyhow::bail!("task {name:?}: unknown extracter tag {:?}", ext.tag);
            }
            Some(
                CompiledExtracter::new(&tag, &ext.pattern)
                    .map_err(|e| anyhow::anyhow!("task {name:?}: {e}"))?,
            )
        }
        None => None,
    };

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
    let filter = match &tc.filter {
        Some(f) => Some(parse_filter(f).map_err(|e| anyhow::anyhow!("task {name:?}: {e}"))?),
        None => None,
    };

    let interval_secs = interval_min
        .checked_mul(60)
        .ok_or_else(|| anyhow::anyhow!("task {name:?}: interval is too large"))?;

    Ok(ParsedTask {
        name,
        feeds: tc.feeds.0,
        downloaders,
        filter,
        extracter,
        interval_secs,
    })
}

pub(crate) fn parse_downloader(dl: &DownloaderConfig) -> anyhow::Result<ParsedDownloader> {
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
    if host.contains('/')
        || host.contains('?')
        || host.contains('#')
        || host.contains('@')
        || host.chars().any(|c| c.is_whitespace())
    {
        anyhow::bail!("invalid downloader host: {:?}", host);
    }
    // URL authority requires IPv6 literals to be bracketed.
    let host_url = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };

    let port = dl.port.unwrap_or(match rpc_type.as_str() {
        "qbittorrent" => DEFAULT_QBITTORRENT_PORT,
        "transmission" => DEFAULT_TRANSMISSION_PORT,
        _ => DEFAULT_ARIA2C_PORT,
    });

    let rpc_path =
        dl.rpc_path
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
    let rpc_url = format!("{scheme}://{host_url}:{port}{rpc_path}");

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

pub type RawConfig = indexmap::IndexMap<String, serde_yaml_ng::Value>;

/// Read the top-level YAML mapping without deserializing individual tasks.
/// Used by API write paths so tasks that currently fail deserialization are
/// preserved verbatim instead of being dropped when another task is edited.
pub fn read_config_values(path: &Path) -> anyhow::Result<RawConfig> {
    let yaml = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("failed to read config: {}", e))?;
    if yaml.trim().is_empty() {
        return Ok(RawConfig::new());
    }
    serde_yaml_ng::from_str(&yaml).map_err(|e| anyhow::anyhow!("failed to parse config: {}", e))
}

/// Read raw YAML config into a `Config` map, skipping structurally invalid
/// tasks so one bad task does not break the API for valid tasks.
pub fn read_config_raw(path: &Path) -> anyhow::Result<Config> {
    let raw = read_config_values(path)?;
    let mut config = Config::new();
    for (name, value) in raw {
        match serde_yaml_ng::from_value(value) {
            Ok(tc) => {
                config.insert(name, tc);
            }
            Err(e) => error!(task = %name, %e, "skipping structurally invalid task in config"),
        }
    }
    Ok(config)
}

fn parse_filter(filter: &FilterConfig) -> anyhow::Result<ParsedFilterConfig> {
    let include = match filter.include.as_slice() {
        [] => IncludeFilter::All,
        [only] if only.is_empty() => IncludeFilter::None,
        _ => IncludeFilter::Groups(split_filter_keywords(&filter.include, "include")?),
    };
    let exclude = split_filter_keywords(&filter.exclude, "exclude")?;
    Ok(ParsedFilterConfig { include, exclude })
}

/// Normalize and pre-split keyword groups (comma-separated strings → Vec<Vec<String>>).
/// Each group is t2s + lowered + split + trimmed. Done once at parse time to avoid
/// repeated split/trim on every feed entry evaluation.
///
/// Empty/blank groups are rejected because they would otherwise mean different
/// things depending on list length (especially `include: ["", "foo"]`).
fn split_filter_keywords(groups: &[String], field: &str) -> anyhow::Result<Vec<Vec<String>>> {
    let mut parsed = Vec::with_capacity(groups.len());
    for (idx, kw) in groups.iter().enumerate() {
        let keywords: Vec<String> = zhconv::normalize(kw)
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if keywords.is_empty() {
            anyhow::bail!(
                "filter {field} group #{} is empty or contains no keywords: {:?}",
                idx + 1,
                kw
            );
        }
        parsed.push(keywords);
    }
    Ok(parsed)
}

/// Apply restrictive permissions to a written config/cache temp file.
#[cfg(unix)]
fn apply_private_permissions(
    path: &Path,
    existing: Option<std::fs::Permissions>,
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = existing.unwrap_or_else(|| std::fs::Permissions::from_mode(0o600));
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn apply_private_permissions(
    _path: &Path,
    _existing: Option<std::fs::Permissions>,
) -> anyhow::Result<()> {
    Ok(())
}

fn write_config_yaml(path: &Path, yaml: &str) -> anyhow::Result<()> {
    use std::io::Write as _;

    let tmp = path.with_extension("tmp");
    let existing_permissions = std::fs::metadata(path).ok().map(|m| m.permissions());
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;

    let write_result = (|| -> anyhow::Result<()> {
        file.write_all(yaml.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = apply_private_permissions(&tmp, existing_permissions) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::anyhow!("failed to rename config file: {e}")
    })?;

    #[cfg(unix)]
    {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(dir_file) = std::fs::File::open(dir) {
            let _ = dir_file.sync_all();
        }
    }

    Ok(())
}

/// Write raw YAML values back atomically, preserving tasks that are not
/// deserializable as `TaskConfig` (and any unknown fields on other tasks).
pub fn write_config_values(path: &Path, config: &RawConfig) -> anyhow::Result<()> {
    let yaml = serde_yaml_ng::to_string(config)?;
    write_config_yaml(path, &yaml)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_task() -> TaskConfig {
        serde_yaml_ng::from_str(
            "downloaders:\n- type: aria2c\nfeeds:\n- https://example.com/rss.xml\n",
        )
        .expect("valid task")
    }

    #[test]
    fn example_config_is_valid() {
        let text = include_str!("../qat-rss.conf.example");
        let cfg: Config = serde_yaml_ng::from_str(text).expect("example YAML should parse");
        assert!(!cfg.is_empty());
        for (name, tc) in &cfg {
            validate_task_config(name, tc)
                .unwrap_or_else(|e| panic!("example task {name:?} is invalid: {e:#}"));
        }
    }

    #[test]
    fn validates_good_task() {
        let tc = base_task();
        assert!(validate_task_config("ok", &tc).is_ok());
    }

    #[test]
    fn rejects_unknown_downloader() {
        let mut tc = base_task();
        tc.downloaders[0].downloader_type = "bogus".into();
        assert!(validate_task_config("bad", &tc).is_err());
    }

    #[test]
    fn rejects_invalid_feed_url() {
        let mut tc = base_task();
        tc.feeds.0 = vec!["".into()];
        assert!(validate_task_config("bad", &tc).is_err());
        tc.feeds.0 = vec!["file:///etc/passwd".into()];
        assert!(validate_task_config("bad", &tc).is_err());
    }

    fn with_filter(yaml_filter: &str) -> TaskConfig {
        let yaml = format!(
            "downloaders:\n- type: aria2c\nfeeds:\n- https://example.com/rss.xml\n{yaml_filter}"
        );
        serde_yaml_ng::from_str(&yaml).expect("valid task yaml")
    }

    #[test]
    fn parses_filter_include_modes() {
        let all = with_filter("filter:\n  include: []\n");
        let parsed = parse_task("t".into(), all, 0).unwrap();
        assert!(matches!(parsed.filter.unwrap().include, IncludeFilter::All));

        let none = with_filter("filter:\n  include:\n  - \"\"\n");
        let parsed = parse_task("t".into(), none, 0).unwrap();
        assert!(matches!(
            parsed.filter.unwrap().include,
            IncludeFilter::None
        ));

        let groups = with_filter("filter:\n  include:\n  - \"1080p, hevc\"\n  - \"720p\"\n");
        let parsed = parse_task("t".into(), groups, 0).unwrap();
        match parsed.filter.unwrap().include {
            IncludeFilter::Groups(g) => {
                assert_eq!(g, vec![vec!["1080p", "hevc"], vec!["720p"]]);
            }
            other => panic!("unexpected include mode: {other:?}"),
        }
    }

    #[test]
    fn rejects_ambiguous_empty_filter_groups() {
        let mixed = with_filter("filter:\n  include:\n  - \"\"\n  - \"foo\"\n");
        assert!(validate_task_config("bad", &mixed).is_err());

        let double_empty = with_filter("filter:\n  include:\n  - \"\"\n  - \"\"\n");
        assert!(validate_task_config("bad", &double_empty).is_err());

        let empty_exclude = with_filter("filter:\n  exclude:\n  - \"\"\n");
        assert!(validate_task_config("bad", &empty_exclude).is_err());
    }

    #[test]
    fn load_config_skips_invalid_tasks_but_keeps_valid_ones() {
        let path = std::env::temp_dir().join(format!(
            "qat-rss-config-test-{}-{}.conf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let yaml = "good:\n  downloaders:\n  - type: aria2c\n  feeds:\n  - https://example.com/rss.xml\nbad:\n  downloaders:\n  - type: unknown\n  feeds:\n  - https://example.com/bad.xml\n";
        std::fs::write(&path, yaml).unwrap();
        let tasks = load_config(&path, 0).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "good");
    }

    #[test]
    fn load_config_skips_structurally_invalid_task() {
        let path = std::env::temp_dir().join(format!(
            "qat-rss-config-struct-test-{}-{}.conf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let yaml = "good:\n  downloaders:\n  - type: aria2c\n  feeds:\n  - https://example.com/rss.xml\nbad:\n  downloaders: nope\n  feeds: 123\n";
        std::fs::write(&path, yaml).unwrap();
        let tasks = load_config(&path, 0).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "good");
    }

    #[test]
    fn read_config_raw_skips_structurally_invalid_task() {
        let path = std::env::temp_dir().join(format!(
            "qat-rss-config-raw-test-{}-{}.conf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let yaml = "good:\n  downloaders:\n  - type: aria2c\n  feeds:\n  - https://example.com/rss.xml\nbad:\n  downloaders: nope\n";
        std::fs::write(&path, yaml).unwrap();
        let cfg = read_config_raw(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(cfg.contains_key("good"));
        assert!(!cfg.contains_key("bad"));
    }

    #[test]
    fn raw_config_write_preserves_structurally_invalid_task() {
        let path = std::env::temp_dir().join(format!(
            "qat-rss-config-preserve-test-{}-{}.conf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let yaml = "good:\n  downloaders:\n  - type: aria2c\n  feeds:\n  - https://example.com/rss.xml\nbad:\n  downloaders: nope\n";
        std::fs::write(&path, yaml).unwrap();
        let mut raw = read_config_values(&path).unwrap();
        assert!(raw.contains_key("bad"));
        let tc: TaskConfig = serde_yaml_ng::from_str(
            "downloaders:\n- type: aria2c\nfeeds:\n- https://example.com/new.xml\n",
        )
        .unwrap();
        raw.insert("new_task".into(), serde_yaml_ng::to_value(tc).unwrap());
        write_config_values(&path, &raw).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let reparsed: RawConfig = serde_yaml_ng::from_str(&written).unwrap();
        assert!(reparsed.contains_key("good"));
        assert!(reparsed.contains_key("new_task"));
        assert!(reparsed.contains_key("bad"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rejects_downloader_host_with_url_components() {
        let mut tc = base_task();
        tc.downloaders[0].host = Some("http://evil.example".into());
        assert!(validate_task_config("bad", &tc).is_err());

        tc.downloaders[0].host = Some("nas.local/path".into());
        assert!(validate_task_config("bad", &tc).is_err());
    }

    #[test]
    fn brackets_ipv6_downloader_host() {
        let mut tc = base_task();
        tc.downloaders[0].host = Some("::1".into());
        let parsed = parse_task("v6".into(), tc, 0).unwrap();
        assert_eq!(parsed.downloaders[0].rpc_url, "http://[::1]:6800/jsonrpc");
    }

    #[test]
    fn preserves_task_order_when_serializing() {
        let yaml = "z_task:\n  downloaders:\n  - type: aria2c\n  feeds:\n  - https://example.com/z.xml\na_task:\n  downloaders:\n  - type: aria2c\n  feeds:\n  - https://example.com/a.xml\n";
        let cfg: Config = serde_yaml_ng::from_str(yaml).expect("valid config");
        let out = serde_yaml_ng::to_string(&cfg).expect("serialize config");
        let z = out.find("z_task").expect("z_task present");
        let a = out.find("a_task").expect("a_task present");
        assert!(z < a, "task order should be preserved: {out}");
    }

    #[test]
    fn rejects_invalid_extracter_regex_and_tag() {
        let mut tc = base_task();
        tc.extracter = Some(ExtracterConfig {
            tag: "title".into(),
            pattern: "(".into(),
        });
        assert!(validate_task_config("bad", &tc).is_err());

        tc.extracter = Some(ExtracterConfig {
            tag: "title".into(),
            pattern: "abc".into(),
        });
        assert!(validate_task_config("ok", &tc).is_ok());

        tc.extracter = Some(ExtracterConfig {
            tag: "unknown".into(),
            pattern: "(abc)".into(),
        });
        assert!(validate_task_config("bad", &tc).is_err());
    }
}
