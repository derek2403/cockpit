#!/usr/bin/env python3
"""Line protocol fixture. No network or external tools."""
import json
import os
from pathlib import Path
import sys

home = Path(os.environ["CODEX_HOME"])
assert home == Path.home() / "fake"
assert not {"AGENT_AUTH_TOKEN", "CLAUDECODE", "CODEX_BIN"}.intersection(os.environ)
assert sys.argv[1] == "app-server"
# What the daemon sets for the commands of Codex, and nothing else.
assert all(
    flag == "-c" and value.startswith("shell_environment_policy.set.GIT_CONFIG_")
    for flag, value in zip(sys.argv[2::2], sys.argv[3::2])
)
home.mkdir(exist_ok=True)
with (home / "starts").open("a") as log:
    print("start", file=log)


saved = {}
off = set()
pending = {}
forks = set()
older = dict(id="old", status="completed", items=[
    dict(id="first", type="userMessage", content=[dict(type="text", text="Earlier")])])
recent = dict(id="recent", status="completed", items=[
    dict(id="ask", type="userMessage", content=[dict(type="text", text="Later"),
                                                dict(type="localImage", path="other.png")]),
    dict(id="think", type="reasoning", startedAtMs=1000, completedAtMs=2400),
    dict(id="read", type="commandExecution", command="pwd", aggregatedOutput="folder",
         status="failed", exitCode=1),
    dict(id="edit", type="fileChange", changes=[dict(path="x", kind=dict(type="add"), diff="one")]),
    dict(id="answer", type="agentMessage", text="Done")])
saved["outside"] = [recent, older]


def send(**message):
    print(json.dumps(message), flush=True)


def notify(method, **fields):
    send(method=method, params=dict(threadId=thread, **fields))


def finish(status):
    saved[thread][0]["status"] = status
    notify("turn/completed", turn=dict(id=turn, status=status))


def item(kind, **fields):
    info = dict(type=kind, id=kind, **fields)
    saved[thread][0]["items"].append(dict(info, status="completed", exitCode=0))
    notify("item/started", item=dict(info, status="inProgress"))
    notify("item/completed", item=dict(info, status="completed", exitCode=0))


def activity(owner, child, kind):
    row = saved[owner][0]
    item = dict(type="subAgentActivity", id="activity-" + str(len(row["items"])),
                agentThreadId=child, kind=kind,
                agentPath="/root/scout" + ("/reader" if child == "nested" else ""),
                model="small" if kind == "started" else None,
                reasoningEffort="medium" if kind == "started" else None)
    row["items"].append(item)
    # These are lifecycle reports, not a tool running until the child finishes.
    send(method="item/completed", params=dict(threadId=owner, turnId=row["id"], item=item))


