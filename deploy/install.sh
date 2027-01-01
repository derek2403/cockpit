#!/bin/bash
# Builds cockpit and installs it as a LaunchAgent. Safe to run again to upgrade.
set -euo pipefail

LABEL=local.cockpit
REPO=$(cd "$(dirname "$0")/.." && pwd)
PREFIX=$HOME/.cockpit
LOAD=1
BUILD=1
INSTALL=1
UI_ONLY=0

usage() {
    cat <<EOF
Usage: deploy/install.sh [--no-load] [--prefix DIR] [--ui-only] [--build-only | --built]

  --no-load      Install every file, including the LaunchAgent plist, but leave
                 launchd alone. The agent then starts at your next login.
  --prefix DIR   Install under DIR instead of ~/.cockpit.
  --build-only   Build, and install nothing. The daemon does this while chats still run.
  --built        Install what --build-only has built from the same commit.
  --ui-only      Only the page, into a cockpit that is installed already. The daemon
                 goes on, so this is for commits that change nothing it is built from.
                 With --build-only or --built, only that half.

An executable file named after-update in the --prefix directory is run at the end, in
the directory of the sources.

HOME decides where the LaunchAgent goes and which paths a new env file gets, so
  HOME=/some/scratch/dir deploy/install.sh --no-load
is a complete dry run.
EOF
}

say() { printf '==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case $1 in
        --no-load) LOAD=0 ;;
        --build-only) INSTALL=0 ;;
        --built) BUILD=0 ;;
        --ui-only) UI_ONLY=1 ;;
        --prefix)
            [ $# -ge 2 ] || die "--prefix needs a directory"
            PREFIX=$2
            shift
            ;;
        --prefix=*) PREFIX=${1#--prefix=} ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
    shift
done

[ "$BUILD$INSTALL" != 00 ] || die "--build-only and --built exclude each other"
case $PREFIX in
    /*) ;;
    *) die "--prefix must be an absolute path" ;;
esac
PREFIX=${PREFIX%/}

ENV_FILE=$PREFIX/env
BIN=$PREFIX/bin/cockpit
SPEECH=$PREFIX/bin/cockpit-speech
LOG_FILE=$PREFIX/logs/daemon.log
PLIST=$HOME/Library/LaunchAgents/$LABEL.plist
SERVICE=gui/$(id -u)/$LABEL

WORK=$(mktemp -d "${TMPDIR:-/tmp}/cockpit-install.XXXXXX")
DAEMON_BUILD=
UI_BUILD=
SPEECH_BUILD=
cleanup() {
    if [ -n "$DAEMON_BUILD" ]; then kill "$DAEMON_BUILD" 2>/dev/null || true; fi
    if [ -n "$UI_BUILD" ]; then kill "$UI_BUILD" 2>/dev/null || true; fi
    if [ -n "$SPEECH_BUILD" ]; then kill "$SPEECH_BUILD" 2>/dev/null || true; fi
    rm -rf "$WORK"
}
trap cleanup EXIT
trap_signals() {
    trap 'exit 130' INT
    trap 'exit 143' TERM HUP
}
trap_signals

# Value of KEY in the installed env file; like the daemon, the last one wins.
env_get() {
    sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*//p" "$ENV_FILE" | sed -n '$p' |
        sed -e 's/[[:space:]]*$//' -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/"
}

