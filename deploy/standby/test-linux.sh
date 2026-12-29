#!/bin/bash
# Runs the checks and tests of the daemon on Linux, in a throwaway container on the standby server.
# How to use it: docs/FALLBACK.md
set -euo pipefail

SETTINGS=$HOME/.cockpit/standby/settings.json
REPO=$(cd "$(dirname "$0")/../.." && pwd)

if [ $# -gt 0 ]; then
    echo "Usage: deploy/standby/test-linux.sh" >&2
    exit 2
fi
if [ ! -f "$SETTINGS" ]; then
    echo "$SETTINGS is missing; docs/FALLBACK.md says what belongs in it" >&2
    exit 1
fi
HOST=$(/usr/bin/python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["hosts"][0])' "$SETTINGS")

# --- Runs on the server. Its standard input is the archive, and then stays open as long as the Mac listens. ---
read -r -d '' REMOTE <<'REMOTE' || true
set -euo pipefail
umask 077
name=cockpit-standby-test
image=rust:1.98.1-slim-bookworm
volume=cockpit-standby-build
work= mine= pulled=

cleanup() {
    status=$?
    trap '' HUP INT TERM PIPE
    set +e
    [ -z "$mine" ] || docker rm -f "$name" >/dev/null 2>&1
    [ -z "$pulled" ] || docker image rm "$image" >/dev/null 2>&1
    [ -z "$work" ] || rm -rf "$work"
    [ -z "${watcher:-}" ] || kill "$watcher" 2>/dev/null
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM PIPE

# In the background, because a trap waits for a command in the foreground.
run() { "$@" </dev/null & wait $!; }

work=$(mktemp -d "${TMPDIR:-/tmp}/cockpit-test-linux.XXXXXX")
# With the time of now: cargo goes by it, and would take an older file for one it has built.
tar -xmf - -C "$work"
main=$$
{ cat >/dev/null; kill -TERM "$main"; } <&0 2>/dev/null &
watcher=$!

if docker container inspect "$name" >/dev/null 2>&1; then
    echo "Another test run is going on (container $name)" >&2
    exit 1
fi
if ! docker image inspect "$image" >/dev/null 2>&1; then
    echo "==> Fetching $image"
    pulled=1
    run docker pull -q "$image" >/dev/null
fi

# It ends by itself after two hours, should this script be killed.
mine=1
run docker run -d --rm --init --name "$name" --platform linux/amd64 --cpus 4 --memory 6g --memory-swap 6g \
    --mount "type=volume,src=$volume,dst=/build" --mount "type=bind,src=$work,dst=/src" --workdir /src \
    "$image" sleep 7200 >/dev/null

echo "==> Preparing the container"
run docker exec -e DEBIAN_FRONTEND=noninteractive "$name" sh -euc '
    mkdir -p /build/apt/partial /build/cargo /build/target
    chown "$1" /build/cargo /build/target
    {
        apt-get -qq update
        apt-get -qq -y -o Dir::Cache::archives=/build/apt install --no-install-recommends \
            pkg-config libssl-dev zsh git make python3 perl procps lsof netcat-openbsd ca-certificates
        rustup component add rustfmt clippy
    } >/tmp/prepare.log 2>&1 || { cat /tmp/prepare.log >&2; exit 1; }
    useradd --uid "$1" --create-home --shell /bin/zsh tester
' sh "$(id -u)"

run docker exec -i --user tester -e HOME=/home/tester -e USER=tester -e SHELL=/bin/zsh -e LANG=C.UTF-8 \
    -e CARGO_HOME=/build/cargo -e CARGO_TARGET_DIR=/build/target -e CARGO_TERM_COLOR=never "$name" bash -uc '
    rustc --version --verbose | grep -E "^(rustc|host)"
    failed=
    check() {
        title=$1
        shift
        echo "==> $title"
        "$@" 2>&1 | tee "/tmp/$title.log"
        [ "${PIPESTATUS[0]}" -eq 0 ] || failed="$failed $title"
    }
    check fmt cargo fmt --all --check
    check clippy cargo clippy --locked --keep-going -p cockpit -p protocol --all-targets -- -D warnings
    # One by one, so that a crate that does not build hides nothing of the other.
    check test-protocol cargo test --locked --no-fail-fast -p protocol
    check test-daemon cargo test --locked --no-fail-fast -p cockpit
    check test-copy python3 deploy/standby/test.py
    echo
    echo "==> Result on Linux"
    for title in fmt clippy test-protocol test-daemon test-copy; do
        case " $failed " in
            *" $title "*) echo "FAILED  $title" ;;
            *) echo "ok      $title" ;;
        esac
    done
    grep -hE "^Diff in " /tmp/fmt.log | sort -u
    # Compiler errors as place and message, then the names of failed tests.
    cat /tmp/clippy.log /tmp/test-*.log | awk "
        /^error/ { message = \$0; next }
        message && /^ *--> / { print \$2 \": \" message }
        { message = \"\" }
    " | sort -u -t : -k 1,1 -k 2,2n -k 3
    grep -hE "^test .* FAILED$" /tmp/test-*.log | sort -u
    grep -hE "^FAIL " /tmp/test-copy.log | sort -u
    [ -z "$failed" ]
'
REMOTE

cd "$REPO"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/cockpit-test-linux.XXXXXX")
ssh_pid=
cleanup() {
    exec 3>&-
    [ -z "$ssh_pid" ] || kill "$ssh_pid" 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

# What git tracks or would add. No .env files, not even templates, and nothing that was deleted.
git ls-files -z --cached --others --exclude-standard | sort -zu | while IFS= read -r -d '' file; do
    case /$file in
        */.env | */.env.* | *.env | /target/* | */.dev.vars) continue ;;
    esac
    if [ -e "$file" ] || [ -L "$file" ]; then printf '%s\0' "$file"; fi
done >"$tmp/files"

mkfifo "$tmp/pipe"
ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=8 \
    "$HOST" "exec bash -c $(printf %q "$REMOTE")" <"$tmp/pipe" &
ssh_pid=$!
# Kept open until the end: the server cleans up as soon as it closes.
exec 3>"$tmp/pipe"
COPYFILE_DISABLE=1 tar --no-xattrs --null -T "$tmp/files" -cf - >&3
status=0
wait "$ssh_pid" || status=$?
ssh_pid=
exit "$status"
