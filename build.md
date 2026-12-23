# Claude Deck

A lightweight, closed-source, dual-mode (`Local` + `Cloud`) web launcher and control plane for **Claude Code** on macOS. Built to replace the VS Code extension inside Cursor/Antigravity IDE with a single-page dashboard for all repositories under `/Users/derek/Developer`.

---

## 1. Goals & Requirements

1. **Zero IDE Clutter:** Select any project folder under `/Users/derek/Developer`, automatically load its existing Claude Code chat history from disk, resume any session, or start a new chat.
2. **Usage Limits Header:** Always-visible top bar displaying live Claude Code usage limits (5-hour session window %, weekly window %, reset countdowns) and Mac daemon connection status.
3. **Embedded Mac Terminal:** An interactive `zsh` pseudo-terminal (PTY) on the same page, tunneled over Tailscale, so the user can run `git clone`, edit files, check logs, or set up repos without switching to an SSH app.
4. **Minimal Mac Hardware Impact:** No resident Node.js/Next.js server, no Docker, no Electron, and no idle `claude` processes. A single compiled Rust daemon sits quietly via macOS `launchd` (~5–15 MB RAM, ~0% idle CPU) and spawns `claude` **only** while a prompt is actively running.
5. **Dual Mode (Same UI & Protocol):**
   - **Local Mode:** `http://127.0.0.1:4123` — daemon serves the compiled static UI directly over loopback.
   - **Cloud Mode:** `https://claude.derek2403.win` — static UI hosted remotely behind authentication (Cloudflare Access or app-level auth), talking to the Mac daemon over **Tailscale** (private mesh VPN) with bearer-token enforcement.

---

## 2. System Architecture

```text
                       ┌──────────────────────────────┐
                       │   Browser / Phone Dashboard  │
                       │     (Leptos CSR / WASM)      │
                       └──────────────┬───────────────┘
                                      │
          ┌───────────────────────────┴───────────────────────────┐
          │                                                       │
   [ Local Mode ]                                          [ Cloud Mode ]
   http://127.0.0.1:4123                           https://claude.derek2403.win
   (Daemon serves static UI)                        (Static UI + Auth Gate)
          │                                                       │
          │ Direct loopback                        Tailscale Private Network
          │                                                       │
          └───────────────────────────┬───────────────────────────┘
                                      ▼
                    ┌───────────────────────────────────┐
                    │   Mac: Rust `axum` Daemon         │
                    │   (~5–15 MB RAM, launchd)         │
                    └──┬─────────────┬───────────────┬──┘
                       │             │               │
          ┌────────────▼───┐  ┌──────▼──────┐  ┌─────▼──────────┐
          │ FSEvents Watch │  │ On-Demand   │  │ PTY Terminal   │
          │ (notify crate) │  │ CLI Runner  │  │ (portable-pty) │
          └────────┬───────┘  └──────┬──────┘  └─────┬──────────┘
                   │                 │               │
                   ▼                 ▼               ▼
          ~/.claude/projects/   `claude -p`      /bin/zsh
          (*.jsonl transcripts) (stream-json)   (auto cd to repo)
```

---

## 3. Tech Stack & Workspace Structure

- **Backend / Daemon:** Rust (`axum`, `tokio`, `notify`, `portable-pty`, `tower-http`, `serde`, `serde_json`).
- **Frontend / UI:** Leptos CSR (`wasm32-unknown-unknown`, built with `trunk`) + `xterm.js` for the terminal pane. *(Alternative: Vite + React static build if faster UI iteration is preferred—zero change to daemon or protocol.)*
- **Shared Contract:** `crates/protocol` containing all serde structs shared between daemon and UI.

