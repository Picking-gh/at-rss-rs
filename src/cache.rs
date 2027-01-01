use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use serde::Deserialize;
use tracing::{debug, info, warn};

const CACHE_HEADER_V3: &str = "# qat-rss cache v3";
const LEGACY_NO_HASH_MARKER: &str = "!added-no-infohash";
/// Negative URL results are retried after this long so a URL that starts
/// serving a v1/hybrid torrent can recover without a process restart.
const UNSUPPORTED_TORRENT_CACHE_TTL: Duration = Duration::from_secs(3600);

/// Per-GUID processing state stored in a feed cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStatus {
    /// Successfully sent to a downloader (or its hashes/identity are already known).
    Added,
    /// Filtered out or no torrent link found; skipped on normal polls and
    /// re-evaluated only after a restart or config reload (or if the marker is
    /// ever explicitly removed).
    Skipped,
    /// Permanent fetch failure for the current feed entry (e.g. HTTP 4xx/oversized).
    Permanent,
}

impl CacheStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Skipped => "skipped",
            Self::Permanent => "permanent",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "added" => Self::Added,
            "permanent" => Self::Permanent,
            _ => Self::Skipped,
        }
    }
}

/// One cached feed entry.
#[derive(Debug, Clone)]
pub struct CacheItem {
    pub status: CacheStatus,
    /// Info-hashes associated with this GUID (informational; global dedup uses
    /// the cache-level `seen_hashes` set so updating a GUID never forgets old hashes).
    pub hashes: Vec<String>,
    /// Canonical magnet identity key for entries without a parseable btih.
    pub no_hash_key: Option<String>,
    /// Last time this entry's marker was written/changed (unix seconds).
    /// Used to expire permanent-failure markers even on active feeds.
    pub timestamp: u64,
}

impl PartialEq for CacheItem {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status
            && self.hashes == other.hashes
            && self.no_hash_key == other.no_hash_key
    }
}

impl Eq for CacheItem {}

impl CacheItem {
    pub fn added(hashes: Vec<String>, no_hash_key: Option<String>) -> Self {
        Self {
            status: CacheStatus::Added,
            hashes,
            no_hash_key,
            timestamp: 0,
        }
    }

    pub fn skipped() -> Self {
        Self {
            status: CacheStatus::Skipped,
            hashes: Vec::new(),
            no_hash_key: None,
            timestamp: 0,
        }
    }

    pub fn permanent() -> Self {
        Self {
            status: CacheStatus::Permanent,
            hashes: Vec::new(),
            no_hash_key: None,
            timestamp: 0,
        }
    }

    fn is_empty_skip(&self) -> bool {
        self.status != CacheStatus::Added && self.hashes.is_empty() && self.no_hash_key.is_none()
    }
}

/// Cached result of downloading/parsing a `.torrent` URL in this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentUrlResult {
    Hashes(Vec<String>),
    UnsupportedV2Only,
}

struct CachedTorrentUrlResult {
    result: TorrentUrlResult,
    recorded_at: Instant,
}

/// Data stored for each feed URL.
#[derive(Debug, Clone, Default)]
pub struct FeedCache {
    /// Map of GUID → processing state.
    pub items: HashMap<String, CacheItem>,
}

/// Persistent cache of processed feed items.
///
/// Text format v3:
/// - `F\tfeed_url\tguid\tstatus\thash1,hash2,...\tno_hash_key\ttimestamp_unix`
/// - `H\tinfohash` (global seen infohashes, never forgotten when a GUID changes)
/// - `N\tno_hash_key` (global cross-feed dedup keys for magnets without btih)
pub struct Cache {
    data: HashMap<String, FeedCache>,
    /// Global set of infohashes ever successfully associated with a downloader.
    seen_hashes: HashSet<String>,
    /// Global set of canonical no-btih magnet identity keys.
    seen_no_hash: HashSet<String>,
    /// In-memory URL→result cache for downloaded .torrent files, used to
    /// avoid re-downloading the same URL across candidates/poll cycles.
    /// Positive hash results persist for the process lifetime; negative
    /// `UnsupportedV2Only` results expire after `UNSUPPORTED_TORRENT_CACHE_TTL`.
    torrent_url_results: HashMap<String, CachedTorrentUrlResult>,
    file_path: PathBuf,
    /// Lazily rebuilt snapshot of `seen_hashes`.
    info_hashes: Arc<HashSet<String>>,
    /// Lazily rebuilt snapshot of `seen_no_hash`.
    no_hash_keys: Arc<HashSet<String>>,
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

