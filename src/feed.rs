use crate::config::{ExtracterConfig, FilterConfig};
use crate::zhconv;
use anyhow::Context;
use feed_rs::model::Entry;
use regex::Regex;
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use tracing::{debug, info, warn};

/// Result of processing a feed item: a torrent to be downloaded.
#[derive(Debug)]
pub struct TorrentItem {
    pub url: String,
    pub info_hashes: Vec<String>,
}

/// Outcome of evaluating a feed entry.
pub enum EntryAction {
    /// Item is ready to be sent to a downloader (magnet link, or enclosure
    /// whose infohash was derived from the URL itself).
    Ready(TorrentItem),
    /// Item is a .torrent file URL that must be downloaded to compute infohashes.
    /// The caller should call `download_torrent()` and then check dedup.
    FetchTorrent { url: String },
    /// Item was skipped (filters, already processed, or no torrent found).
    Skip,
}

/// Fetches and parses an RSS/Atom feed, then processes items.
pub struct FeedParser {
    pub(crate) items: Vec<Entry>,
    filter: Option<FilterConfig>,
    extracter: Option<ParsedExtracter>,
}

struct ParsedExtracter {
    tag: String,
    re: Regex,
}

impl FeedParser {
    /// Fetch and parse a feed. Returns `None` on network/parse errors (logged).
    pub async fn fetch(
        feed_url: &str,
        client: &reqwest::Client,
        filter: Option<FilterConfig>,
        extracter: Option<ExtracterConfig>,
    ) -> anyhow::Result<Option<Self>> {
        let resp = match client.get(feed_url).send().await {
            Ok(r) => r,
            Err(e) => {
                warn!(url = %feed_url, "failed to fetch feed: {e}");
                return Ok(None);
            }
        };

        let body = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                warn!(url = %feed_url, "failed to read feed body: {e}");
                return Ok(None);
            }
        };

        let feed = match feed_rs::parser::parse(&body[..]) {
            Ok(f) => f,
            Err(e) => {
                warn!(url = %feed_url, "failed to parse feed: {e}");
                return Ok(None);
            }
        };

        let parsed_extracter = match extracter {
            Some(e) => {
                let tag = e.tag.to_lowercase();
                let re = Regex::new(&e.pattern)
                    .map_err(|err| anyhow::anyhow!("invalid extracter pattern: {err}"))?;
                Some(ParsedExtracter { tag, re })
            }
            None => None,
        };

        Ok(Some(Self {
            items: feed.entries,
            filter,
            extracter: parsed_extracter,
        }))
    }

    /// Evaluate a single entry synchronously (no network I/O).
    /// Returns `EntryAction::FetchTorrent` for .torrent URLs that need async download.
    pub fn evaluate_entry(
        &self,
        entry: &Entry,
        known_hashes: &HashSet<String>,
    ) -> EntryAction {
        let title = entry
            .title
            .as_ref()
            .map(|t| t.content.clone())
            .unwrap_or_default();

        if self.should_skip(&title) {
            return EntryAction::Skip;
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
        // t2s + lowercase here; filter keywords are already normalized at config parse time.
        let title = zhconv::t2s(title).to_lowercase();
        let filter = match &self.filter {
            Some(f) => f,
            None => return false,
        };

        for kw_group in &filter.exclude {
            if all_keywords_match(&title, kw_group) {
                return true;
            }
        }

        if filter.include.is_empty() {
            return false;
        }
        for kw_group in &filter.include {
            if all_keywords_match(&title, kw_group) {
                return false; // matched → keep
            }
        }
        true // no include group matched → skip
    }

    // ── Trick mode (extracter) ──────────────────────────────────────

    fn try_extract_trick(
        &self,
        entry: &Entry,
        ext: &ParsedExtracter,
        known_hashes: &HashSet<String>,
    ) -> EntryAction {
        let values = get_tag_values(entry, &ext.tag);
        for value in values {
            if let Some(caps) = ext.re.captures(&value) {
                let matched = match caps.get(1) {
                    Some(m) => m,
                    None => continue,
                };
                let hash = match normalize_infohash(matched.as_str()) {
                    Ok(h) => h,
                    Err(_) => continue,
                };
                if known_hashes.contains(&hash) {
                    continue;
                }
                let magnet = format!("magnet:?xt=urn:btih:{hash}");
                info!(%magnet, "found magnet (trick)");
                return EntryAction::Ready(TorrentItem {
                    url: magnet,
                    info_hashes: vec![hash],
                });
            }
        }
        EntryAction::Skip
    }

    // ── Enclosure mode ──────────────────────────────────────────────

    fn try_extract_enclosure(
        &self,
        entry: &Entry,
        known_hashes: &HashSet<String>,
    ) -> EntryAction {
        for link in &entry.links {
            let is_torrent = link
                .media_type
                .as_deref()
                .map(|mt| mt == "application/x-bittorrent")
                .unwrap_or(false);

            if !is_torrent {
                continue;
            }

            let url = &link.href;

            // Magnet link → parse infohash inline, no network I/O
            if let Some(query) = url.strip_prefix("magnet:") {
                let hashes = parse_magnet(query);
                if hashes.is_empty() {
                    info!(%url, "found magnet (no infohash)");
                    return EntryAction::Ready(TorrentItem {
                        url: url.clone(),
                        info_hashes: vec![],
                    });
                }
                let all_known = hashes.iter().all(|h| known_hashes.contains(h));
                if all_known {
                    continue; // already have it, try next enclosure
                }
                info!(%url, ?hashes, "found magnet");
                return EntryAction::Ready(TorrentItem {
                    url: url.clone(),
                    info_hashes: hashes,
                });
            }

            // HTTP(S) .torrent URL → needs async download to compute infohash
            if url.starts_with("http://") || url.starts_with("https://") {
                return EntryAction::FetchTorrent { url: url.clone() };
            }
        }
        EntryAction::Skip
    }

    /// Build a set of valid GUIDs for cache expiration.
    pub(crate) fn guid_set(&self) -> HashSet<String> {
        self.items.iter().map(|e| e.id.clone()).collect()
    }
}

