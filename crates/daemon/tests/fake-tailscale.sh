#!/bin/sh
# Stands in for `tailscale`. Its configuration is one file per HTTPS port in $HOME/ts/web, and
# what it says about itself is $HOME/ts/status.json.
ts=$HOME/ts
printf '%s\n' "$*" >>"$ts/calls"
[ "$TAILSCALE_BE_CLI" = 1 ] && [ -z "$AGENT_AUTH_TOKEN" ] || exit 9

case "$*" in
"status --json --peers=false")
    [ -f "$ts/status.json" ] || { echo "failed to connect" >&2; exit 1; }
    cat "$ts/status.json"
    ;;
"serve status --json")
    [ -f "$ts/status.json" ] || { echo "failed to connect" >&2; exit 1; }
    tcp= web= sep=
    for file in "$ts"/web/*; do
        [ -f "$file" ] || continue
        port=${file##*/}
        tcp="$tcp$sep\"$port\":{\"HTTPS\":true}"
        web="$web$sep\"mac.tail1.ts.net:$port\":{\"Handlers\":{\"/\":{\"Proxy\":\"$(cat "$file")\"}}}"
        sep=,
    done
    printf '{"TCP":{%s},"Web":{%s},"AllowFunnel":{%s}}\n' "$tcp" "$web" "$(cat "$ts/funnel" 2>/dev/null)"
    ;;
"serve --bg --https="*" http://127.0.0.1:"*)
    if [ -f "$ts/serve-is-off" ]; then
        echo "Serve is not enabled on your tailnet. To enable, visit:"
        echo "    https://login.tailscale.com/f/serve?node=x"
        exec sleep 60
    fi
    port=${3#--https=}
    printf %s "$4" >"$ts/web/$port"
    [ -f "$ts/late-funnel" ] && printf '"mac.tail1.ts.net:%s":true' "$port" >"$ts/funnel"
    exit 0
    ;;
"serve --https="*" --set-path=/ off")
    port=${2#--https=}
    [ -f "$ts/web/$port" ] || { echo "error: handler does not exist" >&2; exit 1; }
    rm "$ts/web/$port"
    ;;
*)
    echo "unexpected: $*" >&2
    exit 2
    ;;
esac
