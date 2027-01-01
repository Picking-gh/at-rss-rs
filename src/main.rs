mod api;
mod bencode;
mod cache;
mod config;
mod downloader;
mod feed;
mod ssrf;
mod task;
mod zhconv;

use std::{
    collections::HashMap,
    net::{SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use cache::Cache;
use clap::Parser;
use notify::EventKind;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// RSS feed monitor that auto-pushes torrent/magnet links to downloaders.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file path
    #[arg(
        short,
        long = "conf",
        visible_alias = "config",
        default_value = "qat-rss.conf"
    )]
    config: PathBuf,

    /// Listen address for the web UI/API (e.g., ':8080')
    #[arg(long)]
    web_listen: Option<String>,

    /// Directory containing the web UI static files
    #[arg(long, default_value = "webui/dist")]
    web_ui_dir: PathBuf,

    /// Token for API authentication (empty = no auth)
    #[arg(long, default_value = "")]
    token: String,

    /// Read API token from a file (takes precedence over --token and QAT_RSS_TOKEN)
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// Override cache file path (default: ~/.cache/qat-rss-rs.cache)
    #[arg(long)]
    cache_path: Option<PathBuf>,

    /// Allow feed/torrent requests to private/LAN/loopback addresses (unsafe for untrusted feeds)
    #[arg(long, default_value_t = false)]
    allow_private_network: bool,

    /// Default fetch interval in minutes when a task does not set its own interval
    #[arg(long, default_value = "0")]
    default_fetch_interval: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "qat_rss=info".into()))
        .init();

    let cli = Cli::parse();

    // Register shutdown signal handlers before any potentially long startup
    // work (config load, cache warm-up, initial task execution).
    let shutdown_token = CancellationToken::new();
    spawn_shutdown_listener(shutdown_token.clone());

    // ── Reload channel + file watcher ───────────────────────────────
    // Start the watcher before loading the config and healthy-check it before
    // continuing, so edits during startup or API startup are not missed.
    let (reload_tx, mut reload_rx) = tokio::sync::watch::channel(());
    let watcher_cancel = CancellationToken::new();
    let (watcher_ready_tx, watcher_ready_rx) = tokio::sync::oneshot::channel();
    let watcher_handle = tokio::spawn(watch_config_file(
        cli.config.clone(),
        reload_tx,
        watcher_cancel.clone(),
        watcher_ready_tx,
    ));
    let _ = watcher_ready_rx.await;

    // ── Load initial config ─────────────────────────────────────────
    info!(path = %cli.config.display(), "loading config");
    let parsed_tasks = config::load_config(&cli.config, cli.default_fetch_interval)?;
    if parsed_tasks.is_empty() {
        warn!("no tasks configured");
    }

    // ── Shared HTTP client (one connection pool for all feed/torrent fetching) ─
    install_crypto_provider();
    let mut client_builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(30));
    if cli.allow_private_network {
        warn!("--allow-private-network enabled: SSRF protections are disabled for feed/torrent requests");
    } else {
        // Disable environment HTTP(S)_PROXY for the untrusted fetch client:
        // a proxy would resolve target hosts itself and bypass PublicOnlyResolver.
        client_builder = client_builder
            .no_proxy()
            .dns_resolver(Arc::new(ssrf::PublicOnlyResolver))
            .redirect(ssrf::redirect_policy());
    }
    let http_client = client_builder.build().expect("reqwest Client");

    // ── Initialize cache ────────────────────────────────────────────
    let lock_path = Cache::lock_path(cli.cache_path.as_deref())?;
    let _cache_lock = acquire_instance_lock(&lock_path)?;
    let cache = Cache::new(cli.cache_path.as_deref())?;
    let cache = Arc::new(Mutex::new(cache));

    // ── Start web server ────────────────────────────────────────────
    let api_token = resolve_api_token(&cli)?;
    let web_handle = if let Some(addr) = cli.web_listen {
        let state = api::ApiState {
            config_path: cli.config.clone(),
            config_lock: Arc::new(std::sync::Mutex::new(())),
            api_token: if api_token.is_empty() {
                None
            } else {
                Some(api_token.clone())
            },
        };

        let web_ui = if cli.web_ui_dir.exists() {
            Some(cli.web_ui_dir.clone())
        } else {
            warn!(dir = %cli.web_ui_dir.display(), "web UI directory not found");
            None
        };

        let router = api::build_router(state, web_ui);
        let bind_addr = resolve_listen_addr(&addr)?;
        if api_token.is_empty() && !bind_addr.ip().is_loopback() {
            warn!(
                %bind_addr,
                "web server is listening on a non-loopback address without API authentication"
            );
        }
        let listener = tokio::net::TcpListener::bind(&bind_addr)
            .await
            .map_err(|e| anyhow::anyhow!("failed to bind web server to {bind_addr}: {e}"))?;
        info!(%bind_addr, "web server started");
        Some(tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router).await {
                error!(%e, "web server error");
            }
        }))
    } else {
        info!("web server disabled");
        None
    };

    // ── Build initial task list (all tasks start immediately) ───────
    let mut tasks: Vec<task::ScheduledTask> = parsed_tasks
        .into_iter()
        .map(|pt| task::ScheduledTask::from_parsed(pt, cli.allow_private_network))
        .collect::<anyhow::Result<_>>()?;

    // ── Main loop: serial scheduler ─────────────────────────────────
    let mut reload_enabled = true;
    'main: loop {
        if shutdown_token.is_cancelled() {
            info!("shutting down...");
            break;
        }
        let now = Instant::now();
        let next_due = tasks
            .iter()
            .map(|t| t.next_run)
            .min()
            .unwrap_or(now + Duration::from_secs(60));

        if next_due <= now {
            // Run all due tasks serially
            for task in &mut tasks {
                if shutdown_token.is_cancelled() {
                    info!("shutting down...");
                    break 'main;
                }
                if task.next_run <= now {
                    task.execute(&cache, &http_client).await;
                    task.next_run = Instant::now()
                        .checked_add(Duration::from_secs(task.interval_secs))
                        .unwrap_or_else(|| {
                            Instant::now() + Duration::from_secs(365 * 24 * 60 * 60)
                        });
                }
            }
            continue;
        }

        let sleep_dur = next_due - now;
        tokio::select! {
            _ = shutdown_token.cancelled() => {
                info!("shutting down...");
                break;
            }
            reload = reload_rx.changed(), if reload_enabled => {
                match reload {
                    Ok(()) => {
                        info!("config file changed, reloading...");
                        match config::load_config(&cli.config, cli.default_fetch_interval) {
                            Ok(parsed) => {
                                match reload_tasks(&mut tasks, parsed, cli.allow_private_network) {
                                    Ok(()) => info!(count = tasks.len(), "tasks reloaded"),
                                    Err(e) => error!(%e, "failed to build reloaded tasks – keeping old tasks"),
                                }
                            }
                            Err(e) => error!(%e, "failed to reload config – keeping old tasks"),
                        }
                    }
                    Err(_) => {
                        error!("config watcher stopped; hot reload disabled");
                        reload_enabled = false;
                    }
                }
            }
            _ = tokio::time::sleep(sleep_dur) => {
                // Timeout: loop will re-check task deadlines
            }
        }
    }

    // ── Graceful shutdown ───────────────────────────────────────────
    watcher_cancel.cancel();
    let _ = watcher_handle.await;

    // Flush cache one last time before exit
    if let Ok(mut c) = cache.try_lock() {
        c.flush();
    }

    if let Some(handle) = web_handle {
        handle.abort();
        let _ = handle.await;
    }

    info!("all tasks stopped, exiting");
    Ok(())
}