# A path setting with a leading ~/ expanded, as the daemon does.
env_path() {
    local value
    value=$(env_get "$1")
    case $value in
        \~/*) value=$HOME/${value#??} ;;
    esac
    printf '%s\n' "$value"
}

# Quotes a value for the env file, where bare spaces and dollar signs are special.
env_quote() {
    case $1 in
        *\'*) die "cannot put this path in the env file, because it contains a quote: $1" ;;
        *[!A-Za-z0-9_./@%+-]*) printf "'%s'" "$1" ;;
        *) printf '%s' "$1" ;;
    esac
}

# The daemon refuses to start with this problem, so do not swap a working one for it.
bad_setting() {
    if [ "$LOAD" -eq 1 ]; then die "$1; correct it in $ENV_FILE and run this again"; fi
    warn "$1; correct it in $ENV_FILE"
}

is_loaded() { launchctl print "$SERVICE" >/dev/null 2>&1; }

# True when this script runs in a terminal opened from cockpit itself.
inside_daemon() {
    local daemon pid
    daemon=$(launchctl print "$SERVICE" 2>/dev/null | sed -n 's/^[[:space:]]*pid = //p' | sed -n '1p')
    [ -n "$daemon" ] || return 1
    pid=$$
    while [ -n "$pid" ] && [ "$pid" -gt 1 ]; do
        [ "$pid" != "$daemon" ] || return 0
        pid=$(ps -o ppid= -p "$pid" | tr -d ' ')
    done
    return 1
}

# launchd gets a fixed path, so prefer one that survives upgrades: under mise, the
# `lts` alias instead of the exact node version. The mise shim is no good, because
# it fails in projects that pin another node version.
resolve_claude() {
    local found real installs alias
    found=$(command -v claude || true)
    case $found in
        */mise/shims/*)
            real=$(mise which claude 2>/dev/null || true)
            if [ -x "$real" ]; then found=$real; fi
            ;;
    esac
    case $found in
        /*/installs/node/*/bin/claude)
            installs=${found%/installs/node/*}/installs/node
            for alias in lts latest; do
                if [ "$installs/$alias/bin/claude" -ef "$found" ]; then
                    found=$installs/$alias/bin/claude
                    break
                fi
            done
            ;;
    esac
    case $found in
        /*) printf '%s\n' "$found" ;;
        *) return 1 ;;
    esac
}

# Why this Mac cannot build the helper for Dictate, if so. Without the Command Line Tools
# xcrun would open a window.
no_speech() {
    local version
    version=$(sw_vers -productVersion 2>/dev/null || true)
    version=${version%%.*}
    if [ "${version:-0}" -lt 26 ]; then
        echo "it needs macOS 26 or later"
    elif ! xcode-select -p >/dev/null 2>&1 || ! xcrun --find swiftc >/dev/null 2>&1; then
        echo "there is no swiftc; run: xcode-select --install"
    else
        return 1
    fi
}

# Puts ui.new in the place of ui. Nothing may end this half way, as a running daemon
# serves that folder, and there would be no page left.
swap_ui() {
    trap '' INT TERM HUP
    if [ -d "$PREFIX/ui" ]; then mv "$PREFIX/ui" "$PREFIX/ui.old"; fi
    mv "$PREFIX/ui.new" "$PREFIX/ui" || {
        if [ -d "$PREFIX/ui.old" ]; then mv "$PREFIX/ui.old" "$PREFIX/ui"; fi
        die "cannot put the page in place"
    }
    rm -rf "$PREFIX/ui.old"
    trap_signals
}

stage_ui() {
    rm -rf "$PREFIX/ui.new" "$PREFIX/ui.old"
    cp -R "$REPO/dist" "$PREFIX/ui.new"
    rm -f "$PREFIX/ui.new/.trunk-lock"
}

# For the Update button: where this came from, and which commit it is.
note_source() {
    if [ -n "$COMMIT" ]; then
        # In one step, as the daemon and the copies to a standby server read it any time.
        printf '%s\n' "$REPO" "$COMMIT" "$PREFIX" >"$PREFIX/state/source.new"
        mv -f "$PREFIX/state/source.new" "$PREFIX/state/source"
    else
        rm -f "$PREFIX/state/source"
    fi
}

after_update() {
    if [ -x "$PREFIX/after-update" ]; then
        say "Running $PREFIX/after-update"
        "$PREFIX/after-update" || warn "$PREFIX/after-update failed"
    fi
}

# Text -> XML-escaped, then escaped for the replacement side of sed's s|||.
plist_value() {
    printf '%s' "$1" |
        sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' |
        sed -e 's/[\\&|]/\\&/g'
}

[ "$(uname -s)" = Darwin ] || die "this installer is for macOS"
[ "$(id -u)" -ne 0 ] || die "run this as yourself, not with sudo"
real_home=$(eval "printf '%s' ~$(id -un)")
if [ "$HOME" != "$real_home" ]; then
    # A scratch HOME has no Rust toolchain of its own.
    export RUSTUP_HOME=${RUSTUP_HOME:-$real_home/.rustup} CARGO_HOME=${CARGO_HOME:-$real_home/.cargo}
fi
if [ "$LOAD$INSTALL$UI_ONLY" = 110 ]; then
    [ "$HOME" = "$real_home" ] || die "HOME is not your home directory; use --no-load"
    if inside_daemon; then
        die "this terminal belongs to cockpit and would close half way; use Terminal.app or ssh"
    fi
fi
COMMIT=$(git -C "$REPO" rev-parse --verify -q HEAD 2>/dev/null || true)
# Which commit the build in the target directory is of.
BUILT=$REPO/target/built-commit
BUILT_UI=$REPO/target/built-ui-commit
if [ "$UI_ONLY" -eq 1 ]; then
    [ -n "$COMMIT" ] || die "--ui-only needs a Git checkout"
    [ -x "$BIN" ] && [ -d "$PREFIX/state" ] || die "cockpit is not installed in $PREFIX; leave out --ui-only"
    BUILT=$BUILT_UI
fi
if [ "$BUILD" -eq 0 ]; then
    [ -n "$COMMIT" ] && [ "$(cat "$BUILT" 2>/dev/null)" = "$COMMIT" ] ||
        die "there is no finished build of this commit; run --build-only first"
fi
for tool in cargo trunk openssl; do
    command -v "$tool" >/dev/null || die "$tool is not installed (cargo from rustup.rs, trunk from brew)"
done
if command -v rustup >/dev/null &&
    ! (cd "$REPO" && rustup target list --installed) | grep -x wasm32-unknown-unknown >/dev/null; then
    die "missing Rust target; run: rustup target add wasm32-unknown-unknown"
fi

cd "$REPO"
BUILT_BIN=${CARGO_TARGET_DIR:-$REPO/target}/release/cockpit
BUILT_SPEECH=$BUILT_BIN-speech
if [ "$BUILD" -eq 1 ]; then
    mkdir -p "$REPO/target"
    # Both kinds of build write to dist, so only the last one is there to be installed.
    rm -f "$REPO/target/built-commit" "$BUILT_UI"
    if [ "$UI_ONLY" -eq 1 ]; then
        say "Building the UI"
    else
        say "Building the daemon and the UI (the first build takes a few minutes)"
        cargo build --release --locked -p cockpit >"$WORK/daemon.log" 2>&1 &
        DAEMON_BUILD=$!
        # Never one of another commit. cockpit works without it, so nothing here ends the build.
        rm -f "$BUILT_SPEECH"
        if why=$(no_speech); then
            warn "Dictate is left out: $why"
        else
            # Or it would be built for the macOS of the SDK, which can be newer than this one.
            mkdir -p "${BUILT_SPEECH%/*}"
            xcrun swiftc -parse-as-library -O -target "$(uname -m)-apple-macosx26.0" \
                -o "$BUILT_SPEECH" deploy/speech.swift >"$WORK/speech.log" 2>&1 &
            SPEECH_BUILD=$!
        fi
    fi
    CARGO_TARGET_DIR=$REPO/target/ui trunk build --release >"$WORK/ui.log" 2>&1 &
    UI_BUILD=$!
    failed=
    if [ -n "$DAEMON_BUILD" ]; then wait "$DAEMON_BUILD" || failed="$failed daemon"; fi
    DAEMON_BUILD=
    wait "$UI_BUILD" || failed="$failed ui"
    UI_BUILD=
    if [ -n "$SPEECH_BUILD" ] && ! wait "$SPEECH_BUILD"; then
        rm -f "$BUILT_SPEECH"
        tail -n 20 "$WORK/speech.log" >&2
        warn "Dictate is left out: its helper could not be built"
    fi
    SPEECH_BUILD=
    for part in $failed; do
        printf -- '--- %s build ---\n' "$part" >&2
        tail -n 40 "$WORK/$part.log" >&2
    done
    [ -z "$failed" ] || die "build failed:$failed (nothing was installed)"
fi
[ "$UI_ONLY" -eq 1 ] || [ -x "$BUILT_BIN" ] || die "the build did not produce $BUILT_BIN"
[ -f "$REPO/dist/index.html" ] || die "the build did not produce $REPO/dist/index.html"
if [ "$BUILD" -eq 1 ] && [ -n "$COMMIT" ]; then printf '%s\n' "$COMMIT" >"$BUILT"; fi
if [ "$INSTALL" -eq 0 ]; then
    say "Built. Nothing was installed."
    exit 0
fi

if [ "$UI_ONLY" -eq 1 ]; then
    say "Installing the page into $PREFIX"
    stage_ui
    swap_ui
    note_source
    say "Installed. The daemon was left alone."
    after_update
    exit 0
fi

say "Installing into $PREFIX"
mkdir -p "$PREFIX"
chmod 700 "$PREFIX"
mkdir -p "$PREFIX/bin" "$PREFIX/logs" "$PREFIX/state" "$(dirname "$PLIST")"

if [ -e "$ENV_FILE" ]; then
    say "Keeping your settings in $ENV_FILE"
    chmod 600 "$ENV_FILE"
else
    claude=$(resolve_claude) || die "claude is not on your PATH; install Claude Code first"
    watch_root=$(env_quote "$HOME/Developer")
    claude_dir=$(env_quote "$HOME/.claude")
    codex_bin=$(env_quote "$(command -v codex || echo codex)")
    claude_bin=$(env_quote "$claude")
    state_dir=$(env_quote "$PREFIX/state")
    ui_dir=$(env_quote "$PREFIX/ui")
    # Builtins only from here on: a command's arguments are visible to every process.
    token=$(openssl rand -hex 32)
    [ ${#token} -eq 64 ] || die "openssl did not produce a token"
    (
        umask 077
        while IFS= read -r line || [ -n "$line" ]; do
            case $line in
                WATCH_ROOT=*) line=WATCH_ROOT=$watch_root ;;
                CLAUDE_DIR=*) line=CLAUDE_DIR=$claude_dir ;;
                AGENT_AUTH_TOKEN=*) line=AGENT_AUTH_TOKEN=$token ;;
                CODEX_BIN=*) line=CODEX_BIN=$codex_bin ;;
                CLAUDE_BIN=*) line=CLAUDE_BIN=$claude_bin ;;
                COCKPIT_STATE_DIR=*) line=COCKPIT_STATE_DIR=$state_dir ;;
                UI_DIR=*) line=UI_DIR=$ui_dir ;;
            esac
            printf '%s\n' "$line"
        done <"$REPO/.env.example" >"$ENV_FILE.new"
    )
    unset token
    mv "$ENV_FILE.new" "$ENV_FILE"
    say "Created $ENV_FILE with a new random token"
    say "Using claude at $claude"
fi
watch_root=$(env_path WATCH_ROOT)
if [ -n "$watch_root" ] && [ ! -d "$watch_root" ]; then
    bad_setting "WATCH_ROOT=$watch_root is not a directory"
fi
claude=$(env_path CLAUDE_BIN)
case $claude in
    */*) [ -x "$claude" ] || bad_setting "CLAUDE_BIN=$claude is not an executable file" ;;
