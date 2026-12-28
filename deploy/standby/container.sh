#!/bin/bash
# Installs the standby container on the server, or upgrades it, and starts it.
# Needs install.sh and a first copy before. Sign-ins are made by hand: docs/FALLBACK.md
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
SETTINGS=$HOME/.cockpit/standby/settings.json
if [ $# -ne 0 ]; then
    echo "Usage: deploy/standby/container.sh" >&2
    exit 2
fi
setting() { /usr/bin/python3 -I -c 'import json, sys; v = json.load(open(sys.argv[1]))[sys.argv[2]]; print(v if isinstance(v, str) else v[0])' "$SETTINGS" "$1"; }
HOST=$(setting hosts)
SERVER=$(setting base)
case $SERVER in
    *[!A-Za-z0-9/._-]* | "" | [!/]*) echo "base in $SETTINGS is not a plain absolute path" >&2; exit 1 ;;
esac
case $HOME in
    *[!A-Za-z0-9/._-]*) echo "The home folder's path has characters that .env cannot hold" >&2; exit 1 ;;
esac

umask 077
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
cp "$HERE/compose.yaml" "$HERE/Dockerfile" "$HERE/entrypoint.sh" "$HERE/.dockerignore" "$HERE/.env.example" "$TMP"
zone=$(readlink /etc/localtime)
printf 'STANDBY_USER=%s\nSTANDBY_HOME=%s\nSTANDBY_TZ=%s\n' "$(id -un)" "$HOME" "${zone#*/zoneinfo/}" >"$TMP/env"
git config --global user.name >"$TMP/git-name"
git config --global user.email >"$TMP/git-email"

# Only settings known to hold neither a command nor a secret.
/usr/bin/python3 -I - "$HOME/.claude/settings.json" "$TMP/claude.json" <<'PY'
import json, sys
KEEP = {
    "agentPushNotifEnabled", "attribution", "autoCompactWindow", "effortLevel", "enableWorkflows",
    "includeCoAuthoredBy", "language", "model", "modelSettings", "permissions",
    "skipDangerousModePermissionPrompt", "switchModelsOnFlag", "theme", "tui", "ultracode",
}
old = json.load(open(sys.argv[1]))
with open(sys.argv[2], "w") as f:
    json.dump({k: v for k, v in old.items() if k in KEEP}, f, indent=2)
print("Claude settings left out:", ", ".join(sorted(set(old) - KEEP)) or "none")
PY

COPYFILE_DISABLE=1 tar --no-xattrs -C "$TMP" -cf - . |
    ssh -o BatchMode=yes "$HOST" "umask 077; mkdir -p $SERVER/new-container && tar -xf - -C $SERVER/new-container"
ssh -o BatchMode=yes "$HOST" "bash -s -- $SERVER" <<'REMOTE'
set -euo pipefail
umask 077
cd "$1"
if [ ! -d home/.claude ] || [ ! -d control ]; then
    echo "There is no copy of the Mac here yet; run install.sh first" >&2
    exit 1
fi
mkdir -p tailscale
new=new-container
[ -e .env ] || mv "$new/env" .env
chmod 600 .env
mv -f "$new/compose.yaml" "$new/Dockerfile" "$new/entrypoint.sh" "$new/.dockerignore" "$new/.env.example" .
docker compose config --quiet </dev/null
docker compose build </dev/null
docker compose up -d </dev/null
# Written from inside, where a link in home cannot lead to files of the server.
work() { docker compose exec -T work "$@"; }
work sh -c 'umask 077; cat >"$HOME/.claude/settings.json.new" && mv -f "$HOME/.claude/settings.json.new" "$HOME/.claude/settings.json"' <"$new/claude.json"
work git config --global user.name "$(cat "$new/git-name")" </dev/null
work git config --global user.email "$(cat "$new/git-email")" </dev/null
rm -f "$new/env" "$new/claude.json" "$new/git-name" "$new/git-email"
rmdir "$new"
docker compose ps </dev/null
REMOTE
