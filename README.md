# qat-rss — RSS Feed Monitor for Aria2c, Transmission & qBittorrent

A lightweight daemon that monitors RSS feeds and automatically sends torrent/magnet
links to Aria2c, Transmission, or qBittorrent via their RPC/API. Rust rewrite of
the Go version — static binary, zero runtime dependencies, ~5 MB.

## Features

- Aria2c, Transmission, and qBittorrent RPC/API support
- Multiple downloaders per task with failover (tries in order)
- Flexible keyword filtering: include/exclude with AND/OR logic
- Magnet link extraction from any RSS tag via regex (trick mode)
- Character-level traditional → simplified Chinese conversion for anime feeds
- Serial task execution with shared HTTP connection pool for minimal resource usage
- Persistent cache to avoid duplicate downloads
- Automatic cleanup of completed/stopped downloads
- Hot-reload: edit the YAML config, the daemon picks it up without restart
- Web UI with REST API for managing tasks, including per-task undo of unsaved changes
- Bearer-token authentication for API
- SSRF protection: feed/torrent URLs must resolve to public addresses; private/loopback/link-local targets and redirects are blocked
- Log redaction: feed/torrent URLs omit query strings, fragments and opaque path tokens
- Fully config-compatible with the Go version

## Installation

Requires Rust 1.85+ (matching the locked `reqwest 0.13` MSRV).

```bash
git clone https://github.com/Picking-gh/at-rss-rs.git
cd at-rss-rs
cargo build --release
# Binary at target/release/qat-rss
```

The Web UI is a Svelte SPA shared with the Go project:

```bash
cd webui
npm install && npm run build
```

## Configuration

Same YAML format as the Go version. See
[`qat-rss.conf.example`](./qat-rss.conf.example) for a complete reference.
Invalid tasks are logged and skipped at startup/reload, while API writes reject
invalid task configs with HTTP 400.

```yaml
my_anime:
  downloaders:
  - type: aria2c
    token: "my-secret-token"
    autoCleanUp: true
    downloadDir: /data/downloads/anime   # optional, downloader default if omitted
  - type: transmission             # fallback
    host: "nas.local"
  - type: qbittorrent              # another fallback
    username: admin
    password: adminadmin
    autoCleanUp: true

  feeds:
  - "https://example.com/rss/1080p"
  - "https://example.com/rss/720p"

  filter:
    include:
    - "1080p, hevc"                # AND within a line
    - "720p, x264"                 # OR between lines
    exclude:
    - "batch"

  extracter:
    tag: link
    pattern: "[0-9a-f]{40}"

  interval: 30                     # minutes (default: 10)
```

### Filter reference

- `include`: list of keyword groups. Items match if **any** group matches.
- `exclude`: list of keyword groups. Items are skipped if **any** group matches (exclude wins).
- Keywords within a group are comma-separated and have **AND** semantics.
- Matching is case-insensitive and traditional→simplified normalized.
- Omitting the `filter` section entirely means download everything.
- An empty `include` list means download everything (explicit intent).
- `include: [""]` (single empty string) means download nothing — used as a
  placeholder by the Web UI when downloads are paused.
- Empty/malformed keyword groups (for example `exclude: [""]` or
  `include: ["", "foo"]`) are rejected by config validation; use `exclude: []`
  for no exclusions or `include: [""]` alone to pause all downloads.

### Extractor reference

When `extracter` is present, the daemon extracts a hash from the specified RSS `tag`
using `pattern` (regex; capture group 1 is used when present, otherwise the full
match), then constructs a `magnet:?xt=urn:btih:...` URI. All matches in an entry
are processed in the same cycle. Valid tags: `title`, `link`, `description`,
`enclosure`, `guid`; `link` and `enclosure` scan all matching links in the entry.

### URL infohash extraction

In normal enclosure mode (no `extracter` configured), the daemon also inspects
HTTP(S) torrent/enclosure URLs for an infohash in their query string: a
parameter named `hash`, or **any** query parameter whose value is a valid
40-character hex or 32-character base32 infohash, is converted directly into a
`magnet:?xt=urn:btih:...` link instead of downloading the `.torrent` file.

