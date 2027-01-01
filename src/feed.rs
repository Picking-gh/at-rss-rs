use std::collections::HashSet;

use anyhow::Context;
use feed_rs::model::Entry;
use tracing::{debug, warn};

use crate::{
    config::{CompiledExtracter, IncludeFilter, ParsedFilterConfig},
    zhconv,
};

/// Result of processing a feed item: a torrent to be downloaded.
#[derive(Debug)]
pub struct TorrentItem {
    pub url: String,
    pub info_hashes: Vec<String>,
    /// Canonical magnet identity key used for global dedup when the magnet has
    /// no btih infohash. `None` otherwise.
    pub no_hash_key: Option<String>,
}

/// One actionable candidate found in a feed entry.
pub enum EntryCandidate {
    /// Ready to send to a downloader (magnet link, or enclosure URL whose
    /// infohash was derived from the URL itself).
    Torrent(TorrentItem),
    /// A .torrent file URL that must be downloaded to compute its infohash.
    FetchTorrent(String),
}

/// Outcome of evaluating a feed entry.
pub enum EntryAction {
    /// All actionable torrents found in the entry (trick mode and normal
    /// enclosure mode can both return multiple candidates).
    Candidates(Vec<EntryCandidate>),
    /// Item was skipped (filters, already processed, or no torrent found).
    /// The Vec carries any info-hashes that were discovered but already known
    /// globally — stored to prevent re-evaluation on subsequent cycles.
    Skip(Vec<String>),
}

/// Outcome of processing one torrent/magnet URL within an entry.
enum UrlResult {
    /// Actionable torrent whose infohash is already known from the URL.
    Torrent(TorrentItem),
    /// A .torrent file URL that needs an async download.
    FetchTorrent(String),
    /// Info-hashes that are already known globally; should be recorded in
    /// cache but don't require action now.
    Known(Vec<String>),
    /// Not a usable torrent URL.
    Skip,
}

/// Maximum feed body size (10 MiB), to bound memory on untrusted feeds.
const MAX_FEED_SIZE: usize = 10 << 20;

enum LimitedBodyError {
    TooLarge,
    Read(reqwest::Error),
}

