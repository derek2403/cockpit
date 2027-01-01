#!/bin/sh
# Stands in for the real CLI: same arguments, stream and transcript shapes. The prompt
# picks the behaviour. Files in $HOME let a test look inside and hold a run open.
note() { echo '{"type":"result","subtype":"success","is_error":false,"num_turns":0,"result":"","origin":{"kind":"task-notification"}}'; }
if [ "$1" = plugin ]; then
    off="$HOME/plugin-off"
    case "$2" in
        disable) [ "$3 $4 $5" = "files@shop --scope user" ] && : > "$off" ;;
        enable) rm -f "$off" ;;
    esac
    [ -e "$off" ] && on=false || on=true
    printf '[{"id":"files@shop","displayName":"Files","summary":"Finds files","scope":"user","enabled":%s,"installPath":"private"},{"id":"fixed@org","scope":"managed","enabled":true}]' "$on"
    exit 0
fi
case " $* " in *" --fork-session --session-id "*)
    [ "$(cat)" = "/context" ] || exit 1
    dir="$CLAUDE_CONFIG_DIR/projects/$(pwd -P | sed 's/[^a-zA-Z0-9]/-/g')"
    src="$dir/$3.jsonl"
    dst="$dir/$6.jsonl"
    [ ! -e "$dst" ] || exit 1
    while [ "$#" -gt 0 ]; do
        if [ "$1" = --resume-session-at ]; then
            awk -v id="$2" '{ print; if (index($0, id)) exit }' "$src" > "$dst"
            exit $?
        fi
        shift
    done
    cp "$src" "$dst"
    exit $?
    ;;
esac
case " $* " in *" --fork-session "*)
    # A side question. Its last word picks the behaviour and names the files.
    question=$(cat)
    name=btw-$(printf '%s' "$question" | awk 'END { print substr($NF, 1, 20) }')
    printf '%s\n' "$*" > "$HOME/$name.args"
    printf '%s' "$question" > "$HOME/$name.prompt"
    env > "$HOME/$name.env"
    mkdir -p "$CLAUDE_CONFIG_DIR/sessions"
    live="$CLAUDE_CONFIG_DIR/sessions/$$.json"
    marks=
    if [ -e /proc/$$/stat ]; then
        # As Claude Code does on Linux: the start in clock ticks, and where the number counts.
        marks=$(printf ',"procStart":"%s","pidDomain":"linux::%s"' \
            "$(sed 's/.*) //' /proc/$$/stat | cut -d' ' -f20)" "$(readlink /proc/$$/ns/pid)")
    fi
    printf '{"pid":%s,"sessionId":"%s","cwd":"%s","status":"busy","startedAt":%s000%s}' \
        $$ "$3" "$(pwd -P)" "$(date +%s)" "$marks" > "$live"
    case $name in
    btw-crash)
        echo "something broke" >&2
        exit 3
        ;;
    btw-limit)
        echo '{"type":"result","is_error":true,"result":"You have hit your limit"}'
        exit 1
        ;;
    btw-slow*)
        trap '' INT
        sleep 1000 &
        echo "$$ $!" > "$HOME/$name.tmp"
        mv "$HOME/$name.tmp" "$HOME/$name.pids"
        wait
        ;;
    esac
    echo '{"type":"system","subtype":"init","model":"claude-test-1","slash_commands":["init","__internal","shell","my-skill"],"terminal_slash_commands":["shell"]}'
    note
    echo '{"type":"result","subtype":"success","is_error":false,"result":"It is **42**"}'
    rm "$live"
    exit 0
    ;;
