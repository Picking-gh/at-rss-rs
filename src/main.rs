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
    net::{SocketAddr, ToSocketAddrs},
    path::PathBuf,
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

    // ── Load initial config ─────────────────────────────────────────
    info!(path = %cli.config.display(), "loading config");
    let parsed_tasks = config::load_config(&cli.config, cli.default_fetch_interval)?;
    if parsed_tasks.is_empty() {
        warn!("no tasks configured");
    }

    // ── Shared HTTP client (one connection pool for all feed/torrent fetching) ─
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("rustls ring provider");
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
    let cache = Cache::new(cli.cache_path.as_deref())?;
    let cache = Arc::new(Mutex::new(cache));

    // ── Reload channel (API writes → file watcher → reload) ─────────
    let (reload_tx, mut reload_rx) = tokio::sync::watch::channel(());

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
        .collect();

    // ── File watcher ────────────────────────────────────────────────
    let watcher_cancel = CancellationToken::new();
    let watcher_config = cli.config.clone();
    let watcher_handle = tokio::spawn(watch_config_file(
        watcher_config,
        reload_tx,
        watcher_cancel.clone(),
    ));

    // ── Main loop: serial scheduler ─────────────────────────────────
    let mut reload_enabled = true;
    loop {
        let now = Instant::now();
        let next_due = tasks
            .iter()
            .map(|t| t.next_run)
            .min()
            .unwrap_or(now + Duration::from_secs(60));

        if next_due <= now {
            // Run all due tasks serially
            for task in &mut tasks {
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
            _ = shutdown_signal() => {
                info!("shutting down...");
                break;
            }
            reload = reload_rx.changed(), if reload_enabled => {
                match reload {
                    Ok(()) => {
                        info!("config file changed, reloading...");
                        match config::load_config(&cli.config, cli.default_fetch_interval) {
                            Ok(parsed) => {
                                tasks = parsed
                                    .into_iter()
                                    .map(|pt| task::ScheduledTask::from_parsed(pt, cli.allow_private_network))
                                    .collect();
                                info!(count = tasks.len(), "tasks reloaded");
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

/// Wait for Ctrl+C or (on Unix) SIGTERM.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal as unix_signal, SignalKind};
        let mut terminate = match unix_signal(SignalKind::terminate()) {
            Ok(sig) => sig,
            Err(e) => {
                warn!(%e, "failed to install SIGTERM handler, only handling Ctrl+C");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Watch the config file's parent directory, debounced by 5 seconds.
/// Watches the directory (not the file) to survive atomic save (tmp + rename).
async fn watch_config_file(
    path: PathBuf,
    tx: tokio::sync::watch::Sender<()>,
    cancel: CancellationToken,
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
        cancel.cancelled().await;
        return;
    }

    info!(path = %path.display(), "watching config file for changes");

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