for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialized":
        continue
    if method is None and msg["id"] == "nested-question":
        assert msg["result"] == dict(decision="accept")
        send(method="serverRequest/resolved", params=dict(threadId="nested", requestId=msg["id"]))
        continue
    if method is None and msg["id"] == "child-question":
        assert msg["result"] == dict(decision="accept")
        send(method="serverRequest/resolved", params=dict(threadId="child",requestId="child-question"))
        continue
    if method is None and msg["id"] in pending:
        thread, turn, expected = pending.pop(msg["id"])
        assert msg["result"] == expected
        notify("serverRequest/resolved", requestId=msg["id"])
        finish("completed")
        continue
    if method is None:
        assert msg["error"]["code"] == -32601
        (home / "refused").touch()
        continue
    key = msg["id"]
    p = msg["params"]
    if method == "initialize":
        send(id=key, result={})
    elif method == "thread/list":
        import time
        (home / "listing").touch()
        while (home / "slow").exists():
            time.sleep(0.02)
        rows = []
        if (home / "external").exists() and bool(p.get("archived")) == (home / "archived").exists():
            name = (home / "name").read_text() if (home / "name").exists() else None
            row = dict(id="outside", cwd=p["cwd"], preview="Earlier", name=name,
                       source="cli", updatedAt=1)
            rows = [row, dict(row, id="child", parentThreadId="outside"),
                    dict(row, id="wrong", cwd="elsewhere")]
        send(id=key, result=dict(data=rows, nextCursor=None))
    elif method == "thread/read":
        parent = child_owner if p["threadId"] == "child" else (
            "child" if p["threadId"] == "nested" else "unrelated")
        send(id=key, result=dict(thread=dict(id=p["threadId"], parentThreadId=parent)))
    elif method == "thread/turns/list":
        if p["itemsView"] == "notLoaded":
            assert p["limit"] == 1 and p["sortDirection"] == "desc"
            send(id=key, result=dict(data=[dict(saved[p["threadId"]][0], items=[])]))
            continue
        assert p["itemsView"] == "full" and p["sortDirection"] in ("desc", "asc")
        turns = saved.get(p["threadId"], [])
        start = 0 if not p.get("cursor") else int(p["cursor"].split(":")[1])
        if p["sortDirection"] == "asc":
            turns = turns[::-1]
            end = start + 1  # Even a short export needs a second request.
        else:
            end = start + p["limit"]
        cursor = f"page:{end}" if end < len(turns) else None
        send(id=key, result=dict(data=turns[start:end], nextCursor=cursor))
    elif method == "thread/name/set" and p["threadId"].startswith("saved-"):
        (home / "fork-name").write_text(p["name"])
        send(id=key, result={})
    elif method == "thread/unarchive":
        assert p["threadId"] == "outside"
        (home / "archived").unlink()
        send(id=key, result={})
    elif method == "thread/name/set":
        assert p["threadId"] == "outside"
        (home / "name").write_text(p["name"])
        send(id=key, result={})
    elif method == "thread/archive":
        assert p["threadId"] == "outside"
        (home / "archived").touch()
        send(id=key, result={})
    elif method == "mcpServerStatus/list":
        if p.get("cursor"):
            assert p["cursor"] == "page"
            send(id=key, result=dict(data=[dict(name="source", runtimeStatus="failed", toolsError="private")]))
        else:
            send(id=key, result=dict(data=[dict(name="notes", authStatus="notLoggedIn", httpUrl="private")], nextCursor="page"))
    elif method == "plugin/installed":
        plugin = dict(id="labels@shop", name="labels", installed=True, enabled="labels" not in off, source="private")
        send(id=key, result=dict(marketplaces=[dict(plugins=[plugin])]))
    elif method == "hooks/list":
        hook = dict(eventName="sessionStart", enabled=True, source="user", sourcePath="private")
        send(id=key, result=dict(data=[dict(hooks=[hook])]))
    elif method == "skills/list":
        assert len(p["cwds"]) == 1
        if (home / "skills-unavailable").exists():
            send(id=key, error=dict(code=-32603, message="Cannot load skills"))
            continue
        skills = [dict(name=name, path="/fake/skill", enabled=active, description="Check the tree")
                  for name, active in [("audit", "audit" not in off), ("off", False)]]
        send(id=key, result=dict(data=[dict(skills=skills)]))
    elif method == "skills/config/write":
        assert p["path"] == "/fake/skill"
        off.discard("audit") if p["enabled"] else off.add("audit")
        send(id=key, result=dict(effectiveEnabled=p["enabled"]))
    elif method == "config/value/write":
        assert p["keyPath"] == 'plugins."labels@shop"' and p["mergeStrategy"] == "upsert"
        off.discard("labels") if p["value"]["enabled"] else off.add("labels")
        send(id=key, result=dict(status="ok"))
    elif method == "thread/compact/start":
        thread = p["threadId"]
        assert thread in saved
        turn = str(key)
        send(id=key, result={})
        notify("turn/started", turn=dict(id=turn))
        notify("thread/tokenUsage/updated", tokenUsage=dict(last=dict(totalTokens=345), modelContextWindow=2000))
        finish("completed")
    elif method == "model/list":
        second = p.get("cursor") == "next"
        efforts = ["low", "xhigh"] if second else ["medium"]
        model = dict(id="b" if second else "a", displayName="Large" if second else "Small",
                     model="large" if second else "small", isDefault=not second,
                     serviceTiers=[dict(id="priority", name="Fast", description="Faster replies")] if second else [],
                     additionalSpeedTiers=["fast"] if second else [],
                     defaultReasoningEffort=efforts[0],
                     supportedReasoningEfforts=[dict(reasoningEffort=e) for e in efforts])
        send(id=key, result=dict(data=[model], nextCursor=None if second else "next"))
    elif method == "account/rateLimits/read":
        week = dict(usedPercent=17, resetsAt=4102444800, windowDurationMins=10080)
        send(id=key, result=dict(rateLimits=dict(primary=week, secondary=None)))
    elif method == "account/read":
        account = None if (home / "signed-out").exists() else {"type": "apiKey"}
        send(id=key, result=dict(account=account, requiresOpenaiAuth=True))
    elif method in ("thread/start", "thread/resume"):
        agents = p.get("config", {}).get("agents", {})
        brain = p.get("config", {}).get("mcp_servers", {}).get("cockpit_brain")
        if brain:
            assert brain["url"].endswith("/brain/mcp")
            assert brain["http_headers"]["Authorization"].startswith("Bearer ")
            assert "memory_read" in p["developerInstructions"]
            (home / "brain-tools").touch()
        assert Path(p["cwd"]).name == "app"
        assert (p["approvalPolicy"], p["sandbox"]) in (
            ("on-request", "workspace-write"), ("never", "read-only"),
            ("never", "danger-full-access"))
        if (home / "full").exists():
            assert (p["approvalPolicy"], p["sandbox"]) == ("never", "danger-full-access")
        read_only = p["sandbox"] == "read-only" and p["approvalPolicy"] == "never"
        thread = p.get("threadId", str(key))
        if method == "thread/resume":
            if (home / "missing").exists():
                send(id=key, error=dict(code=-32600, message="no rollout found"))
                continue
            assert p["excludeTurns"]
            (home / "resumed").touch()
        send(id=key, result=dict(thread=dict(id=thread)))
    elif method == "review/start":
        assert read_only and p["threadId"] == thread and thread not in saved
        assert p["delivery"] == "inline"
        (home / "review-target").write_text(json.dumps(p["target"]))
        if (home / "refuse-review").exists():
            send(id=key, error=dict(code=-32600, message="Review unavailable"))
            continue
        turn = str(key)
        enter = dict(type="enteredReviewMode", id="enter", review="Review uncommitted changes")
        leave = dict(type="exitedReviewMode", id="leave", review="Review finding")
        saved[thread] = [dict(id=turn, status="inProgress", items=[enter, leave])]
        send(id=key, result=dict(turn=dict(id=turn), reviewThreadId=thread))
        notify("turn/started", turn=dict(id=turn))
        notify("item/completed", item=enter)
        notify("item/completed", item=leave)
        if not (home / "hold-review").exists():
            finish("completed")
    elif method == "thread/fork" and not p.get("ephemeral"):
        assert p["excludeTurns"] and Path(p["cwd"]).name == "app"
        fork = "saved-" + str(key)
        forks.add(fork)
        rows = saved[p["threadId"]]
        if p.get("lastTurnId"):
            start = next(i for i, r in enumerate(rows) if r["id"] == p["lastTurnId"])
            rows = rows[start:]
        saved[fork] = rows.copy()
        send(id=key, result=dict(thread=dict(id=fork, ephemeral=False, forkedFromId=p["threadId"])))
    elif method == "thread/fork":
        assert p["threadId"] in saved and p["ephemeral"] and p["excludeTurns"]
        assert p["approvalPolicy"] == "never" and p["sandbox"] == "read-only"
        assert Path(p["cwd"]).name == "app"
        if (home / "bad-fork").exists():
            send(id=key, result=dict(thread=dict(id=p["threadId"], ephemeral=False)))
            continue
        fork = "fork-" + str(key)
        forks.add(fork)
        send(id=key, result=dict(thread=dict(id=fork, ephemeral=True, forkedFromId=p["threadId"])))
    elif method == "thread/unsubscribe":
        if p["threadId"] in forks:
            forks.remove(p["threadId"])
            (home / "released").touch()
        else:
            (home / "brain-unloaded").touch()
        send(id=key, result={})
    elif method == "turn/start" and p["threadId"] == "child":
        assert p["input"][0]["text"] == "wake up"
        send(id=key, result=dict(turn=dict(id="child-turn")))
        send(method="turn/started", params=dict(threadId="child", turn=dict(id="child-turn")))
    elif method == "turn/start" and p["threadId"] in forks:
        assert p["sandboxPolicy"]["type"] == "readOnly" and p["approvalPolicy"] == "never"
        assert "side question" in p["input"][0]["text"]
        side = dict(threadId=p["threadId"], turnId=str(key))
        send(id=key, result=dict(turn=dict(id=str(key))))
        if p["input"][0]["text"].endswith("slow"):
            (home / "asking").touch()
            continue
        send(method="item/agentMessage/delta", params=dict(side, delta="side answer"))
        send(method="item/completed", params=dict(side, item=dict(type="agentMessage", text="side answer")))
        send(method="turn/completed", params=dict(side, turn=dict(id=str(key), status="completed")))
    elif method == "turn/start":
        thread = p["threadId"]
        turn = str(key)
        text = p["input"][0]["text"]
        if text == "refuse":
            send(id=key, error=dict(code=-32600, message="turn refused"))
            continue
        if text == "/audit folder":
            assert p["input"][1] == dict(type="skill", name="audit", path="/fake/skill")
        if text == "/not-here":
            assert len(p["input"]) == 1
        if text == "fast turn":
            assert p["model"] == "large" and p["serviceTierForTurn"] == "priority"
            assert "serviceTier" not in p
        elif text == "standard turn":
            assert "serviceTierForTurn" not in p
        if text == "selection":
            assert (p["model"], p["effort"]) == ("large", "xhigh")
            window = dict(usedPercent=32, resetsAt=4102444800, windowDurationMins=300)
            send(method="account/rateLimits/updated", params=dict(rateLimits=dict(primary=window)))
        if "cluster settings test" in text:
            assert (p["model"], p["effort"]) == ("large", "xhigh")
            assert "Reviewer" in text and "Check the tests" in text
            role = Path(agents["cockpit-role-1"]["config_file"])
            assert role.stat().st_mode & 0o777 == 0o600
            definition = role.read_text()
            assert 'model = "small"' in definition
            assert 'model_reasoning_effort = "medium"' in definition
            assert 'sandbox_mode = "read-only"' in definition
            assert "Check the tests" in definition
            (home / "roles-seen").touch()
        if "report access" in text:
            (home / "access").write_text(p["sandboxPolicy"]["type"] + " " + p["approvalPolicy"])
        if text == "brain review":
            assert read_only and p["sandboxPolicy"]["type"] == "readOnly"
            assert (p["model"], p["effort"]) == ("large", "xhigh")
        if text == "limited":
            assert p["approvalPolicy"] == "on-request"
            assert p["sandboxPolicy"]["type"] == "workspaceWrite"
        if text == "full":
            assert p["approvalPolicy"] == "never"
            assert p["sandboxPolicy"]["type"] == "dangerFullAccess"
        if text == "picture":
            image = p["input"][1]
            assert image["type"] == "localImage" and Path(image["path"]).is_file()
            assert p["sandboxPolicy"]["type"] == "readOnly"
        user = dict(id="prompt", type="userMessage", content=p["input"])
        saved.setdefault(thread, []).insert(0, dict(id=turn, status="inProgress", items=[user]))
        send(id=key, result=dict(turn=dict(id=turn)))
        notify("turn/started", turn=dict(id=turn))
        if text == "budget test" or text.startswith("Step: budget test\n"):
            for total in (50, 50, 120):
                notify("thread/tokenUsage/updated", tokenUsage=dict(total=dict(
                    totalTokens=total, inputTokens=total - 5, cachedInputTokens=40, outputTokens=5)))
            # Only a turn/interrupt should release this turn.
            continue
        if "Brain planning chat." in text:
            assert p["sandboxPolicy"]["type"] == "readOnly"
            (home / "plan").write_text(text)
            item("agentMessage", text="Build the UI against test data first.\nPROJECT MEMORY: Cover empty and error states.")
            finish("completed")
            continue
        if text in ("mcp form", "approve", "ask save rule", "deny", "choices", "withdraw", "silent", "skip", "lost"):
            fields = dict(threadId=thread, turnId=turn, itemId="action")
            request = key
            if text == "mcp form":
                method = "mcpServer/elicitation/request"
                schema = dict(type="object", properties=dict(region=dict(type="string", enum=["A","B"]), latest=dict(type="boolean")), required=["region"])
                fields = dict(threadId=thread, turnId=None, message="Where?", mode="form", serverName="notes", requestedSchema=schema)
                expected = dict(action="accept", content=dict(region="A", latest=False))
            elif text in ("choices", "skip"):
                method = "item/tool/requestUserInput"
                fields.update(isBlocking=True, questions=[
                    dict(id="color", header="Color", question="Which color?",
                         options=[dict(label="Blue", description="Cool")]),
                    dict(id="size", header="Size", question="What size?", options=None)])
                expected = dict(answers=dict(color=dict(answers=["Blue"]), size=dict(answers=["10"])))
                if text == "skip":
                    expected = dict(answers={})
            elif text == "deny":
                request = "file-" + turn
                method = "item/fileChange/requestApproval"
                fields.update(grantRoot="src", reason="Save")
                changes = [dict(path="src/x", kind=dict(type="add"), diff="one")]
                notify("item/started", item=dict(type="fileChange", id="action", changes=changes))
                expected = dict(decision="decline")
            else:
                method = "item/commandExecution/requestApproval"
                fields.update(command='/bin/zsh -lc "pwd"', cwd="app", reason="Check")
                expected = dict(decision="accept")
                if text == "ask save rule":
                    fields.update(proposedExecpolicyAmendment=["pwd"])
                    expected = dict(decision=dict(acceptWithExecpolicyAmendment=dict(execpolicy_amendment=["pwd"])))
            send(id=request, method=method, params=fields)
            if text == "withdraw":
                # Stay active so the test can distinguish resolution from end of turn.
                notify("serverRequest/resolved", requestId=request)
            elif text == "lost":
                sys.exit(1)
            elif text != "silent":
                pending[request] = thread, turn, expected
            continue
        if text == "activities":
            child_owner = thread
            for owner, child, kind in [(thread, "child", "started"), ("child", "nested", "interacted")]:
                saved[child] = [dict(id=child + "-turn", status="inProgress", items=[
                    dict(id="intro", type="userMessage", content=[dict(type="text", text="Read files")])])]
                # No thread/started. Only the activity tells cockpit where to route this thread.
                activity(owner, child, kind)
                # The nested turn started before its parent reported it.
                if child != "nested":
                    send(method="turn/started", params=dict(threadId=child, turn=dict(id=child + "-turn")))
                send(method="item/agentMessage/delta", params=dict(threadId=child, delta="private"))
            activity(thread, "child", "interacted")
            continue
        if text == "agents":
            child_owner = thread
            saved["child"] = [dict(id="child-turn", status="inProgress", items=[
                dict(id="work", type="userMessage", content=[dict(type="text", text="Look around")]),
                dict(id="command", type="commandExecution", command="pwd", aggregatedOutput="folder",
                     status="completed", exitCode=0)])]
            send(method="thread/started", params=dict(thread=dict(id="child", parentThreadId=thread,
                 agentNickname="Scout", agentRole="explorer")))
            spawn = dict(type="collabAgentToolCall", id="spawn", tool="spawnAgent",
                         receiverThreadIds=["child", "second"], status="completed",
                         agentsStates={"child": dict(status="running"),"second": dict(status="pendingInit")},
                         prompt="Look around", model="small")
            saved[thread][0]["items"].append(spawn)
            notify("item/started", item=spawn)
            notify("item/completed", item=spawn)
            send(method="turn/started", params=dict(threadId="child", turn=dict(id="child-turn")))
            send(method="item/agentMessage/delta", params=dict(threadId="child", delta="private"))
            continue
        if text == "die":
            sys.exit(1)
        if text == "fail":
            notify("error", error=dict(message="quota", codexErrorInfo="usageLimitExceeded"),
                   willRetry=False)
            finish("failed")
            continue
        send(id="ask", method="unknown/request", params={})
        notify("unknown/notice")
        thought = dict(type="reasoning", id="thinking")
        saved[thread][0]["items"].append(dict(thought, startedAtMs=120, completedAtMs=1520))
        notify("item/started", item=thought, startedAtMs=120)
        notify("item/completed", item=thought, completedAtMs=1520)
        item("commandExecution", command="pwd", aggregatedOutput="folder")
        item("fileChange", changes=[dict(path="x", kind=dict(type="add"), diff="one")])
        notify("item/started", item=dict(type="agentMessage", id="m"))
        notify("item/agentMessage/delta", delta="reply")
        saved[thread][0]["items"].append(dict(type="agentMessage", id="m", text="reply"))
        if text != "hold":
            notify("item/completed", item=dict(type="agentMessage", id="m", text="reply"))
            finish("completed")
    elif method == "turn/steer" and p["threadId"] == "nested":
        assert p["expectedTurnId"] == "nested-turn"
        saved["nested"][0]["items"].append(dict(id="nested-msg", type="userMessage", content=p["input"]))
        send(id=key, result=dict(turnId="nested-turn"))
        send(id="nested-question", method="item/commandExecution/requestApproval",
             params=dict(threadId="nested", turnId="nested-turn", itemId="cmd", command="pwd"))
    elif method == "turn/steer" and p["threadId"] == "child":
        assert p["expectedTurnId"] == "child-turn"
        saved["child"][0]["items"].extend([
            dict(id="child-message", type="userMessage", content=p["input"]),
            dict(id="reply", type="agentMessage", text="Child answer")])
        send(id=key, result=dict(turnId="child-turn"))
        send(id="child-question", method="item/commandExecution/requestApproval",
             params=dict(threadId="child",turnId="child-turn",itemId="command",command="pwd"))
    elif method == "turn/steer":
        assert p["threadId"] == thread and p["expectedTurnId"] == turn
        if p["input"][0]["text"] == "later":
            send(id=key, error=dict(code=-32600, message="activeTurnNotSteerable"))
            continue
        if p["input"][0]["text"] == "image":
            assert p["input"][1]["type"] == "localImage"
        saved[thread][0]["items"].append(dict(type="userMessage", id="steered", content=p["input"]))
        send(id=key, result=dict(turnId=turn))
        if p["input"][0]["text"] == "finish activity":
            activity(thread, "child", "completed")
            saved["child"][0]["status"] = "completed"
            continue
        if p["input"][0]["text"] == "finish child":
            send(method="turn/completed", params=dict(threadId="child", turn=dict(id=turn, status="completed")))
            notify("item/completed", item=dict(type="collabAgentToolCall", id="wait",
                   tool="wait", receiverThreadIds=["second"], status="completed",
                   agentsStates={"second":dict(status="completed")}))
            continue
        finish("completed")
    elif method == "turn/interrupt" and p["threadId"] == "nested":
        assert p["turnId"] == "nested-turn"
        send(id=key, result={})
        saved["nested"][0]["status"] = "interrupted"
        activity("child", "nested", "interrupted")
    elif method == "turn/interrupt" and p["threadId"] == "child":
        assert p["turnId"] == "child-turn"
        send(id=key, result={})
        send(method="turn/completed", params=dict(threadId="child",
             turn=dict(id="child-turn", status="interrupted")))
    elif method == "turn/interrupt" and p["threadId"] in forks:
        (home / "side-stopped").touch()
        send(id=key, result={})
    elif method == "turn/interrupt":
        thread, turn = p["threadId"], p["turnId"]
        send(id=key, result={})
        finish("interrupted")
    else:
        raise AssertionError(method)