```text
claude-deck/
├── Cargo.toml
├── Trunk.toml
├── .env.example
├── crates/
│   ├── protocol/               # Shared API & WebSocket event structs
│   │   ├── Cargo.toml
│   │   └── src/lib.rs
│   ├── daemon/                 # Mac binary (axum + tokio + notify + portable-pty)
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs         # CLI flags, env config, bind addresses, graceful shutdown
│   │       ├── folders.rs      # Scans /Users/derek/Developer & maps ~/.claude/projects
│   │       ├── watcher.rs      # FSEvents watcher for *.jsonl transcripts
│   │       ├── runner.rs       # Spawns `claude -p --resume <id>` on demand
│   │       ├── terminal.rs     # Manages /bin/zsh PTY over WebSocket
│   │       ├── usage.rs        # Reads/caches Claude Code rate-limit snapshots
│   │       ├── auth.rs         # Bearer token middleware
│   │       └── routes.rs       # REST + WebSocket routes + SPA ServeDir fallback
│   └── ui/                     # Leptos CSR frontend
│       ├── Cargo.toml
│       ├── index.html
│       └── src/
│           ├── main.rs
│           ├── app.rs          # Layout: Header + Sidebar + Chat + Terminal Drawer
│           └── api.rs          # REST & WebSocket client (Local vs Cloud URL)
└── deploy/
    └── com.derek2403.claude-daemon.plist
```

---

## 4. UI Layout (Single Page)

```text
┌──────────────────────────────────────────────────────────────────────┐
│ HEADER:  5h Limit: 38% (resets 2h 14m) │ Weekly: 22% │ Mac: Online   │
├───────────────┬──────────────────────────────────────────────────────┤
│ /Users/derek/ │  ACTIVE CHAT: agave   [Resume ▼]   [+ New Chat]      │
│  Developer/   │                                                      │
│               │  > You: Fix the build error                          │
│ > agave   ●   │  < Claude: Checking Cargo.toml...                    │
│   relay       │                                                      │
│   hackmit2026 │  [ Type prompt...                            ] [Send]│
│   sentry      ├──────────────────────────────────────────────────────┤
│   ...         │  MAC TERMINAL (zsh via Tailscale)         [−] [×]    │
│               │  derek@Mac ~/Developer/agave % git status            │
└───────────────┴──────────────────────────────────────────────────────┘
```

### Folder Discovery Rules
- Scan **direct subdirectories only** inside `WATCH_ROOT` (default: `/Users/derek/Developer`). Skip standalone files (e.g., `agave-build.log`, `agave-pr-build.log`).
- Map each folder path to Claude Code's history directory inside `~/.claude/projects/` by encoding the absolute path:
  - `/Users/derek/Developer/agave` → `~/.claude/projects/-Users-derek-Developer-agave/`
  - `/Users/derek/Developer/hackmit2026-control-plane` → `~/.claude/projects/-Users-derek-Developer-hackmit2026-control-plane/`
- Sort sidebar folders by **most recently modified `.jsonl` transcript** so active projects float to the top.
- Show per-folder badges: session count, running indicator dot, and optional git branch.

---

## 5. Daemon API & WebSocket Specification

All `/api/*` and `/ws/*` routes require `Authorization: Bearer <AGENT_AUTH_TOKEN>` (except `/api/health` and optionally loopback-only Local Mode if explicitly configured).

### REST Endpoints

| Method | Path | Description |
| :--- | :--- | :--- |
| `GET` | `/api/health` | Returns daemon status, uptime, and version. |
| `GET` | `/api/usage` | Returns cached Claude Code usage limits (5h %, weekly %, reset timestamps). |
| `GET` | `/api/folders` | Lists project folders under `WATCH_ROOT` with session count, last activity, and running flag. |
| `GET` | `/api/folders/:name/sessions` | Lists `.jsonl` chat sessions for `:name` (newest first: `session_id`, title/first prompt, updated_at, message count). |
| `GET` | `/api/sessions/:id/history` | Returns parsed message history for rendering when opening a session. |
| `POST` | `/api/folders/:name/sessions` | Creates a new session placeholder in `/Users/derek/Developer/:name`. |

### WebSocket Endpoints

