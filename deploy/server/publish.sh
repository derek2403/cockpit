#!/bin/bash
# Publishes the web page to the home server. See docs/DESIGN.md.
#
# Every version is a directory, public/releases/<id>, and nginx/default.conf names the
# one in use together with the CSP for exactly that build. Replacing that file and
# reloading nginx therefore switches page and policy at once.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
SERVER=${COCKPIT_SERVER:-} # an ssh host name
SERVER_DIR=${COCKPIT_SERVER_DIR:-/srv/projects/cockpit}
TRAEFIK=${COCKPIT_TRAEFIK:-http://127.0.0.1:8080} # as seen from the server
DAEMON_HOST=${COCKPIT_DAEMON_HOST:-}
KEEP=5
DIST=
ACTION=publish
TARGET=

usage() {
    cat <<USAGE
Usage: deploy/server/publish.sh [--dist DIR] [--check] <mac>.<tailnet>.ts.net
       deploy/server/publish.sh --rollback [RELEASE]
       deploy/server/publish.sh --list

  <host>       The daemon's Tailscale name, the only other host the page may contact.
               COCKPIT_DAEMON_HOST can hold it instead.
  --dist DIR   Publish this release build instead of making a new one.
  --check      Build, and test the nginx configuration on the server, but change nothing.
  --rollback   Return to the version in use before the last switch, or to RELEASE.
  --list       List the versions on the server.

COCKPIT_SERVER, the server's ssh host name, has to be set. COCKPIT_SERVER_DIR
($SERVER_DIR) and COCKPIT_TRAEFIK ($TRAEFIK) can be overridden.
USAGE
}

say() { printf '==> %s\n' "$*"; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case $1 in
        --dist)
            [ $# -ge 2 ] || die "--dist needs a directory"
            DIST=$2
            shift
            ;;
        --dist=*) DIST=${1#--dist=} ;;
        --check) ACTION=check ;;
        --list) ACTION=list ;;
        --rollback)
            ACTION=rollback
            case ${2:-} in
                "" | -*) ;;
                *)
                    TARGET=$2
                    shift
                    ;;
            esac
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        -*)
            usage >&2
            exit 2
            ;;
        *) DAEMON_HOST=$1 ;;
    esac
    shift
done

# These reach the server's shell, so allow only characters that mean nothing to it.
matches() { [[ $1 =~ $2 ]]; }
matches "$SERVER" '^[A-Za-z0-9][A-Za-z0-9@._-]*$' || die "set COCKPIT_SERVER to the server's ssh host name"
matches "$SERVER_DIR" '^/[A-Za-z0-9._/-]+$' || die "bad COCKPIT_SERVER_DIR: $SERVER_DIR"
matches "$TRAEFIK" '^https?://[A-Za-z0-9.:-]+$' || die "bad COCKPIT_TRAEFIK: $TRAEFIK"
matches "$TARGET" '^[A-Za-z0-9]*$' || die "bad release name: $TARGET"