// ── Download .torrent file and extract infohash (async) ─────────────

/// Maximum .torrent file size (10 MiB), matches Go version for safety.
const MAX_TORRENT_SIZE: usize = 10 << 20;

/// Download a .torrent file from `url`, compute its info-hash.
/// Uses the provided `client` for connection reuse.
pub async fn download_torrent(client: &reqwest::Client, url: &str) -> Option<Vec<String>> {
    let resp = client.get(url).send().await.ok()?;

    if !resp.status().is_success() {
        warn!(%url, status = %resp.status(), "torrent download returned non-2xx");
        return None;
    }

    let bytes = match resp.bytes().await {
        Ok(b) if b.len() <= MAX_TORRENT_SIZE => b,
        Ok(b) => {
            warn!(%url, size = b.len(), "torrent file too large");
            return None;
        }
        Err(e) => {
            warn!(%url, %e, "failed to read torrent body");
            return None;
        }
    };
    extract_infohash(&bytes)
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Filter keywords are already normalized (t2s + lowercase) at config parse time,
/// so no extra case conversion is needed here.
fn all_keywords_match(haystack: &str, keyword_group: &str) -> bool {
    keyword_group.split(',').all(|kw| {
        let kw = kw.trim();
        kw.is_empty() || haystack.contains(kw)
    })
}

fn get_tag_values(entry: &Entry, tag: &str) -> Vec<String> {
    match tag {
        "title" => entry
            .title
            .as_ref()
            .map(|t| vec![t.content.clone()])
            .unwrap_or_default(),
        "link" => entry
            .links
            .first()
            .map(|l| vec![l.href.clone()])
            .unwrap_or_default(),
        "description" => entry
            .summary
            .as_ref()
            .map(|s| vec![s.content.clone()])
            .unwrap_or_default(),
        "guid" => vec![entry.id.clone()],
        "enclosure" => entry.links.iter().map(|l| l.href.clone()).collect(),
        _ => Vec::new(),
    }
}

fn parse_magnet(query: &str) -> Vec<String> {
    let mut hashes = Vec::new();
    for part in query.split('&') {
        if let Some(rest) = part.strip_prefix("xt=urn:btih:") {
            if let Ok(h) = normalize_infohash(rest) {
                hashes.push(h);
            }
        }
    }
    hashes
}

// ── Bencode parsing ─────────────────────────────────────────────────

fn extract_infohash(data: &[u8]) -> Option<Vec<String>> {
    let (start, end) = find_info_range(data)?;
    let info_bytes = &data[start..end];
    let mut hasher = Sha1::new();
    hasher.update(info_bytes);
    Some(vec![hex::encode(hasher.finalize())])
}

fn find_info_range(data: &[u8]) -> Option<(usize, usize)> {
    let mut pos = 0;
    if data.get(pos)? != &b'd' {
        return None;
    }
    pos += 1;

    while pos < data.len() && data[pos] != b'e' {
        let (key, key_end) = read_bstr(data, pos)?;
        pos = key_end;

        if key == b"info" {
            let value_start = pos;
            let (_, value_end) = skip_bvalue(data, pos)?;
            return Some((value_start, value_end));
        } else {
            let (_, new_pos) = skip_bvalue(data, pos)?;
            pos = new_pos;
        }
    }
    None
}

fn read_bstr(data: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let colon = data[start..].iter().position(|&b| b == b':')?;
    let len: usize = std::str::from_utf8(&data[start..start + colon])
        .ok()?
        .parse()
        .ok()?;
    let data_start = start + colon + 1;
    let data_end = data_start + len;
    if data_end > data.len() {
        return None;
    }
    Some((&data[data_start..data_end], data_end))
}

fn skip_bvalue(data: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut pos = start;
    match *data.get(pos)? {
        b'i' => {
            pos += 1;
            while pos < data.len() && data[pos] != b'e' {
                pos += 1;
            }
            pos += 1;
        }
        b'l' => {
            pos += 1;
            while pos < data.len() && data[pos] != b'e' {
                let (_, new_pos) = skip_bvalue(data, pos)?;
                pos = new_pos;
            }
            pos += 1;
        }
        b'd' => {
            pos += 1;
            while pos < data.len() && data[pos] != b'e' {
                let (_, key_end) = read_bstr(data, pos)?;
                pos = key_end;
                let (_, val_end) = skip_bvalue(data, pos)?;
                pos = val_end;
            }
            pos += 1;
        }
        b'0'..=b'9' => {
            let (_, str_end) = read_bstr(data, pos)?;
            pos = str_end;
        }
        _ => return None,
    }
    Some((pos - start, pos))
}

fn normalize_infohash(s: &str) -> anyhow::Result<String> {
    let decoded = url_percent_decode(s);
    match decoded.len() {
        40 => {
            hex::decode(&decoded).context("invalid hex infohash")?;
            Ok(decoded.to_lowercase())
        }
        32 => {
            let bytes = base32_decode(&decoded).context("invalid base32 infohash")?;
            if bytes.len() != 20 {
                anyhow::bail!("decoded infohash must be 20 bytes");
            }
            Ok(hex::encode(bytes))
        }
        _ => anyhow::bail!("unexpected infohash length: {}", decoded.len()),
    }
}

fn url_percent_decode(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(decoded) = hex::decode(&bytes[i + 1..i + 3]) {
                result.push(decoded[0] as char);
                i += 3;
                continue;
            }
        }
        result.push(bytes[i] as char);
        i += 1;
    }
    result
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