async fn read_body_limited(
    mut resp: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, LimitedBodyError> {
    if let Some(len) = resp.content_length() {
        if len > max as u64 {
            return Err(LimitedBodyError::TooLarge);
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(LimitedBodyError::Read)? {
        if body.len().saturating_add(chunk.len()) > max {
            return Err(LimitedBodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn is_magnet_url(url: &str) -> bool {
    strip_ascii_prefix_ignore_case(url, "magnet:").is_some()
}

fn is_http_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https"))
}

fn is_torrent_url(url: &str) -> bool {
    if is_magnet_url(url) {
        return true;
    }
    match url::Url::parse(url) {
        Ok(parsed) => parsed.path().to_ascii_lowercase().ends_with(".torrent"),
        Err(_) => url.to_ascii_lowercase().ends_with(".torrent"),
    }
}

/// Result of a feed fetch, distinguishing retryable and permanent failures.
pub enum FeedFetchResult {
    Fetched(FeedParser),
    Retryable,
    Permanent,
}

fn is_permanent_http_status(status: reqwest::StatusCode) -> bool {
    status.is_client_error()
        && status != reqwest::StatusCode::REQUEST_TIMEOUT
        && status != reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// Fetches and parses an RSS/Atom feed, then processes items.
pub struct FeedParser {
    pub(crate) items: Vec<Entry>,
    filter: Option<ParsedFilterConfig>,
    extracter: Option<CompiledExtracter>,
}

impl FeedParser {
    /// Fetch and parse a feed. Returns `None` on network/parse errors (logged).
    pub async fn fetch(
        feed_url: &str,
        client: &reqwest::Client,
        filter: Option<ParsedFilterConfig>,
        extracter: Option<CompiledExtracter>,
        allow_private_network: bool,
    ) -> anyhow::Result<FeedFetchResult> {
        if !allow_private_network {
            if let Err(reason) = crate::ssrf::ensure_public_url_str(feed_url) {
                warn!(url = %crate::ssrf::redact_url(feed_url), %reason, "blocked feed URL");
                return Ok(FeedFetchResult::Permanent);
            }
        }

        let resp = match client.get(feed_url).send().await {
            Ok(r) => r,
            Err(e) => {
                if !allow_private_network && crate::ssrf::is_blocked_request_error(&e) {
                    warn!(url = %crate::ssrf::redact_url(feed_url), "feed request blocked by network policy");
                    return Ok(FeedFetchResult::Permanent);
                }
                let e = e.without_url();
                warn!(url = %crate::ssrf::redact_url(feed_url), "failed to fetch feed: {e}");
                return Ok(FeedFetchResult::Retryable);
            }
        };

        let status = resp.status();
        if !status.is_success() {
            warn!(url = %crate::ssrf::redact_url(feed_url), %status, "feed fetch returned non-2xx status");
            return Ok(if is_permanent_http_status(status) {
                FeedFetchResult::Permanent
            } else {
                FeedFetchResult::Retryable
            });
        }

        let body = match read_body_limited(resp, MAX_FEED_SIZE).await {
            Ok(b) => b,
            Err(LimitedBodyError::TooLarge) => {
                warn!(url = %crate::ssrf::redact_url(feed_url), "feed body exceeds {MAX_FEED_SIZE} bytes, skipping");
                return Ok(FeedFetchResult::Permanent);
            }
            Err(LimitedBodyError::Read(e)) => {
                let e = e.without_url();
                warn!(url = %crate::ssrf::redact_url(feed_url), "failed to read feed body: {e}");
                return Ok(FeedFetchResult::Retryable);
            }
        };

        let feed = match feed_rs::parser::parse(&body[..]) {
            Ok(f) => f,
            Err(e) => {
                warn!(url = %crate::ssrf::redact_url(feed_url), "failed to parse feed: {e}");
                return Ok(FeedFetchResult::Retryable);
            }
        };

        Ok(FeedFetchResult::Fetched(Self {
            items: feed.entries,
            filter,
            extracter,
        }))
    }

    /// Evaluate a single entry synchronously (no network I/O).
    /// Returns `EntryCandidate::FetchTorrent` for .torrent URLs that need async download.
    pub fn evaluate_entry(&self, entry: &Entry, known_hashes: &HashSet<String>) -> EntryAction {
        let title = entry
            .title
            .as_ref()
            .map(|t| t.content.clone())
            .unwrap_or_default();

        if self.should_skip(&title) {
            return EntryAction::Skip(vec![]);
        }

        debug!(%title, "evaluating item");

        // Trick mode: use extracter regex on a specific tag
        if let Some(ext) = &self.extracter {
            return self.try_extract_trick(entry, ext, known_hashes);
        }

        // Normal mode: look at enclosures / media links
        self.try_extract_enclosure(entry, known_hashes)
    }

    // ── Filter logic ───────────────────────────────────────────────

    fn should_skip(&self, title: &str) -> bool {
        let filter = match &self.filter {
            Some(f) => f,
            None => return false, // no filter → download everything
        };
        // t2s + lowercase here; filter keywords are already normalized at config parse time.
        let title = zhconv::t2s(title).to_lowercase();

        for kw_group in &filter.exclude {
            if all_keywords_match(&title, kw_group) {
                return true;
            }
        }

        match &filter.include {
            IncludeFilter::All => false,
            IncludeFilter::None => true,
            IncludeFilter::Groups(groups) => !groups
                .iter()
                .any(|kw_group| all_keywords_match(&title, kw_group)),
        }
    }

    // ── Trick mode (extracter) ──────────────────────────────────────

    fn try_extract_trick(
        &self,
        entry: &Entry,
        ext: &CompiledExtracter,
        known_hashes: &HashSet<String>,
    ) -> EntryAction {
        let values = get_tag_values(entry, &ext.tag);
        let mut known_hashes_acc: Vec<String> = Vec::new();
        let mut ready: Vec<EntryCandidate> = Vec::new();
        let mut seen_in_entry: HashSet<String> = HashSet::new();
        for value in values {
            for caps in ext.re.captures_iter(&value) {
                // Accept both the documented one-capture-group form and a
                // plain full-match pattern (as used by the example config).
                let matched = match caps.get(1).or_else(|| caps.get(0)) {
                    Some(m) => m,
                    None => continue,
                };
                let hash = match normalize_infohash(matched.as_str()) {
                    Ok(h) => h,
                    Err(_) => continue,
                };
                if known_hashes.contains(&hash) {
                    known_hashes_acc.push(hash);
                    continue;
                }
                if !seen_in_entry.insert(hash.clone()) {
                    continue;
                }
                let magnet = format!("magnet:?xt=urn:btih:{hash}");
                debug!(magnet = %crate::ssrf::redact_url(&magnet), "found magnet (trick)");
                ready.push(EntryCandidate::Torrent(TorrentItem {
                    url: magnet,
                    info_hashes: vec![hash],
                    no_hash_key: None,
                }));
            }
        }
        if !ready.is_empty() {
            return EntryAction::Candidates(ready);
        }
        debug!("extracter did not match, skipping");
        EntryAction::Skip(known_hashes_acc)
    }

    // ── Enclosure mode ──────────────────────────────────────────────

    fn try_extract_enclosure(&self, entry: &Entry, known_hashes: &HashSet<String>) -> EntryAction {
        let mut found_enclosure = false;
        let mut known_hashes_acc: Vec<String> = Vec::new();
        let mut candidates: Vec<EntryCandidate> = Vec::new();
        let mut seen_urls: HashSet<String> = HashSet::new();

        let collect_url = |url: &str,
                           seen_urls: &mut HashSet<String>,
                           candidates: &mut Vec<EntryCandidate>,
                           known_hashes_acc: &mut Vec<String>| {
            if !seen_urls.insert(url.to_owned()) {
                return;
            }
            match self.handle_torrent_url(url, known_hashes) {
                UrlResult::Torrent(item) => candidates.push(EntryCandidate::Torrent(item)),
                UrlResult::FetchTorrent(url) => candidates.push(EntryCandidate::FetchTorrent(url)),
                UrlResult::Known(hashes) => known_hashes_acc.extend(hashes),
                UrlResult::Skip => {}
            }
        };

        // ── Check <enclosure> elements (feed-rs puts them in entry.media) ─
        for mobj in &entry.media {
            for mc in &mobj.content {
                if let Some(ref media_url) = mc.url {
                    let url = media_url.as_str();
                    let is_torrent = mc
                        .content_type
                        .as_ref()
                        .map(|mime| {
                            mime.as_str()
                                .eq_ignore_ascii_case("application/x-bittorrent")
                        })
                        .unwrap_or(false)
                        || is_torrent_url(url);
                    if is_torrent {
                        found_enclosure = true;
                        collect_url(url, &mut seen_urls, &mut candidates, &mut known_hashes_acc);
                    }
                }
            }
        }

        // ── Also check entry.links (magnet/<link>, explicit type) ──
        for link in &entry.links {
            // Explicit enclosure type, OR magnet/.torrent URL in <link>
            let is_torrent = link
                .media_type
                .as_deref()
                .map(|mt| mt.eq_ignore_ascii_case("application/x-bittorrent"))
                .unwrap_or(false)
                || is_torrent_url(&link.href);

            if is_torrent {
                found_enclosure = true;
                collect_url(
                    &link.href,
                    &mut seen_urls,
                    &mut candidates,
                    &mut known_hashes_acc,
                );
            }
        }
        if !candidates.is_empty() {
            return EntryAction::Candidates(candidates);
        }
        if found_enclosure {
            debug!("torrent enclosure found but hash already known, skipping");
        } else {
            debug!("no torrent enclosure found, skipping");
        }
        EntryAction::Skip(known_hashes_acc)
    }

    /// Process a detected torrent URL.
    fn handle_torrent_url(&self, url: &str, known_hashes: &HashSet<String>) -> UrlResult {
        if is_magnet_url(url) {
            let hashes = parse_magnet_url(url);
            if hashes.is_empty() {
                if magnet_has_btmh_xt(url) {
                    warn!(magnet = %crate::ssrf::redact_url(url), "v2-only magnet is unsupported, skipping");
                    return UrlResult::Skip;
                }
                if !magnet_has_xt_parameter(url) {
                    // BEP 9: `xt` is the only mandatory parameter; parameter
                    // names are case-sensitive in the URI query.
                    warn!(magnet = %crate::ssrf::redact_url(url), "invalid magnet without xt parameter, skipping");
                    return UrlResult::Skip;
                }
                let no_hash_key = magnet_identity_key(url);
                debug!(?no_hash_key, "found magnet (no infohash)");
                return UrlResult::Torrent(TorrentItem {
                    url: url.to_owned(),
                    info_hashes: vec![],
                    no_hash_key: Some(no_hash_key),
                });
            }
            let all_known = hashes.iter().all(|h| known_hashes.contains(h));
            if all_known {
                return UrlResult::Known(hashes);
            }
            debug!(?hashes, "found magnet");
            return UrlResult::Torrent(TorrentItem {
                url: url.to_owned(),
                info_hashes: hashes,
                no_hash_key: None,
            });
        }

        if is_http_url(url) {
            // Try to extract an infohash from the URL (e.g. ?hash=xxx patterns)
            if let Some(hash) = extract_infohash_from_url(url) {
                if known_hashes.contains(&hash) {
                    return UrlResult::Known(vec![hash]);
                }
                let magnet = format!("magnet:?xt=urn:btih:{hash}");
                debug!(?hash, "constructed magnet from URL hash");
                return UrlResult::Torrent(TorrentItem {
                    url: magnet,
                    info_hashes: vec![hash],
                    no_hash_key: None,
                });
            }
            // Otherwise download as .torrent file (may redirect, may be raw bencode)
            return UrlResult::FetchTorrent(url.to_owned());
        }

        UrlResult::Skip
    }
}

// ── Download .torrent file and extract infohash (async) ─────────────

/// Maximum .torrent file size (10 MiB), matches Go version for safety.
const MAX_TORRENT_SIZE: usize = 10 << 20;

/// Outcome of downloading and parsing a .torrent file.
pub enum TorrentDownload {
    /// Parsed successfully; contains the v1 SHA1 info-hash.
    Found(Vec<String>),
    /// Pure BitTorrent v2 torrent (`meta version` >= 2 without v1 `pieces`).
    UnsupportedV2Only,
    /// Permanent failure for this URL/entry (4xx, oversized, SSRF-blocked).
    Permanent,
    /// Transient failure; caller may retry on the next poll.
    Retryable,
}

/// Download a .torrent file from `url`, extract its v1 info-hash. Pure v2-only torrents are reported as unsupported.
/// Uses the provided `client` for connection reuse.
pub async fn download_torrent(
    client: &reqwest::Client,
    url: &str,
    allow_private_network: bool,
) -> TorrentDownload {
    if !allow_private_network {
        if let Err(reason) = crate::ssrf::ensure_public_url_str(url) {
            warn!(url = %crate::ssrf::redact_url(url), %reason, "blocked torrent URL");
            return TorrentDownload::Permanent;
        }
    }

    let resp = match client.get(url).send().await {
        Ok(r) => r,
        Err(e) => {
            if !allow_private_network && crate::ssrf::is_blocked_request_error(&e) {
                warn!(url = %crate::ssrf::redact_url(url), "torrent request blocked by network policy");
                return TorrentDownload::Permanent;
            }
            let e = e.without_url();
            warn!(url = %crate::ssrf::redact_url(url), %e, "torrent download network error");
            return TorrentDownload::Retryable;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        if is_permanent_http_status(status) {
            // Permanent failure (403/404) — don't retry
            warn!(url = %crate::ssrf::redact_url(url), %status, "torrent download HTTP client error (skipping permanently)");
            return TorrentDownload::Permanent;
        }
        warn!(url = %crate::ssrf::redact_url(url), %status, "torrent download returned non-2xx");
        return TorrentDownload::Retryable;
    }

    let bytes = match read_body_limited(resp, MAX_TORRENT_SIZE).await {
        Ok(b) => b,
        Err(LimitedBodyError::TooLarge) => {
            warn!(url = %crate::ssrf::redact_url(url), "torrent file too large");
            return TorrentDownload::Permanent;
        }
        Err(LimitedBodyError::Read(e)) => {
            let e = e.without_url();
            warn!(url = %crate::ssrf::redact_url(url), %e, "failed to read torrent body");
            return TorrentDownload::Retryable;
        }
    };
    match crate::bencode::extract_info(&bytes) {
        Some(crate::bencode::TorrentInfo::V1Hash(hash)) => TorrentDownload::Found(vec![hash]),
        Some(crate::bencode::TorrentInfo::V2OnlyUnsupported) => {
            warn!(url = %crate::ssrf::redact_url(url), "v2-only torrent is unsupported, skipping");
            TorrentDownload::UnsupportedV2Only
        }
        None => {
            // Malformed content can be a temporary HTML error/challenge page;
            // keep it retryable on the next poll instead of caching a 30-day
            // permanent failure marker.
            warn!(url = %crate::ssrf::redact_url(url), "torrent file is malformed, will retry");
            TorrentDownload::Retryable
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Filter keywords are already normalized (t2s + lowercase) at config parse time,
/// so no extra case conversion is needed here.
fn all_keywords_match(haystack: &str, keywords: &[String]) -> bool {
    keywords
        .iter()
        .all(|kw| kw.is_empty() || haystack.contains(kw.as_str()))
}

fn get_tag_values(entry: &Entry, tag: &str) -> Vec<String> {
    match tag {
        "title" => entry
            .title
            .as_ref()
            .map(|t| vec![t.content.clone()])
            .unwrap_or_default(),
        "link" => entry.links.iter().map(|l| l.href.clone()).collect(),
        "description" => entry
            .summary
            .as_ref()
            .map(|s| vec![s.content.clone()])
            .unwrap_or_default(),
        "guid" => vec![entry.id.clone()],
        "enclosure" => entry
            .links
            .iter()
            .map(|l| l.href.clone())
            .chain(
                entry
                    .media
                    .iter()
                    .flat_map(|m| m.content.iter())
                    .filter_map(|c| c.url.as_ref().map(|u| u.to_string())),
            )
            .collect(),
        _ => Vec::new(),
    }
}

/// Try to extract an infohash from an HTTP URL's query parameters.
/// Handles patterns like `?r=down&hash=3174b0c7...` (uploadbt, etc.).
fn extract_infohash_from_url(url_str: &str) -> Option<String> {
    let parsed = url::Url::parse(url_str).ok()?;
    for (key, value) in parsed.query_pairs() {
        // Intentional: some trackers hide the btih in an arbitrary query value
        // (not only `hash=`) while still exposing a 32/40-char infohash string.
        if key == "hash" || value.len() == 40 || value.len() == 32 {
            if let Ok(h) = normalize_infohash(&value) {
                return Some(h);
            }
        }
    }
    None
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix = prefix.as_bytes();
    if value.len() < prefix.len() {
        return None;
    }
    if !value.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    Some(&value[prefix.len()..])
}

fn magnet_has_xt_parameter(uri: &str) -> bool {
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    parsed
        .query_pairs()
        .any(|(key, value)| key == "xt" && !value.trim().is_empty())
}

fn magnet_has_btmh_xt(uri: &str) -> bool {
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    parsed.query_pairs().any(|(key, value)| {
        key == "xt" && strip_ascii_prefix_ignore_case(&value, "urn:btmh:").is_some()
    })
}

/// Canonical identity for a magnet without a parseable btih: sorted `xt`
/// values per spec, falling back to the whole URI if no `xt` is present.
/// This is intentionally not an infohash and is kept in a separate dedup set.
fn magnet_identity_key(uri: &str) -> String {
    match url::Url::parse(uri) {
        Ok(parsed) => {
            let mut xt: Vec<String> = parsed
                .query_pairs()
                .filter(|(key, _)| key == "xt")
                .map(|(_, value)| value.into_owned())
                .collect();
            if xt.is_empty() {
                format!("uri:{uri}")
            } else {
                xt.sort();
                xt.dedup();
                format!(
                    "xt:{}",
                    serde_json::to_string(&xt).unwrap_or_else(|_| uri.to_owned())
                )
            }
        }
        Err(_) => format!("uri:{uri}"),
    }
}

/// Parse infohashes from a magnet URI using proper URL parsing (matches Go's approach).
fn parse_magnet_url(uri: &str) -> Vec<String> {
    let parsed = match url::Url::parse(uri) {
        Ok(u) => u,
        Err(_) => return Vec::new(),
    };
    let mut hashes = Vec::new();
    for (key, value) in parsed.query_pairs() {
        if key == "xt" {
            if let Some(hash) = strip_ascii_prefix_ignore_case(&value, "urn:btih:") {
                // query_pairs already does %-decoding
                if let Ok(h) = normalize_infohash(hash) {
                    hashes.push(h);
                }
            }
        }
    }
    hashes
}

fn normalize_infohash(s: &str) -> anyhow::Result<String> {
    if !s.is_ascii() {
        anyhow::bail!("infohash must be ASCII");
    }
    match s.len() {
        40 => {
            hex::decode(s).context("invalid hex infohash")?;
            Ok(s.to_ascii_lowercase())
        }
        32 => {
            let bytes = base32_decode(s).context("invalid base32 infohash")?;
            if bytes.len() != 20 {
                anyhow::bail!("decoded infohash must be 20 bytes");
            }
            Ok(hex::encode(bytes))
        }
        _ => anyhow::bail!("unexpected infohash length: {}", s.len()),
    }
}

fn base32_decode(s: &str) -> anyhow::Result<Vec<u8>> {
    // 256-byte lookup table: valid base32 chars → 5-bit value, others → 0xFF
    const INVALID: u8 = 0xFF;
    let mut table = [INVALID; 256];
    for (i, &c) in b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".iter().enumerate() {
        table[c as usize] = i as u8;
        table[c.to_ascii_lowercase() as usize] = i as u8;
    }

    let mut bits: u64 = 0;
    let mut bit_count: u32 = 0;
    let mut output = Vec::new();

    for &c in s.as_bytes() {
        if c == b'=' {
            continue;
        }
        let val = table[c as usize];
        if val == INVALID {
            anyhow::bail!("invalid base32 char: {}", c as char);
        }
        bits = (bits << 5) | val as u64;
        bit_count += 5;
        if bit_count >= 8 {
            bit_count -= 8;
            output.push((bits >> bit_count) as u8);
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_torrent_urls_with_query_and_case() {
        assert!(is_torrent_url("https://example.com/a.torrent"));
        assert!(is_torrent_url("https://example.com/a.torrent?token=abc"));
        assert!(is_torrent_url("https://example.com/a.TORRENT#x"));
        assert!(is_torrent_url("magnet:?xt=urn:btih:abc"));
        assert!(!is_torrent_url("https://example.com/a.mp4"));
        assert!(!is_torrent_url("https://example.com/torrent"));
    }

    fn parser_with_filter(filter: ParsedFilterConfig) -> FeedParser {
        FeedParser {
            items: Vec::new(),
            filter: Some(filter),
            extracter: None,
        }
    }

    #[test]
    fn classifies_permanent_http_statuses() {
        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::GONE,
        ] {
            assert!(
                is_permanent_http_status(status),
                "{status} should be permanent"
            );
        }
        for status in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
        ] {
            assert!(
                !is_permanent_http_status(status),
                "{status} should be retryable"
            );
        }
    }

    #[test]
    fn trick_mode_returns_all_matches_in_one_evaluation() {
        let h1 = "0123456789abcdef0123456789abcdef01234567";
        let h2 = "89abcdef0123456789abcdef0123456789abcdef";
        let xml = format!(
            r#"<rss version="2.0"><channel><title>t</title><item><title>e</title><guid>g</guid><description>{h1} {h2}</description></item></channel></rss>"#
        );
        let feed = feed_rs::parser::parse(xml.as_bytes()).unwrap();
        let entry = &feed.entries[0];
        for pattern in [r"([0-9a-f]{40})", r"[0-9a-f]{40}"] {
            let parser = FeedParser {
                items: vec![],
                filter: None,
                extracter: Some(CompiledExtracter::new("description", pattern).unwrap()),
            };
            match parser.evaluate_entry(entry, &HashSet::new()) {
                EntryAction::Candidates(items) => {
                    let hashes: Vec<&str> = items
                        .iter()
                        .map(|c| match c {
                            EntryCandidate::Torrent(item) => item.info_hashes[0].as_str(),
                            EntryCandidate::FetchTorrent(_) => panic!("unexpected torrent fetch"),
                        })
                        .collect();
                    assert_eq!(hashes, vec![h1, h2], "pattern {pattern}");
                }
                other => panic!(
                    "expected Candidates for pattern {pattern}, got {:?}",
                    std::mem::discriminant(&other)
                ),
            }
        }
    }

    #[test]
    fn trick_mode_link_tag_scans_all_links() {
        let h2 = "89abcdef0123456789abcdef0123456789abcdef";
        let xml = format!(
            r#"<rss version="2.0"><channel><title>t</title><item><title>e</title><guid>g</guid><link>https://example.com/no-hash</link><link>https://example.com/{h2}</link></item></channel></rss>"#
        );
        let feed = feed_rs::parser::parse(xml.as_bytes()).unwrap();
        let entry = &feed.entries[0];
        let parser = FeedParser {
            items: vec![],
            filter: None,
            extracter: Some(CompiledExtracter::new("link", "[0-9a-f]{40}").unwrap()),
        };
        match parser.evaluate_entry(entry, &HashSet::new()) {
            EntryAction::Candidates(items) => {
                let hashes: Vec<&str> = items
                    .iter()
                    .map(|c| match c {
                        EntryCandidate::Torrent(item) => item.info_hashes[0].as_str(),
                        EntryCandidate::FetchTorrent(_) => panic!("unexpected torrent fetch"),
                    })
                    .collect();
                assert!(hashes.contains(&h2));
            }
            _ => panic!("expected candidates"),
        }
    }

    #[test]
    fn enclosure_mode_returns_all_torrent_links() {
        let h1 = "0123456789abcdef0123456789abcdef01234567";
        let h2 = "89abcdef0123456789abcdef0123456789abcdef";
        let xml = format!(
            r#"<rss version="2.0"><channel><title>t</title><item><title>e</title><guid>g</guid><link>magnet:?xt=urn:btih:{h1}</link><link>magnet:?xt=urn:btih:{h2}</link></item></channel></rss>"#
        );
        let feed = feed_rs::parser::parse(xml.as_bytes()).unwrap();
        let entry = &feed.entries[0];
        let parser = FeedParser {
            items: vec![],
            filter: None,
            extracter: None,
        };
        match parser.evaluate_entry(entry, &HashSet::new()) {
            EntryAction::Candidates(items) => {
                let hashes: Vec<&str> = items
                    .iter()
                    .map(|c| match c {
                        EntryCandidate::Torrent(item) => item.info_hashes[0].as_str(),
                        EntryCandidate::FetchTorrent(_) => panic!("unexpected torrent fetch"),
                    })
                    .collect();
                assert_eq!(hashes, vec![h1, h2]);
            }
            _ => panic!("expected candidates"),
        }
    }

    #[test]
    fn magnet_urn_prefixes_are_case_insensitive() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let magnet = format!("magnet:?xt=URN:BTIH:{}", hash.to_uppercase());
        assert_eq!(parse_magnet_url(&magnet), vec![hash.to_owned()]);
        let upper_scheme = format!("MAGNET:?xt=URN:BTIH:{}", hash.to_uppercase());
        assert!(is_magnet_url(&upper_scheme));
        assert!(is_torrent_url(&upper_scheme));
        assert_eq!(parse_magnet_url(&upper_scheme), vec![hash.to_owned()]);
        let v2 = format!(
            "magnet:?xt=URN:BTMH:1220{}",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_uppercase()
        );
        assert!(magnet_has_btmh_xt(&v2));
        assert!(parse_magnet_url(&v2).is_empty());
    }

    #[test]
    fn magnet_parameter_names_are_case_sensitive() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let upper_key = format!("magnet:?XT=urn:btih:{}", hash.to_uppercase());
        assert!(parse_magnet_url(&upper_key).is_empty());
        assert!(!magnet_has_xt_parameter(&upper_key));

        assert!(!magnet_has_xt_parameter("magnet:?xt=&dn=foo"));
        assert!(!magnet_has_xt_parameter("magnet:?xt=%20%20&dn=foo"));
        assert!(magnet_has_xt_parameter(&format!(
            "magnet:?xt=urn:btih:{}",
            hash.to_uppercase()
        )));

        let xml = format!(
            r#"<rss version="2.0"><channel><title>t</title><item><title>e</title><guid>g</guid><link>{upper_key}</link></item></channel></rss>"#
        );
        let feed = feed_rs::parser::parse(xml.as_bytes()).unwrap();
        let entry = &feed.entries[0];
        let parser = FeedParser {
            items: vec![],
            filter: None,
            extracter: None,
        };
        match parser.evaluate_entry(entry, &HashSet::new()) {
            EntryAction::Skip(hashes) => assert!(hashes.is_empty()),
            EntryAction::Candidates(_) => panic!("invalid magnet should be skipped"),
        }
    }

    #[test]
    fn empty_xt_magnet_is_skipped() {
        let xml = r#"<rss version="2.0"><channel><title>t</title><item><title>e</title><guid>g</guid><link>magnet:?xt=&amp;dn=foo</link></item></channel></rss>"#;
        let feed = feed_rs::parser::parse(xml.as_bytes()).unwrap();
        let entry = &feed.entries[0];
        let parser = FeedParser {
            items: vec![],
            filter: None,
            extracter: None,
        };
        match parser.evaluate_entry(entry, &HashSet::new()) {
            EntryAction::Skip(hashes) => assert!(hashes.is_empty()),
            EntryAction::Candidates(_) => panic!("magnet with empty xt should be skipped"),
        }
    }

    #[test]
    fn uppercase_http_scheme_torrent_link_is_handled() {
        let xml = r#"<rss version="2.0"><channel><title>t</title><item><title>e</title><guid>g</guid><enclosure url="HTTP://example.com/a.torrent" type="application/x-bittorrent"/></item></channel></rss>"#;
        let feed = feed_rs::parser::parse(xml.as_bytes()).unwrap();
        let entry = &feed.entries[0];
        let parser = FeedParser {
            items: vec![],
            filter: None,
            extracter: None,
        };
        match parser.evaluate_entry(entry, &HashSet::new()) {
            EntryAction::Candidates(items) => {
                assert_eq!(items.len(), 1);
                assert!(matches!(
                    &items[0],
                    EntryCandidate::FetchTorrent(url) if url.eq_ignore_ascii_case("HTTP://example.com/a.torrent")
                ));
            }
            _ => panic!("uppercase HTTP scheme should produce a candidate"),
        }
    }

    #[test]
    fn v2_only_magnet_is_skipped() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let xml = format!(
            r#"<rss version="2.0"><channel><title>t</title><item><title>e</title><guid>g</guid><link>magnet:?xt=urn:btmh:1220{hash}</link></item></channel></rss>"#
        );
        let feed = feed_rs::parser::parse(xml.as_bytes()).unwrap();
        let entry = &feed.entries[0];
        let parser = FeedParser {
            items: vec![],
            filter: None,
            extracter: None,
        };
        match parser.evaluate_entry(entry, &HashSet::new()) {
            EntryAction::Skip(hashes) => assert!(hashes.is_empty()),
            EntryAction::Candidates(_) => panic!("v2-only magnet should be skipped"),
        }
    }

    #[test]
    fn magnet_identity_key_is_canonical_across_param_order_and_trackers() {
        let a = "magnet:?xt=urn:ed2k:abcd&tr=http%3A%2F%2Fa";
        let b = "magnet:?tr=http%3A%2F%2Fb&xt=urn:ed2k:abcd";
        assert_eq!(magnet_identity_key(a), magnet_identity_key(b));

        let c = "magnet:?xt=urn:ed2k:abcd&xt=urn:ed2k:ef01";
        let d = "magnet:?xt=urn:ed2k:ef01&xt=urn:ed2k:abcd";
        assert_eq!(magnet_identity_key(c), magnet_identity_key(d));
        assert_ne!(magnet_identity_key(a), magnet_identity_key(c));
    }

    #[test]
    fn infohash_from_url_accepts_implicit_long_query_values() {
        let token = "0123456789abcdef0123456789abcdef01234567";
        let url = format!("https://example.com/a.torrent?token={token}");
        assert_eq!(extract_infohash_from_url(&url).as_deref(), Some(token));

        let url = format!("https://example.com/a.torrent?hash={token}");
        assert_eq!(extract_infohash_from_url(&url).as_deref(), Some(token));
    }

    #[test]
    fn filter_include_modes_behave_explicitly() {
        let all = parser_with_filter(ParsedFilterConfig {
            include: IncludeFilter::All,
            exclude: vec![],
        });
        assert!(!all.should_skip("anything"));

        let none = parser_with_filter(ParsedFilterConfig {
            include: IncludeFilter::None,
            exclude: vec![],
        });
        assert!(none.should_skip("anything"));

        let groups = parser_with_filter(ParsedFilterConfig {
            include: IncludeFilter::Groups(vec![
                vec!["1080p".into(), "hevc".into()],
                vec!["720p".into()],
            ]),
            exclude: vec![vec!["batch".into()]],
        });
        assert!(!groups.should_skip("Show 1080p HEVC"));
        assert!(!groups.should_skip("Show 720p"));
        assert!(groups.should_skip("Show 1080p"));
        assert!(groups.should_skip("Show 720p batch"));
        assert!(groups.should_skip("Show 480p"));
    }

    #[test]
    fn normalizes_hex_and_base32_hashes() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(normalize_infohash(hex).unwrap(), hex);
        assert!(normalize_infohash("zz").is_err());
    }

    #[test]
    fn rejects_percent_encoded_and_non_ascii_infohashes() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let encoded: String = hex.chars().map(|c| format!("%{:02x}", c as u8)).collect();
        assert!(normalize_infohash(&encoded).is_err());
        assert!(normalize_infohash("中中中中中中中中中中中中中中中中").is_err());
    }
}
