# Task: Codex chats inside cockpit

This is a brief for the coding agent that builds it. Read it whole, then `docs/DESIGN.md`
(facts, decisions and rules of this repo), then the files named below. `README.md` says what
cockpit is.

## Goal

cockpit shows and runs Claude Code chats. It shall do the same with Codex chats, in the same
list, the same chat view and with the same notifications, on Mac, iPad and iPhone.
Claude chats must keep working exactly as they do now.

## Rules

1. Build **one step at a time**, in the order below. After each one, stop, say in a few plain
   words what is new and what to try, and wait for a go.
2. Small logical commits in order, straight on `main`, each of which builds and passes the
   checks. Match the style of `git log`. Push only when asked.
3. **Do not install or restart cockpit.** Do not run `deploy/install.sh` or
   `target/update-when-idle.sh`, and do not stop the running daemon: that ends the user's chats
   and terminals, perhaps the one you run in. Say when a step is ready to install.
4. The repo is **public**. No names, home paths, hostnames, addresses, tokens or chat content in
   code, tests, docs or commit messages. `NOTES.local.md` and `build.md` are private and ignored.
5. Never read, print, copy or change `auth.json` or any other credential. Codex signs in by
   itself; cockpit only starts it.
6. Tests use a **fake** `codex`, a temporary `CODEX_HOME` and never the real `~/.codex` or
   `~/.claude`. They use no network and make no sound.
7. No redesign. The screens stay as they are; Codex gets a small mark and its own words.
   Follow the look and the CSS variables that are there, in light and dark.
8. No new dependency without a good reason; say which one and why.
9. If something here turns out wrong, trust what you see, correct this file and say so.

## Where things are

| Part | Place |
|---|---|
| Wire contract of daemon and UI | `crates/protocol/src/lib.rs` |
| Runs of Claude: start, stream, stop, messages, questions, replay | `crates/daemon/src/runner.rs` |
| Claude's output to `ChatEvent` | `crates/daemon/src/stream.rs` |
| Chat socket | `crates/daemon/src/chat.rs` |
| List, rename, delete | `crates/daemon/src/sessions.rs` |
| Old messages | `crates/daemon/src/transcript/history.rs` |
| Models and efforts | `crates/daemon/src/options.rs` |
| Questions and answers | `crates/daemon/src/questions.rs` |
| Limits | `crates/daemon/src/usage.rs` |
| Scheduled prompts, side questions | `crates/daemon/src/schedule.rs`, `btw.rs` |
| Settings and environment | `crates/daemon/src/config.rs`, `deploy/install.sh`, `.env.example` |
| Changes on disk that refresh the UI | `crates/daemon/src/watcher.rs` |
| Routes | `crates/daemon/src/routes.rs` |
| Chat list in the UI | `crates/ui/src/picker.rs`, `sidebar.rs` |
| Prompt box | `crates/ui/src/composer.rs` |
| Chat | `crates/ui/src/chat.rs`, `timeline.rs`, `status.rs` |
| How a tool call looks | `crates/ui/src/blocks.rs`, `tools.rs` |
| Side panel with model, effort and limits | `crates/ui/src/panel.rs` |
| Tests of the daemon, with the fake Claude | `crates/daemon/tests/daemon.rs`, `fake-claude.sh` |

## What Codex offers

`codex app-server` speaks JSON-RPC over stdin and stdout, one message a line, without the
`"jsonrpc"` field. It is marked experimental. The exact types of the installed version:

    CODEX_HOME=$(mktemp -d) codex app-server generate-json-schema --out <empty dir>

### Seen with 0.180.0, in an empty `CODEX_HOME`, not signed in

- `initialize` `{clientInfo: {name, title, version}}`, then the notification `initialized`.
  Answered in under 0.1 s. The process takes about 90 MB.
- `thread/start` `{cwd, approvalPolicy, sandbox}` answers with `thread.id`, a UUID **chosen by
  Codex**. A client cannot choose it.
