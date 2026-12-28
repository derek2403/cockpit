#!/bin/sh
# First in the PATH of a check. Without a template, the mktemp of macOS ignores TMPDIR and
# uses a folder of the user that the check cannot write.
flags= prefix= named=
while getopts :dp:qt:u-: option; do
  case $option in
    d | q | u) flags="$flags -$option" ;;
    p) ;;
    t) prefix=$OPTARG named=1 ;;
    -) case $OPTARG in
        directory | quiet | dry-run) flags="$flags --$OPTARG" ;;
        tmpdir | tmpdir=*) ;;
        *) exec /usr/bin/mktemp "$@" ;;
      esac ;;
    *) exec /usr/bin/mktemp "$@" ;;
  esac
done
if [ $# -ge $OPTIND ]; then
  # With both a prefix and templates it makes all of them. Too rare to copy.
  exec /usr/bin/mktemp "$@"
fi
[ "$named" ] || prefix=tmp
exec /usr/bin/mktemp $flags "${TMPDIR%/}/$prefix.XXXXXXXXXX"
