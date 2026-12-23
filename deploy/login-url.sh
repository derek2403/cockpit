#!/bin/bash
# Installed as ~/.claude-deck/bin/claude-deck-login. Puts the login URL, or only the
# token, on the clipboard, so it stays out of the terminal, shell history and `ps`.
set -euo pipefail

usage() {
    cat <<EOF
Usage: claude-deck-login [--print] [ORIGIN]
       claude-deck-login --copy

Without options, copies a login URL for the browser on this Mac.

  --copy    Copy only the access token, to paste into the sign-in form of the hosted
            page or on another device such as an iPad.
  --print   Write the URL to standard output instead of the clipboard.
  ORIGIN    Where the UI is on this Mac, for example http://localhost:4123.
            Default: the daemon's own address, http://127.0.0.1:4123.
EOF
}

PRINT=0
COPY=0
ORIGIN=
for arg in "$@"; do
    case $arg in
        --print) PRINT=1 ;;
        --copy) COPY=1 ;;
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
if [ "$COPY" -eq 1 ] && { [ "$PRINT" -eq 1 ] || [ -n "$ORIGIN" ]; }; then
    usage >&2
    exit 2
fi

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

is_loopback() {
    local pattern='^https?://(127\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}|localhost|\[::1\])(:[0-9]{1,5})?$'
    [[ $1 =~ $pattern ]]
}

token=$(env_get AGENT_AUTH_TOKEN)
if [ -z "$token" ]; then
    echo "error: AGENT_AUTH_TOKEN is not set in $ENV_FILE" >&2
    exit 1
fi

if [ "$COPY" -eq 1 ]; then
    printf '%s' "$token" | pbcopy
    cat <<EOF
The access token is on the clipboard. Treat it like a password.

  1. Open cockpit on the device and log in there first, if it asks you to.
  2. Only when cockpit itself asks for the access token, paste it.

An iPad or iPhone with the same Apple Account can paste what this Mac has copied.
Copy something else afterwards.
EOF
    exit
fi

# A browser takes the part after # along when a page redirects to a login on another
# site, which would hand that site the token. So links are only for this Mac.
if [ -z "$ORIGIN" ]; then
    for address in $(env_get BIND_ADDR | tr ',' ' '); do
        if is_loopback "http://$address"; then
            ORIGIN=http://$address
            break
        fi
        ORIGIN=${ORIGIN:-http://$address}
    done
    ORIGIN=${ORIGIN:-http://127.0.0.1:4123}
fi
if ! is_loopback "$ORIGIN"; then
    echo "error: login URLs are only for this Mac, not for $ORIGIN." >&2
    echo "Use --copy instead: log in at that address first, then paste the token." >&2
    exit 2
fi

login_url() {
    printf '%s/#token=' "$ORIGIN"
    printf '%s' "$token" | /usr/bin/perl -pe 's/([^A-Za-z0-9_.~-])/sprintf("%%%02X", ord $1)/ge'
}

if [ "$PRINT" -eq 1 ]; then
    login_url
    echo
else
    login_url | pbcopy
    echo "The login URL for $ORIGIN is on the clipboard. Treat it like a password."
fi
