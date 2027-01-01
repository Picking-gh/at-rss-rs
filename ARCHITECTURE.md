# qat-rss Architecture

> Written for human maintainers and AI agents. Explains module boundaries, data flow, and why decisions were made the way they were.

## Overview

qat-rss is a Rust daemon that monitors RSS/Atom feeds for torrent/magnet links and automatically pushes them to downloaders (aria2c JSON-RPC, Transmission RPC, or qBittorrent Web API). It provides a web UI/API for live config management and supports hot-reload via file watcher.

```
┌─────────────────┐    ┌──────────┐    ┌──────────────┐
│  RSS Feeds (N)  │───▶│  qat-rss │───▶│  Downloader   │
│  (RSS/Atom)     │    │          │    │ aria2c/tr/qbt │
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
├── ssrf.rs          # SSRF protection: public-only DNS resolution and redirect checks
├── downloader.rs    # Downloader RPC clients (aria2c + Transmission + qBittorrent)
├── api.rs           # Axum HTTP server: REST API + SPA static files
├── bencode.rs       # Torrent bencode parser: info-hash extraction (zero-copy)
├── zhconv.rs        # Traditional → Simplified Chinese conversion (zero-dependency)
└── t2s_data.rs      # Static character mapping table (~3200 pairs, from OpenCC)
```

### Responsibilities

| Module | Responsibility | Key types |
|--------|---------------|-----------|
| `main.rs` | Spawn server + file watcher + task runner; run main `select!` loop; coordinate graceful shutdown on Ctrl+C/SIGTERM | `Cli` |
| `config.rs` | Load/parse/write YAML config; validate feed URLs, extracter regex and filter groups (skip invalid tasks on load, reject invalid API writes, preserve unparseable tasks on write); parse downloader URLs; normalize filter keywords | `Config`, `RawConfig`, `TaskConfig`, `ParsedTask`, `ParsedFilterConfig`, `IncludeFilter` |
| `task.rs` | Serial task execution: per-interval fetch → cleanup with retries | `ScheduledTask` |
| `feed.rs` | Fetch RSS/Atom with bounded response size; evaluate each entry (filter, all enclosure/link candidates, magnet, .torrent, URL query infohash); download .torrent files | `FeedParser`, `EntryAction`, `EntryCandidate` |
| `cache.rs` | Dedup: tracks per-GUID status/items per feed plus global seen infohash and no-btih magnet key sets; migrates legacy cache v2/JSON formats; expires stale permanent-failure markers; rebuilds hash snapshots lazily | `Cache`, `FeedCache`, `CacheItem`, `CacheStatus` |
| `ssrf.rs` | Protect untrusted feed/torrent downloads: public-only DNS resolver, URL pre-check, redirect target validation | `PublicOnlyResolver` |
| `downloader.rs` | RPC clients for aria2c (JSON-RPC), Transmission (session-id renewal, auth), and qBittorrent (cookie-based SID auth) | `DownloaderClient` |
| `api.rs` | Axum router: CRUD tasks, SPA static file serving, Bearer-token auth middleware | `ApiState` |
| `bencode.rs` | Extract v1 SHA1 info-hash from bencoded .torrent files; pure v2-only torrents are reported as unsupported; operates on raw bytes | `TorrentInfo` |
| `zhconv.rs` | `t2s()` and `normalize()` for Chinese text in filter keywords | — |

## Data Flow

### Startup

```
CLI.parse()
  ├── Install shutdown listener (Ctrl+C / SIGTERM → CancellationToken)
  ├── Spawn file watcher (notify, parent dir watch; ready handshake before load)
  ├── load_config(YAML) → ParsedTask[]
  ├── reqwest::Client (shared, bounded pool: 2 idle/host, 30s timeout, public-only DNS + redirect policy unless --allow-private-network)
  ├── Instance lock (flock on cache lock file; second daemon exits)
  ├── Cache::new()  (~/.cache/qat-rss-rs.cache or --cache-path, XDG_CACHE_HOME aware, migrate old text/JSON)
  ├── Web server (axum, if --web-listen)
  │     └── API validates config → writes config file → file watcher → reload trigger
  └── ScheduledTask[] (one per configured task, all due immediately)
```

