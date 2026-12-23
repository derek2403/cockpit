#!/bin/bash
# Installed as ~/.claude-deck/bin/claude-deck-login. Puts the login URL on the
# clipboard, so the token stays out of the terminal, shell history and `ps`.
set -euo pipefail

usage() {
    cat <<EOF
Usage: claude-deck-login [--print] [ORIGIN]

  --print   Write the URL to standard output instead of the clipboard.
  ORIGIN    Where the UI is, for example https://my-mac.my-tailnet.ts.net.
            Default: the daemon's own address, http://127.0.0.1:4123.
EOF
}

PRINT=0
ORIGIN=
for arg in "$@"; do
    case $arg in
        --print) PRINT=1 ;;
        -h | --help)
            usage
            exit 0
            ;;
        http://* | https://*) ORIGIN=${arg%/} ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
done

ENV_FILE=$(cd "$(dirname "$0")/.." && pwd)/env
if [ ! -r "$ENV_FILE" ]; then
    echo "error: cannot read $ENV_FILE" >&2
    exit 1
fi

# Value of KEY in the env file; like the daemon, the last one wins.
env_get() {
    sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*//p" "$ENV_FILE" | sed -n '$p' |
        sed -e 's/[[:space:]]*$//' -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/"
}

token=$(env_get AGENT_AUTH_TOKEN)
if [ -z "$token" ]; then
    echo "error: AGENT_AUTH_TOKEN is not set in $ENV_FILE" >&2
    exit 1
fi
bind_addr=$(env_get BIND_ADDR | sed -e 's/,.*//' -e 's/[[:space:]]//g')
ORIGIN=${ORIGIN:-http://${bind_addr:-127.0.0.1:4123}}

if [ "$PRINT" -eq 1 ]; then
    printf '%s/#token=%s\n' "$ORIGIN" "$token"
else
    printf '%s/#token=%s' "$ORIGIN" "$token" | pbcopy
    echo "The login URL for $ORIGIN is on the clipboard. Treat it like a password."
fi
