#!/bin/sh
# Takes copies of the Mac in, keeps their history and hands them out: receive.sh --help
# What is copied and how it is kept: docs/FALLBACK.md
here=$(cd "$(dirname "$0")" && pwd) || exit 1
exec nice -n 10 /usr/bin/python3 -I "$here/standby.py" receive "$@"