### Main Loop (`main.rs`)

```
loop {
    next_due = min(all task.next_run)
    if next_due <= now:
        for each due task (serial):
            task.execute(cache, http_client)  ← one at a time
            task.next_run = now + interval
        continue
    tokio::select!:
        shutdown    → graceful shutdown (Ctrl+C / SIGTERM)
        reload_rx   → reload config (unchanged tasks keep schedule/state; changed/new tasks rebuilt)
        sleep(dur)  → wake when next task is due
}
```

Tasks are not spawned — they run serially in the main loop. Only one feed fetch
or torrent download happens at a time. Reload and shutdown signals are only handled
between task executions (not mid-fetch).

### Per-Task Execution (`task.rs`)

```
ScheduledTask::execute(cache, http_client)
  │
  ├── do_fetch(ignore_processed = !first_fetch)
  │     │
  │     ├── Phase 1: snapshot known_hashes + known_no_hash_keys (brief lock)
  │     │
  │     ├── Phase 2: for each feed_url (serially):
  │     │     ├── read processed items for THIS feed only (brief lock)
  │     │     ├── FeedParser::fetch() ── HTTP GET, parse RSS/Atom
  │     │     ├── For each <entry>:
  │     │     │     ├── should_skip? (filter keywords, t2s)
  │     │     │     ├── try_extract_trick? (regex on tag → all matching magnets)
  │     │     │     ├── try_extract_enclosure? (magnet / .torrent)
  │     │     │     ├── no-btih magnet → canonical xt identity key
  │     │     │     └── if .torrent: download_torrent() → hash
  │     │     ├── try_add(hashes) → downloader RPC (+ presence check on ambiguous errors)
  │     │     ├── update in-memory known_hashes (feed B sees feed A's)
  │     │     └── update cache for this feed + flush (brief lock)
  │     │
  │     └── (each feed is flushed immediately after its cache update)
  │
  ├── Retry up to 3 times on failure
  └── cleanup() ── if auto_clean_up: purge completed torrents
```

### API Flow

```
HTTP Request
  │
  ├── /api/tasks → auth_middleware (Bearer token, only on /api/*)
  │     ├── GET    → config_lock → read YAML → mask credentials → JSON
  │     ├── POST   → validate task config → config_lock → write raw YAML → file watcher → reload
  │     ├── PUT    → validate task config → config_lock → merge/normalize credentials + preserve unknown fields → write raw YAML → reload
  │     └── DELETE → config_lock → remove task → write raw YAML → reload
  │
  └── / (SPA fallback) → serve_spa: file lookup → index.html fallback
```

Reload after API writes is **not synchronous** — the file watcher (debounced 5s) detects the change and the main loop reloads tasks on the next iteration.

## Key Design Decisions

### 1. anyhow for binary (not library), no thiserror

The project is a binary, not a library crate. `anyhow` is the right choice per Rust community consensus — it provides ergonomic error propagation with `.context()` without requiring a precise error type hierarchy. Libraries should use `thiserror`, binaries should use `anyhow`.

### 2. File watcher watches parent directory

The watcher uses `notify` on the config file's **parent directory**, not the file itself. This survives atomic save (write `.tmp` → `rename`) which inotify-on-file would miss. A relative config path with no directory component watches `.`. Changes are debounced for 5 seconds before triggering a reload. The watcher starts before the initial config load and reports a ready signal, so edits made during startup are already observed.

### 3. Cache format: tab-separated text (v3)

```
# qat-rss cache v3
# Format: F\tfeed_url\tguid\tstatus\thashes\tno_hash_key\ttimestamp_unix
# Format: H\tinfohash
# Format: N\tno_hash_key
F\thttps://...\tguid-abc\tadded\tabc123,def456\t\t1719234567
H\tabc123
H\tdef456
N\txt:["urn:sha1:abcd"]
```

