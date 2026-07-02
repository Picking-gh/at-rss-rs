# at-rss — RSS Feed Monitor for Aria2c & Transmission

A lightweight daemon that monitors RSS feeds and automatically sends torrent/magnet
links to Aria2c or Transmission via their JSON-RPC interfaces.

This is the **Rust rewrite** — static binary, zero runtime dependencies, ~5 MB.

## Features

- Aria2c and Transmission RPC support with automatic session-id renewal
- Flexible keyword filtering (include/exclude with AND/OR logic)
- Magnet link extraction from any RSS tag via regex (trick mode)
- Character-level traditional → simplified Chinese conversion for anime feeds
- Persistent cache to avoid duplicate downloads
- Automatic cleanup of completed/stopped downloads
- Hot-reload: edit the YAML config, the daemon picks it up without restart
- Web UI with REST API for managing tasks
- Bearer-token authentication for API
- Cross-compiles to ARMv7 musl for SBCs (Odroid XU4, Raspberry Pi, etc.)

## Differences from the Go version

| | Go | Rust |
|---|---|---|
| Binary size | ~12 MB | **~5 MB** (x86_64), **~3 MB** (ARM musl) |
| Runtime deps | glibc | **none** (musl static) |
| Memory baseline | 10–20 MB (GC) | **5–10 MB** |
| Config format | YAML | YAML (fully compatible) |
| Cache file | `~/.cache/at-rss.json` | `~/.cache/at-rss-rs.json` |
| Chinese conversion | `gocc` (pure Go) | built-in char map (348 pairs) |

## Installation

### From source (x86_64)

```bash
# Requires Rust 1.80+ (via rustup or pacman)
git clone https://github.com/picking-gh/at-rss.git
cd at-rss-rs
cargo build --release
# Binary at target/release/at-rss
```

### Cross-compile for ARMv7 (Odroid XU4, RPi 2/3)

```bash
rustup target add armv7-unknown-linux-musleabihf

# Option A: zigbuild (recommended, no extra toolchain)
sudo pacman -S zig
cargo install cargo-zigbuild
cargo zigbuild --profile musl-release --target armv7-unknown-linux-musleabihf
# → target/armv7-unknown-linux-musleabihf/musl-release/at-rss

# Option B: cross (Docker-based)
cargo install cross
cross build --profile musl-release --target armv7-unknown-linux-musleabihf
```

Deploy:

```bash
scp target/armv7-unknown-linux-musleabihf/musl-release/at-rss user@odroid:~/
ssh user@odroid './at-rss -c at-rss.conf --web-listen :8080'
```

### Web UI

The web UI is a Svelte SPA. Build it from the Go project's `webui/` directory:

```bash
cd ../at-rss/webui
npm install && npm run build
# Built assets are in webui/dist/
```

Then point the daemon at it:

```bash
./at-rss --web-ui-dir ../at-rss/webui/dist --web-listen :8080
```

## Configuration

Same YAML format as the Go version. Create `at-rss.conf`:

```yaml
# Task name (arbitrary, for display)
my_anime:
  downloaders:
    - type: aria2c
      token: "my_secret_token"
      autoCleanUp: true

  feeds:
    - "https://example.com/rss/1080p"
    - "https://example.com/rss/720p"

  filter:
    include:
      - "1080p, hevc"       # AND: must contain both
      - "720p, x264"        # OR: this group too
    exclude:
      - "batch"             # skip batches

  extracter:                # optional: regex extraction from a tag
    tag: link
    pattern: "[0-9a-f]{40}"

  interval: 30              # minutes (default: 10)
```

Multiple tasks can be defined in the same file with different names.

### Downloader reference

| Field | Aria2c default | Transmission default |
|---|---|---|
| `host` | `localhost` | `localhost` |
| `port` | `6800` | `9091` |
| `rpcPath` | `/jsonrpc` | `/transmission/rpc` |
| `useHttps` | `false` | `false` |
| Auth | `token` | `username` + `password` |

### Filter reference

- `include`: list of keyword groups. Items match if **any** group matches.
- `exclude`: list of keyword groups. Items are skipped if **any** group matches (exclude wins).
- Keywords within a group are comma-separated and have **AND** semantics.
- All matching is case-insensitive and traditional→simplified normalized.

### Extractor reference

When `extracter` is present, the daemon extracts a hash from the specified RSS `tag`
using `pattern` (regex with exactly one capture group), then constructs a
`magnet:?xt=urn:btih:...` URI. This is useful for feeds that embed infohashes in
unexpected places.

Valid tags: `title`, `link`, `description`, `enclosure`, `guid`.

## CLI

```
Usage: at-rss [OPTIONS]

Options:
  -c, --config <PATH>               Config file [default: at-rss.conf]
      --web-listen <ADDR>           Listen address (e.g. ':8080')
      --web-ui-dir <DIR>            Web UI static files [default: webui/dist]
      --token <TOKEN>               API auth token (empty = no auth)
      --default-fetch-interval <N>  Default interval in minutes [default: 0]
  -h, --help
  -V, --version
```

## REST API

All `/api/*` routes require `Authorization: Bearer <TOKEN>` if `--token` is set.

| Method | Path | Description |
|---|---|---|
| `GET` | `/api/tasks` | List all tasks |
| `POST` | `/api/tasks` | Create a task |
| `GET` | `/api/tasks/{name}` | Get one task |
| `PUT` | `/api/tasks/{name}` | Update a task |
| `DELETE` | `/api/tasks/{name}` | Delete a task |

Credentials in downloader configs are masked (`******`) in API responses.
Config changes take effect on the next polling cycle without restart.

## Cache

Processed feed items are tracked in `~/.cache/at-rss-rs.json`. The cache is flushed
after each fetch cycle. Entries older than 30 days with no info-hash data are
automatically cleaned up.

The Go version uses `~/.cache/at-rss.json`. The two caches are deliberately
separate so both versions can run side-by-side during migration.

## systemd

```ini
[Unit]
Description=at-rss daemon
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/at-rss -c /etc/at-rss.conf --web-listen 127.0.0.1:8080
Restart=always
RestartSec=30
MemoryMax=64M

[Install]
WantedBy=multi-user.target
```

## Architecture

```
Config (YAML)
  ├─ atomic load/reload  (tmp + rename)
  ├─ file watcher        (debounce 5s)
  └─ REST API            (CRUD tasks)

TaskRunner
  ├─ CancellationToken tree  (reload = cancel old, spawn new)
  ├─ JoinSet                 (tracks all tasks, detects panics)
  └─ reqwest::Client pool    (one per downloader, reused)

Feed → evaluate_entry (sync)
  ├─ Magnet links  → parse infohash inline
  ├─ .torrent URLs → async download + SHA1
  └─ Extracter     → regex capture → construct magnet

DownloaderClient (enum)
  ├─ Aria2c       (JSON-RPC, token auth)
  └─ Transmission (JSON-RPC, session-id renewal, basic auth)

Cache (~/.cache/at-rss-rs.json)
  └─ per-feed GUID → info-hash map, atomic write
```

## License

MIT — see [LICENSE](LICENSE).
