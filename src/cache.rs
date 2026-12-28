use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// Data stored for each feed URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedCache {
    /// Map of GUID → info-hashes.
    pub items: HashMap<String, Vec<String>>,
    /// When this feed was last updated.
    pub timestamp: u64, // unix seconds
}

/// Persistent cache of processed feed items.
///
/// Uses a simple line-based text format for human readability and grep-friendliness.
/// Format: `feed_url\tguid\thash1,hash2,...\ttimestamp_unix`
pub struct Cache {
    data: HashMap<String, FeedCache>,
    file_path: PathBuf,
    /// Cached set of all known info-hashes (Arc for cheap clones).
    info_hashes: Arc<HashSet<String>>,
    dirty_hashes: Cell<bool>,
    /// True if in-memory data has changed since last disk flush.
    dirty_disk: Cell<bool>,
}

impl Cache {
    /// Load or create the cache file at `~/.cache/qat-rss-rs.cache`
    /// (or an explicit path). Uses `XDG_CACHE_HOME` when set.
    /// Falls back to legacy text/JSON cache files on first migration.
    pub fn new(cache_path: Option<&Path>) -> anyhow::Result<Self> {
        let (file_path, old_at_path, old_json_paths) = if let Some(path) = cache_path {
            (path.to_path_buf(), None, Vec::new())
        } else {
            let cache_dir = default_cache_dir()?;
            (
                cache_dir.join("qat-rss-rs.cache"),
                Some(cache_dir.join("at-rss-rs.cache")),
                vec![
                    cache_dir.join("at-rss-rs.json"),
                    cache_dir.join("at-rss.json"),
                ],
            )
        };

        // Migrate old cache file on first run
        if let Some(old_at_path) = &old_at_path {
            if !file_path.exists() && old_at_path.exists() {
                info!("migrating cache from at-rss-rs to qat-rss-rs");
                if let Err(e) = std::fs::rename(old_at_path, &file_path) {
                    warn!(%e, "failed to rename old cache file, loading it in place");
                }
            }
        }

        let (data, migrated) = if file_path.exists() {
            (load_cache_file(&file_path), false)
        } else if let Some(old_at_path) = old_at_path.as_ref().filter(|p| p.exists()) {
            (load_cache_file(old_at_path), true)
        } else if let Some(old_json_path) = old_json_paths.iter().find(|p| p.exists()) {
            // Migration: load old JSON format
            info!("migrating from JSON cache to text format");
            let data = load_json_cache(old_json_path);
            // Don't delete the old JSON file — user may check it
            (data, true)
        } else {
            debug!("no existing cache found, starting fresh");
            (HashMap::new(), false)
        };

        let cache = Self {
            data,
            file_path,
            info_hashes: Arc::new(HashSet::new()),
            dirty_hashes: Cell::new(true),
            dirty_disk: Cell::new(migrated),
        };
        Ok(cache)
    }

    /// Get all cached items for a feed URL (including empty-hash entries which
    /// indicate previously processed/skipped items).
    pub fn get(&self, feed_url: &str) -> HashMap<String, Vec<String>> {
        self.data
            .get(feed_url)
            .map(|fc| fc.items.clone())
            .unwrap_or_default()
    }

    /// Store items for a feed URL.
    ///
    /// If `overwrite` is false, existing entries with non-empty info-hashes
    /// are preserved.
    pub fn set(&mut self, feed_url: &str, items: &HashMap<String, Vec<String>>, overwrite: bool) {
        if items.is_empty() {
            return;
        }
        let entry = self
            .data
            .entry(feed_url.to_owned())
            .or_insert_with(|| FeedCache {
                items: HashMap::new(),
                timestamp: now_secs(),
            });
        let mut changed = false;
        for (guid, hashes) in items {
            let is_new = !entry.items.contains_key(guid);
            let existing = entry.items.entry(guid.clone()).or_default();
            if is_new {
                // A brand-new GUID (even with an empty "skipped" marker) must
                // mark the cache dirty so the marker is persisted.
                *existing = hashes.clone();
                changed = true;
                continue;
            }
            let differs = *existing != *hashes;
            // Always persist newly discovered non-empty hashes (including when a
            // GUID's torrent changed). When the incoming value is empty (filtered
            // or skipped), keep an existing non-empty hash on the first-fetch/
            // re-evaluation pass so we don't lose global dedup information.
            let should_update = differs && (!hashes.is_empty() || overwrite || existing.is_empty());
            if should_update {
                *existing = hashes.clone();
                changed = true;
            }
        }
        if changed {
            entry.timestamp = now_secs();
            self.dirty_hashes.set(true);
            self.dirty_disk.set(true);
        }
    }

