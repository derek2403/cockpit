#!/bin/sh
# Starts the work container.
set -u

# These files name running processes. After a start there are none.
sessions=$HOME/.claude/sessions
if [ -d "$sessions" ] && [ ! -L "$sessions" ]; then
    find "$sessions" -mindepth 1 -delete || exit 1
fi
exec standby-app run