# Runs on the server. bash reads all of it before `main` starts, so a dropped
# connection cannot leave it half read.
remote() {
    ssh -o BatchMode=yes "$SERVER" bash -s -- "$SERVER_DIR" "$TRAEFIK" "$KEEP" "$@" <<'REMOTE'
set -euo pipefail
DIR=$1 TRAEFIK=$2 KEEP=$3 ACTION=$4 ID=${5:-}
CONF=nginx/default.conf
HASHED='-[0-9a-f]{12,64}(_bg)?\.[a-z0-9]+$'
switched=0
isnew=0

die() { printf 'error: %s\n' "$*" >&2; exit 1; }
release_of() { sed -n 's/^# release: \([A-Za-z0-9]*\)$/\1/p' "$1" | sed -n 1p; }
# compose and docker must not read this script's stdin.
in_nginx() { docker compose exec -T web nginx "$@" </dev/null; }
install_conf() {
    cp "$1" nginx/.default.conf.new
    chmod 644 nginx/.default.conf.new
    mv -f nginx/.default.conf.new "$CONF"
}

finish() {
    status=$?
    trap - EXIT
    trap '' HUP INT TERM PIPE
    set +e
    if [ "$switched" -eq 1 ]; then
        install_conf "nginx/releases/$old.conf" && in_nginx -t -q && in_nginx -s reload
        if [ $? -eq 0 ]; then
            echo "Put the previous version back: $old" >&2
        else
            echo "COULD NOT RESTORE $old; look at $DIR/$CONF" >&2
        fi
    fi
    if [ "$ACTION" = publish ] && [ -n "$ID" ]; then rm -rf ".incoming-$ID"; fi
    if [ "$status" -ne 0 ] && [ "$isnew" -eq 1 ]; then
        rm -f "nginx/releases/$ID.conf"
        sleep 2 # nginx processes with the failed configuration may still be answering
        rm -rf "public/releases/$ID"
    fi
    exit "$status"
}

get() { curl -sS --noproxy '*' --max-time 10 -H "Host: $domain" "$@"; }
# expect NAME REGEX: the header in $headers matches.
expect() {
    printf '%s\n' "$headers" | grep -iE "^$1: *$2" >/dev/null || die "$path: expected $1: $2"
}

smoke_test() {
    path=/healthz
    [ "$(get -o /dev/null -w '%{http_code}' "$TRAEFIK$path")" = 204 ] || die "/healthz does not answer 204"
    if [ "$ID" = initial ]; then return; fi
    policy=$(sed -n 's/^ *add_header Content-Security-Policy "\(.*\)" always;$/\1/p' "$CONF")
    [ -n "$policy" ] || die "no policy in $CONF"
    # Old workers finish within moments; wait until only the new ones answer.
    seen=0 tries=0
    while [ "$seen" -lt 3 ]; do
        headers=$(get -D - -o /dev/null "$TRAEFIK/" | tr -d '\r')
        if printf '%s\n' "$headers" | grep -ix "x-cockpit-release: $ID" >/dev/null; then
            seen=$((seen + 1))
        else
            seen=0
        fi
        tries=$((tries + 1))
        [ "$tries" -lt 60 ] || die "Traefik does not serve release $ID"
        sleep 0.2
    done
    path=/
    expect cache-control 'no-cache$'
    expect content-type text/html
    printf '%s\n' "$headers" | grep -iF "content-security-policy: $policy" >/dev/null || die "/: wrong policy"
    (cd "public/releases/$ID" && find . -type f) | while IFS= read -r file; do
        path=${file#.}
        get -f "$TRAEFIK$path" | cmp -s - "public/releases/$ID$path" || die "$path: wrong content"
        headers=$(get -H 'Accept-Encoding: gzip' -D - -o /dev/null "$TRAEFIK$path" | tr -d '\r')
        if printf '%s\n' "$path" | grep -E -- "$HASHED" >/dev/null; then
            expect cache-control '.*immutable'
        else
            expect cache-control 'no-cache$'
        fi
        case $path in
            *.wasm)
                expect content-type 'application/wasm$'
                expect content-encoding gzip
                ;;
            *.js) expect content-type '(application|text)/javascript' ;;
            *.css) expect content-type text/css ;;
            *.png) expect content-type 'image/png$' ;;
            *.webmanifest) expect content-type 'application/manifest[+]json$' ;;
        esac
    done
    path=/no-such-file.js
    [ "$(get -o /dev/null -w '%{http_code}' "$TRAEFIK$path")" = 404 ] || die "$path: expected 404"
}

prune() {
    find . -maxdepth 1 -name '.incoming-*' -mmin +60 -exec rm -rf {} +
    n=0
    for id in $(ls -1r public/releases); do
        n=$((n + 1))
        if [ "$n" -le "$KEEP" ] || [ "$id" = "$ID" ] || [ "$id" = "$old" ]; then continue; fi
        rm -rf "public/releases/$id" "nginx/releases/$id.conf"
    done
    for file in public/assets/*; do
        for used in public/releases/*/"${file##*/}"; do
            if [ ! -e "$used" ]; then rm -f "$file"; fi
            break
        done
    done
}