    /// Remove entries whose GUID is no longer present in the feed.
    pub fn remove_not_in(&mut self, feed_url: &str, valid_guids: &HashSet<String>) {
        if let Some(entry) = self.data.get_mut(feed_url) {
            let before = entry.items.len();
            entry.items.retain(|guid, _| valid_guids.contains(guid));
            if entry.items.len() != before {
                entry.timestamp = now_secs();
                self.dirty_hashes.set(true);
                self.dirty_disk.set(true);
            }
        }
    }

    /// Return all known info-hashes across all feeds.
    /// Rebuilds lazily only when the cache has been mutated since last call.
    /// Returns an `Arc` so the set can outlive the MutexGuard.
    pub fn all_info_hashes(&mut self) -> Arc<HashSet<String>> {
        if self.dirty_hashes.get() {
            let mut hashes = HashSet::new();
            for fc in self.data.values() {
                for hlist in fc.items.values() {
                    for h in hlist {
                        hashes.insert(h.clone());
                    }
                }
            }
            self.info_hashes = Arc::new(hashes);
            self.dirty_hashes.set(false);
        }
        Arc::clone(&self.info_hashes)
    }

    /// Persist to disk (only if dirty) and clean up stale entries.
    pub fn flush(&mut self) {
        let cutoff = now_secs().saturating_sub(30 * 24 * 3600);

        // ── Cleanup: remove empty entries from feeds older than 30 days ──
        let mut feeds_to_remove = Vec::new();
        for (url, fc) in self.data.iter_mut() {
            if fc.timestamp < cutoff {
                let before = fc.items.len();
                fc.items.retain(|_, hashes| !hashes.is_empty());
                if fc.items.len() != before {
                    info!(url = %crate::ssrf::redact_url(url), removed = before - fc.items.len(), "cleaned up empty items from old feed");
                    fc.timestamp = now_secs();
                    self.dirty_hashes.set(true);
                    self.dirty_disk.set(true);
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
            self.dirty_hashes.set(true);
            self.dirty_disk.set(true);
        }

        // ── Persist to disk ────────────────────────────────────────
        if self.dirty_disk.get() {
            if let Err(e) = save_cache_file(&self.file_path, &self.data) {
                warn!("failed to save cache: {e}");
            } else {
                self.dirty_disk.set(false);
            }
        }
    }
}

// ── Text format I/O ─────────────────────────────────────────────────

fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Line format: feed_url\tguid\thash1,hash2,...\ttimestamp_unix
///
/// Lines starting with `#` are comments and ignored.
/// This format is human-readable, grep-friendly, and trivial to parse.
fn load_cache_file(path: &Path) -> HashMap<String, FeedCache> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            warn!("failed to open cache file '{}': {e}", path.display());
            return HashMap::new();
        }
    };

    let mut data: HashMap<String, FeedCache> = HashMap::new();
    let reader = BufReader::new(file);
    let mut errors = 0u32;

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let mut fields = line.splitn(4, '\t');
        let feed_url = match fields.next() {
            Some(f) if !f.is_empty() => unescape_field(f),
            _ => {
                errors += 1;
                continue;
            }
        };
        let guid = match fields.next() {
            Some(g) if !g.is_empty() => unescape_field(g),
            _ => {
                errors += 1;
                continue;
            }
        };
        let hashes: Vec<String> = fields
            .next()
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned())
            .collect();
        let timestamp: u64 = fields.next().unwrap_or("0").parse().unwrap_or(0);

        let entry = data
            .entry(feed_url.to_owned())
            .or_insert_with(|| FeedCache {
                items: HashMap::new(),
                timestamp: 0,
            });
        entry.items.insert(guid.to_owned(), hashes);
        if timestamp > entry.timestamp {
            entry.timestamp = timestamp;
        }
    }

    if errors > 0 {
        warn!(errors, path = %path.display(), "skipped malformed cache lines");
    }
    info!(
        entries = data.values().map(|fc| fc.items.len()).sum::<usize>(),
        "loaded cache from text format"
    );

    data
}

