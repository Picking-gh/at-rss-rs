use std::{collections::HashMap, sync::Arc, time::Instant};

use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::{
    cache::{Cache, CacheItem, CacheStatus, TorrentUrlResult},
    config::ParsedTask,
    downloader::DownloaderClient,
    feed::{
        self, EntryAction, EntryCandidate, FeedFetchResult, FeedParser, TorrentDownload,
        TorrentItem,
    },
};

/// A task that runs serially on a fixed interval.
pub struct ScheduledTask {
    pub name: String,
    pub feeds: Vec<String>,
    pub downloaders: Vec<DownloaderClient>,
    pub auto_clean_up: Vec<bool>, // parallel to downloaders
    pub filter: Option<crate::config::ParsedFilterConfig>,
    pub extracter: Option<crate::config::CompiledExtracter>,
    pub interval_secs: u64,
    /// Original parsed config snapshot, used to preserve a running task
    /// (including its next_run/first_fetch state) across config reloads when
    /// its configuration did not change.
    config: ParsedTask,
    /// Next time this task should run.
    pub next_run: Instant,
    /// True until the first execution completes. First fetch uses
    /// `ignore_processed=false` to re-evaluate all entries.
    first_fetch: bool,
    /// Explicit opt-in for local/private feed and torrent URLs.
    allow_private_network: bool,
}

impl ScheduledTask {
    pub fn from_parsed(pt: ParsedTask, allow_private_network: bool) -> anyhow::Result<Self> {
        let auto_clean_up: Vec<bool> = pt.downloaders.iter().map(|d| d.auto_clean_up).collect();
        let downloaders: Vec<DownloaderClient> = pt
            .downloaders
            .iter()
            .map(DownloaderClient::new)
            .collect::<anyhow::Result<_>>()?;

        Ok(Self {
            name: pt.name.clone(),
            feeds: pt.feeds.clone(),
            downloaders,
            auto_clean_up,
            filter: pt.filter.clone(),
            extracter: pt.extracter.clone(),
            interval_secs: pt.interval_secs,
            config: pt,
            next_run: Instant::now(),
            first_fetch: true,
            allow_private_network,
        })
    }

    /// True when this task was built from the exact same parsed config.
    pub fn matches_parsed(&self, pt: &ParsedTask) -> bool {
        self.config == *pt
    }