- `F` records store per-GUID processing state (`added` / `skipped` / `permanent`).
- `H` records are a **global seen infohash set**, separate from GUID state, so updating a GUID to a different torrent never forgets old hashes.
- `N` records are global canonical identity keys for magnet links without a parseable btih (sorted `xt` values, or full URI fallback); they are kept separate from infohashes and never treated as infohashes. No BitTorrent v2 hash semantics are used: pure v2-only `.torrent` files and `urn:btmh`-only magnets are unsupported and skipped, while hybrid `.torrent` files are handled through their v1 SHA1 info-hash. Legacy cache entries or `N` keys carrying obsolete v2 identities (`v2:` keys or older `xt:["urn:btmh:..."]` keys) are sanitized on load (v2-only Added items become Skipped; hybrid entries keep their v1 hashes and drop the v2 key); legacy JSON cache migration also rebuilds the global seen sets from Added items so migrated hashes are not added twice.
- Legacy cache-format v2 text caches (`feed_url\tguid\thashes\ttimestamp`) and old JSON caches migrate on first load; the legacy `!added-no-infohash` marker becomes an `added` item with a legacy key.

Why not JSON/SQLite?
- **Human-readable**: grep/awk friendly for debugging
- **Line-based**: append-safe, trivial to parse
- **Atomic write**: write `.tmp` (0600) → fsync → rename → fsync directory (POSIX atomic)
- **Migration path**: old text/JSON cache formats auto-convert on first load (cache location is `--cache-path`, `XDG_CACHE_HOME`, or `~/.cache`)
- **Escaped fields**: backslashes, tabs, newlines and carriage returns in feed URLs/GUIDs are escaped, so arbitrary feed data cannot corrupt the line format
- **Dedup retention**: feed items and global seen sets are retained for feeds removed from config so frontend/config edits do not cause duplicate downloads
- **Status semantics**: normal polls trust all cached states including `skipped` (so an entry filtered out by unchanged config is not re-evaluated); restarts and config reloads reset `first_fetch` for changed tasks and re-evaluate cached entries once (allowing filter changes to re-include previously skipped entries). `added` and `skipped` markers are retained; `permanent` markers expire 30 days after they were last written; seen hashes are retained. A lock file prevents two daemon instances from sharing/overwriting the same cache

### 4. Cache access: per-feed reads with short lock holds

Cache reads happen per-feed (not bulk-cloned upfront) to minimise peak memory:

```
for each feed:
    lock → read processed items for this feed → unlock
    fetch & process feed (no lock)
    lock → write back → flush to disk → unlock
```

This avoids holding a lock across network I/O and keeps only one feed's cache
data in memory at a time.

`Cell<bool>` for dirty flags: since `Cache` is always behind `Mutex`, `Cell`
provides interior mutability for `&self` methods without adding a nested Mutex.

### 5. Two-phase entry processing

Step 1 (synchronous): evaluate entry → returns all `EntryCandidate`s found in the entry (all matching trick-mode hashes, all enclosure/link magnets and `.torrent` URLs).  
Step 2 (async): download any `.torrent` candidate files. Downloads are processed serially per feed after entry evaluation; an in-memory URL→result cache avoids re-downloading the same `.torrent` URL across candidates and poll cycles within one process run. It stores both parsed v1 hashes and the negative `UnsupportedV2Only` result. Positive hash entries live for the process lifetime; negative `UnsupportedV2Only` entries expire after one hour so a URL that starts serving a v1/hybrid torrent can recover for newly seen GUIDs or on the next re-evaluation pass (config reload/restart) without restarting the process. Already-cached GUIDs marked `skipped` remain skipped on normal polls by design; later `Hashes` results overwrite a negative entry. Pure v2-only torrents are marked unsupported and not added to downloaders.

Benefits:
- Entries evaluated without holding lock or consuming connections
- All torrent links in one entry are processed in the same cycle instead of only the first
- In-cycle hash updates are applied after each successful add, so feed B sees feed A's results

### 5b. Ambiguous downloader failures

