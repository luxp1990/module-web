# module-web

Web server edition of the [Module](https://github.com/luxp1990/Module) desktop task manager.

## Architecture

Module's desktop frontend (`src/renderer`) communicates with the Rust backend exclusively through `window.api`, which is constructed in `api-bridge.js` on top of Tauri's `invoke(cmd, args)` and `event.listen`.

`module-web-server` re-hosts that same invoke surface over HTTP:

- **Static frontend**: Serves the Module renderer directory (`MODULE_WEB_FRONTEND_DIR`, default `./frontend`) via `tower-http`'s `ServeDir`.
- **RPC endpoint**: `POST /api/invoke` accepts `{"cmd": "<command>", "args": { ... }}` and dispatches to the exact same `DataStore` (`store.rs`) and data types (`model.rs`) used by the Tauri desktop app, returning the same JSON shapes (or `{"error": "..."}` with a 4xx/5xx status on failure).
- **Frontend bridge**: `api-bridge.js` checks for `window.api` (Electron) and `window.__TAURI__` (Tauri desktop) first. When neither is present (browser), it builds the exact same `window.api` surface backed by `fetch('/api/invoke')`, while `event.listen` becomes a no-op that still registers callbacks locally. Desktop behavior is untouched.
- **MCP endpoint**: `POST /mcp` speaks MCP (JSON-RPC) over HTTP with a Bearer token, exposing the same 11 tools as the desktop stdio MCP server (`src/mcp.rs` is ported from it). See `AGENT_ACCESS.md`.
- **Today page**: `/today` is a small mobile-first page (overdue / today / tomorrow, quick add, one-tap complete) backed by `reminder_get_payload` — made for a phone home-screen shortcut.

## Build & Run

1. Copy the shared core files and frontend from `luxp1990/Module`:
   - `src-tauri/src/model.rs` -> `src/model.rs` (verbatim)
   - `src-tauri/src/store.rs` -> `src/store.rs` (verbatim)
   - `src-tauri/src/ai.rs` -> `src/ai.rs` (verbatim except the keyring path, see below)
   - `src-tauri/src/mcp.rs` -> tool table + executor in `src/mcp.rs`
   - `src/renderer/*` -> `frontend/` (with the updated `frontend/api-bridge.js`)
2. Build and run:

```bash
cargo build --release
./target/release/module-web-server
```

Then open `http://127.0.0.1:8077/` in a browser. For a long-running deployment, use the provided `module-web.service` systemd unit.

## Environment Variables

| Variable | Default | Description |
| --- | --- | --- |
| `MODULE_WEB_BIND` | `127.0.0.1:8077` | TCP address and port to bind |
| `MODULE_WEB_DATA_DIR` | `./data` | Directory where `tasks-data.json` (and backups) are stored; missing file starts with an empty dataset |
| `MODULE_WEB_FRONTEND_DIR` | `./frontend` | Path to the Module renderer static files |
| `MODULE_WEB_ADMIN_USER` / `MODULE_WEB_ADMIN_PASSWORD` | — | Create the account at first start instead of the `/setup` page (password must be ≥ 8 chars) |
| `MODULE_WEB_MCP_TOKEN` | — | Override the MCP Bearer token; default is a generated token persisted at `<data dir>/mcp-token.txt` (mode 0600) |
| `MODULE_WEB_COOKIE_SECURE` | — | `1` adds the `Secure` flag to the session cookie (use when served over HTTPS) |
| `TZ` | system | Set to the user's timezone (e.g. `Asia/Shanghai`); due-date buckets and report weeks follow local time |

## File-Copy Sync Rule vs. Module Repo

- `src/model.rs` and `src/store.rs` are copied **verbatim** from `luxp1990/Module/src-tauri/src/` (neither file depends on Tauri types).
- `src/ai.rs` is the desktop engine with one web adaptation: with no OS keyring on a headless server, the API key is stored in `ai-secrets.json` next to the data file (mode 0600, desktop `b64:` fallback encoding). The keyring code path remains behind the off-by-default `os-keyring` cargo feature.
- `frontend/` is copied from `luxp1990/Module/src/renderer/`, with `api-bridge.js` containing the tri-engine (Electron / Tauri / Web) fallback plus web overrides, and one added file: `today.html`.
- When syncing updates from upstream `Module`, re-copy `model.rs`, `store.rs`, `ai.rs`, and `src/renderer/*` (preserving the web adaptations: `api-bridge.js`, `today.html`, `manifest.webmanifest`, and the ID-escaping patches in `components/task-item.js`, `views/hierarchy.js`, `views/completed.js`, `views/notes.js`, `views/gantt.js`, `controllers/search-controller.js`, and `widget.html` (the widget also whitelists priority badges and note color classes; paired with server-side validation in `store.rs::valid_id` / `valid_priority` and import-time normalization of priority and note color — stored-XSS fixes; do not revert)).
- Deployment gotcha: after extracting a source tarball on the server, `touch src/*.rs` before `cargo build` — tar preserves the sender's mtimes, and if the server clock (UTC) is ahead of them, cargo may wrongly skip rebuilding changed files.

## Status (2026-12-01)

- **Implemented**: the full desktop command surface — tasks (15), notes (5), config (2), gantt_data, reports (7), undo (4), backups (2), data export/import, Gantt CSV/Excel export (browser download), reminder payload, debug_data_path, app_version, and all 7 AI commands (`ai_get_config`, `ai_save_config`, `ai_test_connection`, `ai_list_models`, `ai_generate_weekly_report`, `ai_breakdown_task`, `ai_notes_to_tasks`) backed by the desktop `ai.rs` engine. Desktop-only surfaces (widget/hotkey/window/tray) return truthful web answers; clipboard, confirm dialogs, and file pickers are handled by browser-native overrides in `api-bridge.js`.
- **Authentication**: single account, argon2 password hashing, 30-day session cookie (HttpOnly, SameSite=Lax, optional `Secure`), per-IP login lockout (5 failures → 60 s). First run redirects to `/setup` to create the account (or use the env vars above). Account store: `<data dir>/auth.json`, written atomically with mode 0600; a corrupted `auth.json` fails startup instead of silently reopening setup. Unauthenticated page requests redirect to `/login`; API requests return 401 (428 while setup is pending).
- **MCP for agents**: `POST /mcp` with `Authorization: Bearer <token>`; tools identical to desktop. Verified end-to-end with an external agent client.
- **Access**: the server binds `127.0.0.1:8077` by default. Reach it via Tailscale (private, e.g. `tailscale serve` for an HTTPS `*.ts.net` name) or an HTTPS tunnel — do not expose the plain HTTP port directly to the internet.
- **Live sync**: the web bridge polls `GET /api/data_version` (data-file mtime+size) every 15 s while the tab is visible; on an external change (MCP agent, another tab) it replays the desktop's `EXTERNAL_DATA_CHANGED` event and the app refreshes itself. Own writes re-baseline the version so a tab never refreshes itself.
- **Not implemented**: Web Push notifications for reminders while the page is closed.