    /// Execute one fetch+cleanup cycle. Uses the shared HTTP client for
    /// feed and torrent downloads (each downloader has its own client
    /// for RPC calls).
    pub async fn execute(&mut self, cache: &Arc<Mutex<Cache>>, http_client: &reqwest::Client) {
        let ignore_processed = !self.first_fetch;
        info!(name = %self.name, ignore_processed, "task executing");

        let mut feed_indices: Vec<usize> = (0..self.feeds.len()).collect();
        for attempt in 0..3u32 {
            match do_fetch(self, cache, http_client, ignore_processed, &feed_indices).await {
                Ok(()) => break,
                Err(FetchFailure::Retryable { feeds, error }) if attempt < 2 => {
                    warn!(
                        name = %self.name,
                        attempt = attempt + 1,
                        failed_feeds = feeds.len(),
                        %error,
                        "fetch failed, retrying failed feeds"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(attempt as u64 + 1)).await;
                    feed_indices = feeds;
                }
                Err(FetchFailure::Retryable { error, .. }) => {
                    error!(name = %self.name, %error, "fetch failed after 3 retries");
                }
                Err(FetchFailure::Permanent(error)) => {
                    error!(name = %self.name, %error, "fetch failed permanently, not retrying this cycle");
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
    Retryable {
        feeds: Vec<usize>,
        error: anyhow::Error,
    },
    Permanent(anyhow::Error),
}

fn merge_added_item(
    new_items: &mut HashMap<String, CacheItem>,
    guid: String,
    hashes: Vec<String>,
    no_hash_key: Option<String>,
) {
    let item = new_items
        .entry(guid)
        .or_insert_with(|| CacheItem::added(Vec::new(), None));
    item.status = CacheStatus::Added;
    for hash in hashes {
        if !item.hashes.contains(&hash) {
            item.hashes.push(hash);
        }
    }
    if no_hash_key.is_some() {
        item.no_hash_key = no_hash_key;
    }
}

async fn do_fetch(
    task: &ScheduledTask,
    cache: &Arc<Mutex<Cache>>,
    http_client: &reqwest::Client,
    ignore_processed: bool,
    feed_indices: &[usize],
) -> Result<(), FetchFailure> {
    // ── Phase 1: snapshot known hashes / no-infohash keys (brief lock) ─
    let (cached_hashes, cached_no_hash_keys) = {
        let mut c = cache.lock().await;
        (c.all_info_hashes(), c.all_no_hash_keys())
    };
    let mut known_hashes = (*cached_hashes).clone();
    let mut known_no_hash = (*cached_no_hash_keys).clone();

    let mut feeds_processed = 0usize;
    let mut retryable_failures: Vec<(usize, anyhow::Error)> = Vec::new();
    let mut permanent_feed_err: Option<anyhow::Error> = None;

    // ── Phase 2: process each feed serially ─────────────────────────
    let filter = task.filter.clone();
    let extracter = task.extracter.clone();

    for &feed_idx in feed_indices {
        let feed_url = match task.feeds.get(feed_idx) {
            Some(url) => url,
            None => continue,
        };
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
                retryable_failures.push((
                    feed_idx,
                    anyhow::anyhow!("failed to fetch feed: {redacted}"),
                ));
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
            Err(e) => {
                return Err(FetchFailure::Retryable {
                    feeds: vec![feed_idx],
                    error: e,
                });
            }
        };
        feeds_processed += 1;

        let mut new_items: HashMap<String, CacheItem> = HashMap::new();
        let mut added_count = 0usize;
        let mut torrents_to_add: Vec<(String, TorrentItem)> = Vec::new();
        let mut retry_guids: Vec<String> = Vec::new();

        'entries: for entry in &parser.items {
            let guid = entry.id.clone();

            if ignore_processed {
                if let Some(cached) = processed.get(&guid) {
                    // Normal poll with unchanged config: trust cached state
                    // (including Skipped) instead of re-evaluating it. A restart
                    // or hot reload resets first_fetch, so cached entries are
                    // re-evaluated once after any config/filter change.
                    new_items.insert(guid.clone(), cached.clone());
                    continue;
                }
            }

            match parser.evaluate_entry(entry, &known_hashes) {
                EntryAction::Candidates(candidates) => {
                    // Single .torrent entries can reuse hashes from an earlier
                    // successful add to avoid re-downloading the same .torrent
                    // during reload passes.
                    if candidates.len() == 1 {
                        if let EntryCandidate::FetchTorrent(url) = &candidates[0] {
                            let cached_hashes = processed
                                .get(&guid)
                                .filter(|cached| {
                                    cached.status == CacheStatus::Added && !cached.hashes.is_empty()
                                })
                                .map(|cached| cached.hashes.clone());
                            if let Some(hashes) = cached_hashes {
                                let all_known = hashes.iter().all(|h| known_hashes.contains(h));
                                if all_known {
                                    debug!(url = %crate::ssrf::redact_url(url), ?hashes, "torrent hash already known from cache, skipping");
                                    merge_added_item(&mut new_items, guid.clone(), hashes, None);
                                } else {
                                    info!(url = %crate::ssrf::redact_url(url), ?hashes, "using cached torrent hash");
                                    torrents_to_add.push((
                                        guid.clone(),
                                        TorrentItem {
                                            url: url.clone(),
                                            info_hashes: hashes,
                                            no_hash_key: None,
                                        },
                                    ));
                                }
                                continue 'entries;
                            }
                        }
                    }

                    let mut permanent_candidate = false;
                    let mut unsupported_v2_candidate = false;
                    let mut transient_failure = false;
                    for candidate in candidates {
                        match candidate {
                            EntryCandidate::Torrent(item) => {
                                if item.info_hashes.is_empty() {
                                    if let Some(existing) = processed
                                        .get(&guid)
                                        .filter(|cached| {
                                            cached.status == CacheStatus::Added
                                                && cached.no_hash_key.is_some()
                                        })
                                        .cloned()
                                    {
                                        debug!(%guid, "magnet without infohash already added, skipping");
                                        new_items.insert(guid.clone(), existing);
                                        continue;
                                    }
                                    if item
                                        .no_hash_key
                                        .as_ref()
                                        .is_some_and(|key| known_no_hash.contains(key))
                                    {
                                        debug!(%guid, "magnet without infohash already known globally, skipping");
                                        merge_added_item(
                                            &mut new_items,
                                            guid.clone(),
                                            vec![],
                                            item.no_hash_key.clone(),
                                        );
                                        continue;
                                    }
                                }
                                torrents_to_add.push((guid.clone(), item));
                            }
                            EntryCandidate::FetchTorrent(url) => {
                                let cached_url =
                                    { cache.lock().await.get_torrent_url_result(&url) };
                                let downloaded = match cached_url {
                                    Some(TorrentUrlResult::Hashes(hashes)) => {
                                        TorrentDownload::Found(hashes)
                                    }
                                    Some(TorrentUrlResult::UnsupportedV2Only) => {
                                        TorrentDownload::UnsupportedV2Only
                                    }
                                    None => {
                                        let result = feed::download_torrent(
                                            http_client,
                                            &url,
                                            task.allow_private_network,
                                        )
                                        .await;
                                        match &result {
                                            TorrentDownload::Found(hashes)
                                                if !hashes.is_empty() =>
                                            {
                                                cache.lock().await.record_torrent_url_result(
                                                    &url,
                                                    &TorrentUrlResult::Hashes(hashes.clone()),
                                                );
                                            }
                                            TorrentDownload::UnsupportedV2Only => {
                                                cache.lock().await.record_torrent_url_result(
                                                    &url,
                                                    &TorrentUrlResult::UnsupportedV2Only,
                                                );
                                            }
                                            _ => {}
                                        }
                                        result
                                    }
                                };
                                match downloaded {
                                    TorrentDownload::Found(info_hashes) => {
                                        let all_known =
                                            info_hashes.iter().all(|h| known_hashes.contains(h));
                                        if all_known {
                                            debug!(url = %crate::ssrf::redact_url(&url), ?info_hashes, "torrent hash already known, skipping");
                                            merge_added_item(
                                                &mut new_items,
                                                guid.clone(),
                                                info_hashes,
                                                None,
                                            );
                                        } else {
                                            debug!(url = %crate::ssrf::redact_url(&url), ?info_hashes, "found torrent");
                                            torrents_to_add.push((
                                                guid.clone(),
                                                TorrentItem {
                                                    url,
                                                    info_hashes,
                                                    no_hash_key: None,
                                                },
                                            ));
                                        }
                                    }
                                    TorrentDownload::UnsupportedV2Only => {
                                        unsupported_v2_candidate = true;
                                    }
                                    TorrentDownload::Permanent => {
                                        permanent_candidate = true;
                                    }
                                    TorrentDownload::Retryable => {
                                        warn!(url = %crate::ssrf::redact_url(&url), "torrent download failed (transient), will retry");
                                        retry_guids.push(guid.clone());
                                        transient_failure = true;
                                    }
                                }
                            }
                        }
                    }
                    if permanent_candidate && !transient_failure && !new_items.contains_key(&guid) {
                        new_items.insert(guid, CacheItem::permanent());
                    } else if unsupported_v2_candidate
                        && !transient_failure
                        && !new_items.contains_key(&guid)
                    {
                        new_items.insert(guid, CacheItem::skipped());
                    }
                }
                EntryAction::Skip(hashes) => {
                    if hashes.is_empty() {
                        new_items.insert(guid, CacheItem::skipped());
                    } else {
                        merge_added_item(&mut new_items, guid, hashes, None);
                    }
                }
            }
        }

        // ── Phase 3: try adding torrents to downloaders ─────────────
        let mut newly_added_hashes: Vec<String> = Vec::new();
        let mut newly_added_no_hash_keys: Vec<String> = Vec::new();
        for (guid, torrent) in torrents_to_add {
            // Another entry in this same batch may already have added all
            // these hashes. Record it as processed without adding it twice.
            if !torrent.info_hashes.is_empty()
                && torrent.info_hashes.iter().all(|h| known_hashes.contains(h))
            {
                debug!(%guid, "torrent already added earlier in this batch, skipping");
                merge_added_item(
                    &mut new_items,
                    guid,
                    torrent.info_hashes,
                    torrent.no_hash_key,
                );
                continue;
            }
            if torrent.info_hashes.is_empty() {
                if let Some(key) = &torrent.no_hash_key {
                    if known_no_hash.contains(key) {
                        debug!(%guid, "magnet without infohash already added earlier in this batch, skipping");
                        merge_added_item(&mut new_items, guid, vec![], Some(key.clone()));
                        continue;
                    }
                }
            }

            let added = try_add(&task.downloaders, &torrent).await;
            if added {
                added_count += 1;
                for h in &torrent.info_hashes {
                    known_hashes.insert(h.clone());
                    newly_added_hashes.push(h.clone());
                }
                if let Some(key) = &torrent.no_hash_key {
                    known_no_hash.insert(key.clone());
                    newly_added_no_hash_keys.push(key.clone());
                }
                merge_added_item(
                    &mut new_items,
                    guid,
                    torrent.info_hashes,
                    torrent.no_hash_key,
                );
            } else {
                new_items.remove(&guid);
                retry_guids.push(guid);
            }
        }

        // If any candidate belonging to a GUID failed transiently, do not
        // persist that GUID as processed. Successfully added hashes are still
        // recorded globally below, so only the failed candidate is retried.
        for guid in &retry_guids {
            new_items.remove(guid);
        }

        // ── Phase 4: update cache per-feed (brief lock) ─────────────
        {
            let mut c = cache.lock().await;
            c.record_seen_hashes(&newly_added_hashes, &newly_added_no_hash_keys);
            // A GUID whose re-evaluation failed transiently must not keep an
            // old empty/skip marker, otherwise the next normal cycle would
            // treat it as processed and never retry until the next reload.
            for guid in &retry_guids {
                c.remove_item(feed_url, guid);
            }
            // Do not prune entries just because they scrolled out of the
            // current feed snapshot: temporarily empty/truncated feeds or
            // rolling-window feeds would otherwise lose dedup state and
            // re-download old items when they reappear.
            c.apply_items(feed_url, &new_items);
            // Persist after each feed to shrink the crash window between a
            // successful downloader add and the cache reaching disk.
            c.flush();
        }
        info!(url = %crate::ssrf::redact_url(feed_url), total = parser.items.len(), added = added_count, cached = new_items.len(), "feed processed");
    }

    // Retry only the feeds that failed retryably; healthy feeds are not
    // re-fetched during the remaining attempts of this cycle.
    if !retryable_failures.is_empty() {
        let feeds: Vec<usize> = retryable_failures.iter().map(|(idx, _)| *idx).collect();
        let error = retryable_failures
            .into_iter()
            .next()
            .map(|(_, err)| err)
            .unwrap_or_else(|| anyhow::anyhow!("feed fetch failed"));
        return Err(FetchFailure::Retryable { feeds, error });
    }
    if feeds_processed == 0 && !feed_indices.is_empty() {
        if let Some(err) = permanent_feed_err {
            return Err(FetchFailure::Permanent(err));
        }
        return Err(FetchFailure::Retryable {
            feeds: feed_indices.to_vec(),
            error: anyhow::anyhow!("all feeds failed to fetch"),
        });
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
                if client.has_torrent(&torrent.info_hashes).await {
                    info!(
                        url = %crate::ssrf::redact_url(&torrent.url),
                        "torrent already present in downloader despite add error; treating as added"
                    );
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;

    use axum::{extract::State, routing::post, Json, Router};

    use crate::config::{IncludeFilter, ParsedDownloader, ParsedFilterConfig, ParsedTask};

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[derive(Clone)]
    struct FakeAria2 {
        add_calls: Arc<AtomicUsize>,
        fail_first: bool,
    }

    async fn fake_aria2(
        State(state): State<FakeAria2>,
        Json(req): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        if method == "aria2.addUri" {
            let call = state.add_calls.fetch_add(1, Ordering::SeqCst);
            if state.fail_first && call == 0 {
                return Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "qat-rss",
                    "error": {"message": "transient failure"}
                }));
            }
            return Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": "qat-rss",
                "result": "gid-1"
            }));
        }
        Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": "qat-rss",
            "result": []
        }))
    }

    async fn spawn_aria2(
        fail_first: bool,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = FakeAria2 {
            add_calls: Arc::new(AtomicUsize::new(0)),
            fail_first,
        };
        let calls = state.add_calls.clone();
        let app = Router::new()
            .route("/jsonrpc", post(fake_aria2))
            .with_state(state);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/jsonrpc"), calls, handle)
    }

    async fn spawn_feed(body: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/feed",
            axum::routing::get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/feed"), handle)
    }

    async fn spawn_torrent_bytes(
        body: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let state_calls = calls.clone();
        let app = Router::new().route(
            "/torrent",
            axum::routing::get(move || {
                let body = body.clone();
                let calls = state_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    body
                }
            }),
        );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/torrent"), calls, handle)
    }

    fn v2_only_torrent_bytes_fixture() -> Vec<u8> {
        let info = b"d12:meta versioni2e4:name1:ae";
        let mut torrent = b"d4:info".to_vec();
        torrent.extend_from_slice(info);
        torrent.push(b'e');
        torrent
    }

    fn feed_xml(title: &str) -> String {
        format!(
            r#"<rss version="2.0"><channel><title>t</title><item><title>{title}</title><guid>g1</guid><link>magnet:?xt=urn:btih:{HASH}</link></item></channel></rss>"#
        )
    }

    fn ensure_crypto_provider() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(crate::install_crypto_provider);
    }

    fn build_task(feed_url: &str, aria_url: &str, first_fetch: bool) -> ScheduledTask {
        ensure_crypto_provider();
        let dl = ParsedDownloader {
            rpc_type: "aria2c".into(),
            rpc_url: aria_url.into(),
            token: None,
            username: None,
            password: None,
            auto_clean_up: false,
            download_dir: None,
        };
        let config = ParsedTask {
            name: "test".into(),
            feeds: vec![feed_url.into()],
            downloaders: vec![dl],
            filter: Some(ParsedFilterConfig {
                include: IncludeFilter::Groups(vec![vec!["1080p".into()]]),
                exclude: vec![],
            }),
            extracter: None,
            interval_secs: 60,
        };
        let mut task = ScheduledTask::from_parsed(config, true).unwrap();
        task.first_fetch = first_fetch;
        task
    }

    fn temp_cache_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "qat-rss-task-cache-{}-{}.cache",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn http_client() -> reqwest::Client {
        ensure_crypto_provider();
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn hot_reload_widened_filter_downloads_previously_skipped_entry() {
        let (feed_url, feed_handle) = spawn_feed(feed_xml("Show 1080p")).await;
        let (aria_url, add_calls, aria_handle) = spawn_aria2(false).await;
        let cache_path = temp_cache_path();
        let cache = Arc::new(Mutex::new(Cache::new(Some(&cache_path)).unwrap()));
        {
            let mut c = cache.lock().await;
            let mut items = HashMap::new();
            items.insert("g1".to_owned(), CacheItem::skipped());
            c.apply_items(&feed_url, &items);
        }

        let mut task = build_task(&feed_url, &aria_url, true);
        task.execute(&cache, &http_client()).await;

        let item = cache.lock().await.get(&feed_url).remove("g1").unwrap();
        assert_eq!(item.status, CacheStatus::Added);
        assert_eq!(item.hashes, vec![HASH]);
        assert_eq!(add_calls.load(Ordering::SeqCst), 1);

        feed_handle.abort();
        aria_handle.abort();
        let _ = std::fs::remove_file(&cache_path);
    }

    #[tokio::test]
    async fn hot_reload_transient_add_failure_retries_next_cycle() {
        let (feed_url, feed_handle) = spawn_feed(feed_xml("Show 1080p")).await;
        let (aria_url, add_calls, aria_handle) = spawn_aria2(true).await;
        let cache_path = temp_cache_path();
        let cache = Arc::new(Mutex::new(Cache::new(Some(&cache_path)).unwrap()));
        {
            let mut c = cache.lock().await;
            let mut items = HashMap::new();
            items.insert("g1".to_owned(), CacheItem::skipped());
            c.apply_items(&feed_url, &items);
        }

        let client = http_client();
        let mut task = build_task(&feed_url, &aria_url, true);
        task.execute(&cache, &client).await;
        assert!(!cache.lock().await.get(&feed_url).contains_key("g1"));
        assert_eq!(add_calls.load(Ordering::SeqCst), 1);

        task.execute(&cache, &client).await;
        let item = cache.lock().await.get(&feed_url).remove("g1").unwrap();
        assert_eq!(item.status, CacheStatus::Added);
        assert_eq!(item.hashes, vec![HASH]);
        assert_eq!(add_calls.load(Ordering::SeqCst), 2);

        feed_handle.abort();
        aria_handle.abort();
        let _ = std::fs::remove_file(&cache_path);
    }

    #[tokio::test]
    async fn skipped_entry_is_skipped_on_normal_poll() {
        let (feed_url, feed_handle) = spawn_feed(feed_xml("Show 1080p")).await;
        let (aria_url, add_calls, aria_handle) = spawn_aria2(false).await;
        let cache_path = temp_cache_path();
        let cache = Arc::new(Mutex::new(Cache::new(Some(&cache_path)).unwrap()));
        {
            let mut c = cache.lock().await;
            let mut items = HashMap::new();
            items.insert("g1".to_owned(), CacheItem::skipped());
            c.apply_items(&feed_url, &items);
        }

        let mut task = build_task(&feed_url, &aria_url, false);
        task.execute(&cache, &http_client()).await;

        let item = cache.lock().await.get(&feed_url).remove("g1").unwrap();
        assert_eq!(item.status, CacheStatus::Skipped);
        assert!(item.hashes.is_empty());
        assert_eq!(add_calls.load(Ordering::SeqCst), 0);

        feed_handle.abort();
        aria_handle.abort();
        let _ = std::fs::remove_file(&cache_path);
    }

    #[tokio::test]
    async fn hot_reload_known_hash_is_not_downloaded_again() {
        let (feed_url, feed_handle) = spawn_feed(feed_xml("Show 1080p")).await;
        let (aria_url, add_calls, aria_handle) = spawn_aria2(false).await;
        let cache_path = temp_cache_path();
        let cache = Arc::new(Mutex::new(Cache::new(Some(&cache_path)).unwrap()));
        {
            let mut c = cache.lock().await;
            let mut items = HashMap::new();
            items.insert(
                "g1".to_owned(),
                CacheItem::added(vec![HASH.to_owned()], None),
            );
            c.apply_items(&feed_url, &items);
        }

        let mut task = build_task(&feed_url, &aria_url, true);
        task.execute(&cache, &http_client()).await;

        assert_eq!(add_calls.load(Ordering::SeqCst), 0);
        let item = cache.lock().await.get(&feed_url).remove("g1").unwrap();
        assert_eq!(item.status, CacheStatus::Added);
        assert_eq!(item.hashes, vec![HASH]);

        feed_handle.abort();
        aria_handle.abort();
        let _ = std::fs::remove_file(&cache_path);
    }

    #[tokio::test]
    async fn v2_only_torrent_is_cached_skipped_and_not_redownloaded() {
        let torrent_bytes = v2_only_torrent_bytes_fixture();
        let (torrent_url, torrent_calls, torrent_handle) = spawn_torrent_bytes(torrent_bytes).await;
        let feed = format!(
            r#"<rss version="2.0"><channel><title>t</title><item><title>Show 1080p</title><guid>g1</guid><enclosure url="{torrent_url}" type="application/x-bittorrent"/></item></channel></rss>"#
        );
        let (feed_url, feed_handle) = spawn_feed(feed).await;
        let (aria_url, add_calls, aria_handle) = spawn_aria2(false).await;
        let cache_path = temp_cache_path();
        let cache = Arc::new(Mutex::new(Cache::new(Some(&cache_path)).unwrap()));

        let client = http_client();
        let mut task = build_task(&feed_url, &aria_url, false);
        task.execute(&cache, &client).await;

        let item = cache.lock().await.get(&feed_url).remove("g1").unwrap();
        assert_eq!(item.status, CacheStatus::Skipped);
        assert_eq!(add_calls.load(Ordering::SeqCst), 0);
        assert_eq!(torrent_calls.load(Ordering::SeqCst), 1);

        // Normal poll trusts the cached Skipped marker and does not re-download.
        task.execute(&cache, &client).await;
        assert_eq!(torrent_calls.load(Ordering::SeqCst), 1);

        // Reload/re-evaluation in the same process reuses the in-memory
        // negative URL result, so it still does not re-download.
        task.first_fetch = true;
        task.execute(&cache, &client).await;
        assert_eq!(torrent_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            cache.lock().await.get(&feed_url)["g1"].status,
            CacheStatus::Skipped
        );

        // A fresh process loses the in-memory negative result and re-checks the
        // URL once, but still records it as skipped and never adds it.
        let restarted_cache = Arc::new(Mutex::new(Cache::new(Some(&cache_path)).unwrap()));
        let mut restarted_task = build_task(&feed_url, &aria_url, true);
        restarted_task.execute(&restarted_cache, &client).await;
        assert_eq!(torrent_calls.load(Ordering::SeqCst), 2);
        assert_eq!(add_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            restarted_cache.lock().await.get(&feed_url)["g1"].status,
            CacheStatus::Skipped
        );

        feed_handle.abort();
        aria_handle.abort();
        torrent_handle.abort();
        let _ = std::fs::remove_file(&cache_path);
    }
}