main() {
    umask 022
    cd "$DIR"
    if [ "$ACTION" = check ]; then
        # The configuration comes in base64, since stdin is this script.
        image=$(docker inspect -f '{{.Config.Image}}' "$(docker compose ps -q web </dev/null)" </dev/null)
        printf '%s' "$5" | base64 -d | docker run --rm -i --network none --entrypoint sh "$image" \
            -c 'cat >/etc/nginx/conf.d/default.conf && nginx -t'
        return
    fi
    current=$(release_of "$CONF")
    current=${current:-initial}
    if [ "$ACTION" = list ]; then
        previous=$(cat nginx/releases/previous 2>/dev/null || true)
        for conf in nginx/releases/*.conf; do
            [ -e "$conf" ] || continue
            id=${conf##*/} id=${id%.conf} note=
            if [ "$id" = "$current" ]; then note=' (in use)'; fi
            if [ "$id" = "$previous" ]; then note=' (--rollback returns here)'; fi
            echo "$id$note"
        done
        return
    fi

    trap finish EXIT
    trap 'exit 1' HUP INT TERM PIPE
    exec 9<.
    flock -n 9 || die "another publish is running"
    domain=$(sed -n 's/^APP_DOMAIN=//p' .env | tr -d "\"' ")
    [ -n "$domain" ] || die "no APP_DOMAIN in $DIR/.env"
    [ -n "$(docker compose ps -q web </dev/null)" ] || die "the web container is not running"
    mkdir -p nginx/releases public/releases public/assets
    old=$current

    if [ "$ACTION" = publish ]; then
        [ ! -e "public/releases/$ID" ] || die "release $ID exists"
        isnew=1
        mv ".incoming-$ID/default.conf" "nginx/releases/$ID.conf"
        mv ".incoming-$ID/site" "public/releases/$ID"
        for file in "public/releases/$ID"/*; do
            name=${file##*/}
            if printf '%s\n' "$name" | grep -E -- "$HASHED" >/dev/null && [ ! -e "public/assets/$name" ]; then
                ln "$file" "public/assets/$name"
            fi
        done
    else
        ID=${ID:-$(cat nginx/releases/previous 2>/dev/null || true)}
        [ -n "$ID" ] || die "there is no previous version"
        [ -f "nginx/releases/$ID.conf" ] || die "release $ID is not on the server"
        [ "$ID" != "$old" ] || die "release $ID is already in use"
        [ "$ID" = initial ] || [ -f "public/releases/$ID/index.html" ] || die "release $ID has no files"
    fi

    # Also covers the placeholder that was there before the first release.
    cp "$CONF" "nginx/releases/$old.conf"
    switched=1
    install_conf "nginx/releases/$ID.conf"
    in_nginx -t -q
    in_nginx -s reload
    smoke_test
    printf '%s\n' "$old" >nginx/releases/previous
    switched=0
    prune || echo "warning: could not remove old versions" >&2
    echo "Now serving $ID at https://$domain (before: $old)"
}

main "$@"
exit
REMOTE
}

case $ACTION in
    list | rollback)
        remote "$ACTION" "$TARGET"
        exit
        ;;
esac

DAEMON_HOST=$(printf '%s' "$DAEMON_HOST" | tr '[:upper:]' '[:lower:]')
matches "$DAEMON_HOST" '^([a-z0-9]([a-z0-9-]*[a-z0-9])?\.)+ts\.net$' ||
    die "give the daemon's name, <mac>.<tailnet>.ts.net (from: tailscale serve status), without https://"

WORK=$(mktemp -d "${TMPDIR:-/tmp}/cockpit-publish.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

if [ -z "$DIST" ]; then
    say "Building the page"
    (cd "$REPO" && CARGO_TARGET_DIR=$REPO/target/ui trunk build --release) >"$WORK/build.log" 2>&1 || {
        tail -n 40 "$WORK/build.log" >&2
        die "the build failed; nothing was published"
    }
    DIST=$REPO/dist
fi
[ -f "$DIST/index.html" ] || die "$DIST/index.html not found"
DIST=$(cd "$DIST" && pwd)

# Copies known kinds of web files only, and stops at anything else: this must never
# pick up an env file or a key.
mkdir "$WORK/upload" "$WORK/upload/site"
(cd "$DIST" && find . ! -type d) >"$WORK/files"
while IFS= read -r file; do
    file=${file#./}
    case $file in
        .trunk-lock | .DS_Store | */.DS_Store | _headers) continue ;;
    esac
    [ ! -L "$DIST/$file" ] || die "$file is a symbolic link; not publishing"
    matches "$file" '^[A-Za-z0-9_][A-Za-z0-9._-]*(/[A-Za-z0-9_][A-Za-z0-9._-]*)*$' ||
        die "unexpected file in $DIST: $file"
    case ${file##*/} in
        *.html | *.js | *.css | *.wasm | *.svg | *.png | *.ico | *.woff2 | *.webmanifest | LICENSE*) ;;
        *) die "unexpected file in $DIST: $file" ;;
    esac
    mkdir -p "$WORK/upload/site/$(dirname "$file")"
    cp "$DIST/$file" "$WORK/upload/site/$file"
done <"$WORK/files"
SITE=$WORK/upload/site
INDEX=$SITE/index.html

