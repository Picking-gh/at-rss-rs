# at-rss Architecture

> Written for human maintainers and AI agents. Explains module boundaries, data flow, and why decisions were made the way they were.

## Overview

at-rss is a Rust daemon that monitors RSS/Atom feeds for torrent/magnet links and automatically pushes them to downloaders (aria2c JSON-RPC or Transmission RPC). It provides a web UI/API for live config management and supports hot-reload via file watcher.

```
┌─────────────────┐    ┌──────────┐    ┌──────────────┐
│  RSS Feeds (N)  │───▶│  at-rss  │───▶│  Downloader   │
│  (RSS/Atom)     │    │          │    │  aria2c / tr  │
└─────────────────┘    └──────────┘    └──────────────┘
                             │
                        ┌────▼────┐
                        │ Web UI  │
                        │ API     │
                        └─────────┘
```

## Module Map

```
src/
├── main.rs         # Entry point: CLI parsing, wiring, shutdown orchestration
├── config.rs        # YAML config schema, parsing, serialization
├── task.rs          # Task lifecycle: reload, scheduling, fetch-then-push loop
├── feed.rs          # Feed fetching, entry evaluation, torrent download, filter logic
├── cache.rs         # Persistent dedup cache (text format, ~/.cache)
├── downloader.rs    # Downloader RPC clients (aria2c + Transmission)
├── api.rs           # Axum HTTP server: REST API + SPA static files
├── bencode.rs       # Torrent bencode parser: info-hash extraction (zero-copy)
├── zhconv.rs        # Traditional → Simplified Chinese conversion (zero-dependency)
└── t2s_data.rs      # Static character mapping table (~300 pairs)
```

### Responsibilities

| Module | Responsibility | Key types |
|--------|---------------|-----------|
| `main.rs` | Spawn server + file watcher + task runner; run main `select!` loop; coordinate graceful shutdown | `Cli` |
| `config.rs` | Load/parse/write YAML config; parse downloader URLs; normalize filter keywords | `Config`, `TaskConfig`, `ParsedTask`, `ParsedFilterConfig` |
| `task.rs` | Owns task loop: per-interval `fetch_once` → `cleanup`; retries; reload cancels old tasks | `TaskRunner`, `RunningTask` |
| `feed.rs` | Fetch RSS/Atom; evaluate each entry (filter, enclosure, magnet, .torrent); download .torrent files | `FeedParser`, `EntryAction` |
| `cache.rs` | Dedup: tracks GUID→info-hashes per feed; expires stale entries; rebuilds global hash set lazily | `Cache`, `FeedCache` |
| `downloader.rs` | RPC clients for aria2c (JSON-RPC) and Transmission (session-id renewal, auth) | `DownloaderClient` |
| `api.rs` | Axum router: CRUD tasks, SPA static file serving, Bearer-token auth middleware | `ApiState` |
| `bencode.rs` | Extract SHA1 info-hash from bencoded .torrent files; operates on raw bytes (no alloc) | — |
| `zhconv.rs` | `t2s()` and `normalize()` for Chinese text in filter keywords | — |

## Data Flow

### Startup

```
CLI.parse() → load_config(YAML) → ParsedTask[]
  ├── Cache::new()  (~/.cache/at-rss-rs.cache, migrate old JSON if present)
  ├── Web server (axum, if --web-listen)
  │     └── API writes config file → file watcher → reload trigger
  ├── TaskRunner::reload(tasks) → spawn per-task loops (staggered 3s)
  └── File watcher (notify, parent dir watch for atomic save)
```

### Per-Task Loop (`task.rs`)

```
interval.tick() ────────────────────────────────────────────────────────┐
  │                                                                     │
  ▼                                                                     │
fetch_once(cache, ignore_processed=true on Nth tick)                    │
  │                                                                     │
  ├── Phase 1: snapshot cache (brief lock) → known_hashes + feed_cache  │
  │                                                                     │
  ├── Phase 2: for each feed_url:                                       │
  │     │                                                               │
  │     ├── FeedParser::fetch() ── HTTP GET, parse RSS/Atom             │
  │     │                                                               │
  │     ├── For each <entry>:                                           │
  │     │     │                                                         │
  │     │     ├── should_skip? (filter keywords, t2s, case-insensitive) │
  │     │     ├── try_extract_trick? (regex on tag → magnet)            │
  │     │     ├── try_extract_enclosure? (magnet / .torrent URL)        │
  │     │     └── if .torrent: download_torrent() → hash               │
  │     │                                                               │
  │     ├── try_add(hashes) → aria2c/transmission RPC                  │
  │     └── update in-memory known_hashes (feed B sees feed A's new)    │
  │                                                                     │
  ├── Phase 3: update cache (brief lock)                                │
  │     remove_not_in(valid GUIDs) + set(new_items)                     │
  │                                                                     │
  └── Phase 4: cache.flush() (only if dirty, atomic write)              │
  │                                                                     │
  ▼                                                                     │
cleanup() ── if auto_clean_up: purge completed torrents                │
  │                                                                     │
  └── loop ─────────────────────────────────────────────────────────────┘
```

