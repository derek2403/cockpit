#!/bin/bash
# Stops cockpit and removes the program. Settings and state stay unless --purge.
# Claude Code's own data under ~/.claude is never touched.
set -euo pipefail

LABEL=local.cockpit
PREFIX=$HOME/.cockpit
PURGE=0

usage() {
    cat <<EOF
Usage: deploy/uninstall.sh [--purge] [--prefix DIR]

  --purge        Also delete the env file (with its token), state and logs.
  --prefix DIR   Where cockpit was installed, if not ~/.cockpit.
EOF
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case $1 in
        --purge) PURGE=1 ;;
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

case $PREFIX in
    /*) ;;
    *) die "--prefix must be an absolute path" ;;
esac
PREFIX=${PREFIX%/}

# Without the program the hook could not be removed as easily, and would fail each time.
if [ -x "$PREFIX/bin/cockpit" ] &&
    "$PREFIX/bin/cockpit" hooks uninstall --dry-run 2>/dev/null | grep "would change" >/dev/null; then
    die "Claude Code's settings still have the hook; run this first: $PREFIX/bin/cockpit hooks uninstall"
fi

# With a scratch HOME the loaded agent is somebody else's: the real installation.
SERVICE=gui/$(id -u)/$LABEL
if [ "$HOME" = "$(eval "printf '%s' ~$(id -un)")" ] && launchctl print "$SERVICE" >/dev/null 2>&1; then
    launchctl bootout "$SERVICE" 2>/dev/null || true
    tries=0
    while launchctl print "$SERVICE" >/dev/null 2>&1; do
        tries=$((tries + 1))
        [ "$tries" -le 60 ] || die "launchd did not stop $SERVICE"
        sleep 0.5
    done
    echo "Stopped $LABEL"
fi
rm -f "$HOME/Library/LaunchAgents/$LABEL.plist"

rm -f "$PREFIX/bin/cockpit" "$PREFIX/bin/cockpit.new"
rm -f "$PREFIX/bin/cockpit-speech" "$PREFIX/bin/cockpit-speech.new"
rm -f "$PREFIX/bin/cockpit-login" "$PREFIX/bin/cockpit-login.new"
if [ -f "$PREFIX/ui/index.html" ]; then rm -rf "$PREFIX/ui"; fi
rm -rf "$PREFIX/ui.new" "$PREFIX/ui.old"
rmdir "$PREFIX/bin" 2>/dev/null || true

if [ "$PURGE" -eq 1 ]; then
    if [ -f "$PREFIX/signing/cockpit.keychain-db" ]; then
        security delete-keychain "$PREFIX/signing/cockpit.keychain-db" || true
        rm -rf "$PREFIX/signing" "$PREFIX/signing.new"
    fi
    if [ -f "$PREFIX/env" ]; then
        rm -f "$PREFIX/env" "$PREFIX/env.new" "$PREFIX/logs/daemon.log" "$PREFIX/logs/daemon.log.1"
        # Read only, so that no tool installs its hooks in there.
        chmod -R u+w "$PREFIX/state/source.git-hooks" 2>/dev/null || true
        rm -rf "$PREFIX/state"
    fi
    rmdir "$PREFIX/logs" "$PREFIX" 2>/dev/null || true
    echo "Removed cockpit and its settings"
elif [ -d "$PREFIX" ]; then
    echo "Removed cockpit. Settings, state and logs are still in $PREFIX (--purge deletes them)"
else
    echo "Removed cockpit"
fi
