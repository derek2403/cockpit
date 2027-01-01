# Standby copies on a home server

A server can hold a fresh copy of this Mac's projects, chats and cockpit data, so that work can go
on there when the Mac is down. The copies are made every 5 minutes, with a history, and a
[container](#the-container) on the server has the Mac's tools to work on them. It runs
[cockpit](#cockpit-in-the-container) on standby, at the Mac's version.
You switch by hand, with *Take over* and *Return to Mac*.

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
| `compose.yaml`, `Dockerfile`, `entrypoint.sh`, `.env.example` | The containers and their Tailscale node |
| `app.py` | In the container: builds, tests and runs cockpit, keeps its home folder, looks after itself |
| `pair.sh` | On the Mac: makes the two keys of the pair |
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
`push-key.json`, `brain-mcp*`, `awake.json`, `wake.json`, `previews.json`, `usage.json`,
`source`, and what begins with `push.` or `source.`; `~/.claude.json`, sign-ins and
everything else that is not listed above. Recordings of **Dictate** are never on the disk, so there is
nothing to copy. Lock files (`*.lock`) are left out in `.git`, `.claude`, `.codex` and `.cockpit`; elsewhere, as with
`Cargo.lock`, they are project files. The server checks every name again.

### Wallet keys

- In `.env` files the value of a wallet key is blank: a private key in hex under a name such as
  `..._KEY`, `..._PK` or `DEPLOYER_...`, one in base58 or in Sui's form under any name, a Solana key
  array or a recovery phrase. **After a restore these must be filled in by hand.**
- Files that are nothing but a key, a recovery phrase, a Solana keypair or an Ethereum keystore, and
  `keyshare*.json` and `share-p*.json`, are left out.
- Where a chat, a state file or a Codex database quotes such a key, its characters are overwritten
  with `1` or `0`. The same goes for PEM keys, and for sign-ins that show what they are, such as those of
  Claude, GitHub, npm and Tailscale. The file keeps its length, but is not identical to the Mac's.
- In project files below 5 MB this is done for every key of an `.env` file, and for what is named
  as a private key. Passwords in the addresses of a `.git/config` are overwritten too.
- A hex or base58 key stays hidden after it has left its `.env` file. `known-keys.json` on the Mac
  holds SHA-256 fingerprints for that, not the keys.
- An `.env` file that cannot be read stops the copy, as its keys could not be found elsewhere.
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
BASE/control/kept/<id>/         what a copy put aside in home: entered wallet keys, folders in the way
BASE/control/takeover.json      a Take over that was asked for; the next try uses the same switch
BASE/control/drained.json       the switch for which all work here has ended
BASE/control/final.json         the final copy of the last return
BASE/control/status.json        the last copy and the last good copy of each part
HISTORY/copies/<id>/            files/ and manifest.json
HISTORY/late/<id>/              copies that arrived while the server was active
HISTORY/incoming/               a transfer in progress
```

On the Mac, `~/.cockpit/standby` holds `role.json`, `status.json`, the scripts, `settings.json` and
`cache.json`, which may be deleted at any time. During a Take over `handover.json` holds the role to
go back to if the last copy does not arrive.

A **copy id** is the time in UTC, the host and a random end: `20270102T030405.678Z-mac-0a1b2c`.

**`manifest.json`**

| Field | Meaning |
|---|---|
| `id`, `host`, `home`, `at` | Copy id, `mac` or `server`, the Mac's home folder, time |
| `switch`, `last` | The switch id of the sender's `role.json`; whether it was sent with `--last` |
| `commit`, `claude`, `codex` | The installed cockpit commit and the versions of the two tools |
| `parts` | For each part `ok`, `copy` and `good_at` of its last good version, and `problem` |
| `projects` | For each project and each git folder in it: `head`, `head_ref`, `branches`, `tags`, `stashes`, `staged` (as in `git diff --cached --raw`) and `worktrees` with `path`, `head`, `head_ref`, `staged` |
| `unchecked` | On the server's copies: projects that failed their check. They are kept, and a return never installs them by itself |
| `files` | For each path `[kind, mode, mtime in ns, size, SHA-256]`; the kind is `f`, `d` or `l`, and a link has its target in place of the hash |

**`home.json`**: `copy`, `commit`, `claude`, `codex`, `home`, `at`, and `state`: `applying` or
`complete`. While it says `applying`, or after a crash, do not start anything on `home`; the next
copy finishes it. Without the Mac, the container does so from the history within an hour, or
`BASE/receive.sh finish` at once. `problems` lists paths that could not be written.

**`status.json`**: `copy`, `at`, `parts` as above, `withheld`, `home` (what became of the working
copy), `put_aside` (what went to `control/kept`), `late` (why a copy was kept aside), `error` and [`checks`](#cockpit-in-the-container). On the Mac also `tried_at`; if a run fails,
the other fields stay as they were after the last copy.

**`role.json`** is written by cockpit into `BASE/control` and `~/.cockpit/standby`, with the same
content:

```json
{"active": "mac", "switch": "random id", "parent": null, "base": null, "phase": "active", "at_ms": 0, "earlier": []}
```

`active` is `mac` or `server`; `phase` is `active`, `returning` or `split`; `base` is a copy id or
null. Without the file the Mac is active. While the server is active or the phase is `split`,
`copy.sh` sends nothing, except with `--last` for the Mac's final copy, and `receive.sh` changes
nothing in `home` and puts what arrives under `late`. A file that is not valid counts as "do not
touch". Whoever switches must hold `control/lock` while writing it on the server.

The server's git never reads the config of a copied repository, as a config can name programs to
run and whoever works in `home` can write it. If one of the top folders of `home` is a link, `home`
is left alone and `status.json` says so.

## Pairing the daemons

Set `COCKPIT_HOST` to `mac` or `server` and point `COCKPIT_ROLE_FILE` at each host's local
`role.json`. Without a configured path the daemon always runs as active and refuses step-down.
Keep the daemon settings private and outside the copied projects. Set all three peer settings
on both hosts, or leave all three unset to disable pairing and polling.

| Setting | Mac | Server |
|---|---|---|
| `COCKPIT_PEER_URL` | Server's HTTP(S) origin | Mac's HTTP(S) origin |
| `COCKPIT_PEER_KEY` | Mac's incoming key | Server's incoming key |
| `COCKPIT_PEER_SEND_KEY` | Server's incoming key | Mac's incoming key |

Use HTTPS over Tailscale. Generate a separate random key for each direction, for example by
running `openssl rand -hex 32` twice. Each key must have at least 32 visible ASCII characters
and differ from `AGENT_AUTH_TOKEN`. The daemon removes both keys from child environments.

Only the incoming bearer key authorizes these two requests. Dashboard credentials and device
sign-ins cannot make them. Peer keys grant no access to the dashboard API, sockets or Brain.

- `GET /api/peer/role` returns `active`, `switch`, `parent`, `earlier` and `phase`. Before the
  first switch both ids are null and the history is empty. Both daemons poll on startup and
  five seconds after each attempt. A missed reply never triggers a switch.
- `POST /api/peer/step-down` accepts the complete new role as JSON. Name the other host as
  active, use a fresh switch id, set `parent` to the current switch and append that id to
  `earlier` if present. Set `at_ms` to the switch time in Unix milliseconds. A stale parent
  returns HTTP 409. The active daemon writes the role under lock, refuses new work, stops
  running work and saves before replying. The supervisor restarts it on standby. A missing
  or unsuccessful reply does not confirm a handover. This request never promotes the caller.

On a paired host, authenticated `GET /api/host` includes `peer_url` and `peer_last_seen_ms`,
the local time of the last valid reply in Unix milliseconds, or null until the first reply
since startup. Public `/api/health` gives the host kind and omits the role.

### When the Mac does not answer

The role poll of the peer asks with `?full=true`, and an active host adds `work` to that answer: how
many `chats`, `steps` of Brain and `terminals` with a program are at work, and `awake` while **Keep
awake** is on. An older daemon sends none, which counts as idle and not kept awake.

A server on standby with Take over switched on sends one notification, "The Mac does not answer",
to the devices signed in to it. It says for how long, what was running and how old the last good
copy is, and opens the page with Take over.

| The last answer said | Told after | Constant in `host/alert.rs` |
|---|---|---|
| something was running | 3 minutes | `BUSY` |
| nothing was running, Keep awake is on | 30 minutes | `IDLE` |
| nothing was running, Keep awake is off | never, as a Mac that goes to sleep idle is normal | |

- Each outage is told once, also across a restart of the server. When the Mac answers again after
  that, one more notification says "The Mac is back". After a Take over there is none.
- After a start the server listens for the shorter time before it tells of an outage that began
  earlier, as its own network may not be up yet.
- A step of Brain runs in a chat. It counts as a step, not as a chat too.
- The server cannot tell a Mac that is down from a connection that is. It does not count time in
  which it slept itself.
- The switch "Tell me when the Mac stops answering" on the standby page is on by default
  (`PUT /api/host/alert` with `{"on": false}`). Below it, each device allows notifications for itself:
  a device that gets them from the Mac does not get them from the server by that.
- The choice and the outage are in `push.peer.json` in the server's state folder. The copies of the
  Mac's state leave out every file there that begins with `push.`, so they do not touch it.
- `COCKPIT_PEER_ALERT_MINUTES=3,30` sets both waits in the daemon's environment, for tests. The
  container does not pass it on.

### Take over

The button on the standby server works only with `COCKPIT_TAKE_OVER=on` in `BASE/.env`. The Mac needs
the same line in `~/.cockpit/env`. Without it the Mac stays active, whatever the server says. If the
Mac is ever stuck on standby, remove that line and `~/.cockpit/standby/role.json`, and restart cockpit.

- **The Mac answers:** it ends its work, sends a last copy, waiting up to 5 minutes for one that is
  running, and goes on standby. The server starts only once that copy is in `home`.
- **The last copy breaks off:** the server stays on standby, and the Mac takes its old role back when
  it restarts. Press Take over again; it uses the same switch, so a lost answer causes no split.
- **The Mac does not answer:** the server asks for a confirmation and starts from the newest copy. An
  error from Tailscale's proxy with no cockpit behind it counts as no answer.

The confirmation names parts that are older than the last copy or were never copied whole. Without a
good copy of the Claude, Codex or cockpit data there is no Take over. Take over also works while a
return is not confirmed yet.

Scheduled prompts that came due before the switch are shown as overdue and wait for you, on either
host. Messages that waited behind an interrupted turn are offered on the host that goes on.

### When the Mac returns

The Mac checks the server on startup, after sleep and as contact resumes. A gap of more
than 30 seconds between wall time and elapsed time counts as sleep. Turns can continue
during the request. Due schedules wait up to one minute. If the server does not answer,
the Mac shows a short note and continues working while it retries. When the server is
active on a newer switch, the Mac records that switch, ends work and restarts on standby.

Different switches with a common parent or unrelated histories put both hosts in
`split`. Each keeps its own switch and records the other as `split_with`. Neither runs
work. Once both are online, choose which host should continue on either signed-in page.
The host staying on standby records the choice first. The new switch includes both
branches in `earlier`. The choice decides where work runs and does not merge any files.

### Return to Mac

Use matching versions of the daemons and standby scripts on both hosts. With the Mac
online and on standby, choose **Return to Mac** on either host. The Mac pauses the
server, waits for its work to stop and asks it to keep a final copy. In the first seconds after a
Take over with both hosts on, it asks you to try again, as the Mac still notes the last copy. The server
protects that copy and the takeover base from pruning in `HISTORY/returns.json`.
The Mac reuses matching local files and verifies the download in
`~/.cockpit/standby/incoming` before installing anything.

Close terminals, commands and chat tools working in the affected folders. If the
return stops, **Resume return** uses the same final copy. The journal `return.json`
beside the Mac's role file records each exchange and the location of the previous
files. **Continue here** on the paused server puts the server back to work and
leaves the Mac on standby. Exchanges already completed on the Mac and their backups
stay there, and the next return compares those parts with what was installed, so nothing comes back
twice. If the server stopped before it had confirmed its pause, Resume return asks it again.

A part counts as changed when its content, its commits, its index or an executable bit changed. New
times alone, `git status`, `git fetch` and `git gc` are no change. A part that is the same on both hosts stays as it is.

When a project changed on both hosts, the Mac keeps its checkout and puts the
server's version in `~/Cockpit Returned/<project> YYYY-MM-DD`. A number is added
if the name is taken. Linked worktrees point into the returned folder. Worktrees
from outside the project or inside excluded build folders are under a hidden
`.worktrees-…` directory there.

In the original repository, `git for-each-ref refs/cockpit/server/` lists the
imported tips by copy ID. Each copy has `heads/<branch>`, `stashes/<number>`
(newest first, starting at zero) and `detached/main` or
`detached/worktrees/<name>` for detached checkouts. The return leaves the Mac's
branches, index and stash list alone.

Review the details before confirming. They list differing `.env` paths without
showing values. Existing Mac `.env` files, `.git/config` and git hooks are never replaced, and hooks
from the server do not come along. If two names in
a project differ only by case, the Mac skips that project. The server records
its copy ID in `HISTORY/case-conflicts.json` and keeps the full snapshot even
after confirmation.

The Mac shows the return results until you choose **Confirm return**. Expand
**Unchanged** to see the items that stayed the same. For changes on both hosts,
the results show where to find each version.

- **Claude chats** keep the longer file when the shorter one matches its first
  bytes exactly. If the histories diverge, the server chat continues under the
  original name. The Mac transcript is saved beside it as a `.backup` file with
  a downloadable Markdown export. The backup holds the original JSONL bytes.
- **Codex** keeps the Mac's sessions and databases together. Download the new
  or changed server thread logs as JSONL from the results. The server's complete
  copied set is under `final/files/.codex` in the journal's `incoming` folder.
  A thread edited on both hosts has no verified individual import procedure.
  When only the server changed, its sessions and databases return together.
- **Cockpit state** keeps the Mac file and saves the server file beside it with
  a `.backup` suffix. Differing JSON entries appear as paths, including array
  positions starting at zero. Values stay out of the report.

Confirmation closes the results and downloads, releases the normal history
protection and allows scheduled copies again. Local backups and exports remain
on disk. The Mac records their paths in `return.json`.

### Tested cases

Two test daemons, one as the Mac and one as the server, with made-up home folders and the real copy
scripts; only ssh is replaced by a stand-in that can break off. Each test compares paths, kinds,
executable bits and SHA-256 of the homes before and after. They are in
`crates/daemon/tests/host/peer/returning/cases.rs`; the letter begins the name of the test.

On 2026-12-29 all of them passed twice in a row on the Mac and twice in a row on Linux.

| Case | What must come out | Mac | Linux |
|---|---|---|---|
| (a) The server did nothing | Not one file of the Mac is touched | passed | passed |
| (b) Only the server changed | The Mac is as the server was: commits, new projects, chats, databases | passed | passed |
| (c) Only the Mac changed | The Mac stays as it is | passed | passed |
| (d) Both committed | The Mac's project stays, the server's is in `~/Cockpit Returned`, its commits also under `refs/cockpit/server/` | passed | passed |
| (e) Both edited one file | Both versions, as in (d); other projects are not touched | passed | passed |
| (f) One chat continued on both | Claude: the server's goes on, the Mac's is beside it as `.backup`. Codex: the Mac's stays, the server's can be downloaded | passed | passed |
| (g) Deleted on one side | Unchanged on the other: deleted. Edited on the other: the edit is kept | passed | passed |
| (h) Stash, detached HEAD, worktree | All return, with and without a conflict | passed | passed |
| (i) Return broken off | Goes on where it stopped, after a broken download, a crash between two projects, a server that stopped while pausing, and Continue here. Nothing comes twice | passed | passed |
| (j) Second outage before the confirmation | The Mac's newer work is kept, and no conflict copy is made again, with the Mac online or down | passed | passed |
| (k) Only `git status` and `git fetch` | "Unchanged", no file touched | passed | passed |
| (l) Names that differ in case | The Mac skips that project, the server keeps both spellings for good, other projects return | passed | passed |
| (m) The Mac restarts while the server is active | It stays on standby, sends no copy and no scheduled prompt | passed | passed |
| (n) Network drops during the last copy | The server stays on standby, the Mac goes on, and the same Take over works later. Cut before, during and after the upload, and with a lost answer | passed | passed |

On the Mac, (l) gives the server's copy both spellings by hand, because a Mac disk cannot hold them;
on Linux the folders are real. The same file tests what else the review of the code found, such as
executable bits, lost worktrees, stale git locks, prompts that would have been sent twice, and a return
asked for right after a Take over.

Known limits:

- **The server fails for good while it is active.** The Mac has no button for this. Make sure that the
  server is off, delete `~/.cockpit/standby/role.json` on the Mac and restart cockpit. The Mac then goes
  on with what it has. What the server did since is only on its disks. If the server comes back
  still active, the Mac goes on standby again.
- A change only in special git refs, such as `refs/notes`, is not noticed and does not return by itself.
- If both hosts changed the list of interrupted chats, the Mac's stays and the server's is beside it as `.backup`.

## The container

After `install.sh` and a first copy, run `deploy/standby/container.sh` on the Mac. The server needs
Docker with Compose, `/dev/net/tun`, and user id 1000 for the owner of `base` and `history`.
It starts three services:

| Service | What it is |
|---|---|
| `tailscale` | A Tailscale node `cockpit-standby`. Only it mounts `BASE/tailscale`, which holds the node's key |
| `work` | cockpit and the tools, in the network of `tailscale`. Mounts `BASE/home` at the Mac's home path, `BASE/control` at `/control` and a volume for builds at `/app`, nothing else of the server |
| `keeper` | Keeps `home` in the history while the server is active. Only it mounts `HISTORY`; it has no network |

No port is published on the server. What listens on all interfaces in `work` can be reached over
Tailscale, as far as the tailnet policy allows; what listens on `127.0.0.1` cannot. `work` runs as
a normal user without capabilities, with at most 8 GB, 6 CPUs and 4096 processes, and without the
Docker socket. **Claude Code runs there without asking for permission**
(`CLAUDE_PERMISSION_MODE=bypassPermissions`), so whatever lies in `home` is within its reach.

`container.sh` adds to `BASE/.env` (mode 600) what is missing there: user name, home path, time zone,
history folder and a new random token for the server's cockpit. Token and keys reach only cockpit,
as files in `/run/secrets`, and no shell opened with `docker exec`.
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
- The versions of Claude Code and Codex in the `Dockerfile` are only for the time before the first build.
- **Restart:** `~/.claude/sessions` is emptied at each start. When `tailscale` alone starts again,
  `work` follows about half a minute later. If `tailscale` was down for longer, Docker leaves `work`
  stopped, and it takes `docker compose up -d`.
- **Backup:** the copied folders are in the history. Sign-ins, `node_modules` and build output are
  not, nor is `BASE/tailscale`: after losing them, sign in and build again.
- Do not put Codex settings into `~/.codex/config.toml` there, as the copies overwrite it; the
  image's are in `/etc/codex`. Codex's own sandbox does not work in the container.
- Do not start a project's services there while they run elsewhere with the same keys.

## Cockpit in the container

`standby-app` in `work` follows `home.json`. When it names another commit, or another version of
Claude Code or Codex, and the Mac is active, it does this by itself:

1. It fetches the branches of `home/Developer/cockpit` into a clone in the volume and checks out the
   commit, which must be on a local branch. The Update button installs from `main`, so there it is.
   Nothing in `home` is changed. The commit also changes when the Mac installed only a new page or
   noted new documentation without a restart. The server then builds the whole version all the same,
   and its cockpit restarts.
2. It builds the daemon and the page with at most 4 CPUs, and installs the two tools beside the old ones.
3. **Start test:** the build runs with empty folders on another port. It must say that it is a server on
   standby, refuse work and serve its page. A commit from before the standby existed fails here,
   as it would work beside the Mac.
4. It takes the place of the running build. Only when it answers there does `/app/current` move, so
   after an interruption the old one starts. The last working build stays as `/app/previous`.

If something fails, the running build stays. The same version is tried again after an hour, then ever
less often, at most once a day. While the server is active or the two sides are split, nothing is built.
When cockpit ends by itself, as after a switch, the container starts again, so that nothing its chats
started runs on.

**Dictate** is not there: it needs the speech models of macOS, so the page on the server shows no
microphone.

`tailscale serve` offers it at `https://cockpit-standby.<tailnet>.ts.net`, inside the tailnet only.
The tailnet needs MagicDNS and HTTPS certificates. **The name in a certificate is public** in the
certificate logs, though the address answers only in your tailnet.

`checks` in `status.json`:

| Field | Meaning |
|---|---|
| `at`, `signed_in`, `versions`, `free_bytes`, `problems` | Once a day: sign-ins to Claude, Codex and GitHub, versions, free space of the disk with `home`. For Claude and Codex it sees only that a sign-in is stored; no prompt is sent |
| `history_free_bytes` | Once a day: free space of the disk with the history |
| `build` | The last build: versions, time and `problem`, or null |
| `kept` | The last hourly copy of `home`: time and `problem`, or null |

While the server is active, `keeper` calls `receive.sh keep` every hour. The last 3 stay, and
[one a day](#how-long-copies-are-kept).

```sh
ssh my-server docker logs --tail 50 cockpit-standby-work              # what it did
ssh my-server docker exec cockpit-standby-work tail -50 /app/build.log
ssh my-server docker exec cockpit-standby-work standby-app check      # the daily look, now
```

### Pair

Once the node is approved, run `deploy/standby/pair.sh` on the Mac. It makes both keys and writes
them, with the addresses and the Mac's `COCKPIT_ROLE_FILE`, into `~/.cockpit/env` and `BASE/.env`,
without showing them. The Mac uses them from cockpit's next start on, for example after an update.
`--new` replaces the keys; restart cockpit on the Mac then.

### Token of the server

The server has a token of its own. This puts it on the Mac's clipboard without showing it:

```sh
ssh my-server "sed -n 's/^AGENT_AUTH_TOKEN=//p' BASE/.env" | tr -d '\n' | pbcopy
```

Keep it in your password manager: with the Mac down you cannot sign in on a new device without it.

## Codex data

Do chats copied from the Mac go on in the container? Tested on 2026-12-29 with Claude Code 2.1.357
and Codex 0.180.0, in a throwaway container of the same image with a scratch copy of `home`.

**The container was not signed in, so no real model has answered yet.** The scratch container had no
network. A stand-in for both model services on `127.0.0.1` logged each request and always answered
`STUB-OK`. That shows what the tools find, send and store. It does not show that the real services
accept these chats under the container's own sign-in; the last column says so.

| Test | On the server's side | Real answer |
|---|---|---|
| (a) Claude goes on with a copied chat | **Pass** | open |
| (b) The same, last line cut off | **Pass**, only the cut line is lost | open |
| (c) Codex goes on with a copied thread, copied databases | **Pass** | open |
| (d) Codex log newer than the databases: list and go on | **Pass** | open |
| (d) The same: show the history before going on | **Fail** until `thread/resume` | not needed |
| (e) Codex side question | **Pass** | open |
| (e) Codex turn with full access | **Pass**, the command ran | open |

### Claude Code: (a) and (b)

In the chat's project folder, with a chat of 49 lines:

```sh
claude -p --resume <id> "Remember the word ALPHA. Reply OK." --output-format json --permission-mode bypassPermissions
```

- **(a)** `is_error` was false and the session id the same. The request held all 4 old texts, and a
  second resume also sent the first one's prompt. New lines went to the end of the same file.
- **(b)** With the last line cut in half: the same, 4 of 4. Cut within the last answer: 3 of 4, so
  that answer is gone and the rest is there. The broken line stays in the file on a line of its own
  and did no harm to the second resume. A whole last line without its newline lost nothing.

### Codex: (c), (d) and (e)

Through `codex app-server`, with the calls that cockpit makes: `thread/list` with `cwd`,
`thread/resume` with `"sandbox":"danger-full-access"` and `"excludeTurns":true`, `turn/start` with
`"sandboxPolicy":{"type":"dangerFullAccess"}`, and `thread/turns/list` for the history.

- **(c)** The copied threads were listed. One with 2 turns was resumed, the request held both old
  questions, and it then had 3 turns. This worked on the command line as well:
  `codex exec --dangerously-bypass-approvals-and-sandbox resume <id> "…"`.
- **(d)** One scratch copy added a turn to thread X and made a new thread Y with 2 turns. Its
  `sessions` folder was then put over a fresh copy with the older databases, which had no row for Y.
  - `thread/list` showed X and Y, X with its new date. `thread/resume` and a turn worked for both,
    with or without listing first, and the requests held the turns made elsewhere.
  - But `thread/turns/list`, from which cockpit shows a chat, still gave 2 turns for X instead of 3,
    and **none for Y**, without an error. `thread/read` with `includeTurns` gave the same. So did an
    app-server that was already running when the logs changed, and restarting it did not help.
  - The reason: `thread_history_1.sqlite` keeps the turns, and in `thread_history_projection_state`
    how many bytes of the log it has read. Only `thread/resume` reads on from there. After it, without
    any turn, X had 3 turns and Y 2, also after a restart.
  - Deleting `thread_history_1.sqlite` does not help: every thread then looks empty until it is
    resumed. With the other side's databases copied as well, all turns were there at once.
  - With the end of X's log cut off, it went on too, and the turn made elsewhere was sent.
- **(e)** The side question, as cockpit asks it (`thread/fork` with `"ephemeral":true` and
  `"sandbox":"read-only"`, tools off), sent the old questions and completed. It left no log, no
  listed thread and no turn in the original. In a normal turn with full access, the stand-in asked for
  a command: it ran as user 1000 in the project folder with exit code 0 and wrote a file. The same with
  a read-only sandbox failed with `bwrap: No permissions to create a new namespace`.

### For the return to the Mac

- Bringing back only the logs in `sessions` loses nothing, and Codex lists and continues them. But
  call `thread/resume` once for every added or extended thread, then `thread/unsubscribe`, or cockpit
  shows it without the server's turns.
- Copying the databases back avoids that, but replaces what the Mac's databases gained meanwhile.
- Not tested: a thread that grew on both sides, archived threads, and databases newer than the logs.

### Still to do

After [signing in](#sign-in) to Claude and Codex, repeat the five tests with real answers. Copy the
sign-ins into the scratch copy only while they are fresh: if a tool renews one there, the one in the
real `home` may stop working.

## How long copies are kept

Keep the last 3 copies of each host and the newest of each day for 14 days.
Pruning always preserves the `base` in `role.json`, the copy that `home` is made from,
late copies sent with `--last`, copies listed in `HISTORY/case-conflicts.json`, and copies of a
`home` that had changed although the server was not active.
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
`cargo clippy --all-targets` with warnings as errors, and `cargo test`. The copy tests in
`deploy/standby/test.py` run there too. Files that git ignores,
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