esac

# Everything is staged next to its destination, so the swap below is only renames.
cp "$BUILT_BIN" "$BIN.new"
chmod 755 "$BIN.new"
# So that macOS keeps what the user has allowed, such as opening Documents.
if ! "$REPO/deploy/sign.sh" "$PREFIX" "$BIN.new"; then
    warn "could not sign cockpit; macOS will ask again for access to Documents and the like"
fi
rm -f "$SPEECH.new"
if [ -x "$BUILT_SPEECH" ]; then
    cp "$BUILT_SPEECH" "$SPEECH.new"
    chmod 755 "$SPEECH.new"
    # So that it stays the same program to macOS after an update.
    "$REPO/deploy/sign.sh" "$PREFIX" "$SPEECH.new" local.cockpit.speech ||
        warn "could not sign the helper for Dictate"
fi
cp "$REPO/deploy/login-url.sh" "$PREFIX/bin/cockpit-login.new"
chmod 755 "$PREFIX/bin/cockpit-login.new"
stage_ui

agent_path=$HOME/.local/bin:$HOME/.local/share/mise/shims:$HOME/.cargo/bin
agent_path=$agent_path:/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin
agent_path=$agent_path:/usr/bin:/bin:/usr/sbin:/sbin
sed -e "s|__BIN__|$(plist_value "$BIN")|" \
    -e "s|__ENV_FILE__|$(plist_value "$ENV_FILE")|" \
    -e "s|__LOG_FILE__|$(plist_value "$LOG_FILE")|" \
    -e "s|__HOME__|$(plist_value "$HOME")|" \
    -e "s|__PATH__|$(plist_value "$agent_path")|" \
    "$REPO/deploy/$LABEL.plist" >"$WORK/agent.plist"
