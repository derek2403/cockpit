#!/bin/sh
# Stands in for the real CLI: same arguments, stream and transcript shapes. The prompt
# picks the behaviour. Files in $HOME let a test look inside and hold a run open.
echo "$@" > "$HOME/args"
env > "$HOME/env"
id=$3
prompt=$(cat)
dir="$CLAUDE_CONFIG_DIR/projects/$(pwd -P | sed 's/[^a-zA-Z0-9]/-/g')"
log="$dir/$id.jsonl"

record() { mkdir -p "$dir"; printf '%s\n' "$1" >> "$log"; }
delta() {
    printf '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"%s"}}}\n' "$1"
}
wait_for() { while [ ! -e "$HOME/$1" ]; do sleep 0.02; done; }

if [ "$2" = --resume ] && [ ! -e "$log" ]; then
    echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found"]}'
    exit 1
fi
case $prompt in
crash)
    echo "something broke" >&2
    exit 3
    ;;
stubborn)
    trap '' INT
    touch "$HOME/started"
    while :; do sleep 0.1; done
    ;;
esac

record "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"$prompt\"},\"cwd\":\"$(pwd -P)\",\"timestamp\":\"2026-12-24T00:00:00.000Z\"}"
echo '{"type":"system","subtype":"init"}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"m1","content":[]}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}'
delta "Hel"
delta "lo "
if [ "$prompt" = hold ]; then
    touch "$HOME/started"
    wait_for go
fi
delta "there"
record '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Hello there"}]}}'
echo '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","content":[{"type":"text","text":"Hello there"}]}}'
echo '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}'
if [ "$prompt" = flood ]; then
    awk 'BEGIN {
        text = sprintf("%4000s", "")
        for (i = 0; i < 6000; i++)
            printf "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"f%d\",\"content\":\"%s\"}]}}\n", i, text
    }'
    touch "$HOME/flooded"
    wait_for go
fi
if [ "$prompt" = huge ]; then
    printf '{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"'
    head -c 6000000 /dev/zero | tr '\0' x
    echo '"}]}}'
else
    echo '{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"files"}]}}'
fi
echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"utilization":0.25,"resetsAt":1798070400}}}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Hello there"}'