### API Flow

```
HTTP Request
  │
  ├── /api/tasks → auth_middleware (Bearer token, only on /api/*)
  │     ├── GET    → config_lock → read YAML → mask credentials → JSON
  │     ├── POST   → config_lock → validate → write YAML → file watcher → reload
  │     ├── PUT    → config_lock → merge credentials → write YAML → reload
  │     └── DELETE → config_lock → remove task → write YAML → reload
  │
  └── / (SPA fallback) → serve_spa: file lookup → index.html fallback
```

Reload after API writes is **not synchronous** — the file watcher (debounced 5s) detects the change and triggers `TaskRunner::reload()`.

## Key Design Decisions

### 1. anyhow for binary (not library), no thiserror

The project is a binary, not a library crate. `anyhow` is the right choice per Rust community consensus — it provides ergonomic error propagation with `.context()` without requiring a precise error type hierarchy. Libraries should use `thiserror`, binaries should use `anyhow`.

### 2. File watcher watches parent directory

The watcher uses `notify` on the config file's **parent directory**, not the file itself. This survives atomic save (write `.tmp` → `rename`) which inotify-on-file would miss. Debounced 5 seconds with immediate first tick on change.

### 3. Cache format: tab-separated text

```
# at-rss cache v2
# Format: feed_url\tguid\thash1,hash2,...\ttimestamp_unix
https://...\tguid-abc\tabc123,def456\t1719234567
```

Why not JSON/SQLite?
- **Human-readable**: grep/awk friendly for debugging
- **Line-based**: append-safe, trivial to parse
- **Atomic write**: write `.tmp` → rename (POSIX atomic)
- **Migration path**: old JSON format auto-converts on first load

### 4. Cache concurrency: Arc<Mutex<Cache>> with short lock holds

The cache is shared across all running tasks. Lock is held only for brief reads/writes:

```
snapshot known_hashes → release lock → fetch feeds (no lock) → acquire lock → write back
```

This avoids holding a lock across network I/O (`.await`).

`Cell<bool>` for dirty flags: since `Cache` is always behind `Mutex`, `Cell` provides interior mutability for `&self` methods without adding a nested Mutex.

### 5. Two-phase entry processing

Step 1 (synchronous): evaluate entry → returns `EntryAction`.  
Step 2 (async): for `FetchTorrent`, download .torrent file in parallel.

Benefits:
- Entries evaluated without holding lock or consuming connections
- .torrent downloads happen after all evaluation, with in-cycle hash updates so feed B sees feed A's results

### 6. Staggered task startup

```
for (i, pt) in tasks.into_iter().enumerate() {
    let delay = i as u64 * 3;  // 3s per index
    spawn(run_task(pt, delay));
}
```

Prevents all tasks from hitting the network simultaneously on reload. First task fires immediately, Nth task after `(N-1)*3` seconds.

### 7. Credential masking in API

Downloader credentials (tokens, passwords) are replaced with `"******"` in API responses. On update, if the incoming credential is `"******"` or missing, the existing value is preserved. Matched by `(type, host, port)` not array index.

### 8. Filter keyword normalization at parse time

Filter keywords are pre-split, lowered, and t2s-converted once during `load_config()`. The `all_keywords_match()` hot path does zero allocation — pure string `contains()` on pre-split `&[String]`.

### 9. Graceful shutdown with cancellation tokens

```
main CancellationToken
  ├── child token → per-task loop (select! cancel/interval)
  ├── child token → file watcher (select! cancel/event)
  └── web server (tokio::spawn, abort on shutdown)
```

All tasks cooperate: check `cancel.cancelled()` in `select!`. Shutdown sequence:
1. Cancel all tokens
2. Join watcher
3. `runner.shutdown()` — cancel + join all task handles
4. Abort web server

### 10. Transmission session-id renewal

Transmission requires a session-id header. On 409 Conflict, the response contains a new session-id. The client retries once (max 2 attempts, loop bounded) with the refreshed id.

## External Dependencies

| Crate | Why |
|-------|-----|
| `tokio` | Async runtime, task spawning, channels, timers |
| `axum` | HTTP framework (lightweight, tower-based) |
| `reqwest` + `rustls-tls` | HTTP client (no OpenSSL dependency) |
| `feed-rs` | RSS/Atom parsing |
| `serde_yaml` | YAML config |
| `clap` | CLI argument parsing |
| `notify` (macos_kqueue) | File system watcher (no heavy inotify dep on Linux builds) |
| `anyhow` | Ergonomic error handling for binary |
| `sha1` + `hex` | Torrent info-hash computation |
| `url` | URL parsing for magnet links |
| `regex` | Extracter pattern matching |
| `tracing` + `tracing-subscriber` | Structured logging with env-filter |

Notably absent: no `openssl` (rustls instead), no `serde_json` for cache (text format), no heavy NLP for Chinese conversion (static ~300-entry table, no dictionary crate).