/// Install the ring-backed rustls provider. Ring is kept for portability and
/// small static builds; rustls marks it deprecated only because it lacks
/// post-quantum key exchange, which this client does not require.
#[allow(deprecated)]
pub(crate) fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Rebuild the task list while preserving unchanged tasks (including their
/// `next_run` schedule and `first_fetch` state) across config reloads.
/// On error, `tasks` is left untouched.
fn reload_tasks(
    tasks: &mut Vec<task::ScheduledTask>,
    parsed: Vec<config::ParsedTask>,
    allow_private_network: bool,
) -> anyhow::Result<()> {
    let mut reuse = vec![false; parsed.len()];
    let mut replacements: Vec<Option<task::ScheduledTask>> = Vec::with_capacity(parsed.len());

    for (idx, pt) in parsed.iter().enumerate() {
        if tasks.iter().any(|old| old.matches_parsed(pt)) {
            reuse[idx] = true;
            replacements.push(None);
        } else {
            replacements.push(Some(task::ScheduledTask::from_parsed(
                pt.clone(),
                allow_private_network,
            )?));
        }
    }

    let mut old_by_name: HashMap<String, task::ScheduledTask> = std::mem::take(tasks)
        .into_iter()
        .map(|t| (t.name.clone(), t))
        .collect();
    let mut new_tasks = Vec::with_capacity(parsed.len());
    for (idx, pt) in parsed.into_iter().enumerate() {
        if reuse[idx] {
            if let Some(task) = old_by_name.remove(&pt.name) {
                new_tasks.push(task);
            }
        } else if let Some(task) = replacements[idx].take() {
            new_tasks.push(task);
        }
    }
    *tasks = new_tasks;
    Ok(())
}

/// Hold an exclusive non-blocking lock for the lifetime of the process so a
/// second daemon cannot corrupt the same cache/config state.
#[cfg(unix)]
fn acquire_instance_lock(lock_path: &Path) -> anyhow::Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)
        .with_context(|| format!("failed to open cache lock {}", lock_path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        anyhow::bail!(
            "another qat-rss instance is already using this cache (lock {}): {}",
            lock_path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(Some(file))
}

#[cfg(not(unix))]
fn acquire_instance_lock(_lock_path: &Path) -> anyhow::Result<Option<std::fs::File>> {
    warn!("cache instance locking is not supported on this platform");
    Ok(None)
}

fn resolve_api_token(cli: &Cli) -> anyhow::Result<String> {
    if let Some(path) = &cli.token_file {
        let token = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read token file {}", path.display()))?;
        return Ok(token.trim().to_owned());
    }
    if !cli.token.is_empty() {
        return Ok(cli.token.clone());
    }
    Ok(std::env::var("QAT_RSS_TOKEN").unwrap_or_default())
}

/// Install Ctrl+C / SIGTERM handlers synchronously and cancel `token` when a
/// shutdown signal arrives. The Unix streams register their OS handlers as
/// soon as `signal()` returns, so signals during startup task execution are
/// captured instead of terminating the process with the default action.
fn spawn_shutdown_listener(token: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal as unix_signal, SignalKind};

        let interrupt = unix_signal(SignalKind::interrupt());
        let terminate = unix_signal(SignalKind::terminate());
        let (mut interrupt, mut terminate) = match (interrupt, terminate) {
            (Ok(interrupt), Ok(terminate)) => (interrupt, terminate),
            (interrupt, terminate) => {
                let err = interrupt.err().or_else(|| terminate.err());
                warn!(
                    error = ?err,
                    "failed to install Unix signal handlers, falling back to Ctrl+C"
                );
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    token.cancel();
                });
                return;
            }
        };

        tokio::spawn(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            token.cancel();
        });
    }
    #[cfg(not(unix))]
    {
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            token.cancel();
        });
    }
}

