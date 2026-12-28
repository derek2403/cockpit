#!/bin/bash
# Installs copy.sh on this Mac and receive.sh on the server, and starts the timer.
# Safe to run again to upgrade. With --no-load the timer is not started.
set -euo pipefail

LABEL=local.cockpit.standby
HERE=$(cd "$(dirname "$0")" && pwd)
MAC=$HOME/.cockpit/standby
SETTINGS=$MAC/settings.json
PLIST=$HOME/Library/LaunchAgents/$LABEL.plist
SERVICE=gui/$(id -u)/$LABEL

LOAD=1
case ${1:-} in
    "") ;;
    --no-load) LOAD=0 ;;
    *) echo "Usage: deploy/standby/install.sh [--no-load]" >&2; exit 2 ;;
esac

if [ ! -f "$SETTINGS" ]; then
    echo "First write $SETTINGS; docs/FALLBACK.md says what belongs in it" >&2
    exit 1
fi
setting() { /usr/bin/python3 -I -c 'import json, sys; v = json.load(open(sys.argv[1]))[sys.argv[2]]; print(v if isinstance(v, str) else v[0])' "$SETTINGS" "$1"; }
HOST=$(setting hosts)
SERVER=$(setting base)
case $SERVER in
    *[!A-Za-z0-9/._-]* | "" | [!/]*) echo "base in $SETTINGS is not a plain absolute path" >&2; exit 1 ;;
esac

# Files go in by renaming, so that a run in progress keeps the version it has read.
mkdir -p "$MAC" "$HOME/.cockpit/logs"
chmod 700 "$MAC"
for f in rules.py engine.py standby.py copy.sh; do
    cp "$HERE/$f" "$MAC/$f.new"
    mv -f "$MAC/$f.new" "$MAC/$f"
done

# The new files are unpacked next to the old ones first.
COPYFILE_DISABLE=1 tar --no-xattrs -C "$HERE" -cf - rules.py engine.py standby.py receive.sh -C "$MAC" settings.json |
    ssh -o BatchMode=yes "$HOST" "set -e; umask 077; mkdir -p $SERVER/new; cd $SERVER/new; tar -xf -; mv -f rules.py engine.py standby.py receive.sh settings.json ..; cd ..; rmdir new"

sed "s|__HOME__|$HOME|g" "$HERE/$LABEL.plist" >"$PLIST.new"
plutil -lint -s "$PLIST.new"
mv -f "$PLIST.new" "$PLIST"
if [ "$LOAD" -eq 1 ]; then
    launchctl bootout "$SERVICE" 2>/dev/null || true
    for _ in $(seq 40); do launchctl print "$SERVICE" >/dev/null 2>&1 || break; sleep 0.25; done
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
    echo "The timer runs. Log: $HOME/.cockpit/logs/standby.log"
fi
