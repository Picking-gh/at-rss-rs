use std::{collections::HashMap, sync::Arc, time::Duration};

use tokio::{sync::Mutex, task::JoinSet, time};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::{
    cache::Cache,
    config::ParsedTask,
    downloader::DownloaderClient,
    feed::{self, EntryAction, FeedParser, TorrentItem},
};

/// A task ready to run, with pre-created downloader clients.
struct RunningTask {
    name: String,
    feeds: Vec<String>,
    downloaders: Vec<DownloaderClient>,
    auto_clean_up: Vec<bool>, // parallel to downloaders
    filter: Option<crate::config::ParsedFilterConfig>,
    extracter: Option<crate::config::ExtracterConfig>,
    interval_secs: u64,
    http_client: reqwest::Client,
}

/// Manages a set of running tasks.
pub struct TaskRunner {
    cache: Arc<Mutex<Cache>>,
    cancel: CancellationToken,
    handles: JoinSet<()>,
}

impl TaskRunner {
    pub fn new(cache: Arc<Mutex<Cache>>) -> Self {
        Self {
            cache,
            cancel: CancellationToken::new(),
            handles: JoinSet::new(),
        }
    }

    pub async fn reload(&mut self, tasks: Vec<ParsedTask>) {
        info!("reloading tasks...");
        self.cancel.cancel();

        while let Some(result) = self.handles.join_next().await {
            if let Err(e) = result {
                warn!(%e, "task panicked during shutdown");
            }
        }

        if tasks.is_empty() {
            info!("no tasks configured");
            return;
        }

        self.cancel = CancellationToken::new();

        for (i, pt) in tasks.into_iter().enumerate() {
            let token = self.cancel.child_token();
            let cache = self.cache.clone();
            let rt = RunningTask::from(pt);
            self.handles.spawn(async move {
                // Stagger initial fetch: 3s per task index to avoid
                // all tasks hitting the network simultaneously.
                let delay = (i as u64) * 3;
                if delay > 0 {
                    time::sleep(Duration::from_secs(delay)).await;
                }
                run_task(rt, cache, token).await;
            });
        }
    }

    pub async fn shutdown(self) {
        self.cancel.cancel();
        let mut handles = self.handles;
        while let Some(result) = handles.join_next().await {
            if let Err(e) = result {
                warn!(%e, "task panicked during shutdown");
            }
        }
    }
}

impl From<ParsedTask> for RunningTask {
    fn from(pt: ParsedTask) -> Self {
        let auto_clean_up: Vec<bool> = pt.downloaders.iter().map(|d| d.auto_clean_up).collect();
        let downloaders: Vec<DownloaderClient> =
            pt.downloaders.iter().map(DownloaderClient::new).collect();

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest Client");

        Self {
            name: pt.name,
            feeds: pt.feeds,
            downloaders,
            auto_clean_up,
            filter: pt.filter,
            extracter: pt.extracter,
            interval_secs: pt.interval_secs,
            http_client,
        }
    }
}

async fn run_task(task: RunningTask, cache: Arc<Mutex<Cache>>, cancel: CancellationToken) {
    let mut interval = time::interval(Duration::from_secs(task.interval_secs));
    // tokio::time::interval fires immediately on first tick (unlike Go's time.NewTicker).
    // Track the first tick to use ignore_processed=false only on the initial fetch.
    let mut first_tick = true;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                info!(name = %task.name, "task stopped");
                return;
            }
            _ = interval.tick() => {
                fetch_once(&task, &cache, !first_tick).await;
                cleanup(&task).await;
                first_tick = false;
            }
        }
    }
}

async fn fetch_once(task: &RunningTask, cache: &Arc<Mutex<Cache>>, ignore_processed: bool) {
    let retries = 3;
    for attempt in 0..retries {
        match do_fetch(task, cache, ignore_processed).await {
            Ok(()) => return,
            Err(e) if attempt < retries - 1 => {
                warn!(name = %task.name, attempt = attempt + 1, %e, "fetch failed, retrying");
                time::sleep(Duration::from_secs(attempt as u64 + 1)).await;
            }
            Err(e) => {
                error!(name = %task.name, retries, %e, "fetch failed after retries");
            }
        }
    }
}

