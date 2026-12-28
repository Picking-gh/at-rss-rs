use std::{collections::HashMap, sync::Arc, time::Instant};

use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::{
    cache::Cache,
    config::ParsedTask,
    downloader::DownloaderClient,
    feed::{self, EntryAction, FeedFetchResult, FeedParser, TorrentItem},
};

/// A task that runs serially on a fixed interval.
pub struct ScheduledTask {
    pub name: String,
    pub feeds: Vec<String>,
    pub downloaders: Vec<DownloaderClient>,
    pub auto_clean_up: Vec<bool>, // parallel to downloaders
    pub filter: Option<crate::config::ParsedFilterConfig>,
    pub extracter: Option<crate::config::ExtracterConfig>,
    pub interval_secs: u64,
    /// Next time this task should run.
    pub next_run: Instant,
    /// True until the first execution completes. First fetch uses
    /// `ignore_processed=false` to re-evaluate all entries.
    first_fetch: bool,
    /// Explicit opt-in for local/private feed and torrent URLs.
    allow_private_network: bool,
}

impl ScheduledTask {
    pub fn from_parsed(pt: ParsedTask, allow_private_network: bool) -> Self {
        let auto_clean_up: Vec<bool> = pt.downloaders.iter().map(|d| d.auto_clean_up).collect();
        let downloaders: Vec<DownloaderClient> =
            pt.downloaders.iter().map(DownloaderClient::new).collect();

        Self {
            name: pt.name,
            feeds: pt.feeds,
            downloaders,
            auto_clean_up,
            filter: pt.filter,
            extracter: pt.extracter,
            interval_secs: pt.interval_secs,
            next_run: Instant::now(),
            first_fetch: true,
            allow_private_network,
        }
    }