        let loaded = if file_path.exists() {
            load_cache_file(&file_path)
        } else if let Some(old_at_path) = old_at_path.as_ref().filter(|p| p.exists()) {
            let mut loaded = load_cache_file(old_at_path);
            loaded.needs_rewrite = true;
            loaded
        } else if let Some(old_json_path) = old_json_paths.iter().find(|p| p.exists()) {
            // Migration: load old JSON format
            info!("migrating from JSON cache to text format");
            let loaded = load_json_cache(old_json_path);
            // Don't delete the old JSON file — user may check it
            loaded
        } else {
            debug!("no existing cache found, starting fresh");
            LoadedCache::default()
        };

        let cache = Self {
            data: loaded.data,
            seen_hashes: loaded.seen_hashes,
            seen_no_hash: loaded.seen_no_hash,
            torrent_url_results: HashMap::new(),
            file_path,
            info_hashes: Arc::new(HashSet::new()),
            no_hash_keys: Arc::new(HashSet::new()),
            dirty_hashes: Cell::new(true),
            dirty_disk: Cell::new(loaded.needs_rewrite),
        };
        Ok(cache)
    }

    /// Path of the lock file guarding the cache against concurrent daemon
    /// instances. Must be resolved without touching migration state.
    pub fn lock_path(cache_path: Option<&Path>) -> anyhow::Result<PathBuf> {
        let cache_file = if let Some(path) = cache_path {
            path.to_path_buf()
        } else {
            default_cache_dir()?.join("qat-rss-rs.cache")
        };
        Ok(cache_file.with_extension("lock"))
    }

    /// Get all cached items for a feed URL.
    pub fn get(&self, feed_url: &str) -> HashMap<String, CacheItem> {
        self.data
            .get(feed_url)
            .map(|fc| fc.items.clone())
            .unwrap_or_default()
    }

    /// Store/replace items for a feed URL.
    ///
    /// Updating a GUID never removes old hashes from the global seen sets.
    /// A non-empty skip result does not downgrade an existing `Added` entry.
    pub fn apply_items(&mut self, feed_url: &str, items: &HashMap<String, CacheItem>) {
        if items.is_empty() {
            return;
        }

        let mut new_hashes: Vec<String> = Vec::new();
        let mut new_no_hash_keys: Vec<String> = Vec::new();
        let mut feed_changed = false;

        {
            let entry = self.data.entry(feed_url.to_owned()).or_default();

            for (guid, item) in items {
                let existing = entry.items.get(guid);
                let should_update = match existing {
                    None => true,
                    Some(existing) => {
                        existing != item
                            && !(item.is_empty_skip() && existing.status == CacheStatus::Added)
                    }
                };
                if !should_update {
                    continue;
                }
                let mut stored = item.clone();
                stored.timestamp = now_secs();
                entry.items.insert(guid.clone(), stored);
                feed_changed = true;

                if item.status == CacheStatus::Added {
                    new_hashes.extend(item.hashes.iter().cloned());
                    if let Some(key) = &item.no_hash_key {
                        new_no_hash_keys.push(key.clone());
                    }
                }
            }
        }

        if feed_changed {
            let mut seen_changed = false;
            for hash in new_hashes {
                if self.seen_hashes.insert(hash) {
                    seen_changed = true;
                }
            }
            for key in new_no_hash_keys {
                if self.seen_no_hash.insert(key) {
                    seen_changed = true;
                }
            }
            if seen_changed {
                self.dirty_hashes.set(true);
            }
            self.dirty_disk.set(true);
        }
    }

    pub fn get_torrent_url_result(&mut self, url: &str) -> Option<TorrentUrlResult> {
        let expired = self.torrent_url_results.get(url).is_some_and(|entry| {
            matches!(entry.result, TorrentUrlResult::UnsupportedV2Only)
                && entry.recorded_at.elapsed() >= UNSUPPORTED_TORRENT_CACHE_TTL
        });
        if expired {
            self.torrent_url_results.remove(url);
            return None;
        }
        self.torrent_url_results
            .get(url)
            .map(|entry| entry.result.clone())
    }

    pub fn record_torrent_url_result(&mut self, url: &str, result: &TorrentUrlResult) {
        let recorded_at = Instant::now();
        match result {
            TorrentUrlResult::Hashes(hashes) if hashes.is_empty() => {}
            TorrentUrlResult::Hashes(hashes) => {
                let entry = self
                    .torrent_url_results
                    .entry(url.to_owned())
                    .or_insert_with(|| CachedTorrentUrlResult {
                        result: TorrentUrlResult::Hashes(Vec::new()),
                        recorded_at,
                    });
                entry.recorded_at = recorded_at;
                match &mut entry.result {
                    TorrentUrlResult::Hashes(existing) => {
                        for hash in hashes {
                            if !existing.contains(hash) {
                                existing.push(hash.clone());
                            }
                        }
                    }
                    TorrentUrlResult::UnsupportedV2Only => {
                        entry.result = TorrentUrlResult::Hashes(hashes.clone());
                    }
                }
            }
            TorrentUrlResult::UnsupportedV2Only => {
                self.torrent_url_results.insert(
                    url.to_owned(),
                    CachedTorrentUrlResult {
                        result: TorrentUrlResult::UnsupportedV2Only,
                        recorded_at,
                    },
                );
            }
        }
    }

    /// Record successfully added hashes/keys globally even if the owning GUID
    /// is not persisted (e.g. one of several candidates failed transiently).
    pub fn record_seen_hashes(&mut self, hashes: &[String], no_hash_keys: &[String]) {
        let mut changed = false;
        for hash in hashes {
            if self.seen_hashes.insert(hash.clone()) {
                changed = true;
            }
        }
        for key in no_hash_keys {
            if self.seen_no_hash.insert(key.clone()) {
                changed = true;
            }
        }
        if changed {
            self.dirty_hashes.set(true);
            self.dirty_disk.set(true);
        }
    }

    /// Remove one cached item for a feed (e.g. so a transient failure during
    /// a relaxed/re-evaluation pass is retried on the next normal cycle).
    /// Previously seen hashes remain in the global seen sets.
    pub fn remove_item(&mut self, feed_url: &str, guid: &str) {
        if let Some(fc) = self.data.get_mut(feed_url) {
            if fc.items.remove(guid).is_some() {
                self.dirty_disk.set(true);
            }
        }
    }

    fn refresh_hash_sets(&mut self) {
        if self.dirty_hashes.get() {
            self.info_hashes = Arc::new(self.seen_hashes.clone());
            self.no_hash_keys = Arc::new(self.seen_no_hash.clone());
            self.dirty_hashes.set(false);
        }
    }

    /// Return all globally known info-hashes across all feeds, including hashes
    /// retained from previous GUID revisions.
    pub fn all_info_hashes(&mut self) -> Arc<HashSet<String>> {
        self.refresh_hash_sets();
        Arc::clone(&self.info_hashes)
    }

    /// Return all globally known no-btih magnet identity keys.
    pub fn all_no_hash_keys(&mut self) -> Arc<HashSet<String>> {
        self.refresh_hash_sets();
        Arc::clone(&self.no_hash_keys)
    }

    /// Persist to disk (only if dirty) and clean up stale entries.
    pub fn flush(&mut self) {
        let cutoff = now_secs().saturating_sub(30 * 24 * 3600);

        // ── Cleanup: drop permanent-failure markers older than 30 days ──
        // Added and Skipped markers are retained: Skipped markers must keep
        // filtering unchanged entries out of re-evaluation, while Permanent
        // markers can recover after 30 days without waiting for a reload.
        let mut feeds_to_remove = Vec::new();
        let mut removed_any = false;
        for (url, fc) in self.data.iter_mut() {
            let before = fc.items.len();
            fc.items.retain(|_, item| {
                item.status != CacheStatus::Permanent || item.timestamp >= cutoff
            });
            if fc.items.len() != before {
                info!(
                    url = %crate::ssrf::redact_url(url),
                    removed = before - fc.items.len(),
                    "cleaned up stale permanent-failure items"
                );
                removed_any = true;
            }
            if fc.items.is_empty() {
                feeds_to_remove.push(url.clone());
            }
        }
        if removed_any {
            self.dirty_disk.set(true);
        }

        for url in &feeds_to_remove {
            self.data.remove(url);
        }
        if !feeds_to_remove.is_empty() {
            info!(count = feeds_to_remove.len(), "removed empty feeds");
            self.dirty_disk.set(true);
        }

        // ── Persist to disk ────────────────────────────────────────
        if self.dirty_disk.get() {
            if let Err(e) = save_cache_file(
                &self.file_path,
                &self.data,
                &self.seen_hashes,
                &self.seen_no_hash,
            ) {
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

#[derive(Default)]
struct LoadedCache {
    data: HashMap<String, FeedCache>,
    seen_hashes: HashSet<String>,
    seen_no_hash: HashSet<String>,
    needs_rewrite: bool,
}

fn load_cache_file(path: &Path) -> LoadedCache {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            warn!("failed to open cache file '{}': {e}", path.display());
            return LoadedCache::default();
        }
    };

    let mut loaded = LoadedCache::default();
    let reader = BufReader::new(file);
    let mut errors = 0u32;
    let mut version = 0u8;

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let trimmed_end = line.trim_end_matches(['\r', '\n']);
        if trimmed_end.trim().is_empty() {
            continue;
        }
        if trimmed_end.trim_start().starts_with('#') {
            if trimmed_end.trim() == CACHE_HEADER_V3 {
                version = 3;
            }
            continue;
        }
        if version == 0 {
            version = if trimmed_end.starts_with("F\t")
                || trimmed_end.starts_with("H\t")
                || trimmed_end.starts_with("N\t")
            {
                3
            } else {
                2
            };
        }
        if version == 3 {
            if !parse_v3_line(trimmed_end, &mut loaded) {
                errors += 1;
            }
        } else {
            loaded.needs_rewrite = true;
            if !parse_v2_line(trimmed_end, &mut loaded) {
                errors += 1;
            }
        }
    }

    if sanitize_legacy_v2_cache(&mut loaded) {
        loaded.needs_rewrite = true;
    }
    rebuild_seen_sets_from_added(&mut loaded);

    if errors > 0 {
        warn!(errors, path = %path.display(), "skipped malformed cache lines");
        let backup = path.with_extension("corrupt");
        match std::fs::copy(path, &backup) {
            Ok(_) => warn!(path = %backup.display(), "backed up malformed cache file"),
            Err(e) => warn!(%e, "failed to back up malformed cache file"),
        }
    }
    info!(
        entries = loaded.data.values().map(|fc| fc.items.len()).sum::<usize>(),
        hashes = loaded.seen_hashes.len(),
        no_hash_keys = loaded.seen_no_hash.len(),
        "loaded cache from text format"
    );

    loaded
}

