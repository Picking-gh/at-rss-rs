use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tracing::{debug, info, warn};

/// Data stored for each feed URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedCache {
    /// Map of GUID → info-hashes.
    pub items: HashMap<String, Vec<String>>,
    /// When this feed was last updated.
    pub timestamp: u64, // unix seconds
}

/// Persistent, thread-safe cache of processed feed items.
///
/// Uses a simple file-backed JSON store with atomic writes.
pub struct Cache {
    data: HashMap<String, FeedCache>,
    file_path: PathBuf,
}

impl Cache {
    /// Load or create the cache file at `~/.cache/at-rss-rs.json`.
    pub fn new() -> anyhow::Result<Self> {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| anyhow::anyhow!("HOME environment variable not set"))?;
        let file_path = Path::new(&home).join(".cache").join("at-rss-rs.json");

        let data = match std::fs::read_to_string(&file_path) {
            Ok(contents) => {
                serde_json::from_str(&contents).unwrap_or_else(|e| {
                    warn!("failed to parse cache, starting fresh: {e}");
                    HashMap::new()
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!("no existing cache found, starting fresh");
                HashMap::new()
            }
            Err(e) => {
                warn!("failed to read cache file: {e}");
                HashMap::new()
            }
        };

        Ok(Self { data, file_path })
    }

    /// Get a copy of the items for a feed URL.
    pub fn get(&self, feed_url: &str) -> HashMap<String, Vec<String>> {
        self.data
            .get(feed_url)
            .map(|fc| fc.items.clone())
            .unwrap_or_default()
    }

    /// Store items for a feed URL.
    ///
    /// If `overwrite` is false, existing entries with non-empty info-hashes are preserved.
    pub fn set(&mut self, feed_url: &str, items: &HashMap<String, Vec<String>>, overwrite: bool) {
        if items.is_empty() {
            return;
        }
        let entry = self.data.entry(feed_url.to_owned()).or_insert_with(|| {
            FeedCache {
                items: HashMap::new(),
                timestamp: now_secs(),
            }
        });
        let mut changed = false;
        for (guid, hashes) in items {
            let existing = entry.items.entry(guid.clone()).or_default();
            if overwrite || existing.is_empty() {
                if *existing != *hashes {
                    *existing = hashes.clone();
                    changed = true;
                }
            }
        }
        if changed {
            entry.timestamp = now_secs();
        }
    }

    /// Remove entries whose GUID is no longer present in the feed.
    pub fn remove_not_in(&mut self, feed_url: &str, valid_guids: &HashSet<String>) {
        if let Some(entry) = self.data.get_mut(feed_url) {
            let before = entry.items.len();
            entry.items.retain(|guid, _| valid_guids.contains(guid));
            if entry.items.len() != before {
                entry.timestamp = now_secs();
            }
        }
    }

    /// Collect all known info-hashes across all feeds.
    pub fn all_info_hashes(&self) -> HashSet<String> {
        let mut set = HashSet::new();
        for fc in self.data.values() {
            for hashes in fc.items.values() {
                for h in hashes {
                    set.insert(h.clone());
                }
            }
        }
        set
    }

    /// Persist to disk and clean up stale entries (>30 days old, with empty info-hashes).
    pub fn flush(&mut self) {
        let cutoff = now_secs().saturating_sub(30 * 24 * 3600);

        // Clean up old empty items
        let mut feeds_to_remove = Vec::new();
        for (url, fc) in self.data.iter_mut() {
            if fc.timestamp < cutoff {
                let before = fc.items.len();
                fc.items.retain(|_, hashes| !hashes.is_empty());
                if fc.items.len() != before {
                    info!(%url, removed = before - fc.items.len(), "cleaned up empty items from old feed");
                    fc.timestamp = now_secs();
                }
            }
            if fc.items.is_empty() {
                feeds_to_remove.push(url.clone());
            }
        }

        for url in &feeds_to_remove {
            self.data.remove(url);
        }
        if !feeds_to_remove.is_empty() {
            info!(count = feeds_to_remove.len(), "removed empty feeds");
        }

        // Atomic write
        if let Err(e) = save_atomic(&self.file_path, &self.data) {
            warn!("failed to save cache: {e}");
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// Write data to `path` atomically: write to `.tmp` then rename.
fn save_atomic(path: &Path, data: &impl Serialize) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let json = serde_json::to_string_pretty(data)?;
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