    /// Execute one fetch+cleanup cycle. Uses the shared HTTP client for
    /// feed and torrent downloads (each downloader has its own client
    /// for RPC calls).
    pub async fn execute(&mut self, cache: &Arc<Mutex<Cache>>, http_client: &reqwest::Client) {
        let ignore_processed = !self.first_fetch;
        info!(name = %self.name, ignore_processed, "task executing");

        for attempt in 0..3u32 {
            match do_fetch(self, cache, http_client, ignore_processed).await {
                Ok(()) => break,
                Err(FetchFailure::Retryable(e)) if attempt < 2 => {
                    warn!(name = %self.name, attempt = attempt + 1, %e, "fetch failed, retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(attempt as u64 + 1)).await;
                }
                Err(FetchFailure::Retryable(e)) => {
                    error!(name = %self.name, %e, "fetch failed after 3 retries");
                }
                Err(FetchFailure::Permanent(e)) => {
                    error!(name = %self.name, %e, "fetch failed permanently, not retrying this cycle");
                    break;
                }
            }
        }

        // Cleanup after fetch (even if fetch partially failed)
        self.cleanup().await;

        self.first_fetch = false;
    }

    async fn cleanup(&self) {
        for (i, client) in self.downloaders.iter().enumerate() {
            if self.auto_clean_up.get(i).copied().unwrap_or(false) {
                client.cleanup().await;
            }
        }
    }
}

enum FetchFailure {
    Retryable(anyhow::Error),
    Permanent(anyhow::Error),
}

async fn do_fetch(
    task: &ScheduledTask,
    cache: &Arc<Mutex<Cache>>,
    http_client: &reqwest::Client,
    ignore_processed: bool,
) -> Result<(), FetchFailure> {
    // ── Phase 1: snapshot known hashes (brief lock) ─────────────────
    let cached_hashes = { cache.lock().await.all_info_hashes() };
    let mut known_hashes = (*cached_hashes).clone();

    let mut feeds_processed = 0usize;
    let mut last_feed_err: Option<anyhow::Error> = None;
    let mut permanent_feed_err: Option<anyhow::Error> = None;

    // ── Phase 2: process each feed serially ─────────────────────────
    let filter = task.filter.clone();
    let extracter = task.extracter.clone();

    for feed_url in &task.feeds {
        // Read cached items for THIS feed only (brief lock) — no more
        // bulk-cloning the entire cache upfront.
        let processed = { cache.lock().await.get(feed_url) };

        let parser = FeedParser::fetch(
            feed_url,
            http_client,
            filter.clone(),
            extracter.clone(),
            task.allow_private_network,
        )
        .await;

        let parser = match parser {
            Ok(FeedFetchResult::Fetched(p)) => p,
            Ok(FeedFetchResult::Retryable) => {
                let redacted = crate::ssrf::redact_url(feed_url);
                last_feed_err = Some(anyhow::anyhow!("failed to fetch feed: {redacted}"));
                warn!(url = %redacted, "skipping feed");
                continue;
            }
            Ok(FeedFetchResult::Permanent) => {
                let redacted = crate::ssrf::redact_url(feed_url);
                permanent_feed_err = Some(anyhow::anyhow!(
                    "failed permanently to fetch feed: {redacted}"
                ));
                warn!(url = %redacted, "skipping feed permanently for this cycle");
                continue;
            }
            Err(e) => return Err(FetchFailure::Retryable(e)),
        };
        feeds_processed += 1;

        let mut new_items: HashMap<String, Vec<String>> = HashMap::new();
        let mut added_count = 0usize;
        let mut torrents_to_add: Vec<(String, TorrentItem)> = Vec::new();

        for entry in &parser.items {
            let guid = entry.id.clone();

            if ignore_processed {
                if let Some(cached) = processed.get(&guid) {
                    new_items.insert(guid.clone(), cached.clone());
                    continue;
                }
            }

            match parser.evaluate_entry(entry, &known_hashes) {
                EntryAction::Ready(item) => {
                    torrents_to_add.push((guid, item));
                }
                EntryAction::FetchTorrent { url } => {
                    let cached_hashes = processed.get(&guid).cloned();
                    if let Some(ref hashes) = cached_hashes {
                        if !hashes.is_empty() {
                            let all_known = hashes.iter().all(|h| known_hashes.contains(h));
                            if all_known {
                                debug!(url = %crate::ssrf::redact_url(&url), ?hashes, "torrent hash already known from cache, skipping");
                                new_items.insert(guid, hashes.clone());
                                continue;
                            }
                            info!(url = %crate::ssrf::redact_url(&url), ?hashes, "using cached torrent hash");
                            torrents_to_add.push((
                                guid,
                                TorrentItem {
                                    url: url.clone(),
                                    info_hashes: hashes.clone(),
                                },
                            ));
                            continue;
                        }
                        if ignore_processed {
                            debug!(url = %crate::ssrf::redact_url(&url), "previously skipped, skipping");
                            new_items.insert(guid, vec![]);
                            continue;
                        }
                    }
                    match feed::download_torrent(http_client, &url, task.allow_private_network)
                        .await
                    {
                        Some(hashes) if hashes.is_empty() => {
                            new_items.insert(guid, vec![]);
                        }
                        Some(hashes) => {
                            let all_known = hashes.iter().all(|h| known_hashes.contains(h));
                            if all_known {
                                debug!(url = %crate::ssrf::redact_url(&url), ?hashes, "torrent hash already known, skipping");
                                new_items.insert(guid, hashes);
                            } else {
                                debug!(url = %crate::ssrf::redact_url(&url), ?hashes, "found torrent");
                                torrents_to_add.push((
                                    guid,
                                    TorrentItem {
                                        url: url.clone(),
                                        info_hashes: hashes,
                                    },
                                ));
                            }
                        }
                        None => {
                            warn!(url = %crate::ssrf::redact_url(&url), "torrent download failed (transient), will retry");
                        }
                    }
                }
                EntryAction::Skip(known_hashes) => {
                    new_items.insert(guid, known_hashes);
                }
            }
        }

        // ── Phase 3: try adding torrents to downloaders ─────────────
        for (guid, torrent) in torrents_to_add {
            // Another entry in this same batch may already have added all
            // these hashes. Record it as processed without adding it twice.
            if !torrent.info_hashes.is_empty()
                && torrent.info_hashes.iter().all(|h| known_hashes.contains(h))
            {
                debug!(%guid, "torrent already added earlier in this batch, skipping");
                new_items.insert(guid, torrent.info_hashes);
                continue;
            }

            let added = try_add(&task.downloaders, &torrent).await;
            if added {
                added_count += 1;
                for h in &torrent.info_hashes {
                    known_hashes.insert(h.clone());
                }
                new_items.insert(guid, torrent.info_hashes);
            } else {
                new_items.remove(&guid);
            }
        }

        // ── Phase 4: update cache per-feed (brief lock) ─────────────
        {
            let mut c = cache.lock().await;
            let valid = parser.guid_set();
            c.remove_not_in(feed_url, &valid);
            c.set(feed_url, &new_items, ignore_processed);
        }
        info!(url = %crate::ssrf::redact_url(feed_url), total = parser.items.len(), added = added_count, cached = new_items.len(), "feed processed");
    }

    // Flush after all feeds processed
    cache.lock().await.flush();

    if feeds_processed == 0 && !task.feeds.is_empty() {
        if let Some(err) = permanent_feed_err {
            return Err(FetchFailure::Permanent(err));
        }
        let err = last_feed_err.unwrap_or_else(|| anyhow::anyhow!("all feeds failed to fetch"));
        return Err(FetchFailure::Retryable(err));
    }
    Ok(())
}

async fn try_add(clients: &[DownloaderClient], torrent: &TorrentItem) -> bool {
    for client in clients {
        match client.add_torrent(&torrent.url).await {
            Ok(()) => {
                info!("torrent added");
                return true;
            }
            Err(e) => {
                warn!(url = %crate::ssrf::redact_url(&torrent.url), %e, "failed to add torrent");
            }
        }
    }
    false
}