- `thread/list` `{cwd}` leaves out a thread that has had no prompt, even if it has a name.
- `thread/name/set` `{threadId, name}` works, also before the first prompt.
- `model/list` works without signing in. Each model has its own `supportedReasoningEfforts`.
- `account/rateLimits/read` fails unless signed in.
- When stdin closes, the process exits with 0 within a second.
- The names of all requests and notifications are the same in 0.160.1 and 0.180.0.

### Requests from the schema (see DESIGN.md for the live probes)

| For | Message |
|---|---|
| Prompt | `turn/start` `{threadId, input: [{type: "text"} or {type: "localImage", path}], model, effort, approvalPolicy, sandboxPolicy}` |
| Message during a turn | `turn/steer` `{threadId, expectedTurnId, input}`; may fail with `activeTurnNotSteerable` |
| Stop | `turn/interrupt` `{threadId, turnId}` |
| Go on with an old chat | `thread/resume` `{threadId}`, with `excludeTurns` |
| Old messages, by page | `thread/turns/list`, `thread/items/list` with `cursor`, `limit`, `sortDirection` |
| Delete | `thread/delete`, or `thread/archive` which can be undone |
| Copy that leaves no trace | `thread/fork` with `ephemeral: true` |
| Review | `review/start` with `target: {type: "uncommittedChanges"}` |

### To find out first

Try these in a scratch folder. They need a few short real prompts, so tell the user before you
spend any of their limit.

1. Does a thread survive if the server stops before its first prompt? If not, its id changes,
   and cockpit needs its own id and a stored map to that of Codex.
2. Which `source` do chats of the terminal and of cockpit have, and does `thread/list` show both
   without `sourceKinds`? Are chats of subagents left out?
3. Can cockpit tell that a chat is open in a terminal or in the ChatGPT app at the same time?
   Two writers in one chat must not happen unnoticed.
4. What does the stream look like for a command, a file change, a failure, a stop and a limit
   that is used up? Base the fake `codex` on it, with invented content.

Write what you find into the "Verified facts" of `docs/DESIGN.md`.

## Design

- **One server for all Codex chats.** It starts at the first need and stops when no turn has run
  and nobody has asked for anything for about a minute. This matters twice: it saves memory, and
  the updater waits until the daemon has no child process.
- It runs in its own process group, with the environment cleaned as in `runner::claude`, and
  is ended with the daemon. If it dies, every running Codex chat ends with a clear error, and the
  next prompt starts it anew. Claude does not notice.
- **Shared parts stay shared.** Runs of both agents feed the same `Session`, `ActiveRun`, replay,
  `ChatFrame`s and flags, so notifications, green flags, reconnecting and several devices work by
  themselves. Take out of `runner.rs` what both need and keep it small. Put Codex into
  `crates/daemon/src/codex.rs` and `codex/`. No general plugin system, but do not make a third
  agent impossible.
- **Protocol.** Add `Agent { Claude, Codex }`, with `#[serde(default)]` as Claude, to
  `SessionSummary`, `NewSession`, what `POST /api/folders/{name}/sessions` takes, and whatever
  else needs it. A page of the old version must keep working with the new daemon.
- **Ids.** `parse_session_id` takes any UUID, so those of Codex fit. The daemon has to know for
  each id which agent it belongs to, also after a restart. Never guess: an unknown id must not
  start a Claude chat by mistake.
- **Settings.** `CODEX_BIN`, found like `CLAUDE_BIN` but optional. Without Codex, all is as it is
  today and nothing about it is shown. `codex` is a script run by the `node` beside it, which the
  `PATH` of launchd lacks; `runner::claude` shows the way out.