/// True for obsolete BitTorrent v2 identity keys left by older builds:
/// either the temporary `v2:<sha256>` format or the older
/// `xt:["urn:btmh:..."]` canonical xt format.
fn is_legacy_v2_identity(key: &str) -> bool {
    if key.starts_with("v2:") {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    (lower.starts_with("xt:[") && lower.contains("urn:btmh:"))
        || (lower.starts_with("uri:magnet:") && lower.contains("xt=urn:btmh:"))
}

/// Drop identities left over from older builds that briefly supported
/// BitTorrent v2 identities. v2-only Added entries become Skipped; hybrid
/// entries keep their v1 hashes but lose the obsolete v2 key.
fn sanitize_legacy_v2_cache(loaded: &mut LoadedCache) -> bool {
    let mut changed = false;
    let before = loaded.seen_no_hash.len();
    loaded
        .seen_no_hash
        .retain(|key| !is_legacy_v2_identity(key));
    if loaded.seen_no_hash.len() != before {
        changed = true;
    }
    for fc in loaded.data.values_mut() {
        for item in fc.items.values_mut() {
            let has_v2_key = item
                .no_hash_key
                .as_deref()
                .is_some_and(is_legacy_v2_identity);
            if !has_v2_key {
                continue;
            }
            changed = true;
            if item.status == CacheStatus::Added && item.hashes.is_empty() {
                let timestamp = item.timestamp;
                *item = CacheItem::skipped();
                item.timestamp = timestamp;
            } else {
                item.no_hash_key = None;
            }
        }
    }
    changed
}

/// Ensure the global seen sets are consistent with persisted Added items.
fn rebuild_seen_sets_from_added(loaded: &mut LoadedCache) {
    let item_records: Vec<(String, CacheItem)> = loaded
        .data
        .values()
        .flat_map(|fc| {
            fc.items
                .iter()
                .map(|(guid, item)| (guid.clone(), item.clone()))
        })
        .collect();
    for (_, item) in item_records {
        if item.status == CacheStatus::Added {
            for hash in item.hashes {
                loaded.seen_hashes.insert(hash);
            }
            if let Some(key) = item.no_hash_key {
                loaded.seen_no_hash.insert(key);
            }
        }
    }
}

fn parse_v3_line(line: &str, loaded: &mut LoadedCache) -> bool {
    if let Some(rest) = line.strip_prefix("H\t") {
        if !rest.is_empty() {
            loaded.seen_hashes.insert(rest.to_owned());
        }
        return true;
    }
    if let Some(rest) = line.strip_prefix("N\t") {
        if !rest.is_empty() {
            loaded.seen_no_hash.insert(unescape_field(rest));
        }
        return true;
    }

    let mut fields = line.splitn(7, '\t');
    if fields.next() != Some("F") {
        return false;
    }
    let feed_url = unescape_field(fields.next().unwrap_or(""));
    let guid = unescape_field(fields.next().unwrap_or(""));
    if feed_url.is_empty() || guid.is_empty() {
        return false;
    }
    let status = CacheStatus::parse(fields.next().unwrap_or(""));
    let hashes: Vec<String> = fields
        .next()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let key_raw = fields.next().unwrap_or("");
    let no_hash_key = if key_raw.is_empty() {
        None
    } else {
        Some(unescape_field(key_raw))
    };
    let timestamp: u64 = fields.next().unwrap_or("0").parse().unwrap_or(0);
    let timestamp = if timestamp == 0 {
        now_secs()
    } else {
        timestamp
    };

    let item = CacheItem {
        status,
        hashes,
        no_hash_key,
        timestamp,
    };
    let entry = loaded.data.entry(feed_url).or_default();
    entry.items.insert(guid, item);
    true
}

fn parse_v2_line(line: &str, loaded: &mut LoadedCache) -> bool {
    let mut fields = line.splitn(4, '\t');
    let feed_url = match fields.next() {
        Some(f) if !f.is_empty() => unescape_field(f),
        _ => return false,
    };
    let guid = match fields.next() {
        Some(g) if !g.is_empty() => unescape_field(g),
        _ => return false,
    };
    let raw_hashes: Vec<&str> = fields
        .next()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .collect();
    let timestamp: u64 = fields.next().unwrap_or("0").parse().unwrap_or(0);

    let mut hashes = Vec::new();
    let mut no_hash_key = None;
    for hash in raw_hashes {
        if hash == LEGACY_NO_HASH_MARKER {
            no_hash_key = Some(format!("legacy:{feed_url}:{guid}"));
        } else {
            hashes.push(hash.to_owned());
        }
    }
    let mut item = if !hashes.is_empty() || no_hash_key.is_some() {
        CacheItem::added(hashes, no_hash_key)
    } else {
        CacheItem::skipped()
    };
    item.timestamp = if timestamp == 0 {
        now_secs()
    } else {
        timestamp
    };

    let entry = loaded.data.entry(feed_url).or_default();
    entry.items.insert(guid, item);
    true
}

fn save_cache_file(
    path: &Path,
    data: &HashMap<String, FeedCache>,
    seen_hashes: &HashSet<String>,
    seen_no_hash: &HashSet<String>,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp = path.with_extension("tmp");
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
    let mut file = std::fs::File::create(&tmp)?;

    writeln!(file, "{CACHE_HEADER_V3}")?;
    writeln!(
        file,
        "# Format: F\\tfeed_url\\tguid\\tstatus\\thashes\\tno_hash_key\\ttimestamp_unix"
    )?;
    writeln!(file, "# Format: H\\tinfohash")?;
    writeln!(file, "# Format: N\\tno_hash_key")?;

    // Sort by feed_url for stable output (diff-friendly)
    let mut feeds: Vec<_> = data.iter().collect();
    feeds.sort_by_key(|(url, _)| *url);

    for (feed_url, fc) in &feeds {
        // Sort GUIDs for stable output
        let mut items: Vec<_> = fc.items.iter().collect();
        items.sort_by_key(|(guid, _)| *guid);

        for (guid, item) in &items {
            writeln!(
                file,
                "F\t{}\t{}\t{}\t{}\t{}\t{}",
                escape_field(feed_url),
                escape_field(guid),
                item.status.as_str(),
                item.hashes.join(","),
                item.no_hash_key
                    .as_deref()
                    .map(escape_field)
                    .unwrap_or_default(),
                item.timestamp,
            )?;
        }
    }

    let mut hashes: Vec<_> = seen_hashes.iter().collect();
    hashes.sort();
    for hash in hashes {
        writeln!(file, "H\t{hash}")?;
    }

    let mut keys: Vec<_> = seen_no_hash.iter().collect();
    keys.sort();
    for key in keys {
        writeln!(file, "N\t{}", escape_field(key))?;
    }

    file.flush()?;
    file.sync_all()?;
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

#[derive(Deserialize)]
struct LegacyFeedCache {
    items: HashMap<String, Vec<String>>,
    #[serde(default)]
    timestamp: u64,
}

/// Load the old JSON format for one-time migration.
fn load_json_cache(path: &Path) -> LoadedCache {
    let parsed: HashMap<String, LegacyFeedCache> = match std::fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_else(|e| {
            warn!("failed to parse JSON cache during migration: {e}");
            HashMap::new()
        }),
        Err(e) => {
            warn!("failed to read JSON cache for migration: {e}");
            HashMap::new()
        }
    };

    let mut loaded = LoadedCache {
        needs_rewrite: true,
        ..LoadedCache::default()
    };
    for (feed_url, legacy) in parsed {
        let legacy_timestamp = if legacy.timestamp == 0 {
            now_secs()
        } else {
            legacy.timestamp
        };
        let entry = loaded.data.entry(feed_url.clone()).or_default();
        for (guid, raw_hashes) in legacy.items {
            let mut hashes = Vec::new();
            let mut no_hash_key = None;
            for hash in raw_hashes {
                if hash == LEGACY_NO_HASH_MARKER {
                    no_hash_key = Some(format!("legacy:{feed_url}:{guid}"));
                } else if !hash.is_empty() {
                    hashes.push(hash);
                }
            }
            let mut item = if !hashes.is_empty() || no_hash_key.is_some() {
                CacheItem::added(hashes, no_hash_key)
            } else {
                CacheItem::skipped()
            };
            item.timestamp = legacy_timestamp;
            entry.items.insert(guid, item);
        }
    }
    let _ = sanitize_legacy_v2_cache(&mut loaded);
    rebuild_seen_sets_from_added(&mut loaded);
    loaded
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

    fn test_cache() -> Cache {
        Cache {
            data: HashMap::new(),
            seen_hashes: HashSet::new(),
            seen_no_hash: HashSet::new(),
            torrent_url_results: HashMap::new(),
            file_path: PathBuf::from("/dev/null"),
            info_hashes: Arc::new(HashSet::new()),
            no_hash_keys: Arc::new(HashSet::new()),
            dirty_hashes: Cell::new(false),
            dirty_disk: Cell::new(false),
        }
    }

    fn temp_path(suffix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "qat-rss-cache-{suffix}-{}-{}.cache",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn field_escape_round_trip() {
        let original = "https://example.com/rss?x=1\tfoo\nbar\r\\baz";
        assert_eq!(unescape_field(&escape_field(original)), original);
    }

    #[test]
    fn seen_hashes_survive_guid_update() {
        let mut cache = test_cache();
        let mut first = HashMap::new();
        first.insert(
            "g1".to_owned(),
            CacheItem::added(vec!["oldhash".into()], None),
        );
        cache.apply_items("feed", &first);

        let mut changed = HashMap::new();
        changed.insert(
            "g1".to_owned(),
            CacheItem::added(vec!["newhash".into()], None),
        );
        cache.apply_items("feed", &changed);

        let item = cache.get("feed").remove("g1").unwrap();
        assert_eq!(item.hashes, vec!["newhash"]);
        let hashes = cache.all_info_hashes();
        assert!(hashes.contains("oldhash"));
        assert!(hashes.contains("newhash"));
    }

    #[test]
    fn skipped_result_does_not_downgrade_added_entry() {
        let mut cache = test_cache();
        let mut first = HashMap::new();
        first.insert(
            "g1".to_owned(),
            CacheItem::added(vec!["oldhash".into()], None),
        );
        cache.apply_items("feed", &first);

        let mut skipped = HashMap::new();
        skipped.insert("g1".to_owned(), CacheItem::skipped());
        cache.apply_items("feed", &skipped);

        let item = cache.get("feed").remove("g1").unwrap();
        assert_eq!(item.status, CacheStatus::Added);
        assert_eq!(item.hashes, vec!["oldhash"]);
    }

    #[test]
    fn explicit_cache_path_round_trips() {
        let path = temp_path("roundtrip");
        let mut cache = Cache::new(Some(&path)).unwrap();
        let mut items = HashMap::new();
        items.insert("g1".to_owned(), CacheItem::added(vec!["abc".into()], None));
        cache.apply_items("https://example.com/rss", &items);
        cache.flush();

        let reloaded = Cache::new(Some(&path)).unwrap();
        let item = reloaded
            .get("https://example.com/rss")
            .remove("g1")
            .unwrap();
        assert_eq!(item.hashes, vec!["abc"]);
        let mut reloaded = reloaded;
        assert!(reloaded.all_info_hashes().contains("abc"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remove_item_forces_reevaluation_next_cycle() {
        let mut cache = test_cache();
        let mut skipped = HashMap::new();
        skipped.insert("g1".to_owned(), CacheItem::skipped());
        cache.apply_items("feed", &skipped);
        cache.remove_item("feed", "g1");
        assert!(!cache.get("feed").contains_key("g1"));
        assert!(cache.dirty_disk.get());
    }

    #[test]
    fn torrent_url_results_are_cached_in_memory() {
        let mut cache = test_cache();
        assert!(cache
            .get_torrent_url_result("https://example.com/a.torrent")
            .is_none());
        cache.record_torrent_url_result(
            "https://example.com/a.torrent",
            &TorrentUrlResult::Hashes(vec!["abc".into()]),
        );
        assert_eq!(
            cache.get_torrent_url_result("https://example.com/a.torrent"),
            Some(TorrentUrlResult::Hashes(vec!["abc".to_owned()]))
        );
        cache.record_torrent_url_result(
            "https://example.com/b.torrent",
            &TorrentUrlResult::UnsupportedV2Only,
        );
        assert_eq!(
            cache.get_torrent_url_result("https://example.com/b.torrent"),
            Some(TorrentUrlResult::UnsupportedV2Only)
        );
        assert!(!cache.dirty_disk.get());
    }

    #[test]
    fn torrent_url_result_overwrites_negative_cache_and_expires() {
        let mut cache = test_cache();
        let url = "https://example.com/a.torrent";
        cache.record_torrent_url_result(url, &TorrentUrlResult::UnsupportedV2Only);
        assert_eq!(
            cache.get_torrent_url_result(url),
            Some(TorrentUrlResult::UnsupportedV2Only)
        );
        cache.record_torrent_url_result(url, &TorrentUrlResult::Hashes(vec!["abc".into()]));
        assert_eq!(
            cache.get_torrent_url_result(url),
            Some(TorrentUrlResult::Hashes(vec!["abc".into()]))
        );

        cache.torrent_url_results.get_mut(url).unwrap().result =
            TorrentUrlResult::UnsupportedV2Only;
        cache.torrent_url_results.get_mut(url).unwrap().recorded_at =
            Instant::now() - UNSUPPORTED_TORRENT_CACHE_TTL - Duration::from_secs(1);
        assert!(cache.get_torrent_url_result(url).is_none());
    }

    #[test]
    fn generic_magnet_keys_containing_btmh_text_are_not_sanitized() {
        let mut cache = test_cache();
        let mut items = HashMap::new();
        items.insert(
            "g1".to_owned(),
            CacheItem::added(vec![], Some("uri:magnet:?dn=urn:btmh:not-an-xt".into())),
        );
        cache.apply_items("feed", &items);
        let mut loaded = LoadedCache {
            data: cache.data,
            seen_hashes: cache.seen_hashes,
            seen_no_hash: cache.seen_no_hash,
            needs_rewrite: false,
        };
        assert!(!sanitize_legacy_v2_cache(&mut loaded));
        assert_eq!(loaded.data["feed"].items["g1"].status, CacheStatus::Added);
    }

    #[test]
    fn legacy_v2_identities_are_cleaned_up_on_load() {
        let path = temp_path("legacy-v2-id");
        let text = "# qat-rss cache v3\n\
F\thttps://example.com/rss\tv2only\tadded\t\tv2:deadbeef\t1700000000\n\
F\thttps://example.com/rss\thybrid\tadded\tabc123\tv2:deadbeef\t1700000000\n\
F\thttps://example.com/rss\toldxt\tadded\t\txt:[\"urn:btmh:1220abcd\"]\t1700000000\n\
N\tv2:deadbeef\n\
N\txt:[\"urn:btmh:1220abcd\"]\n";
        std::fs::write(&path, text).unwrap();
        let mut cache = Cache::new(Some(&path)).unwrap();
        let items = cache.get("https://example.com/rss");
        assert_eq!(items["v2only"].status, CacheStatus::Skipped);
        assert_eq!(items["hybrid"].status, CacheStatus::Added);
        assert_eq!(items["hybrid"].hashes, vec!["abc123"]);
        assert!(items["hybrid"].no_hash_key.is_none());
        assert_eq!(items["oldxt"].status, CacheStatus::Skipped);
        assert!(cache.all_no_hash_keys().is_empty());
        assert!(cache.dirty_disk.get());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn json_cache_migration_rebuilds_global_seen_sets() {
        let path = temp_path("json-migration");
        let json = r#"{
            "https://example.com/rss": {
                "items": {
                    "g1": ["abc123"],
                    "g2": ["!added-no-infohash"]
                },
                "timestamp": 1700000000
            }
        }"#;
        std::fs::write(&path, json).unwrap();
        let loaded = load_json_cache(&path);
        assert_eq!(
            loaded.data["https://example.com/rss"].items["g1"].status,
            CacheStatus::Added
        );
        assert!(loaded.seen_hashes.contains("abc123"));
        assert!(loaded
            .seen_no_hash
            .contains("legacy:https://example.com/rss:g2"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn recorded_seen_hash_survives_item_removal() {
        let mut cache = test_cache();
        cache.record_seen_hashes(&["keephash".into()], &[]);
        let hashes = cache.all_info_hashes();
        assert!(hashes.contains("keephash"));
    }

    #[test]
    fn no_hash_keys_are_global_and_separate_from_info_hashes() {
        let mut cache = test_cache();
        let mut added = HashMap::new();
        added.insert(
            "g1".to_owned(),
            CacheItem::added(vec![], Some("xt:[\"urn:btmh:1220abcd\"]".into())),
        );
        cache.apply_items("feed", &added);

        assert!(cache.all_info_hashes().is_empty());
        assert!(cache
            .all_no_hash_keys()
            .contains("xt:[\"urn:btmh:1220abcd\"]"));
    }

    #[test]
    fn new_skipped_marker_marks_dirty() {
        let mut cache = test_cache();
        let mut skipped = HashMap::new();
        skipped.insert("g1".to_owned(), CacheItem::skipped());
        cache.apply_items("feed", &skipped);
        assert!(cache.get("feed").contains_key("g1"));
        assert!(cache.dirty_disk.get());
    }

    #[test]
    fn skipped_markers_are_retained_but_permanent_markers_expire() {
        let path = temp_path("expire");
        let mut cache = Cache::new(Some(&path)).unwrap();
        let mut old_items = HashMap::new();
        old_items.insert("old_skip".to_owned(), CacheItem::skipped());
        old_items.insert("old_perm".to_owned(), CacheItem::permanent());
        cache.apply_items("feed", &old_items);
        cache
            .data
            .get_mut("feed")
            .unwrap()
            .items
            .get_mut("old_skip")
            .unwrap()
            .timestamp = 1;
        cache
            .data
            .get_mut("feed")
            .unwrap()
            .items
            .get_mut("old_perm")
            .unwrap()
            .timestamp = 1;

        cache.flush();
        let items = cache.get("feed");
        assert!(items.contains_key("old_skip"));
        assert!(!items.contains_key("old_perm"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_v2_cache_migrates_to_v3() {
        let path = temp_path("v2");
        let yaml = "# qat-rss cache v2\n# Format: feed_url\\tguid\\thash1\\ttimestamp_unix\nhttps://example.com/rss\tg1\tabc123\t1700000000\nhttps://example.com/rss\tg2\t!added-no-infohash\t1700000000\n";
        std::fs::write(&path, yaml).unwrap();

        let mut cache = Cache::new(Some(&path)).unwrap();
        let items = cache.get("https://example.com/rss");
        assert_eq!(items["g1"].status, CacheStatus::Added);
        assert_eq!(items["g1"].hashes, vec!["abc123"]);
        assert_eq!(items["g2"].status, CacheStatus::Added);
        assert!(items["g2"].no_hash_key.is_some());
        assert!(cache.all_info_hashes().contains("abc123"));
        assert_eq!(cache.all_no_hash_keys().len(), 1);

        cache.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(CACHE_HEADER_V3));
        let _ = std::fs::remove_file(&path);
    }
}
