#!/bin/sh
# Sends a copy of this Mac to the standby server, or fetches one: copy.sh --help
# What is copied and how it is kept: docs/FALLBACK.md
here=$(cd "$(dirname "$0")" && pwd) || exit 1
exec nice -n 10 /usr/bin/python3 -I "$here/standby.py" copy "$@"