esac
echo "$@" > "$HOME/args"
env > "$HOME/env"
id=$3
capture_roles() {
    while [ "$#" -ge 2 ]; do
        if [ "$1" = --agents ]; then
            cp -p "$2" "$HOME/roles.json" || exit 1
            printf '%s' "$2" > "$HOME/role-path"
            break
        fi
        shift
    done
}
capture_roles "$@"
# The next message on the input: its id and its text, still escaped for JSON.
next_message() {
    while IFS= read -r line; do
        case $line in
        '{"message"'*)
            uuid=$(printf '%s' "$line" | sed 's/.*"uuid":"\([^"]*\)"}$/\1/')
            quoted=$(printf '%s' "$line" | sed 's/^{"message":{"content":\(.*\),"role":"user"},.*/\1/
                s/^\[{"text":\(.*\),"type":"text"}\]$/\1/; s/^"//; s/"$//')
            return 0
            ;;
        esac
        printf '%s\n' "$line" >> "$HOME/control"
    done
    return 1
}
next_message
prompt=$(printf '%b' "$(printf '%s' "$quoted" | sed 's/\\"/"/g')")
printf '%s' "$prompt" > "$HOME/prompt"
dir="$CLAUDE_CONFIG_DIR/projects/$(pwd -P | sed 's/[^a-zA-Z0-9]/-/g')"
log="$dir/$id.jsonl"

record() { mkdir -p "$dir"; printf '%s\n' "$1" >> "$log"; }
delta() {
    printf '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"%s"}}}\n' "$1"
}
# A system line about task $2.
task() { printf '{"type":"system","subtype":"task_%s","task_id":"%s",%s}\n' "$1" "$2" "$3"; }
init() { echo '{"type":"system","subtype":"init","model":"claude-test-1","slash_commands":["init","__internal","shell","my-skill"],"terminal_slash_commands":["shell"]}'; }
result() { printf '{"type":"result","subtype":"success","is_error":false,"result":"%s"}\n' "$1"; }
lifecycle() { printf '{"type":"command_lifecycle","command_uuid":"%s","state":"%s"}\n' "$uuid" "$1"; }
replay() { printf '{"type":"user","isReplay":true,"uuid":"%s","message":{"role":"user","content":[{"type":"text","text":"%s"}]}}\n' "$uuid" "$quoted"; }
# Each further message gets a turn of its own, until the input is closed.
further_turns() {
    while next_message; do
        lifecycle queued
        replay
        lifecycle started
        init
        record "{\"type\":\"user\",\"uuid\":\"$uuid\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"$quoted\"}]}}"
        result "Answer."
        if [ "$quoted" = "agent done" ]; then
            # Either would keep the run going.
            task updated b1 '"patch":{"status":"completed"}'
            task updated a1 '"patch":{"status":"completed"}'
            task notification a1 '"tool_use_id":"t1","status":"completed","summary":"x"'
            init
            result "Agent heard."
        fi
    done
    exit 0
}
# A run that its test left behind must not go on for days.
wait_for() { while [ ! -e "$HOME/$1" ]; do [ -d "$HOME" ] || exit 1; sleep 0.02; done; }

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
    while [ -d "$HOME" ]; do sleep 0.1; done
    ;;
esac

record "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"$quoted\"},\"cwd\":\"$(pwd -P)\",\"timestamp\":\"2026-12-24T00:00:00.000Z\"}"
init
case "$prompt" in
    *"brain hold"*) touch "$HOME/brain-started"; wait_for brain-release; result 'done'; exit 0 ;;
    *"brain write "*) { cat "$HOME/to-write" 2> /dev/null || echo made; } > "$(printf '%s' "$prompt" | sed -n 's/.*brain write \([^ ]*\).*/\1/p' | head -1)"; result 'written'; exit 0 ;;
    *"Request from "*)
        case "$prompt" in
            *"helper hold"*) touch "$HOME/helper-started"; wait_for helper-release ;;
        esac
        result 'helper answer'
        exit 0 ;;
    "helper ask"*) prompt=ask ;;
    "Planning: ask agent"*"<cockpit-brain>"*) prompt="ask agent" ;;
    "Planning: ask plan"*"<cockpit-brain>"*) prompt="ask plan" ;;
    "Planning: ask edit"*"<cockpit-brain>"*) prompt="ask edit" ;;
    *"Brain planning chat."*)
        case "$prompt" in
            "Planning: hold planning"*) touch "$HOME/planning"; wait_for release ;;
            "Planning: failed planning"*) exit 1 ;;
            "Planning: Lay out the steps."*)
                result '1. Backend | Define API | Document the guest checkout fields | -\n2. Frontend | Connect form | Use the agreed API | 1'
                exit 0 ;;
        esac
        result 'Define the API contract before connecting the UI.\nPROJECT MEMORY: Test API compatibility before release.'
        exit 0 ;;
    "usage exhausted")
        echo '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","unifiedWindows":{"five_hour":{"utilization":1,"resetsAt":4102444800}}}}'
        echo '{"type":"result","is_error":true,"result":"You hit your usage limit"}'
        exit 1 ;;
    "/compact keep tests")
        echo '{"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":333}}'
        result "Summary"
        exit 0 ;;
    "/context")
        result "Files 200 tokens"
        exit 0 ;;