When a downloader add call returns an error, the client performs a best-effort
presence query for the torrent's v1 infohashes (aria2c `tellActive` plus paged
`tellWaiting`/`tellStopped`, Transmission `torrent-get` with `hashString`,
qBittorrent `torrents/info`). If the torrent is already present, the add is
treated as successful so timeout-after-accept does not trigger failover
duplicates or endless retries. Presence checks use v1 hash fields only:
aria2c `infoHash`, Transmission `hashString`, and qBittorrent `hash` /
`infohash_v1` (hybrid detection on older qBittorrent builds without `infohash_v1`
is best-effort). Pure v2-only torrents are unsupported and never checked. Trick-
mode extraction returns all matches from an entry in one pass, keeping
re-evaluation idempotent.

### 6. Serial task execution

Tasks run one at a time in the main loop — no per-task spawns or JoinSet;
a CancellationToken is used only for watcher/shutdown orchestration. A simple
scheduler computes the next wake time and runs all due tasks in order:

```
next_due = min(task.next_run for all tasks)
if next_due <= now: execute due tasks serially
else: sleep until next_due or reload/ctrl_c
```

This eliminates concurrent connection pool contention and keeps resource usage
predictable. All tasks share a single `reqwest::Client`.

### 7. Credential masking in API

Non-empty downloader credentials (tokens, passwords) are replaced with `"******"` in API responses. On update, if the incoming credential is `"******"` or missing, the existing value is preserved; empty strings and leftover masks are normalized to `None` before writing. API write paths operate on raw `serde_yaml_ng::Value` task mappings, so structurally invalid tasks and unknown top-level task fields are preserved when other tasks are edited; unknown top-level fields on an updated task are merged back where possible. Incoming downloaders are matched to existing ones by exact `(type, host, port)` first, then by same array slot/type, then by unique remaining downloader of the same type, so editing host/port/rpcPath does not immediately drop credentials. Task creation uses the same credential normalization as updates.

### 8. Filter keyword normalization and tri-state include

Filter keywords are pre-split, lowered, and t2s-converted once during `load_config()`. The `all_keywords_match()` hot path does zero allocation — pure string `contains()` on pre-split `&[String]`. The extracter regex is also compiled once during `load_config()` and reused for every feed fetch/poll.

`include` is parsed into an explicit tri-state:

- `IncludeFilter::All` — empty/omitted include → download everything not excluded
- `IncludeFilter::None` — the single placeholder `include: [""]` → download nothing
- `IncludeFilter::Groups` — normal include groups

Empty/blank keyword groups in include or exclude are rejected during validation instead of having implicit behavior based on list length. Configuration loading logs and skips invalid tasks so one bad task does not stop the daemon; API task writes reject invalid tasks with HTTP 400.

### 9. Graceful shutdown

Shutdown is handled with a `CancellationToken` cancelled by a spawned signal
listener task. Since tasks run serially, Ctrl+C and (on Unix) SIGTERM are
processed between executions. The Unix signal streams are registered
synchronously before startup work and the initial task execution, so signals
during startup still trigger graceful shutdown; the shutdown token is checked
between due tasks as well as in the scheduler `tokio::select!`.

Shutdown sequence:
1. Cancel file watcher token, join watcher handle
2. Flush cache one last time
3. Abort web server handle

### 10. Transmission session-id renewal

Transmission requires a session-id header. On 409 Conflict, the response contains a new session-id. The client retries once (max 2 attempts, loop bounded) with the refreshed id. Cleanup removes only stopped (`status == 0`) finished torrents (`isFinished` or `percentDone >= 1.0`); actively seeding torrents are kept. When `downloadDir` is configured, cleanup is limited to torrents from that directory.

### 11. qBittorrent SID cookie authentication

qBittorrent uses cookie-based session authentication: `POST /api/v2/auth/login` returns a `SID` cookie. The client caches this cookie and attaches it to subsequent requests. On 403 Forbidden (expired session or already-logged-in IP), the client clears the cached SID and re-authenticates. Login/add responses check qBittorrent's `"Fails."` body text in addition to HTTP status; cleanup retries once after re-authenticating on 403. Cleanup removes only paused/stopped completed torrents (`pausedUP`/`stoppedUP`, or paused/stopped with `progress >= 1.0`), keeping actively seeding torrents; when `downloadDir` is configured, cleanup is scoped to that save path. aria2c cleanup with a configured `downloadDir` collects matching stopped GIDs across all pages before deleting them, avoiding pagination shifts during deletion.

