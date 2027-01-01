# Setting up cockpit

This guide takes you from a fork to a signed-in cockpit running on your own Mac, then covers
the optional features, updates and removal.

cockpit runs on **macOS only**. It runs as you, from the time you log in to the Mac's desktop.

> [!WARNING]
> Whoever has cockpit's access token has a shell on your Mac. Treat the token and the login
> URL like a password, and keep the daemon on loopback or inside your own Tailscale network.

## 1. Prerequisites

| What | How to get it | Notes |
| --- | --- | --- |
| Xcode Command Line Tools | `xcode-select --install` | Brings the compiler and `git`. |
| Rust 1.91 or later | [rustup.rs](https://rustup.rs) | Use the rustup installer, so that the Update button finds `cargo`. |
| WebAssembly target | `rustup target add wasm32-unknown-unknown` | The interface is compiled to WebAssembly. |
| Trunk | `brew install trunk` or `cargo install trunk --locked` | Builds the interface. |
| Claude Code | [Install guide](https://docs.claude.com/en/docs/claude-code/setup) | Run `claude` once and **sign in** before you install cockpit. Tested with 2.1.357. |

`openssl`, which makes the access token, comes with macOS. Node is not needed to build
cockpit. The first build downloads dependencies, so you need to be online.

Optional, and each can be added later:

| What | For |
| --- | --- |
| [Codex CLI](https://github.com/openai/codex), signed in with `codex login` | Codex chats |
| [GitHub CLI](https://cli.github.com), signed in with `gh auth login` | Pull requests |
| [Tailscale](https://tailscale.com) | Using cockpit from other devices, and dev site previews |

Open a new terminal after installing these, then check that they are found:

```sh
cargo --version && trunk --version && claude --version
rustup target list --installed | grep wasm32-unknown-unknown
```

## 2. Fork and clone

Fork the repository on GitHub, then clone your fork:

```sh
mkdir -p ~/Developer
cd ~/Developer
git clone https://github.com/<you>/cockpit.git
cd cockpit
git remote add upstream https://github.com/derek2403/cockpit.git
```

The Update button relies on three things, so it is best to set them up now:

- Clone with Git. A downloaded ZIP cannot be updated from the page.
- Keep the branch name `main`.
- Leave the clone where it is after installing. If you move it, run the installer again.

A clone inside your home folder, outside Documents and Desktop, avoids macOS privacy prompts.

## 3. Install

Run this from Terminal.app or over ssh:

```sh
deploy/install.sh
```

The first build takes a few minutes. The script then:

- installs the program, the interface and your settings in `~/.cockpit`;
- writes `~/.cockpit/env` with a new random access token;
- adds a LaunchAgent, `local.cockpit`, which starts cockpit when you log in;
- starts it at <http://127.0.0.1:4123> and checks that it answers.

macOS may ask on the Mac's screen whether cockpit may open folders such as Documents.

The script expects `~/Developer` to exist, which the commands above take care of. To start
somewhere else, change `WATCH_ROOT` in `~/.cockpit/env` and run the script again.

## 4. Sign in and send your first prompt

```sh
~/.cockpit/bin/cockpit-login
```

This copies your login URL to the clipboard. Paste it into the browser's address bar. Then:

1. Open a project folder.
2. If cockpit asks **Trust this folder?**, confirm it. Prompts are refused until you do.
   Folders you already trusted in Claude Code are not asked about again.
3. Send a prompt.

Folders must be inside your home folder. Hidden folders, `~/Library` and the home folder
itself cannot be opened.

## 5. Settings

Settings are in `~/.cockpit/env`, one `KEY=value` per line. Put a value that contains spaces
or a dollar sign in single quotes.

| Setting | What it does |
| --- | --- |
| `WATCH_ROOT` | Where the dialog for opening a folder starts. |
| `CLAUDE_DIR` | Claude Code's data folder, usually `~/.claude`. |
| `BIND_ADDR` | Address to listen on. Keep the default, `127.0.0.1:4123`. |
| `AGENT_AUTH_TOKEN` | The access token, at least 32 characters. A new one signs out [every device](#signed-in-devices). |
| `CLAUDE_BIN` | Full path of `claude`. |
| `CODEX_BIN` | Path of `codex`, if it is not found by itself. |
| `TAILSCALE_BIN` | Path of `tailscale`, if it is not found by itself. |
| `CLAUDE_PERMISSION_MODE` | Permission mode for prompts from the web, such as `acceptEdits`. Unset, your Claude Code settings decide. |
| `ALLOWED_ORIGIN` | Only for [hosting the page yourself](#appendix-hosting-the-page-on-your-own-server). |
| `COCKPIT_TERMINAL_KEEP_MINUTES` | How long a terminal outlives its page. 30 by default. |
| `COCKPIT_COMMIT_CHECK` | `off` lets agents and terminals commit without the [check for secrets](#the-check-for-secrets). On by default. |
| `COCKPIT_TAKE_OVER` | `on` lets a [standby server](#a-standby-server) take over. Off by default. |

Leave `COCKPIT_STATE_DIR` and `UI_DIR` as the installer wrote them.

After a change, restart cockpit. This ends running prompts and terminals:

```sh
launchctl kickstart -k gui/$(id -u)/local.cockpit
```

cockpit does not read your shell profile, so variables exported in `~/.zshrc` do not reach it.

## 6. Optional features

### Use it from a tablet, phone or another computer

1. Install Tailscale on the Mac and on the other device, and sign in to the same tailnet.
2. Turn on MagicDNS and HTTPS Certificates on the DNS page of the Tailscale admin console.
3. On the Mac, run `tailscale serve --bg 4123`. With the Tailscale app, the command may be at
   `/Applications/Tailscale.app/Contents/MacOS/Tailscale`.
4. Open the `https://<mac>.<tailnet>.ts.net` address it prints.
5. On the Mac, run `~/.cockpit/bin/cockpit-login --copy` and paste the token into the sign-in
   form on the other device.

Leave `BIND_ADDR` on loopback. The Mac has to be awake and logged in to be reached; **Keep
awake** in cockpit helps, but closing the lid still puts it to sleep.

To install cockpit as an app on an iPad or iPhone, add it to the home screen.

### Signed-in devices

- Each browser or app exchanges the access token for a sign-in of its own and keeps only that.
  Devices from before do so by themselves the next time cockpit loads there. Reload pages that
  were open during that update: until then they use the access token, and signing out does not
  reach them.
- **Settings → Devices** lists them. **Sign out** ends that device at once: its chats, terminals,
  screen, notifications and previews. What runs on the Mac goes on.
- Scripts, the permission hook and the installer keep using the access token itself.

If a device is lost:

1. On another device, open **Settings → Devices** and sign it out. Remove it from your tailnet
   too.
2. If somebody could have used it unlocked, or it is not in the list, also replace the access
   token: whoever has a shell on the Mac can read it. Set `AGENT_AUTH_TOKEN` in
   `~/.cockpit/env` to the output of `openssl rand -hex 32` and restart cockpit
   ([section 5](#5-settings)). This signs out every device; sign in again with
   `cockpit-login`.

### A standby server

A home server can stand in when the Mac is down. It holds a copy of your projects and chats, made
every 5 minutes, and runs a cockpit of its own on standby. Read [docs/FALLBACK.md](docs/FALLBACK.md)
first: the copies are **not encrypted**, and Claude Code runs there without asking for permission.

You need ssh access with a key to a Linux server on x86_64 with Docker and Compose, and Tailscale set
up as above. In your clone, on the Mac:

1. Write `~/.cockpit/standby/settings.json`, as [described there](docs/FALLBACK.md#set-up), then run
   `deploy/standby/install.sh`. It starts the copies.
2. After the first copy, run `deploy/standby/container.sh`.
3. [Sign in](docs/FALLBACK.md#sign-in) on the server to Tailscale, Claude, Codex and GitHub, and
   switch off the key expiry of `cockpit-standby` in the Tailscale console.
4. Run `deploy/standby/pair.sh`, then press **Update** in cockpit. With nothing to update, restart
   cockpit ([section 5](#5-settings)).
5. The server builds the same version by itself, now and after every update. The first build takes
   10 to 20 minutes.
6. On each device open the server's address, which `pair.sh` prints, and sign in with
   [the server's token](docs/FALLBACK.md#token-of-the-server). On an iPad or iPhone add it to the home
   screen, open it from there and turn on notifications. Keep the token in your password manager.
7. Take over is off at first, and has to be switched on at both ends. Once both hosts run the same
   version, begin with the server, using its ssh name and the `base` from `settings.json`:

   ```sh
   ssh my-server "cd BASE && sed -i '/^COCKPIT_TAKE_OVER=/d' .env && echo COCKPIT_TAKE_OVER=on >>.env && docker compose up -d --no-build work"
   ```

   On the Mac, add the line `COCKPIT_TAKE_OVER=on` to `~/.cockpit/env` and restart cockpit
   ([section 5](#5-settings)). Without it the Mac stays active, whatever the server says.

   From then on the server tells your devices when the Mac stops answering. On the server's page,
   switch on **Notify this device** on each device that should hear it. A Mac that goes to sleep with
   nothing running and **Keep awake** off is normal and not told.

The badge on the logo shows whether you are looking at the Mac or the server. Press the logo to
choose the other one from the list. That only changes which cockpit you look at: work moves to
the other host only with **Take over** and **Return to Mac**.

#### Take over: go on without the Mac

1. Open the server's cockpit on your phone or tablet. It says **The Mac is active**. Look at the age of
   the last copies.
2. Press **Take over**. If the Mac is on, it stops its work and sends a last copy first.
3. If the Mac does not answer, press **Confirm take over**. The server then starts from the last copy,
   so the Mac's last minutes may be missing there. They stay on the Mac.
4. After a few seconds your projects appear. A chat that was running is marked as interrupted: open it
   and write what it should do next.

A Mac that comes back stays on standby and changes nothing. Closing the lid counts as down.

#### Return to the Mac

1. Close terminals and programs on the Mac that work in your projects, then press **Return to Mac** on
   either host. If it says that the server has only just taken over, wait a few seconds.
2. Wait for **Returned to the Mac** and read the list. If the return stops half way, press
   **Resume return**.
3. Press **Confirm return**. Until then no new copies are sent to the server.

What changed only on the server is in its place. If a project changed on both, the Mac's version stays
and the server's is in `~/Cockpit Returned/<project> <date>`. That happens easily when the Mac went to
sleep in the middle of work. To join the two, tell a chat in the project the full path of that folder
and ask it to read the files there; without the path it may only write what it remembers. More on
[what returns and how](docs/FALLBACK.md#return-to-mac).

#### Restore a copy by hand

For a file that was deleted or spoiled, or for a new Mac. This never overwrites anything:

```sh
~/.cockpit/standby/copy.sh --list                                                     # oldest first
~/.cockpit/standby/copy.sh --fetch latest --to ~/restored --only Developer/my-project
~/.cockpit/standby/copy.sh --fetch <id> --to ~/restored-all                           # everything
```

The folder has to be new or empty. Compare, then move what you need into place yourself. Wallet keys are
blank in the copies and have to be filled in again, keys quoted in chats are overwritten, and `node_modules` and the like are left out. What to watch for with chats,
databases and worktrees is in [Restore](docs/FALLBACK.md#restore).

### Dev site previews

With Tailscale set up as above, cockpit can open what runs at localhost on the Mac from any
device in your tailnet. It runs `tailscale serve` itself on ports 8443 to 8450.

### Permission questions from your editor or terminal

cockpit can also answer when Claude Code asks for permission outside it. This adds one hook
to Claude Code's settings. See the change first, then make it:

```sh
~/.cockpit/bin/cockpit hooks install --dry-run
~/.cockpit/bin/cockpit hooks install
```

### Wake the Mac for scheduled prompts

```sh
sudo ~/.cockpit/bin/cockpit wake install
```

This lets cockpit schedule wake times with `pmset` without a password, and nothing else.

### Notifications

Turn them on in cockpit, on an `https` address or on the Mac itself. There are no keys to
create. On an iPad or iPhone (iOS 16.4 or later), add cockpit to the home screen first.

They also tell you when a command in a terminal ends that ran for 30 seconds or more, unless a
device shows that terminal. A switch below turns this off, for all your devices.

### Dictate prompts

The microphone in the prompt box needs macOS 26 or later on the Mac, and the Command Line Tools for
macOS 26 when cockpit is installed. Otherwise the installer says that Dictate is left out, and the
page shows no microphone. After an upgrade, run `deploy/install.sh` again from Terminal.app.

- The browser asks whether cockpit may use the microphone of the device you speak into. That needs
  the `https` address, or the Mac itself. Safari may ask again on later visits, unless you allow
  the microphone for cockpit in its settings for the website.
- cockpit on the Mac needs no permission of its own, as only the browser listens. If you dictate on
  the Mac itself, macOS may ask once for that browser. To change the answer, open **System Settings
  → Privacy & Security → Microphone**.
- The languages are those that macOS has for turning speech into text. Some are on the Mac already.
  The first time you choose another one, macOS downloads its model from Apple.
- The recording goes only to your Mac. It is kept in memory while it is turned into text.

### See the Mac's screen

Turn on **System Settings → General → Sharing → Screen Sharing**, then sign in from the page
with a Mac user who is allowed to share the screen.

### Codex, pull requests and Brain

- **Codex**: install it, run `codex login`, then restart cockpit ([section 5](#5-settings)).
  If cockpit still does not find it, set `CODEX_BIN`.
- **Pull requests**: run `gh auth login`. Publish your branch before you open one.
- **Committing and pushing** use your own Git setup and cannot ask for a password, so set
  `user.name` and `user.email`, and use an SSH key or a credential helper.
- **Brain** needs no setup. See [what it does](README.md#brain). For clusters that work at the
  same time on branches of their own, the project needs Git, at least one commit and no
  uncommitted changes. Their copies are in `~/Cockpit Worktrees`, without files that Git ignores,
  such as `.env` and `node_modules`. More on [working at the same time](docs/BRAIN.md#from-plan-to-run).

### The check for secrets

Before a commit, cockpit looks for keys, tokens and values of your `.env` files in what is staged.
If it finds any, nothing is committed and you see the places, by name only. In the page you can
then choose **Commit anyway** for this one commit.

Agents and terminals that cockpit starts are checked by a Git hook. Your repositories and your Git
settings are not changed, and hooks of your own still run. Three things to know:

- To skip the check once in a terminal, put `COCKPIT_COMMIT_CHECK=off` before `git commit`.
  Agents are told to ask you first.
- Tools that install Git hooks, such as lefthook, pre-commit or Git LFS, cannot do so there. Put
  `GIT_CONFIG_COUNT=0` before their install command, or use a terminal outside cockpit.
  `git lfs track` does not even say so: run `GIT_CONFIG_COUNT=0 git lfs install --local` once in a
  new repository, or its large files are not pushed.
- `git commit --no-verify` skips it, as it skips every hook. Git before 2.31 does not know this
  way to set a hook, so there is no check with it.

`cockpit check-commit` runs the same check by hand in any repository.

## 7. Update

Bring the new commits into your local `main`:

```sh
cd ~/Developer/cockpit
git switch main
git fetch upstream
git merge upstream/main
```

Then press **Update** in cockpit, or run `deploy/install.sh` again from Terminal.app.

The Update button never contacts GitHub: it compares what is installed with your local
`main`. After **Sync fork** on GitHub, run `git pull` first. It also needs a clone without
uncommitted changes to tracked files. Your settings are kept.

The new version is built while you go on working. It is installed once no chat or terminal
is busy, as cockpit restarts for it.

If only the screen changes, the dialog says so. Then the new page is installed as soon as it is
built, cockpit does not restart, and nothing is interrupted. Other open pages offer to reload.

## 8. Uninstall

If you added them, remove the hook and the wake permission first:

```sh
~/.cockpit/bin/cockpit hooks uninstall
sudo ~/.cockpit/bin/cockpit wake uninstall
```

Then:

```sh
deploy/uninstall.sh          # keeps settings, state and logs
deploy/uninstall.sh --purge  # removes those too
```

`--purge` leaves a few files behind, such as `logs/update.log` and your `after-update`
script. To remove everything that is left, delete the `~/.cockpit` folder.

Claude Code's own data in `~/.claude` is not deleted. If you ran `tailscale serve`, turn it
off with `tailscale serve reset`, which clears everything Tailscale serves on the Mac.

## Troubleshooting

The log is `~/.cockpit/logs/daemon.log`. The Update button writes to
`~/.cockpit/logs/update.log`.

| Problem | What to do |
| --- | --- |
| `claude is not on your PATH` | Open a new terminal and check `command -v claude`. A shell alias does not count. |
| The disk is almost full | Open the Mac page and look at **Storage**. Build files and downloads there can be cleared; they are made again when needed. |
| `missing Rust target` | `rustup target add wasm32-unknown-unknown` |
| `WATCH_ROOT=… is not a directory` | Create the folder or change the setting, then run the installer again. |
| `port 4123 is in use` | Stop the other program, or change `BIND_ADDR`. |
| The installer refuses a cockpit terminal | Run it from Terminal.app or over ssh. |
| Prompts fail after a Node upgrade | Point `CLAUDE_BIN` at the new `claude`, then restart. |
| Signed out, or a new device | `~/.cockpit/bin/cockpit-login`, with `--copy` for another device. |

## Development

For a development daemon beside an installed one:

```sh
cp .env.example .env
```

In `.env`, set your paths, a token from `openssl rand -hex 32`, and these three, so that it
does not collide with the installed copy:

```sh
BIND_ADDR=127.0.0.1:4124
UI_DIR=dist
COCKPIT_STATE_DIR=/Users/you/.cockpit-dev
```

Then:

```sh
trunk build
cargo run -p cockpit -- --env-file .env
```

Checks:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
CARGO_TARGET_DIR=target/wasm-check cargo clippy -p ui --target wasm32-unknown-unknown -- -D warnings
cargo test --workspace
```

The tests use stand-ins for Claude, Codex and Tailscale; the Codex one needs `python3`. On macOS 26
one test also builds the real helper for Dictate and gives it a file made by `say`, without a sound.

`cargo run` does not build that helper. To have Dictate in a development daemon, build it and set
`COCKPIT_SPEECH_BIN` in `.env` to its full path:

```sh
xcrun swiftc -parse-as-library -O -target "$(uname -m)-apple-macosx26.0" \
    -o target/debug/cockpit-speech deploy/speech.swift
```

Builds for development pile up and can reach many gigabytes. With no build running, you can
delete `target/debug`, `target/wasm32-unknown-unknown` and `target/wasm-check`; the next build
makes them again and takes longer. The Update button builds in `target/release` and `target/ui`.

## Appendix: hosting the page on your own server

You do not need this. The daemon already serves the page. It is for serving the interface
from your own domain while the daemon stays on your Mac, and it assumes a particular server:

- reachable by ssh with a key, with Docker Compose, `curl` and `flock`;
- Traefik on an external Docker network named `proxy`, with an entrypoint named `web`;
- HTTPS provided in front of it, which the compose file does not set up.

The page is public unless you put a login in front of it. The daemon still asks for the
token.

1. Copy `deploy/server/` to `/srv/projects/cockpit` on the server.
2. There, create `.env` with `APP_DOMAIN=cockpit.yourdomain.com` and run
   `docker compose up -d`.
3. On the Mac, set up `tailscale serve` as above, set
   `ALLOWED_ORIGIN=https://cockpit.yourdomain.com` in `~/.cockpit/env`, and restart.
4. Check, then publish:

```sh
COCKPIT_SERVER=<ssh-host> deploy/server/publish.sh --check <mac>.<tailnet>.ts.net
COCKPIT_SERVER=<ssh-host> deploy/server/publish.sh <mac>.<tailnet>.ts.net
```

`publish.sh --help` covers rollback and the settings for another folder or Traefik address.
To publish after every update, put the command in an executable `~/.cockpit/after-update`.

## License

cockpit is released under the [MIT License](LICENSE).