esac
if [ "$prompt" = tree ]; then
    mkdir -p "$dir/$id/subagents"
    echo '{"type":"user","isSidechain":true,"message":{"content":"Outer job"}}' > "$dir/$id/subagents/agent-outer.jsonl"
    echo '{"type":"user","isSidechain":true,"message":{"content":"Inside job"}}' > "$dir/$id/subagents/agent-inner.jsonl"
    task started outer '"tool_use_id":"t1","description":"Outer","task_type":"local_agent"'
    task started inner '"tool_use_id":"t2","description":"Inner","parent_task_id":"outer","task_type":"local_agent"'
    wait_for done
    task notification inner '"status":"completed"'
    task notification outer '"status":"completed"'
    result "Done"
    exit 0
fi
if [ "$prompt" = child ]; then
    record '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Agent","input":{"description":"Check"}}]}}'
    record '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Started"}]},"toolUseResult":{"status":"async_launched","agentId":"a1"}}'
    mkdir -p "$dir/$id/subagents"
    file="$dir/$id/subagents/agent-a1.jsonl"
    echo '{"type":"user","isSidechain":true,"message":{"content":"Check it"}}' > "$file"
    task started a1 '"tool_use_id":"t1","description":"Check","is_backgrounded":true,"task_type":"local_agent"'
    next_message || exit 1
    printf '%s' "$quoted" > "$HOME/relay"
    lifecycle started
    replay
    echo '{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"Child answer"}]}}' >> "$file"
    task updated a1 '"patch":{"status":"completed"}'
    result "Done"
    exit 0
