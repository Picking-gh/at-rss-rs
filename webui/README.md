# qat-rss Web UI

Svelte 5 + TypeScript + Vite single-page application for managing qat-rss tasks.

## Development

```bash
npm install
npm run dev
```

## Build

```bash
npm run build
```

The production bundle is written to `dist/` and served by the Rust daemon via:

```bash
./qat-rss -c /path/to/qat-rss.conf --web-listen 127.0.0.1:8080 --web-ui-dir webui/dist
```

## Checks

```bash
npm run check
```

The UI talks to the `/api/tasks` endpoints and stores the optional API Bearer
token in browser `localStorage`.