/// Watch the config file's parent directory, debounced by 5 seconds.
/// Watches the directory (not the file) to survive atomic save (tmp + rename).
async fn watch_config_file(
    path: PathBuf,
    tx: tokio::sync::watch::Sender<()>,
    cancel: CancellationToken,
    ready: tokio::sync::oneshot::Sender<()>,
) {
    use notify::{RecursiveMode, Watcher};
    use tokio::sync::mpsc;

    let (event_tx, mut event_rx) = mpsc::channel(16);
    let file_name = path.file_name().map(|n| n.to_os_string());

    let mut watcher = match notify::recommended_watcher(move |event| {
        if let Ok(event) = event {
            let _ = event_tx.blocking_send(event);
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            error!(%e, "failed to create file watcher; hot reload disabled");
            let _ = ready.send(());
            // Keep the watch sender alive so the main loop does not treat the
            // closed channel as an endless stream of config-change events.
            cancel.cancelled().await;
            return;
        }
    };

    let watch_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    if let Err(e) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        error!(%e, dir = %watch_dir.display(), "failed to watch config directory; hot reload disabled");
        let _ = ready.send(());
        cancel.cancelled().await;
        return;
    }

    info!(path = %path.display(), "watching config file for changes");
    let _ = ready.send(());

    let mut debounce: Option<tokio::time::Interval> = None;
    const DEBOUNCE: Duration = Duration::from_secs(5);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            event = event_rx.recv() => {
                match event {
                    Some(e) if is_config_change(&e, file_name.as_deref()) && debounce.is_none() => {
                        let mut iv = tokio::time::interval(DEBOUNCE);
                        iv.tick().await;
                        debounce = Some(iv);
                    }
                    None => return,
                    _ => {}
                }
            }
            _ = async {
                if let Some(ref mut iv) = debounce {
                    iv.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                let _ = tx.send(());
                debounce = None;
            }
        }
    }
}