1. **`WS /ws/chat/:session_id`**
   - **Client → Server:** `{ "type": "prompt", "folder": "agave", "text": "..." }` or `{ "type": "abort" }`.
   - **Server → Client:** Streams normalized events parsed from:
     ```bash
     claude -p --resume <session_id> --output-format stream-json --verbose --include-partial-messages
     ```
     Event types: `text_delta`, `tool_use`, `tool_result`, `status` (`running`/`idle`), `usage_update`, `error`, `done`.
   - Spawns `claude` **only** while processing a prompt; terminates cleanly when done so RAM returns to baseline.

2. **`WS /ws/terminal?folder=<name>`**
   - Opens a real `/bin/zsh` PTY via `portable-pty` with initial working directory `/Users/derek/Developer/<name>` (defaults to `WATCH_ROOT` if omitted).
   - Bidirectional raw bytes/text stream for `xterm.js`, plus resize control messages (`{ "type": "resize", "cols": 120, "rows": 32 }`).

---

## 6. Usage Limits Header Implementation

- Capture rate-limit data from Claude Code's local **statusline hook JSON** (which includes `rate_limits` for the 5-hour and 7-day windows) or CLI stream metadata.
- Cache the latest snapshot in memory (and optionally a small file under `~/.claude-deck/usage.json`).
- Push updates to connected clients whenever a turn completes so the header stays current without polling APIs.

---

## 7. Security Model

1. **Never Bind to Public `0.0.0.0`:** Bind only to `127.0.0.1:4123` (Local Mode) and/or your private Tailscale interface IP (`100.x.y.z:4123`).
2. **Outer Identity Gate (Cloud Mode):** Put `claude.derek2403.win` behind **Cloudflare Zero Trust Access** (allowlist your email/Google/GitHub SSO).
3. **Daemon Bearer Token:** Enforce `AGENT_AUTH_TOKEN` on **every** REST route and **both** the chat and terminal WebSockets.
4. **Path Traversal Protection:** Canonicalize `:name` in `/api/folders/:name/*` and `/ws/terminal?folder=...` and verify the resolved path is strictly a child of `WATCH_ROOT`.

---

## 8. Environment Variables (`.env.example`)

```env
# Directory containing your project folders
WATCH_ROOT=/Users/derek/Developer

# Where Claude Code stores local session transcripts
CLAUDE_DIR=/Users/derek/.claude

# Daemon bind address (use 127.0.0.1:4123 for local, or Tailscale IP for remote)
BIND_ADDR=127.0.0.1:4123

# Required bearer token for API & WebSocket access
AGENT_AUTH_TOKEN=replace-with-long-random-secret

# Optional CORS origin for Cloud Mode UI
ALLOWED_ORIGIN=https://claude.derek2403.win
```

---

## 9. Recommended Build Order (For Claude Code)

1. **Phase 1 — Workspace & Protocol:** Scaffold `Cargo.toml` workspace and `crates/protocol` structs (`FolderInfo`, `SessionSummary`, `ChatEvent`, `UsageSnapshot`, `TerminalControl`).
2. **Phase 2 — Read-Only Daemon:** Implement `folders.rs`, `auth.rs`, `/api/health`, `/api/folders`, `/api/folders/:name/sessions`, and `/api/sessions/:id/history`. Verify it lists `/Users/derek/Developer` and skips standalone log files.
3. **Phase 3 — Live Chat Runner:** Implement `runner.rs` spawning `claude -p --resume <id> --output-format stream-json --verbose --include-partial-messages` and streaming over `/ws/chat/:session_id`.
4. **Phase 4 — Embedded Terminal PTY:** Implement `terminal.rs` using `portable-pty` over `/ws/terminal` with resize support and path-traversal validation.
5. **Phase 5 — Usage Limits Header:** Implement `usage.rs` to cache and broadcast 5h/weekly limit snapshots.
6. **Phase 6 — Frontend UI:** Build the single-page layout (Header + Folder Sidebar + Chat Pane + Collapsible `xterm.js` Terminal Drawer).
7. **Phase 7 — Deployment & Autostart:** Add the `launchd` plist (`KeepAlive`, `RunAtLoad`), configure Tailscale access, and deploy the static UI to `claude.derek2403.win` behind auth.