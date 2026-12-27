#!/usr/bin/env python3
"""Line protocol fixture. No network or external tools."""
import json
import os
from pathlib import Path
import sys

home = Path(os.environ["CODEX_HOME"])
assert home == Path.home() / "fake"
assert not {"AGENT_AUTH_TOKEN", "CLAUDECODE", "CODEX_BIN"}.intersection(os.environ)
assert sys.argv[1:] == ["app-server"]
home.mkdir(exist_ok=True)
with (home / "starts").open("a") as log:
    print("start", file=log)


def send(**message):
    print(json.dumps(message), flush=True)


def notify(method, **fields):
    send(method=method, params=dict(threadId=thread, **fields))


def finish(status):
    notify("turn/completed", turn=dict(id=turn, status=status))


def item(kind, **fields):
    info = dict(type=kind, id=kind, **fields)
    notify("item/started", item=dict(info, status="inProgress"))
    notify("item/completed", item=dict(info, status="completed", exitCode=0))


for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialized":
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
        if (home / "external").exists() and not (home / "archived").exists():
            name = (home / "name").read_text() if (home / "name").exists() else None
            row = dict(id="outside", cwd=p["cwd"], preview="Earlier", name=name,
                       source="cli", updatedAt=1)
            rows = [row, dict(row, id="child", parentThreadId="outside"),
                    dict(row, id="wrong", cwd="elsewhere")]
        send(id=key, result=dict(data=rows, nextCursor=None))
    elif method == "thread/name/set":
        assert p["threadId"] == "outside"
        (home / "name").write_text(p["name"])
        send(id=key, result={})
    elif method == "thread/archive":
        assert p["threadId"] == "outside"
        (home / "archived").touch()
        send(id=key, result={})
    elif method == "account/read":
        account = None if (home / "signed-out").exists() else {"type": "apiKey"}
        send(id=key, result=dict(account=account, requiresOpenaiAuth=True))
    elif method in ("thread/start", "thread/resume"):
        assert Path(p["cwd"]).name == "app"
        assert (p["approvalPolicy"], p["sandbox"]) in (
            ("on-request", "workspace-write"), ("never", "read-only"),
            ("never", "danger-full-access"))
        if (home / "full").exists():
            assert (p["approvalPolicy"], p["sandbox"]) == ("never", "danger-full-access")
        thread = p.get("threadId", str(key))
        if method == "thread/resume":
            if (home / "missing").exists():
                send(id=key, error=dict(code=-32600, message="no rollout found"))
                continue
            assert p["excludeTurns"]
            (home / "resumed").touch()
        send(id=key, result=dict(thread=dict(id=thread)))
    elif method == "turn/start":
        thread = p["threadId"]
        turn = str(key)
        text = p["input"][0]["text"]
        if text == "refuse":
            send(id=key, error=dict(code=-32600, message="turn refused"))
            continue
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
        send(id=key, result=dict(turn=dict(id=turn)))
        notify("turn/started", turn=dict(id=turn))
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
        notify("item/started", item=thought, startedAtMs=120)
        notify("item/completed", item=thought, completedAtMs=1520)
        item("commandExecution", command="pwd", aggregatedOutput="folder")
        item("fileChange", changes=[dict(path="x", kind=dict(type="add"), diff="one")])
        notify("item/started", item=dict(type="agentMessage", id="m"))
        notify("item/agentMessage/delta", delta="reply")
        if text != "hold":
            notify("item/completed", item=dict(type="agentMessage", id="m", text="reply"))
            finish("completed")
    elif method == "turn/interrupt":
        thread, turn = p["threadId"], p["turnId"]
        send(id=key, result={})
        finish("interrupted")
    else:
        raise AssertionError(method)