fn is_config_change(event: &notify::Event, file_name: Option<&std::ffi::OsStr>) -> bool {
    let Some(name) = file_name else { return false };
    let relevant = matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_));
    if !relevant {
        return false;
    }
    event.paths.iter().any(|p| p.file_name() == Some(name))
}

fn resolve_listen_addr(addr: &str) -> anyhow::Result<SocketAddr> {
    if let Some(port_str) = addr.strip_prefix(':') {
        let port: u16 = port_str.parse().context("invalid port in listen address")?;
        return Ok(SocketAddr::from(([0, 0, 0, 0], port)));
    }
    addr.to_socket_addrs()
        .context("failed to resolve listen address")?
        .next()
        .context("listen address resolved to zero addresses")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ParsedDownloader, ParsedTask};

    fn ensure_crypto_provider() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(install_crypto_provider);
    }

    fn parsed_task(name: &str, feed: &str, interval_min: u64) -> ParsedTask {
        ParsedTask {
            name: name.into(),
            feeds: vec![feed.into()],
            downloaders: vec![ParsedDownloader {
                rpc_type: "aria2c".into(),
                rpc_url: "http://127.0.0.1:6800/jsonrpc".into(),
                token: None,
                username: None,
                password: None,
                auto_clean_up: false,
                download_dir: None,
            }],
            filter: None,
            extracter: None,
            interval_secs: interval_min * 60,
        }
    }

    #[test]
    fn reload_preserves_unchanged_task_schedule_and_rebuilds_changed_task() {
        ensure_crypto_provider();
        let mut tasks = vec![
            task::ScheduledTask::from_parsed(
                parsed_task("unchanged", "https://example.com/a", 10),
                false,
            )
            .unwrap(),
            task::ScheduledTask::from_parsed(
                parsed_task("changed", "https://example.com/b", 10),
                false,
            )
            .unwrap(),
        ];
        let preserved = Instant::now() + Duration::from_secs(3600);
        tasks[0].next_run = preserved;

        let before = Instant::now();
        reload_tasks(
            &mut tasks,
            vec![
                parsed_task("unchanged", "https://example.com/a", 10),
                parsed_task("changed", "https://example.com/b", 30),
                parsed_task("added", "https://example.com/c", 10),
            ],
            false,
        )
        .unwrap();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[0].name, "unchanged");
        assert_eq!(tasks[0].next_run, preserved);
        assert_eq!(tasks[1].name, "changed");
        assert!(tasks[1].next_run >= before);
        assert_eq!(tasks[1].interval_secs, 30 * 60);
        assert_eq!(tasks[2].name, "added");
    }

    #[cfg(unix)]
    #[test]
    fn instance_lock_rejects_second_holder() {
        let path = std::env::temp_dir().join(format!(
            "qat-rss-lock-test-{}-{}.lock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let first = acquire_instance_lock(&path).unwrap();
        assert!(first.is_some());
        assert!(acquire_instance_lock(&path).is_err());
        drop(first);
        let second = acquire_instance_lock(&path).unwrap();
        assert!(second.is_some());
        drop(second);
        let _ = std::fs::remove_file(&path);
    }
}
