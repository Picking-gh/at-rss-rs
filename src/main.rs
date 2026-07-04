mod api;
mod bencode;
mod cache;
mod config;
mod downloader;
mod feed;
mod task;
mod zhconv;

use std::{
    net::{SocketAddr, ToSocketAddrs},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use cache::Cache;
use clap::Parser;
use config::load_config;
use notify::EventKind;
use tokio::{signal, sync::Mutex, time};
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
        default_value = "at-rss.conf"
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

    /// Default fetch interval in minutes (overrides per-task config)
    #[arg(long, default_value = "0")]
    default_fetch_interval: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "at_rss=info".into()))
        .init();

    let cli = Cli::parse();

    // ── Load initial config ─────────────────────────────────────────
    info!(path = %cli.config.display(), "loading config");
    let tasks = load_config(&cli.config, cli.default_fetch_interval)?;
    if tasks.is_empty() {
        warn!("no tasks configured");
    }

    // ── Initialize cache ────────────────────────────────────────────
    let cache = Cache::new()?;
    let cache = Arc::new(Mutex::new(cache));

    // ── Reload channel (API writes → file watcher → reload) ─────────
    let (reload_tx, mut reload_rx) = tokio::sync::watch::channel(());

    // ── Start web server ────────────────────────────────────────────
    let web_handle = if let Some(addr) = cli.web_listen {
        let state = api::ApiState {
            config_path: cli.config.clone(),
            config_lock: Arc::new(std::sync::Mutex::new(())),
            api_token: if cli.token.is_empty() {
                None
            } else {
                Some(cli.token.clone())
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

    // ── Start task runner ───────────────────────────────────────────
    let mut runner = task::TaskRunner::new(cache);
    runner.reload(tasks).await;

    // ── File watcher ────────────────────────────────────────────────
    let watcher_cancel = CancellationToken::new();
    let watcher_config = cli.config.clone();
    let watcher_handle = tokio::spawn(watch_config_file(
        watcher_config,
        reload_tx,
        watcher_cancel.clone(),
    ));

    // ── Main loop: wait for reload signal or shutdown ───────────────
    let shutdown = async {
        loop {
            tokio::select! {
                _ = signal::ctrl_c() => {
                    info!("shutting down...");
                    break;
                }
                _ = reload_rx.changed() => {
                    info!("config file changed, reloading...");
                    match load_config(&cli.config, cli.default_fetch_interval) {
                        Ok(tasks) => runner.reload(tasks).await,
                        Err(e) => error!(%e, "failed to reload config – keeping old tasks"),
                    }
                }
            }
        }
    };

    shutdown.await;

    // ── Graceful shutdown ───────────────────────────────────────────
    watcher_cancel.cancel();
    let _ = watcher_handle.await;

    runner.shutdown().await;

    if let Some(handle) = web_handle {
        handle.abort();
        let _ = handle.await;
    }

    info!("all tasks stopped, exiting");
    Ok(())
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
            error!(%e, "failed to create file watcher");
            return;
        }
    };

    // Watch the parent directory, not the file itself.
    // This survives atomic save (write tmp + rename) which inotify-on-file misses.
    let watch_dir = path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    if let Err(e) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        error!(%e, dir = %watch_dir.display(), "failed to watch config directory");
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
                        let mut iv = time::interval(DEBOUNCE);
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

/// Check if a filesystem event targets our config file.
fn is_config_change(event: &notify::Event, file_name: Option<&std::ffi::OsStr>) -> bool {
    let Some(name) = file_name else { return false };
    let relevant = matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_));
    if !relevant {
        return false;
    }
    event.paths.iter().any(|p| p.file_name() == Some(name))
}

/// Resolve a listen address like `:8080` or `127.0.0.1:8080` to a `SocketAddr`.
/// Handles the `:PORT` shorthand (binds all interfaces) without DNS lookup.
fn resolve_listen_addr(addr: &str) -> anyhow::Result<SocketAddr> {
    // `:PORT` shorthand — no hostname, no DNS needed
    if let Some(port_str) = addr.strip_prefix(':') {
        let port: u16 = port_str.parse().context("invalid port in listen address")?;
        return Ok(SocketAddr::from(([0, 0, 0, 0], port)));
    }
    // Otherwise use standard resolution (handles `ip:port`, `host:port`)
    addr.to_socket_addrs()
        .context("failed to resolve listen address")?
        .next()
        .context("listen address resolved to zero addresses")
}