fi
if [ "$prompt" = separate ]; then
    task started a1 '"tool_use_id":"t1","description":"Inspect","is_backgrounded":true,"task_type":"local_agent"'
    task started b1 '"tool_use_id":"t2","description":"Serve","is_backgrounded":true,"task_type":"local_bash"'
    while IFS= read -r line; do
        case $line in
        *'"stop_task"'*)
            request=$(printf '%s' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
            target=$(printf '%s' "$line" | sed 's/.*"task_id":"\([^"]*\)".*/\1/')
            task updated "$target" '"patch":{"status":"stopped"}'
            printf '{"type":"control_response","response":{"request_id":"%s","subtype":"success"}}\n' "$request"
            [ "$target" = b1 ] && break
            ;;
        esac
    done
    result "Finished."
    exit 0
fi
if [ "$prompt" = talk ]; then
    # The chat was cut off before; this is not yet the answer.
    note
    wait_for noted
    init
    # Works on until it has read "enough", with one subagent it waits for.
    task started a1 '"tool_use_id":"t1","description":"Look \"here\"","is_backgrounded":true,"task_type":"local_agent"'
    task started a2 '"tool_use_id":"t2","description":"Wait","is_backgrounded":false,"task_type":"local_agent"'
    task started b1 '"tool_use_id":"t3","description":"Serve","is_backgrounded":true,"task_type":"local_bash"'
    touch "$HOME/started"
    while next_message; do
        lifecycle queued
        if [ "$quoted" = "drop this" ]; then
            lifecycle cancelled
            touch "$HOME/dropped"
            continue
        fi
        wait_for go
        lifecycle started
        record "{\"attachment\":{\"type\":\"queued_command\",\"commandMode\":\"prompt\",\"source_uuid\":\"$uuid\",\"prompt\":[{\"type\":\"text\",\"text\":\"$quoted\"}]},\"type\":\"attachment\"}"
        replay
        [ "$quoted" = enough ] && break
    done
    task updated a2 '"patch":{"status":"completed"}'
    result "First."
    further_turns
fi
if [ "$prompt" = build ]; then
    # Has answered, while a command goes on in the background.
    task started b1 '"tool_use_id":"t1","description":"Build","is_backgrounded":true,"task_type":"local_bash"'
    result "Building."
    next_message || exit 1
    lifecycle queued
    replay
    lifecycle started
    init
    result "Heard."
    wait_for built
    task updated b1 '"patch":{"status":"completed"}'
    task notification b1 '"tool_use_id":"t1","status":"completed","summary":"x"'
    init
    result "Built."
    while read -r line; do :; done
    exit 0
fi
if [ "$prompt" = late ]; then
    # Has answered and reads no more, but takes its time to end.
    result "First."
    while read -r line; do :; done
    touch "$HOME/closed"
    wait_for go
    exit 0
fi
if [ "$prompt" = queue ]; then
    # Waits for a command, reads only what is urgent, and gives the rest back if asked.
    task started b1 '"tool_use_id":"t1","description":"Sleep","is_backgrounded":false,"task_type":"local_bash"'
    task started a1 '"tool_use_id":"t2","description":"Look","is_backgrounded":true,"task_type":"local_agent"'
    task started b2 '"tool_use_id":"t3","description":"Its own","is_backgrounded":false,"task_type":"local_bash","owned_by_subagent":true'
    touch "$HOME/started"
    while IFS= read -r line; do
        printf '%s\n' "$line" >> "$HOME/input"
        case $line in
        *'"cancel_async_message"'*)
            uuid=$(printf '%s' "$line" | sed 's/.*"message_uuid":"\([^"]*\)".*/\1/')
            kept=$(sed -n "s/^$uuid //p" "$HOME/queue")
            answer='"subtype":"success"'
            case $kept in
            "") answer="$answer"',"response":{"cancelled":false}' ;;
            old) answer='"subtype":"error","error":"Unsupported"' ;;
            slow) wait_for go; exit 0 ;;
            *)
                sed -i.bak "/^$uuid /d" "$HOME/queue"
                lifecycle cancelled
                answer="$answer"',"response":{"cancelled":true}'
                ;;
            esac
            printf '{"type":"control_response","response":{"request_id":"take-back-%s",%s}}\n' "$uuid" "$answer"
            continue
            ;;
        '{"message"'*) ;;
        *) continue ;;
        esac
        uuid=$(printf '%s' "$line" | sed 's/.*"uuid":"\([^"]*\)"}$/\1/')
        quoted=$(printf '%s' "$line" | sed 's/.*{"text":"\(.*\)","type":"text"}.*/\1/')
        # An id counts only once, and this one is read without a word.
        grep -q "$uuid" "$HOME/seen" 2>/dev/null && continue
        echo "$uuid" >> "$HOME/seen"
        touch "$HOME/queue"
        [ "$quoted" = secret ] && continue
        lifecycle queued
        case $line in
        *'"priority":"now"'*)
            result ""
            lifecycle started
            init
            replay
            delta "Read $quoted."
            ;;
        *) printf '%s %s\n' "$uuid" "$quoted" >> "$HOME/queue" ;;
        esac
    done
    exit 0
