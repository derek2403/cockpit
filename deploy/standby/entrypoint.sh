#!/bin/sh
# Keeps the work container up. Work comes in through docker exec.
set -u
trap 'exit 0' TERM INT

# These files name running processes. After a start there are none.
sessions=$HOME/.claude/sessions
if [ -d "$sessions" ] && [ ! -L "$sessions" ]; then
    find "$sessions" -mindepth 1 -delete || exit 1
fi

# The network belongs to the tailscale container. When that starts again this one is left without,
# and only a start of its own brings it into the new network. Docker tries that once, and it fails
# while tailscale is down, so give tailscale time to come back first.
while [ -e /sys/class/net/eth0 ]; do
    sleep 5 &
    wait $!
done
sleep 30 &
wait $!
echo "The network is gone; starting again" >&2
exit 1