plutil -lint -s "$WORK/agent.plist" || die "the rendered LaunchAgent is not a valid plist"

# BIND_ADDR may list several addresses; the first is as good as any for the checks.
bind_addr=$(env_get BIND_ADDR | sed -e 's/,.*//' -e 's/[[:space:]]//g')
bind_addr=${bind_addr:-127.0.0.1:4123}
if [ "$LOAD" -eq 1 ]; then
    if is_loaded; then
        say "Stopping the running daemon (this ends its prompts and terminals)"
        launchctl bootout "$SERVICE" 2>/dev/null || true
        tries=0
        while is_loaded; do
            tries=$((tries + 1))
            [ "$tries" -le 60 ] || die "launchd did not stop $SERVICE"
            sleep 0.5
        done
    fi
    holder=$(lsof -nP -t -iTCP:"${bind_addr##*:}" -sTCP:LISTEN 2>/dev/null | sed -n '1p' || true)
    [ -z "$holder" ] || die "port ${bind_addr##*:} is in use by process $holder; stop it and run this again"
fi

mv -f "$BIN.new" "$BIN"
# One from before may not fit this version.
if [ -x "$SPEECH.new" ]; then mv -f "$SPEECH.new" "$SPEECH"; else rm -f "$SPEECH"; fi
mv -f "$PREFIX/bin/cockpit-login.new" "$PREFIX/bin/cockpit-login"
swap_ui
note_source
cp "$WORK/agent.plist" "$PLIST"
chmod 644 "$PLIST"