fi
# Asks for a permission: request id, tool, input and further fields.
ask() { printf '{"type":"control_request","request_id":"%s","request":{"subtype":"can_use_tool","tool_name":"%s","input":%s%s}}\n' "$1" "$2" "$3" "$4"; }
# Waits for one answer, and keeps it.
next_answer() {
    while IFS= read -r line; do
        case $line in
        '{"type":"control_response"'*)
            printf '%s\n' "$line" >> "$HOME/answers"
            return 0
            ;;
        '{"message"'*)
            uuid=$(printf '%s' "$line" | sed 's/.*"uuid":"\([^"]*\)"}$/\1/')
            lifecycle started
            ;;
        esac
        printf '%s\n' "$line" >> "$HOME/early"
    done
    return 1
}
danger='{"command":"cd a; rm -rf b/*","description":"Empty the folder"}'
why=',"description":"Empty the folder","decision_reason":"Dangerous rm operation on b/*","tool_use_id":"t1"'
case $prompt in
ask | "ask cancel" | "ask crash")
    echo '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","content":[{"type":"tool_use","id":"t1","name":"Bash","input":'"$danger"'}]}}'
    ask r1 Bash "$danger" "$why"
    touch "$HOME/started"
    if [ "$prompt" = "ask cancel" ]; then
        wait_for go
        echo '{"type":"control_cancel_request","request_id":"r1"}'
    elif [ "$prompt" = "ask crash" ]; then
        wait_for go
        exit 3
    else
        next_answer || exit 1
        case $line in
        *'"behavior":"allow"'*) said='"content":"done","is_error":false' ;;
        *) said='"content":"denied","is_error":true' ;;
        esac
        echo '{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"t1",'"$said"'}]}}'
    fi
    result "Went on."
    further_turns
    ;;
"mcp form")
    echo '{"type":"system","subtype":"init","model":"claude-test-1","skills":["summarize"],"plugins":[{"name":"files","path":"private"}],"mcp_servers":[{"name":"lists","status":"connected"},{"name":"docs","status":"needs-auth"}]}'
    echo '{"type":"control_request","request_id":"e1","request":{"subtype":"elicitation","mcp_server_name":"notes","message":"Where?","mode":"form","requested_schema":{"type":"object","properties":{"region":{"type":"string","enum":["A","B"]},"latest":{"type":"boolean"}},"required":["region"]}}}'
    next_answer && result "Went on."
    further_turns
    ;;
"ask save rule")
    ask r1 Bash '{"command":"git status"}' ',"permission_suggestions":[{"type":"addRules","destination":"localSettings","behavior":"allow","rules":[{"toolName":"Bash","ruleContent":"git status"}]}]'
    next_answer && result "Went on."
    further_turns
    ;;
"ask long")
    lines=$(awk 'BEGIN { for (i = 1; i <= 80; i++) printf "echo \\\"line %d\\\" >> out.txt && \\\\\\n", i }')
    ask r1 Bash '{"command":"'"$lines"'rm -rf the-very-last-line"}' "$why"
    next_answer && result "Went on."
    further_turns
    ;;
"ask edit")
    ask r1 Edit '{"file_path":"'"$(pwd -P)"'/src/main.rs","old_string":"fn main() {\n    one();\n}","new_string":"fn main() {\n    two();\n    three();\n}"}'
    next_answer && result "Went on."
    further_turns
    ;;
"ask agent")
    ask r1 mcp__cockpit_brain__ask_agent '{"agent":"Check","message":"Read the notes"}'
    next_answer && result "Went on."
    further_turns
    ;;
"ask plan")
    ask r1 ExitPlanMode '{"plan":"# The plan\n\n1. Look at `a`\n2. Change **b**","planFilePath":"/x/plan.md"}'
    next_answer && result "Went on."
    further_turns
    ;;
"ask choices")
    ask r1 AskUserQuestion '{"questions":[{"question":"Which color?","header":"Color","options":[{"label":"Red","description":"Like a rose"},{"label":"Blue","description":"Like the sea"}],"multiSelect":false},{"question":"Which sizes?","header":"Sizes","options":[{"label":"S","description":"Small"},{"label":"M","description":"Medium"},{"label":"L","description":"Large"}],"multiSelect":true}]}'
    next_answer && result "Went on."
    further_turns
    ;;
"ask three")
    # From Claude itself, and from a subagent that works on after the turn.
    task started a1 '"tool_use_id":"t9","description":"Tidy up","subagent_type":"Explore","is_backgrounded":true,"task_type":"local_agent"'
    ask r1 Bash "$danger" "$why"
    ask r2 Bash '{"command":"rm two"}' ',"agent_id":"a1"'
    ask r3 WebFetch '{"url":"https://example.com/","prompt":"Read"}' ',"agent_id":"gone"'
    echo '{"type":"control_request","request_id":"r4","request":{"subtype":"mystery"}}'
    result "Turn over."
    touch "$HOME/started"
    for _ in 1 2 3; do next_answer || exit 1; done
    task updated a1 '"patch":{"status":"completed"}'
    result "All answered."
    further_turns
    ;;
