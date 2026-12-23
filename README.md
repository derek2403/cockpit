# Claude Deck

A single web page for running Claude Code across every project in `~/Developer`: browse
and resume past chats, start new ones, watch your usage limits, and use a real `zsh`
terminal. A small Rust daemon runs on the Mac under `launchd` and starts `claude` only
while a prompt is being answered.

- **Local mode**: the daemon serves the page at `http://127.0.0.1:4123`.
- **Cloud mode**: the same page at `https://claude.derek2403.win`, behind Cloudflare
  Access, reaching the Mac over your Tailscale network.

**The access token is equivalent to a shell on this Mac.** Read
[Security](#security) before turning on cloud mode.

## Requirements

- macOS, with Claude Code installed and signed in (`claude` works in a terminal)
- Rust with the wasm target: `rustup target add wasm32-unknown-unknown`
- [Trunk](https://trunkrs.dev): `brew install trunk`

These are needed to build. At run time only the daemon and `claude` are used.

## Quick start

```sh
deploy/install.sh
~/.claude-deck/bin/claude-deck-login
```

The first command builds everything, installs it under `~/.claude-deck`, starts the
daemon and checks that it answers. The second copies your login URL,
`http://127.0.0.1:4123/#token=...`, to the clipboard. Paste it into the address bar.
Browsers do not send the part after `#` to any server, so the token reaches no log.

The daemon starts at every login. To upgrade, update the source and run
`deploy/install.sh` again; your settings and token are kept. An upgrade restarts the
daemon, which ends running prompts and terminals, so do it from Terminal.app rather
than from Claude Deck's own terminal (the installer refuses that).

`deploy/install.sh --help` lists the options. To rehearse an install without touching
your home directory or `launchd`:

```sh
HOME=/some/scratch/dir deploy/install.sh --no-load
```

## Daily use

- **Sidebar**: every direct subfolder of `WATCH_ROOT`, most recently used first. A dot
  marks folders where Claude is working.
- **Chats**: opening a session reads the same transcripts the Claude Code CLI uses, so
  chats move freely between the terminal, the IDE and this page.
- **Prompts keep running** if you close the tab or your phone drops off. Reopen the chat
  to catch up. Each session answers one prompt at a time.
- **Open elsewhere**: a chat that is open in an IDE or terminal is read-only here, because
  two writers would corrupt the conversation. Close it there first, or start a new chat.
- **Terminal**: `zsh` in the selected folder. It keeps running if you minimise it, reload
  the page, lose the connection or leave the app, and the page returns to it with its
  recent output (the last 256 KB). Closing it ends the shell and whatever runs in it.
  - Without a connected page it ends after 30 minutes; see `COCKPIT_TERMINAL_KEEP_MINUTES`.
    Use `tmux` or `nohup` for longer jobs.
  - One page at a time shows a terminal. Tabs of one browser share it, and the latest to
    open it takes it over.
  - At most 8 terminals run at once, including those without a connected page.

Operating the daemon:

```sh
launchctl kickstart -k gui/$(id -u)/com.derek2403.claude-daemon   # restart, e.g. after editing env
launchctl print gui/$(id -u)/com.derek2403.claude-daemon          # state and last exit code
tail -f ~/.claude-deck/logs/daemon.log
deploy/uninstall.sh            # remove the program, keep settings and logs
deploy/uninstall.sh --purge    # remove those too
```

Neither form of uninstall touches `~/.claude`.

## Configuration

Settings are in `~/.claude-deck/env`, one `KEY=value` per line, readable only by you.
Put a value that contains spaces in single quotes. Restart the daemon after a change.
`.env.example` is the commented template.

| Key | Installed value | Meaning |
| :-- | :-- | :-- |
| `WATCH_ROOT` | `~/Developer` | Its direct subfolders are the projects |
| `CLAUDE_DIR` | `~/.claude` | Claude Code's data directory |
| `BIND_ADDR` | `127.0.0.1:4123` | Listen address; keep it on loopback |
| `AGENT_AUTH_TOKEN` | random | Access token, at least 32 characters |
| `ALLOWED_ORIGIN` | unset | Cloud mode: exact origin of the hosted page |
| `CLAUDE_BIN` | found by the installer | The `claude` program to run |
| `CLAUDE_PERMISSION_MODE` | unset | Overrides the permission mode of your Claude settings |
| `DECK_STATE_DIR` | `~/.claude-deck/state` | The daemon's own small state |
| `UI_DIR` | `~/.claude-deck/ui` | The built web page |
| `COCKPIT_TERMINAL_KEEP_MINUTES` | unset (30) | How long a terminal runs on without a connected page; `0` ends it at once |

To replace the token, put the output of `openssl rand -hex 32` in the file, restart, and
sign in again on every device. Do this whenever a device is lost.

## Cloud mode

The hosted page is only static files. It holds no data and no token; your browser talks
straight to the Mac over Tailscale. Browsers block an `https` page from calling plain
`http`, so the daemon stays on loopback and `tailscale serve` puts `https` in front of it.

**1. Tailscale.** It is not installed on this Mac yet.

1. Install it on the Mac with `brew install --cask tailscale-app` (or from
   <https://tailscale.com/download>), open it and sign in. Install it on your phone and
   other devices with the same account.
2. For the `tailscale` command, open the app's **Settings**, find **CLI integration**,
   and choose **Show me how**, then **Install Now**.
3. On the DNS page of the Tailscale admin console, turn on **MagicDNS** and **HTTPS
   Certificates**. This publishes the Mac's name in the public certificate log, so rename
   the machine first if its name is private.

**2. Serve the daemon to your tailnet.**

```sh
tailscale serve --bg http://127.0.0.1:4123
tailscale serve status
```

`status` prints the address, `https://<mac>.<tailnet>.ts.net`. Because of `--bg` it
survives restarts. `tailscale serve reset` turns it off. Never use `tailscale funnel`: it
would expose the daemon to the whole internet. If you share the tailnet with others,
limit who can reach this Mac in its access controls.

From another device on the tailnet, `https://<mac>.<tailnet>.ts.net/api/health` should
now answer. The first request can take a few seconds while the certificate is issued.

**This is already enough for your own devices.** The daemon serves the whole page at that
address too. Run `~/.claude-deck/bin/claude-deck-login https://<mac>.<tailnet>.ts.net` to
get a login URL for it, and stop here unless you want the `claude.derek2403.win` address.

**3. Allow the hosted page.** In `~/.claude-deck/env` set the line below, then restart
the daemon. The value must match exactly, without a trailing slash.

```
ALLOWED_ORIGIN=https://claude.derek2403.win
```

**4. Publish the page behind Access.** Follow [deploy/cloud/README.md](deploy/cloud/README.md).

**5. Sign in.** Open `https://claude.derek2403.win` on a device connected to Tailscale,
pass the Access login, then enter the daemon address from step 2 and your token. Chrome may
ask to allow access to devices on your local network; allow it, since Tailscale addresses
count as local.

The Mac must be awake and you must be logged in to it. Set that up in System Settings if
you rely on remote access.

## Security

- **The token is a shell.** Whoever has it and can reach the daemon can open the terminal
  and run anything as you. Treat the login URL like a password. The token is stored in
  `~/.claude-deck/env` and in each signed-in browser.
- **Every API and WebSocket route needs the token**, on loopback too, because any web page
  open on this Mac can send requests to `127.0.0.1`. The exceptions are `/api/health` and
  the page's static files.
- **The network is the other lock.** The daemon listens on loopback and refuses public
  addresses, so other devices need to be on your tailnet as well as hold the token.
- **Cloudflare Access protects the hosted page, not the daemon.** Anyone on your tailnet
  can reach the daemon without passing Access. What stops them is the token.
- **You trust whoever can publish the hosted page.** Its code handles your token, so
  control of the Cloudflare account amounts to control of the Mac. Use two-factor sign-in
  there.
- **Permissions.** Prompts run as `claude -p`, which cannot stop to ask you. Whatever your
  Claude settings allow runs; whatever would have asked is denied and shown as a failed
  tool call.
- **`bypassPermissions` applies here too.** If your own Claude settings
  (`~/.claude/settings.json`) make it the default mode, prompts from the web also run
  without permission checks. To be stricter on the web only, set
  `CLAUDE_PERMISSION_MODE`, for example to `manual` or `acceptEdits`.
- **Folder names are confined** to direct children of `WATCH_ROOT`. This keeps requests
  tidy; it does not sandbox Claude or the terminal.

## Limits

- Usage figures come from Claude's own replies, so they refresh only after a turn run
  through Claude Deck. Use in the IDE, a terminal or on claude.ai shows up after the next
  one.
- Permission requests cannot be approved from the page. Allow the tool in your Claude
  settings, or run that task in a terminal.
- `launchd` never trims the log. The installer sets it aside once it passes 10 MB.

## Development

```
crates/protocol   types shared by both sides (the wire contract)
crates/daemon     the Mac daemon, binary `claude-deck`
crates/ui         the web page (Leptos, compiled to wasm by Trunk)
deploy            installer, LaunchAgent, cloud hosting
docs/DESIGN.md    verified facts about the CLI, and design decisions
```

```sh
cp .env.example .env                 # set the token, a free port, and UI_DIR=<repo>/dist
CARGO_TARGET_DIR=target/ui trunk build
cargo run -p claude-deck -- --env-file .env

cargo test -p claude-deck -p protocol
cargo clippy -p claude-deck -p protocol --all-targets
```

The separate target directory lets the UI and the daemon build at the same time. Tests use
a fake `claude` and never touch `~/.claude`.

## Troubleshooting

| Symptom | What to do |
| :-- | :-- |
| Page does not load | `launchctl print` (above) shows whether it runs; the end of the log says why not. A bad setting makes the daemon exit, and `launchd` retries every 10 seconds |
| "The daemon did not accept the token" | The token has changed. Run `~/.claude-deck/bin/claude-deck-login` and use the new URL |
| Log says `CLAUDE_BIN` is not an executable file | It points to a missing file, often after a Node upgrade. Reinstall Claude Code, or correct the path to match `which claude` |
| Claude says it is not logged in | Run `claude` in Terminal.app and sign in |
| Tools fail with a permission error | See Permissions under [Security](#security) |
| Usage shows no figures | Send one prompt from Claude Deck |
| Cloud page loads but says "Mac offline" | Check in order: Tailscale is connected on both devices; `/api/health` opens at the `ts.net` address; `ALLOWED_ORIGIN` matches; the browser's local network permission is granted; the Mac is awake |
| Hosted page is blank | Its CSP hash is stale. Run `deploy/cloud/make-headers.sh` after each build, then deploy again |
| macOS asks whether `claude-deck` may access a folder | You opened a protected place, such as Documents, from the terminal. It is your choice |