- **Permissions** use `CLAUDE_PERMISSION_MODE` when set, otherwise `permissions.defaultMode`
  in the Claude directory's `settings.json`. Plan mode always takes precedence.

  | Effective mode | `approvalPolicy` | sandbox |
  |---|---|---|
  | `bypassPermissions` | `never` | `danger-full-access` |
  | anything else | `on-request` | `workspace-write` |
  | plan mode on for this prompt | `never` | `read-only` |

  As with Claude, a client cannot ask for more than the daemon allows, and a folder has to be
  trusted before anything runs in it.
- **Unknown messages** are skipped, never an error. An unknown *request* from the server gets a
  JSON-RPC error as its answer, as Codex would wait forever otherwise.

### Codex to cockpit

| Codex | `ChatEvent` |
|---|---|
| `turn/started`, `turn/completed` | begin of the run; `Done` and `Status` idle |
| `item/agentMessage/delta` | `TextStart`, `TextDelta`, with the pace that `runner.rs` has |
| item `reasoning` | `Thought` with its duration; the thoughts are not shown |
| item `commandExecution` | `ToolUse` named `Bash` with `{command}`, and `ToolResult` from `aggregatedOutput` and `exitCode` |
| item `fileChange` | an own tool name with `changes: [{path, kind, diff}]`, shown like an edit; `diff` is text, not old and new content |
| item `mcpToolCall`, `webSearch` and others | `ToolUse` in one line |
| `turn/plan/updated` | the to-do list, like `TodoWrite` |
| `thread/tokenUsage/updated` | `Context`, from `last.totalTokens` and `modelContextWindow` |
| `error` | `Notice` if `willRetry`, else `Error` |

`item/started` and `item/completed` have the same `id`. Cut long output as is done for Claude.
Old messages must look the same as live ones, so both go through the same code.

## Steps

### 1. Chat
- "New chat" lets one choose Claude or Codex. The last choice is remembered on the device.
- Prompt, images, live answer, commands, file changes, stop, errors.
- Not signed in: say "Run `codex login` on the Mac", nothing more.
- A reload or a second device in the middle of a turn shows all of it.

### 2. Chat list
- One list, newest first, with a small mark for Codex. Chats begun in the terminal are there too.
- Open with old messages by page, go on, rename, delete with the question that is there now.
  Prefer a way of deleting that can be undone.
- The list must not wait for Codex: show the Claude chats at once if it is slow or broken.
- Chats begun elsewhere show up without a reload, as those of Claude do.

### 3. Controls
- Models and efforts from `model/list`, separate from Claude's, each model with its own efforts.
- `item/commandExecution/requestApproval`, `item/fileChange/requestApproval` and
  `item/tool/requestUserInput` become a `Question`. Silence never means yes. Close it on
  `serverRequest/resolved`.
- The limits of Codex beside those of Claude, clearly told apart.

### 4. While it works
- The daemon keeps waiting messages itself and sends them as the next turn. "Send now" uses
  `turn/steer`. Thus edit and take back work as they do with Claude.
- Side questions with an ephemeral fork. Check that the chat stays untouched.
- Subagents in the side panel; they never make a sound.
- Scheduled prompts can go to Codex. Those that are saved stay with Claude.

### 5. Handover
- A button on a Claude chat, only when files have changed: "Let Codex review this". It opens a
  new Codex chat in the same folder that reviews the uncommitted changes. The other way round
  likewise.

## Done means

Run these for every step, all without warnings:

    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    CARGO_TARGET_DIR=target/wasm-check cargo clippy -p ui --target wasm32-unknown-unknown -- -D warnings
    cargo test --workspace
    CARGO_TARGET_DIR=$PWD/target/ui trunk build --release

If `target/checks.sh` is there, it runs all but the last at the same time.

- New behaviour has tests with the fake `codex`: a normal turn, a stop, a failure, the server
  dying in the middle, a reconnect, and no Codex at all.
- The existing tests pass **unchanged**, unless the protocol made a change necessary.
- Say honestly what was not tried, such as a real iPad.
