# Standby copies on a home server

A server can hold a fresh copy of this Mac's projects, chats and cockpit data, so that work can go
on there when the Mac is down. The copies are made every 5 minutes, with a history, and a
[container](#the-container) on the server has the Mac's tools to work on them.
Running cockpit there and switching over are not built yet.

**The copies are not encrypted.** Code, chats and `.env` files can be read by whoever controls the
server or holds its disks. Wallet keys are left out, see [below](#wallet-keys).

| File in `deploy/standby` | What it does |
|---|---|
| `copy.sh` | On the Mac: sends a copy over ssh, or fetches one |
| `receive.sh` | On the server: takes copies in, keeps the history, hands copies out |
| `rules.py` | The one list of what is copied, for every direction |
| `engine.py`, `standby.py` | Reading, checking and storing copies; the command line |
| `install.sh`, `local.cockpit.standby.plist` | Installs both sides and starts the timer |
| `container.sh` | On the Mac: installs, upgrades and starts the container on the server |
| `compose.yaml`, `Dockerfile`, `entrypoint.sh`, `.env.example` | The container and its Tailscale node |
| `test.py` | Tests with fake files in temporary folders |
| `test-linux.sh` | Checks and tests the daemon on Linux, on the server |

## Set up

The server needs ssh access with a key, `python3` 3.8 or newer and `git`. Write
`~/.cockpit/standby/settings.json`, which stays out of this repository:

```json
{
  "hosts": ["my-server", "my-server-from-outside"],
  "base": "/srv/projects/cockpit-standby",
  "history": "/mnt/backups/cockpit-standby",
  "skip": ["Developer/project/large-folder"]
}
```

`hosts` are ssh names, tried in this order. `base` should be on a fast disk, `history` on a large
one. `skip` names more folders to leave out. Then run `deploy/standby/install.sh`, also to upgrade.
It installs into `~/.cockpit/standby` and into `base`, and starts the launchd timer
`local.cockpit.standby`. The log is `~/.cockpit/logs/standby.log`. To stop the timer:

```sh
launchctl bootout gui/$(id -u)/local.cockpit.standby
```

## What is copied

- **Projects:** `~/Developer`, `~/Cockpit Worktrees` and `~/Cockpit Returned`, with whole `.git`
  folders, all worktrees, uncommitted files and `.env` files (always mode 600, templates such as `.env.example` aside). Without
  `node_modules`, `target`, `.next`, `.venv`, `__pycache__` and the `skip` folders, except for git
  worktrees that lie inside one of these.
- **Claude Code:** `projects`, `file-history` and `plans` in `~/.claude`.
- **Codex:** `sessions`, `archived_sessions` and `session_index.jsonl`; six databases, through
  SQLite's backup call; `config.toml` without any setting that may hold a secret.
- **cockpit:** `~/.cockpit/state`, and the folders that Claude Code trusts, one path a line, in
  `.cockpit/standby/trusted-folders.txt`.

Never copied: `~/.cockpit/env` and `signing`; in the state folder `devices.json`, `push.json`,
`push-key.json`, `brain-mcp*`, `awake.json`, `wake.json`, `previews.json`, `usage.json` and
`source`; `~/.claude.json`, sign-ins and everything else that is not listed above. Lock files
(`*.lock`) are left out in `.git`, `.claude`, `.codex` and `.cockpit`; elsewhere, as with
`Cargo.lock`, they are project files. The server checks every name again.

### Wallet keys

- In `.env` files the value of a wallet key is blank: a private key in hex or base58 under a name
  such as `..._KEY`, a Solana key array or a recovery phrase. **After a restore these must be filled in by hand.**
- Files that are a whole Solana keypair or Ethereum keystore, and `keyshare*.json` and
  `share-p*.json`, are left out.
- Where a chat, a state file or a Codex database quotes such a key, its characters are overwritten
  with `1` or `0`. The file keeps its length, but is not identical to the Mac's.
- `status.json` lists under `withheld` which files in projects lost what, by name only.
- This goes by patterns. It cannot see a key that is committed to git, is inside an image or an
  archive, or is written in an unusual way.

## How a copy is made

1. `copy.sh` reads cockpit's JSON, the Codex databases and the chats. Then in each project `HEAD`,
   the refs and the index come first, git objects next, files last. So a copy never names a commit
   it does not hold.
2. It sends only what differs from the last copy, and of a chat that grew only the new end. A file
   is read again only if its size or times changed. A broken transfer goes on where it stopped.
3. `receive.sh` judges each project, the Claude chats, the Codex data and the cockpit state on their
   own. JSON must parse (a chat's last line may be unfinished), `PRAGMA quick_check` and
   `git fsck --connectivity-only` must pass, and every hash must match. Of a part that fails, the
   copy holds the last good version.
4. The copy goes into the history. Then `home` is brought up to date while `control/lock` is held.

`home` keeps everything that is not on the list, such as `node_modules` and sign-ins. If files on
the list were changed there since the last copy, `home` is first put into the history as a copy of
the server.

## Folders and files

On the server:

```text
BASE/home/                      the working copy, laid out like the Mac's home folder
BASE/tailscale/                 the key of the container's Tailscale node
BASE/control/lock               flock: held while home is changed, and to be held to switch sides
BASE/control/role.json          who is active; written by cockpit
BASE/control/home.json          which copy home is made from
BASE/control/status.json        the last copy and the last good copy of each part
HISTORY/copies/<id>/            files/ and manifest.json
HISTORY/late/<id>/              copies that arrived while the server was active
HISTORY/incoming/               a transfer in progress
```

On the Mac, `~/.cockpit/standby` holds `role.json`, `status.json`, the scripts, `settings.json` and
`cache.json`, which may be deleted at any time.

A **copy id** is the time in UTC, the host and a random end: `20270102T030405.678Z-mac-0a1b2c`.

**`manifest.json`**

| Field | Meaning |
|---|---|
| `id`, `host`, `home`, `at` | Copy id, `mac` or `server`, the Mac's home folder, time |
| `switch`, `last` | The switch id of the sender's `role.json`; whether it was sent with `--last` |
| `commit`, `claude`, `codex` | The installed cockpit commit and the versions of the two tools |
| `parts` | For each part `ok`, `copy` and `good_at` of its last good version, and `problem` |
| `projects` | For each project and each git folder in it: `head`, `head_ref`, `branches`, `tags`, `stashes`, `staged` (as in `git diff --cached --raw`) and `worktrees` with `path`, `head`, `head_ref`, `staged` |
| `files` | For each path `[kind, mode, mtime in ns, size, SHA-256]`; the kind is `f`, `d` or `l`, and a link has its target in place of the hash |

**`home.json`**: `copy`, `commit`, `claude`, `codex`, `home`, `at`, and `state`: `applying` or
`complete`. While it says `applying`, or after a crash, do not start anything on `home`; the next
copy finishes it. `problems` lists paths that could not be written.

**`status.json`**: `copy`, `at`, `parts` as above, `withheld`, `home` (what became of the working
copy), `late` (why a copy was kept aside) and `error`. On the Mac also `tried_at`; if a run fails,
the other fields stay as they were after the last copy.

**`role.json`** is written by cockpit into `BASE/control` and `~/.cockpit/standby`, with the same
content:

```json
{"active": "mac", "switch": "random id", "parent": "the switch id before", "base": null, "phase": "active"}
```

`active` is `mac` or `server`; `phase` is `active`, `returning` or `split`; `base` is a copy id or
null. Without the file the Mac is active. While the server is active or the phase is `split`,
`copy.sh` sends nothing, except with `--last` for the Mac's final copy, and `receive.sh` changes
nothing in `home` and puts what arrives under `late`. A file that is not valid counts as "do not
touch". Whoever switches must hold `control/lock` while writing it on the server.

The server's git never reads the config of a copied repository, as a config can name programs to
run and whoever works in `home` can write it. If one of the top folders of `home` is a link, `home`
is left alone and `status.json` says so.

## The container

After `install.sh` and a first copy, run `deploy/standby/container.sh` on the Mac. The server needs
Docker with Compose, `/dev/net/tun`, and user id 1000 for the owner of `base`. It starts two services:

| Service | What it is |
|---|---|
| `tailscale` | A Tailscale node `cockpit-standby`. Only it mounts `BASE/tailscale`, which holds the node's key |
| `work` | The tools, in the network of `tailscale`. Mounts `BASE/home` at the Mac's home path and `BASE/control` at `/control`, nothing else of the server |

No port is published on the server. What listens on all interfaces in `work` can be reached over
Tailscale, as far as the tailnet policy allows; what listens on `127.0.0.1` cannot. `work` runs as
a normal user without capabilities, with at most 8 GB, 6 CPUs and 4096 processes, and without the
Docker socket. **Claude Code runs there without asking for permission**
(`CLAUDE_PERMISSION_MODE=bypassPermissions`), so whatever lies in `home` is within its reach.

`container.sh` writes `BASE/.env` (mode 600: user name, home path and time zone) if it is missing.
Every run writes `~/.claude/settings.json` in the container anew from the Mac's, with known harmless
settings only (no hooks, environment values or helper commands), and git's `user.name` and
`user.email`.

### Sign in

Once, by hand; a sign-in is never copied from the Mac. On the Mac, with your server's ssh name:

```sh
ssh my-server docker exec cockpit-standby-tailscale tailscale status    # prints a link to approve the node
ssh -t my-server docker exec -it cockpit-standby-work claude auth login
ssh -t my-server docker exec -it cockpit-standby-work codex login --device-auth
ssh -t my-server docker exec -it cockpit-standby-work gh auth login --hostname github.com --git-protocol https --web
```

In Tailscale's admin console, switch off the key expiry of `cockpit-standby`; otherwise it drops out
after some months. Until the node is approved `tailscale` does not count as healthy. Check the others
in the container with `claude auth status`, `codex login status` and `gh auth status`. git uses the
sign-in of `gh`, for ssh addresses of GitHub too.

### Use, update, repair

```sh
ssh -t my-server docker exec -it cockpit-standby-work zsh       # a shell; on the Mac
cd BASE && docker compose ps                                    # on the server, as the next ones
cd BASE && docker compose restart
cd BASE && docker compose up -d                                 # brings back a service that is down
```

- **Update:** no tool updates itself. Change versions, checksums and image digests in `Dockerfile`
  and `compose.yaml`, then run `container.sh`. It ends what runs in the container. Keep Claude Code
  and Codex at the Mac's versions, as they share chats and databases.
- **Restart:** `~/.claude/sessions` is emptied at each start. When `tailscale` alone starts again,
  `work` follows about half a minute later. If `tailscale` was down for longer, Docker leaves `work`
  stopped, and it takes `docker compose up -d`.
- **Backup:** the copied folders are in the history. Sign-ins, `node_modules` and build output are
  not, nor is `BASE/tailscale`: after losing them, sign in and build again.
- Do not put Codex settings into `~/.codex/config.toml` there, as the copies overwrite it; the
  image's are in `/etc/codex`. Codex's own sandbox does not work in the container.
- Do not start a project's services there while they run elsewhere with the same keys.

## How long copies are kept

The last 3 of the Mac and of the server each, and the newest of each day for 14 days. Never deleted:
the `base` in `role.json`, the copy that `home` is made from, and late copies sent with `--last`.
Unchanged files are hard links, so a copy takes little space. **Never edit a file in the history**:
the change would show in every copy that shares it.

## Restore

From the Mac:

```sh
~/.cockpit/standby/copy.sh --list
~/.cockpit/standby/copy.sh --fetch latest --to /tmp/back
~/.cockpit/standby/copy.sh --fetch <id> --to /tmp/back --only Developer/project --only .claude/plans
```

The folder must be empty or new, and every file is checked against its hash. Compare, then move
what you need into place yourself; nothing is overwritten. Stop Claude Code and Codex before
replacing their files, and delete the `-wal` and `-shm` files next to a Codex database you replace.
Fill in the blank wallet keys, and run `npm install` and the like again.

Worktrees remember absolute paths. In a restored project their git commands work only once the
project lies where it was, or after `git worktree repair`.

On the server the same files are in `HISTORY/copies/<id>/files`; copy them out, never move them.
To put the server's own `home` into the history: `BASE/receive.sh keep`. It does not take
`control/lock`, so it can be called while holding it.

## Test cockpit on Linux

```sh
deploy/standby/test-linux.sh
```

This sends the files of the checkout, uncommitted changes included, to the first of the `hosts` in
`settings.json` and runs there, for `crates/daemon` and `crates/protocol`: `cargo fmt --all --check`,
`cargo clippy --all-targets` with warnings as errors, and `cargo test`. Files that git ignores,
`target` and every `.env` file, templates too, stay on the Mac. The server needs Docker, and your
user there the right to use it.

At the end it lists each check as `ok` or `FAILED`, then the compiler errors with their places and
the names of failed tests. The exit status is 0 only if everything passed. While a crate does not
build, its tests cannot run, and fixing the listed errors may bring up more. Tests of what only macOS has,
such as running the checks of a step, count as `ignored`.

It all happens in a container `cockpit-standby-test` with Rust 1.98.1 on x86_64, a normal user, at
most 4 CPUs and 6 GB, Docker's default security settings and no published ports. Afterwards, also
after Ctrl-C, the container, the temporary folder and the Rust image are removed; an image that was
there before stays. Only the volume `cockpit-standby-build` is kept, with crates, packages and build
output, so that the next run is quick. `docker volume rm cockpit-standby-build` on the server frees
its space. One run at a time; a second one ends with a message.
