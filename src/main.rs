mod api;
mod cache;
mod config;
mod downloader;
mod feed;
mod task;
mod zhconv;

use cache::Cache;
use clap::Parser;
use config::load_config;
use std::{
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{signal, sync::Mutex, time};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// RSS feed monitor that auto-pushes torrent/magnet links to downloaders.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file path
    #[arg(short, long, default_value = "at-rss.conf")]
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
        .with_env_filter(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "at_rss=info".into()),
        )
        .init();

    let cli = Cli::parse();

    // ── Load initial config ─────────────────────────────────────────
    let tasks = load_config(&cli.config, cli.default_fetch_interval)?;
    if tasks.is_empty() {
        warn!("no tasks configured");
    }

    // ── Initialize cache ────────────────────────────────────────────
    let cache = Cache::new()?;
    let cache = Arc::new(Mutex::new(cache));

    // ── Reload channel (API writes → file watcher → reload) ─────────
    let (reload_tx, mut reload_rx) = tokio::sync::watch::channel(());
    let reload_tx2 = reload_tx.clone();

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
            reload_tx: reload_tx2,
        };

        let web_ui = if cli.web_ui_dir.exists() {
            Some(cli.web_ui_dir.clone())
        } else {
            warn!(dir = %cli.web_ui_dir.display(), "web UI directory not found");
            None
        };

        let router = api::build_router(state, web_ui);
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        info!(%addr, "web server started");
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

/// Watch the config file for writes, debounced by 5 seconds.
async fn watch_config_file(
    path: PathBuf,
    tx: tokio::sync::watch::Sender<()>,
    cancel: CancellationToken,
) {
    use notify::{EventKind, RecursiveMode, Watcher};
    use tokio::sync::mpsc;

    let (event_tx, mut event_rx) = mpsc::channel(16);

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

    if let Err(e) = watcher.watch(&path, RecursiveMode::NonRecursive) {
        error!(%e, path = %path.display(), "failed to watch config file");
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
                    Some(e) if matches!(e.kind, EventKind::Modify(_)) => {
                        if debounce.is_none() {
                            debounce = Some(time::interval(DEBOUNCE));
                            // consume the first immediate tick
                            if let Some(ref mut iv) = debounce {
                                iv.tick().await;
                            }
                        }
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
