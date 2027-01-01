#!/bin/sh
# cockpit wrote this file and writes it anew, so changes here are lost.
#
# git finds it through core.hooksPath in the environment of the agents and terminals that
# cockpit starts. Before a commit it looks for secrets in what is staged. Then it runs the hook
# that the repository would have run without cockpit, with the same arguments and input.
own=__OWN__
cockpit=__COCKPIT__
hook=${0##*/}

# Takes cockpit's entry out of git's settings in the environment. From here on they are those
# of the repository, also for whatever its hook starts.
count=${GIT_CONFIG_COUNT:-0}
case $count in *[!0-9]*) count=0 ;; esac
i=0
while [ "$i" -lt "$count" ]; do
    eval "key=\${GIT_CONFIG_KEY_$i-} value=\${GIT_CONFIG_VALUE_$i-}"
    case $key in [Cc][Oo][Rr][Ee].[Hh][Oo][Oo][Kk][Ss][Pp][Aa][Tt][Hh])
        if [ "$value" = "$own" ]; then
            if [ "$i" -eq "$((count - 1))" ]; then
                unset "GIT_CONFIG_KEY_$i" "GIT_CONFIG_VALUE_$i"
                count=$i
                GIT_CONFIG_COUNT=$count
            else
                # The entries after it keep their numbers, so this one only loses its meaning.
                eval "GIT_CONFIG_KEY_$i=cockpit.hooks GIT_CONFIG_VALUE_$i=forwarded"
            fi
        fi
        ;;
    esac
    i=$((i + 1))
done
[ "$count" -gt 0 ] || unset GIT_CONFIG_COUNT

# Never twice in one chain of hooks, whatever the settings say.
case ":${COCKPIT_HOOKS_SEEN-}:" in *":$own:"*) exit 0 ;; esac
COCKPIT_HOOKS_SEEN=${COCKPIT_HOOKS_SEEN-}:$own
export COCKPIT_HOOKS_SEEN

if [ "$hook" = pre-commit ] && [ -x "$cockpit" ]; then
    "$cockpit" check-commit </dev/null
    case $? in
    0) ;;
    1) exit 1 ;;
    *) echo "cockpit: the check for secrets did not work, so this commit goes on without it" >&2 ;;
    esac
fi

# Where the repository keeps its hooks: its own core.hooksPath, or the folder in its git
# directory. A path that is not absolute starts where git runs hooks, which is here.
dir=$(git rev-parse --git-path hooks 2>/dev/null) || exit 0
[ -n "$dir" ] || exit 0
[ "$dir" != "$own" ] || exit 0
if [ -f "$dir/$hook" ] && [ -x "$dir/$hook" ]; then
    exec "$dir/$hook" "$@"
fi
exit 0