This is an intentional feature for trackers that hide magnet links and only
expose the infohash through URL parameters. Explicit string/tag extraction via
the `extracter` regex setting is opt-in per task and can be removed from the
task configuration at any time; URL query extraction is part of the automatic
enclosure path and is independent of `extracter`. If a feed's unrelated query
token happens to match that shape, avoid relying on the automatic enclosure
path for that feed or adjust the task/feed configuration accordingly.

## Running

```bash
# Basic usage
./qat-rss -c /path/to/qat-rss.conf

# With Web UI
./qat-rss -c /path/to/qat-rss.conf --web-listen :8080 --web-ui-dir webui/dist

# With API auth
./qat-rss -c /path/to/qat-rss.conf --web-listen :8080 --token my-secret

# Token from file / environment (preferred over argv)
./qat-rss -c /path/to/qat-rss.conf --web-listen :8080 --token-file /etc/qat-rss-token
QAT_RSS_TOKEN=my-secret ./qat-rss -c /path/to/qat-rss.conf --web-listen :8080
```

## CLI

```
Usage: qat-rss [OPTIONS]

  -c, --conf <PATH>               Config file [default: qat-rss.conf]
      --web-listen <ADDR>         Listen address (e.g. ':8080')
      --web-ui-dir <DIR>          Web UI static files [default: webui/dist]
      --token <TOKEN>             API auth token (empty = no auth)
      --token-file <PATH>         Read API token from file (preferred over --token/QAT_RSS_TOKEN)
      --cache-path <PATH>         Override cache file path [default: ~/.cache/qat-rss-rs.cache]
      --allow-private-network     Allow private/LAN/loopback feed and torrent targets
      --default-fetch-interval <N>  Default interval in minutes [default: 0]
  -h, --help
  -V, --version
```

## REST API

All `/api/*` routes require `Authorization: Bearer <TOKEN>` if `--token` is set.

| Method   | Path                 | Description    |
|----------|----------------------|----------------|
| `GET`    | `/api/tasks`         | List all tasks |
| `POST`   | `/api/tasks`         | Create a task  |
| `GET`    | `/api/tasks/{name}`  | Get one task   |
| `PUT`    | `/api/tasks/{name}`  | Update a task  |
| `DELETE` | `/api/tasks/{name}`  | Delete a task  |

Credentials in downloader configs are masked (`******`) in API responses; empty
credentials are normalized to absent. On update, masked/missing credentials are
preserved by matching existing downloaders: exact `(type, host, port)` first, then
same array slot/type, then a unique remaining downloader of the same type. Task create/update payloads
are validated (downloader types, feed URLs, extracter regex/tag, filter groups)
and invalid tasks return HTTP 400. Config changes take effect on the next polling
cycle without restart.

## Cache

Processed feed items are tracked in `~/.cache/qat-rss-rs.cache` (overridable
with `--cache-path`; `XDG_CACHE_HOME` is respected). The cache keeps per-GUID
state together with a global seen-infohash set and a separate global identity
set for magnets without a parseable btih; legacy v2 text and JSON cache files are
migrated automatically when present. Cache keys are the exact configured feed URL
and entry GUID; rotating feed URL tokens or non-stable GUIDs only affect per-GUID
state (seen infohashes still deduplicate globally), so prefer stable feed URLs and
GUIDs. The daemon locks a sibling `.lock` file on startup and refuses to start if
another instance is already using the same cache.

## Memory usage

The daemon uses a shared HTTP client with a bounded connection pool (2 idle
connections per host, 30s idle timeout), bounded feed/torrent response sizes
(10 MiB) and serial task execution — at most one feed fetch or torrent download
happens at a time. Memory footprint stabilizes after the initial cache warm-up.
The shared feed/torrent client blocks private/loopback/link-local targets via
SSRF protection and ignores environment HTTP(S) proxy variables (a proxy would
resolve target hosts itself and bypass the resolver check); downloader RPC clients
are separate, also bypass environment proxies, and can still access LAN
downloaders. Use `--allow-private-network` only when explicitly subscribing to
local/LAN feeds.

## systemd

```ini
[Unit]
Description=qat-rss daemon
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/qat-rss -c /etc/qat-rss.conf --web-listen 127.0.0.1:8080
Restart=always
RestartSec=30
MemoryMax=32M

[Install]
WantedBy=multi-user.target
```

## License

MIT — see [LICENSE](LICENSE).
