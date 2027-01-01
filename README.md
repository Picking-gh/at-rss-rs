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
- Automatic cleanup of completed/stopped downloads (scoped to `downloadDir` when configured)
- BitTorrent v1/hybrid SHA1 infohash extraction; pure v2-only torrents and magnets are unsupported and skipped
- Hot-reload: edit the YAML config, the daemon picks it up without restart
- Web UI with REST API for managing tasks, including per-task undo of unsaved changes
- Bearer-token authentication for API
- SSRF protection: feed/torrent URLs must resolve to public addresses; private/loopback/link-local targets and redirects are blocked
- Log redaction: logged HTTP(S) URLs keep only scheme/host/port; paths, queries, fragments and userinfo are redacted
- Fully config-compatible with the Go version

## Installation

Requires Rust 1.91+ (matching the `notify 9` MSRV).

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

### BitTorrent v2 support

qat-rss only handles BitTorrent v1 identities. Hybrid `.torrent` files that
contain a v1 `pieces` field are handled through their v1 SHA1 info-hash. Pure
v2-only `.torrent` files (`meta version >= 2` without v1 `pieces`) and magnet
links whose `xt` contains only `urn:btmh:` (no parseable `urn:btih:`) are
treated as unsupported and skipped (cached as skipped entries so normal polls do
not retry them). The in-memory negative URL result expires after one hour, so a
URL that starts serving a v1/hybrid torrent can recover for newly seen GUIDs or
on the next reload/restart re-evaluation; already-cached skipped GUIDs remain
skipped on normal polls. qat-rss does not compute or match v2
SHA-256 identities, and downloader presence checks only compare v1 hash fields
(`infoHash` for aria2c, `hashString` for Transmission, `hash` / `infohash_v1`
for qBittorrent). Hybrid presence checks on qBittorrent rely on the API exposing
`infohash_v1`; builds that only return a v2-truncated `hash` field may not detect
an already-added hybrid torrent after an ambiguous add error.

### Magnet link handling

qat-rss is infohash-centric: a magnet link is valid only if it contains at least
one `xt=urn:btih:` value that normalizes to a 40-character hex or 32-character
base32 v1 infohash. Every valid btih `xt` is extracted and deduplicated. Invalid
or unknown `xt` values are ignored when a valid btih exists; if no valid btih
exists, a magnet with `urn:btmh:` is treated as unsupported v2-only, and anything
else (no `xt`, empty `xt`, or only invalid btih values) is treated as invalid.
Both cases are skipped, and magnets without a valid v1 infohash are not passed
through as opaque identities.

Case handling follows URI/URN semantics: URL schemes (`HTTP`, `MAGNET`, ...) and
URN prefixes (`urn:btih:` / `urn:btmh:`) are case-insensitive, while magnet query
parameter names are case-sensitive (`xt` must be lowercase).

### Log redaction

Untrusted feed/torrent URLs and magnet URIs are logged with strict structural
redaction instead of guessing which path segments look sensitive:

- HTTP(S): scheme, host and port are kept; a non-root path becomes `/<redacted>`,
  query becomes `?<redacted>`, fragment becomes `#<redacted>`, and userinfo is
  omitted.
- Magnet links are logged as `magnet:<redacted>`.
- Other schemes are logged as `<scheme>:<redacted>`; unparseable URLs as
  `<invalid-url>`.
- `reqwest` errors are logged with their URL removed (`without_url()`).

Limitations: scheme, host and port remain visible, and hostnames can themselves
contain sensitive information. Downloader RPC endpoint URLs come from local
configuration and are not passed through this redaction. This redaction applies
only to this daemon's tracing logs for feed/torrent URLs; raw URLs still exist in
configuration/cache files, and upstream proxies or downloader-side logs are
outside its control. It is a reasonable default for a public repository, not a
guarantee that every possible leak is covered. Forks with different logging
exposure can change `ssrf::redact_url`.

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
state together with a global seen-infohash set. Legacy cache-format v2 text and
JSON files are migrated automatically when present; legacy no-hash/v2 identity
entries are sanitized to skipped/ignored records because dedup is infohash-only.
Cache keys are the exact configured feed URL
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