esac
if [ "$prompt" = tasks ] || [ "$prompt" = "tasks cut" ]; then
    use='{"input_tokens":10,"cache_read_input_tokens":200,"cache_creation_input_tokens":3000,"output_tokens"'
    echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"m1","model":"claude-test-1","content":[]}}}'
    echo '{"type":"assistant","parent_tool_use_id":null,"thinking_duration_ms":2500,"message":{"id":"m1","model":"claude-test-1","usage":'"$use"':4},"content":[{"type":"thinking","thinking":"","signature":"abc"}]}}'
    echo '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","model":"claude-test-1","usage":'"$use"':4},"content":[{"type":"tool_use","id":"t1","name":"Agent","input":{"description":"Count files","subagent_type":"Explore"}}]}}'
    task started a1 '"tool_use_id":"t1","description":"Count files","subagent_type":"Explore","is_backgrounded":false,"task_type":"local_agent"'
    task started b1 '"tool_use_id":"t2","description":"Build","is_backgrounded":true,"task_type":"local_bash"'
    task started b2 '"tool_use_id":"t3","description":"Foreground","is_backgrounded":false,"task_type":"local_bash"'
    echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_delta","delta":{},"usage":'"$use"':700}}}'
    awk 'BEGIN { for (i = 1; i <= 3000; i++)
        printf "{\"type\":\"system\",\"subtype\":\"task_progress\",\"task_id\":\"a1\",\"description\":\"Step %d\",\"usage\":{\"tool_uses\":%d}}\n", i, i }'
    echo '{"type":"assistant","parent_tool_use_id":"t1","message":{"id":"s1","model":"claude-small-1","usage":'"$use"':9},"content":[{"type":"tool_use","id":"t4","name":"Bash","input":{"command":"ls"}}]}}'
    touch "$HOME/started"
    wait_for go
    [ "$prompt" = "tasks cut" ] && exit 0
    task updated a1 '"patch":{"status":"completed","end_time":1798058356307}'
    task notification a1 '"tool_use_id":"t1","status":"completed","summary":"A long report"'
    echo '{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"1 file"}]},"tool_use_result":{"status":"completed","agentType":"Explore","resolvedModel":"claude-small-1","totalDurationMs":60000,"totalToolUseCount":3001}}'
    task updated b1 '"patch":{"status":"failed"}'
    task notification b1 '"tool_use_id":"t2","status":"failed","summary":"exit 2"'
    record '{"type":"assistant","timestamp":"2026-12-24T00:00:01.000Z","thinkingDurationMs":2500,"message":{"id":"m1","model":"claude-test-1","usage":'"$use"':4},"content":[{"type":"thinking","thinking":"","signature":"abc"}]}}'
    record '{"type":"assistant","timestamp":"2026-12-24T00:00:02.000Z","message":{"id":"m1","model":"claude-test-1","usage":'"$use"':700},"content":[{"type":"tool_use","id":"t1","name":"Agent","input":{"description":"Count files","subagent_type":"Explore"}}]}}'
    record '{"type":"user","timestamp":"2026-12-24T00:01:02.000Z","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"1 file"}]},"toolUseResult":{"status":"completed","agentType":"Explore","resolvedModel":"claude-small-1","totalDurationMs":60000,"totalToolUseCount":3001}}'
    echo '{"type":"result","subtype":"success","is_error":false,"result":"","modelUsage":{"claude-test-1":{"contextWindow":200000},"claude-small-1":{"contextWindow":100000}}}'
    further_turns
fi
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"m1","content":[]}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}'
delta "Hel"
delta "lo "
if [ "$prompt" = hold ]; then
    # The sh of macOS ignores an interrupt that comes just as a command in it ends.
    trap 'trap - INT; kill -INT $$' INT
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
result "Hello there"
further_turns