fn save_cache_file(path: &Path, data: &HashMap<String, FeedCache>) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;

    writeln!(file, "# qat-rss cache v2")?;
    writeln!(
        file,
        "# Format: feed_url\\tguid\\thash1,hash2,...\\ttimestamp_unix"
    )?;

    // Sort by feed_url for stable output (diff-friendly)
    let mut feeds: Vec<_> = data.iter().collect();
    feeds.sort_by_key(|(url, _)| *url);

    for (feed_url, fc) in &feeds {
        // Sort GUIDs for stable output
        let mut items: Vec<_> = fc.items.iter().collect();
        items.sort_by_key(|(guid, _)| *guid);

        for (guid, hashes) in &items {
            writeln!(
                file,
                "{}\t{}\t{}\t{}",
                escape_field(feed_url),
                escape_field(guid),
                hashes.join(","),
                fc.timestamp,
            )?;
        }
    }

    file.flush()?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }

    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::anyhow!("failed to rename cache file: {e}")
    })?;

    Ok(())
}

/// Load the old JSON format for one-time migration.
fn load_json_cache(path: &Path) -> HashMap<String, FeedCache> {
    match std::fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_else(|e| {
            warn!("failed to parse JSON cache during migration: {e}");
            HashMap::new()
        }),
        Err(e) => {
            warn!("failed to read JSON cache for migration: {e}");
            HashMap::new()
        }
    }
}

fn default_cache_dir() -> anyhow::Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg));
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow::anyhow!("HOME/XDG_CACHE_HOME environment variable not set"))?;
    Ok(Path::new(&home).join(".cache"))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_escape_round_trip() {
        let original = "https://example.com/rss?x=1\tfoo\nbar\r\\baz";
        assert_eq!(unescape_field(&escape_field(original)), original);
    }

    #[test]
    fn set_updates_changed_non_empty_hash_even_without_overwrite() {
        let mut cache = Cache {
            data: HashMap::new(),
            file_path: PathBuf::from("/dev/null"),
            info_hashes: Arc::new(HashSet::new()),
            dirty_hashes: Cell::new(false),
            dirty_disk: Cell::new(false),
        };
        let mut first = HashMap::new();
        first.insert("g1".to_owned(), vec!["oldhash".to_owned()]);
        cache.set("feed", &first, true);

        let mut changed = HashMap::new();
        changed.insert("g1".to_owned(), vec!["newhash".to_owned()]);
        cache.set("feed", &changed, false);

        assert_eq!(
            cache
                .get("feed")
                .get("g1")
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("newhash")
        );
    }

    #[test]
    fn set_preserves_non_empty_hash_when_incoming_empty_without_overwrite() {
        let mut cache = Cache {
            data: HashMap::new(),
            file_path: PathBuf::from("/dev/null"),
            info_hashes: Arc::new(HashSet::new()),
            dirty_hashes: Cell::new(false),
            dirty_disk: Cell::new(false),
        };
        let mut first = HashMap::new();
        first.insert("g1".to_owned(), vec!["oldhash".to_owned()]);
        cache.set("feed", &first, true);

        let mut skipped = HashMap::new();
        skipped.insert("g1".to_owned(), vec![]);
        cache.set("feed", &skipped, false);

        assert_eq!(
            cache
                .get("feed")
                .get("g1")
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("oldhash")
        );
    }

    #[test]
    fn explicit_cache_path_round_trips() {
        let path = std::env::temp_dir().join(format!(
            "qat-rss-cache-test-{}-{}.cache",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cache = Cache::new(Some(&path)).unwrap();
        let mut items = HashMap::new();
        items.insert("g1".to_owned(), vec!["abc".to_owned()]);
        cache.set("https://example.com/rss", &items, true);
        cache.flush();

        let reloaded = Cache::new(Some(&path)).unwrap();
        assert_eq!(
            reloaded
                .get("https://example.com/rss")
                .get("g1")
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("abc")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn set_new_empty_marker_marks_dirty() {
        let mut cache = Cache {
            data: HashMap::new(),
            file_path: PathBuf::from("/dev/null"),
            info_hashes: Arc::new(HashSet::new()),
            dirty_hashes: Cell::new(false),
            dirty_disk: Cell::new(false),
        };
        let mut skipped = HashMap::new();
        skipped.insert("g1".to_owned(), vec![]);
        cache.set("feed", &skipped, false);

        assert!(cache.get("feed").contains_key("g1"));
        assert!(cache.dirty_disk.get());
        assert!(cache.dirty_hashes.get());
    }
}