### 12. SSRF protection for feed/torrent downloads

The shared HTTP client used for feed and torrent fetching has:

- a custom DNS resolver (`PublicOnlyResolver`) that filters out private, loopback, link-local, CGNAT, documentation/reserved, multicast and IPv6 ULA addresses;
- a redirect policy that re-validates every redirect target and caps the chain;
- pre-request URL validation rejecting non-http(s) schemes, localhost names and non-public IP literals;
- environment `HTTP(S)_PROXY` is disabled for this client (a proxy resolves targets itself and bypasses `PublicOnlyResolver`).

Downloader RPC clients are separate, bypass environment proxies (`.no_proxy()`), and may still connect to localhost/LAN downloaders. Feed and torrent URLs must resolve to public addresses by default; pass `--allow-private-network` to explicitly disable this protection for local feed setups.

### 13. Log URL redaction and feed failure classification

Feed/torrent URLs and magnet URIs are redacted structurally before logging; the code does not try to guess which path segments look like tokens:

- HTTP(S) logs keep only scheme, host and port; a non-root path becomes `/<redacted>`, query becomes `?<redacted>`, fragment becomes `#<redacted>`, and userinfo is omitted.
- Magnet links are logged as `magnet:<redacted>`; other schemes as `<scheme>:<redacted>`; invalid URLs as `<invalid-url>`.
- Redirect targets use the same `redact_url` function, and `reqwest` errors are logged after `.without_url()`.

Limitations: scheme/host/port remain visible (hostnames themselves may be sensitive); downloader RPC endpoint URLs from local config are outside this redaction; and redaction covers this daemon's tracing logs for feed/torrent URLs only—not upstream proxies, downloader logs, or raw config/cache files on disk. Forks with different logging exposure can adjust `ssrf::redact_url`.

Feed and `.torrent` HTTP 4xx responses (except 408/429), oversized bodies and SSRF-blocked targets (including DNS-resolver and redirect rejections) are classified as permanent failures for the current cycle, so the task does not sleep and retry them three times. Malformed `.torrent` content is treated as retryable (it is often a temporary HTML error/challenge page), along with network errors, 5xx, 408/429 and feed parse errors, which retry on the next interval. With multiple feeds, retries within the cycle target only the retryably failed feed(s); healthy feeds are not re-fetched.

Cache entries whose GUID scrolls out of the current feed snapshot are retained (not pruned per fetch), so temporarily empty/truncated feeds or rolling-window feeds do not cause duplicate downloads when old entries reappear. `added`/`skipped` markers are retained; `permanent` markers expire 30 days after they were last written.

## External Dependencies

| Crate | Why |
|-------|-----|
| `tokio` | Async runtime, task spawning, channels, timers |
| `axum` | HTTP framework (lightweight, tower-based) |
| `reqwest` + `rustls` (ring) | HTTP client: `json` + `form` features (no OpenSSL dependency, ring crypto for pure-Rust builds) |
| `feed-rs` | RSS/Atom parsing |
| `serde_yaml_ng` | YAML config |
| `indexmap` | Preserve YAML task order across API writes |
| `clap` | CLI argument parsing |
| `notify` | File system watcher for config hot-reload |
| `libc` (Unix) | `flock` instance lock for cache file |
| `anyhow` | Ergonomic error handling for binary |
| `sha1` + `hex` | v1 torrent info-hash computation/encoding |
| `url` | URL parsing for magnet links |
| `regex` | Extracter pattern matching |
| `tracing` + `tracing-subscriber` | Structured logging with env-filter |

Notably absent: no `openssl` (rustls instead), no `serde_json` for cache (text format), no heavy NLP for Chinese conversion (static ~3200-entry table from OpenCC, no dictionary crate).