if [ "$LOAD" -eq 0 ]; then
    say "Installed. The daemon was not started. To start it now:"
    printf '    launchctl bootstrap gui/%s %q\n' "$(id -u)" "$PLIST"
    exit 0
fi

# launchd appends to this file for ever; keep one old copy once it gets big.
if [ -f "$LOG_FILE" ] && [ "$(stat -f %z "$LOG_FILE")" -gt 10485760 ]; then
    mv -f "$LOG_FILE" "$LOG_FILE.1"
fi

say "Starting the daemon"
launchctl enable "$SERVICE"
launchctl bootstrap "gui/$(id -u)" "$PLIST" ||
    die "launchctl could not load $PLIST (you must be logged in to the Mac's desktop)"

healthy=0
tries=0
while [ "$tries" -lt 40 ]; do
    if curl -fsS --noproxy '*' --max-time 2 "http://$bind_addr/api/health" >/dev/null 2>&1; then
        healthy=1
        break
    fi
    tries=$((tries + 1))
    sleep 0.5
done
if [ "$healthy" -eq 0 ]; then
    printf -- '--- end of %s ---\n' "$LOG_FILE" >&2
    tail -n 20 "$LOG_FILE" >&2 || true
    die "the daemon is not answering on http://$bind_addr/api/health"
fi
# The header goes through stdin, so the token never appears in curl's arguments.
printf 'header = "Authorization: Bearer %s"\n' "$(env_get AGENT_AUTH_TOKEN)" |
    curl -fsS --noproxy '*' --max-time 5 -K - "http://$bind_addr/api/usage" >/dev/null ||
    die "the daemon is up but rejects the token in $ENV_FILE"

say "cockpit is running at http://$bind_addr"
after_update
cat <<EOF

To sign in, copy your personal login URL to the clipboard and paste it into the
browser's address bar:

    $PREFIX/bin/cockpit-login

It has the form http://$bind_addr/#token=... The part after # is never sent to a
server, so it does not reach any log. Treat the URL like a password.

Optional: also answer here when Claude Code asks for permission in an editor or a
terminal. This adds a hook to Claude Code's settings; see first what it would change:

    $BIN hooks install --dry-run
EOF
