#!/bin/bash
# Makes the two keys with which the Mac and the standby server ask each other who is active, and
# writes them into ~/.cockpit/env here and into .env on the server. Shows neither.
# Safe to run again: it keeps keys that are there. With --new it makes new ones.
set -euo pipefail

ENV_FILE=$HOME/.cockpit/env
SETTINGS=$HOME/.cockpit/standby/settings.json
NEW=0
case ${1:-} in
    "") ;;
    --new) NEW=1 ;;
    *) echo "Usage: deploy/standby/pair.sh [--new]" >&2; exit 2 ;;
esac
setting() { /usr/bin/python3 -I -c 'import json, sys; v = json.load(open(sys.argv[1]))[sys.argv[2]]; print(v if isinstance(v, str) else v[0])' "$SETTINGS" "$1"; }
HOST=$(setting hosts)
SERVER=$(setting base)
case $SERVER in
    *[!A-Za-z0-9/._-]* | "" | [!/]*) echo "base in $SETTINGS is not a plain absolute path" >&2; exit 1 ;;
esac

ts=$(command -v tailscale || echo /Applications/Tailscale.app/Contents/MacOS/Tailscale)
name() { /usr/bin/python3 -I -c 'import json, sys; print(((json.load(sys.stdin).get("Self") or {}).get("DNSName") or "").rstrip("."))'; }
mac=$("$ts" status --json --peers=false | name)
server=$(ssh -o BatchMode=yes "$HOST" docker exec cockpit-standby-tailscale tailscale status --json --peers=false | name)
case $mac in *.ts.net) ;; *) echo "This Mac has no Tailscale name" >&2; exit 1 ;; esac
case $server in *.ts.net) ;; *) echo "The server's node is not signed in to Tailscale yet: docs/FALLBACK.md" >&2; exit 1 ;; esac

# Values go through files and pipes only, as arguments can be seen by every process.
umask 077
TMP=$(mktemp -d)
trap 'rm -rf "$TMP" "$ENV_FILE.new"' EXIT
/usr/bin/python3 -I - "$ENV_FILE" "$TMP/server" "$NEW" "https://$mac" "https://$server" "$HOME/.cockpit/standby/role.json" <<'PY'
import os, re, secrets, sys
path, out, new, mac, server, role = sys.argv[1:]
KEYS = ("COCKPIT_ROLE_FILE", "COCKPIT_PEER_URL", "COCKPIT_PEER_KEY", "COCKPIT_PEER_SEND_KEY")
lines = open(path).read().splitlines()
have = {}
for line in lines:
    m = re.match(r"\s*([A-Z_]+)\s*=\s*(\S*)\s*$", line)
    if m and m[1] in KEYS:
        have[m[1]] = m[2].strip("'\"")
def key(name):
    old = have.get(name, "")
    return old if new == "0" and re.fullmatch(r"[0-9a-f]{64}", old) else secrets.token_hex(32)
mine, theirs = key("COCKPIT_PEER_KEY"), key("COCKPIT_PEER_SEND_KEY")
quote = lambda v: v if re.fullmatch(r"[\w./@%+-]+", v) else "'%s'" % v
kept = [l for l in lines if not re.match(r"\s*(%s)\s*=" % "|".join(KEYS), l)]
kept += ["COCKPIT_ROLE_FILE=" + quote(role), "COCKPIT_PEER_URL=" + server, "COCKPIT_PEER_KEY=" + mine, "COCKPIT_PEER_SEND_KEY=" + theirs]
with open(path + ".new", "w") as f:
    f.write("\n".join(kept) + "\n")
with open(out, "w") as f:
    f.write("COCKPIT_PEER_URL=%s\nCOCKPIT_PEER_KEY=%s\nCOCKPIT_PEER_SEND_KEY=%s\n" % (mac, theirs, mine))
PY
# The server first: if that fails, nothing has changed here.
ssh -o BatchMode=yes "$HOST" "set -e; umask 077; cd $SERVER; { grep -v '^COCKPIT_PEER_' .env; cat; } >.env.new; mv -f .env.new .env; docker compose up -d --no-build --no-deps --force-recreate work </dev/null" <"$TMP/server"
mv -f "$ENV_FILE.new" "$ENV_FILE"
echo "Paired. The Mac uses it from cockpit's next start on."
echo "Mac:    https://$mac"
echo "Server: https://$server"