async fn do_fetch(
    task: &RunningTask,
    cache: &Arc<Mutex<Cache>>,
    ignore_processed: bool,
) -> anyhow::Result<()> {
    // ── Phase 1: snapshot cache state (two brief lock acquisitions) ─
    let cached_hashes = { cache.lock().await.all_info_hashes() };
    let feed_cache = {
        let c = cache.lock().await;
        load_feed_cache(&c, task)
    };

    // ── Phase 2: fetch feeds + evaluate entries (no lock) ───────────
    // Local mutable set: starts with cached hashes, updated in-cycle
    // so that feed B sees hashes added by feed A in the same task.
    let mut known_hashes = (*cached_hashes).clone();
    let mut feeds_processed = 0usize;
    let mut last_feed_err: Option<anyhow::Error> = None;

    for feed_url in &task.feeds {
        let parser = FeedParser::fetch(
            feed_url,
            &task.http_client,
            task.filter.clone(),
            task.extracter.clone(),
        )
        .await;

        let parser = match parser {
            Ok(Some(p)) => p,
            Ok(None) => {
                last_feed_err = Some(anyhow::anyhow!("failed to fetch feed: {feed_url}"));
                warn!(url = %feed_url, "skipping feed");
                continue;
            }
            Err(e) => return Err(e),
        };
        feeds_processed += 1;

        let processed = feed_cache.get(feed_url).cloned().unwrap_or_default();

        let mut new_items: HashMap<String, Vec<String>> = HashMap::new();
        let mut added_count = 0usize;

        // Two-phase entry processing
        let mut torrents_to_add: Vec<(String, TorrentItem)> = Vec::new();

        for entry in &parser.items {
            let guid = entry.id.clone();

            if ignore_processed && processed.contains_key(&guid) {
                let cached = processed.get(&guid).cloned().unwrap_or_default();
                new_items.insert(guid, cached);
                continue;
            }

            match parser.evaluate_entry(entry, &known_hashes) {
                EntryAction::Ready(item) => {
                    torrents_to_add.push((guid, item));
                }
                EntryAction::FetchTorrent { url } => {
                    // Check if we already have hashes for this GUID in cache
                    let cached_hashes =
                        feed_cache.get(feed_url).and_then(|p| p.get(&guid)).cloned();
                    if let Some(ref hashes) = cached_hashes {
                        if !hashes.is_empty() {
                            // Already downloaded and hashed — skip re-download
                            let all_known = hashes.iter().all(|h| known_hashes.contains(h));
                            if all_known {
                                debug!(%url, ?hashes, "torrent hash already known from cache, skipping");
                                new_items.insert(guid, hashes.clone());
                                continue;
                            }
                            // Hash not in known_hashes (unlikely after restart) → use cached hash
                            info!(%url, ?hashes, "using cached torrent hash");
                            torrents_to_add.push((
                                guid,
                                TorrentItem {
                                    url: url.clone(),
                                    info_hashes: hashes.clone(),
                                },
                            ));
                            continue;
                        }
                        // Empty cached hashes: on reload, re-evaluate (filter may have changed).
                        // On normal cycle, skip (previously filter-unmatched or permanent failure).
                        if ignore_processed {
                            debug!(%url, "previously skipped, skipping");
                            new_items.insert(guid, vec![]);
                            continue;
                        }
                        // ignore_processed=false → fall through to download_torrent
                    }
                    // Async download .torrent file, compute infohash
                    match feed::download_torrent(&task.http_client, &url).await {
                        Some(hashes) if hashes.is_empty() => {
                            // Empty hashes = permanent skip (403/404/too large).
                            // Cache as processed to avoid retrying every cycle.
                            new_items.insert(guid, vec![]);
                        }
                        Some(hashes) => {
                            let all_known = hashes.iter().all(|h| known_hashes.contains(h));
                            if all_known {
                                debug!(%url, ?hashes, "torrent hash already known, skipping");
                                new_items.insert(guid, hashes);
                            } else {
                                debug!(%url, ?hashes, "found torrent");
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
                            // Transient error (network, server error) — will retry next cycle
                            warn!(%url, "torrent download failed (transient), will retry");
                        }
                    }
                }
                EntryAction::Skip(known_hashes) => {
                    // Item was evaluated and skipped (filter, no enclosure, known hash).
                    // known_hashes may be non-empty when magnet/enclosure hashes were
                    // found but already known globally — store them to avoid
                    // re-evaluation on subsequent cycles.
                    new_items.insert(guid, known_hashes);
                }
            }
        }

        // ── Phase 3: try adding torrents to downloaders ─────────────
        for (guid, torrent) in torrents_to_add {
            let added = try_add(&task.downloaders, &torrent).await;
            if added {
                added_count += 1;
                // Track in-cycle so subsequent feeds see this hash
                for h in &torrent.info_hashes {
                    known_hashes.insert(h.clone());
                }
                new_items.insert(guid, torrent.info_hashes);
            } else {
                new_items.remove(&guid);
            }
        }

        // ── Phase 4: update cache (brief lock) ──────────────────────
        {
            let mut c = cache.lock().await;
            let valid = parser.guid_set();
            c.remove_not_in(feed_url, &valid);
            c.set(feed_url, &new_items, ignore_processed);
        }
        info!(url = %feed_url, total = parser.items.len(), added = added_count, cached = new_items.len(), "feed processed");
    }

    // Flush after all feeds processed
    cache.lock().await.flush();

    if feeds_processed == 0 && !task.feeds.is_empty() {
        let err = last_feed_err.unwrap_or_else(|| anyhow::anyhow!("all feeds failed to fetch"));
        return Err(err);
    }
    Ok(())
}

/// Load cached items for all feeds in this task.
/// Always loads the full cache so cached hashes are available even
/// on reload, avoiding unnecessary .torrent re-downloads.
fn load_feed_cache(
    cache: &Cache,
    task: &RunningTask,
) -> HashMap<String, HashMap<String, Vec<String>>> {
    let mut per_feed = HashMap::new();
    for feed_url in &task.feeds {
        per_feed.insert(feed_url.clone(), cache.get(feed_url));
    }
    per_feed
}

async fn try_add(clients: &[DownloaderClient], torrent: &TorrentItem) -> bool {
    for client in clients {
        match client.add_torrent(&torrent.url).await {
            Ok(()) => {
                info!("torrent added");
                return true;
            }
            Err(e) => {
                warn!(url = %torrent.url, %e, "failed to add torrent");
            }
        }
    }
    false
}

async fn cleanup(task: &RunningTask) {
    for (i, client) in task.downloaders.iter().enumerate() {
        if task.auto_clean_up.get(i).copied().unwrap_or(false) {
            client.cleanup().await;
        }
    }
}