# Tells the page where the daemon is, in the copy only. The name was checked above.
DAEMON_URL=https://$DAEMON_HOST /usr/bin/perl -0777 -i -pe '
    my $n = s{<meta\s+name="cockpit-daemon"\s+content="[^"]*"\s*/?>}{<meta name="cockpit-daemon" content="$ENV{DAEMON_URL}" />}g;
    die "expected one cockpit-daemon meta tag, found " . ($n || 0) . "\n" if $n != 1;' "$INDEX" ||
    die "cannot put the daemon address into index.html; is the build up to date?"
[ "$(grep -cF "<meta name=\"cockpit-daemon\" content=\"https://$DAEMON_HOST\" />" "$INDEX")" = 1 ] ||
    die "the daemon address did not get into index.html"

# The token goes to grep through a pipe, never as an argument or a message.
for env_file in "$REPO/.env" "$HOME/.cockpit/env"; do
    [ -f "$env_file" ] || continue
    [ -r "$env_file" ] || die "cannot read $env_file to check for its token"
    token=$(sed -n 's/^[[:space:]]*\(export[[:space:]]*\)\{0,1\}AGENT_AUTH_TOKEN[[:space:]]*=[[:space:]]*//p' "$env_file" |
        sed -n '$p' | tr -d "\"'[:space:]")
    [ ${#token} -ge 16 ] || continue
    if grep -rqF -f <(printf '%s\n' "$token") "$SITE"; then
        die "the build contains the token from $env_file; not publishing"
    fi
done
token=

if grep -q '\.well-known/trunk/ws' "$INDEX"; then
    die "this is a \`trunk serve\` build; use \`trunk build --release\`"
fi
[ -f "$SITE/manifest.webmanifest" ] || die "the build has no manifest.webmanifest"
/usr/bin/perl -0777 -ne 'print "$1\n" while m{["\x27]/([\w./-]+\.(?:js|css|wasm|svg|png|ico|webmanifest))["\x27]}g' \
    "$INDEX" "$SITE/manifest.webmanifest" |
    while IFS= read -r file; do
        [ -f "$SITE/$file" ] || die "the page refers to $file, which is missing"
    done

# Trunk starts the wasm from an inline script that changes with every build, so the
# policy allows it by hash. Browsers hash it after turning CRLF and CR into LF.
hashes=$(/usr/bin/perl -MDigest::SHA=sha256_base64 -0777 -ne '
    s/\r\n?/\n/g;
    s/<!--.*?-->//gs;
    while (/<script\b([^>]*)>(.*?)<\/script\s*>/gis) {
        my ($attrs, $body) = ($1, $2);
        next if $attrs =~ /(?:^|\s)src\s*=/i || $body eq "";
        my $h = sha256_base64($body);
        $h .= "=" while length($h) % 4;
        print " \x27sha256-$h\x27";
    }' "$INDEX")
[ -n "$hashes" ] || die "no inline script in $INDEX; is it a trunk build?"

csp="default-src 'none'"
csp="$csp; script-src 'self' 'wasm-unsafe-eval'$hashes"
csp="$csp; style-src 'self' 'unsafe-inline'" # xterm.js sets styles at run time
csp="$csp; img-src 'self' data: https://$DAEMON_HOST; media-src https://$DAEMON_HOST"
csp="$csp; frame-src https://$DAEMON_HOST" # HTML files, which the daemon sends in a sandbox
csp="$csp; font-src 'self'; manifest-src 'self'"
csp="$csp; connect-src 'self' https://$DAEMON_HOST wss://$DAEMON_HOST"
csp="$csp; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"

ID=$(date -u +%Y%m%dT%H%M%SZ)
sed -e "s|__RELEASE__|$ID|g" -e "s|__CSP__|$csp|" "$HERE/nginx/default.conf.template" >"$WORK/upload/default.conf"
chmod -R u=rwX,go=rX "$WORK/upload"

say "Testing the nginx configuration on $SERVER"
remote check "$(base64 <"$WORK/upload/default.conf" | tr -d '\n')"
if [ "$ACTION" = check ]; then
    say "Changed nothing. The policy would be:"
    printf '%s\n' "$csp"
    exit
fi

say "Uploading release $ID"
incoming=$SERVER_DIR/.incoming-$ID
COPYFILE_DISABLE=1 tar -C "$WORK/upload" --format ustar -czf - site default.conf |
    ssh -o BatchMode=yes "$SERVER" \
        "umask 022 && mkdir '$incoming' && { tar -xzf - -C '$incoming' || { rm -rf '$incoming'; exit 1; }; }"
say "Switching to it"
remote publish "$ID"
