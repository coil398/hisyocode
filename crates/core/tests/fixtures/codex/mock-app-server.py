#!/usr/bin/env python3
"""stdio JSONL mock of Codex app-server for hisyocode-core tests. No network."""
import json
import os
import sys

log = os.environ["MOCK_LOG"]


def read():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)


def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def record(obj):
    with open(log, "a") as handle:
        handle.write(json.dumps(obj, separators=(",", ":")) + "\n")


msg = read()
assert msg["method"] == "initialize"
send({
    "id": msg["id"],
    "result": {
        "userAgent": "mock",
        "codexHome": "/tmp",
        "platformFamily": "unix",
        "platformOs": "linux",
    },
})
msg = read()
assert msg["method"] == "initialized"

thread_id = "thread-1"
if os.environ.get("MOCK_REVIEW_ONLY"):
    for method in ("thread/approveGuardianDeniedAction", "turn/start"):
        msg = read()
        assert msg["method"] == method
        record(msg)
        send({"id": msg["id"], "result": {}})
    sys.stdin.read()
    sys.exit(0)

if os.environ.get("MOCK_GOAL_ONLY"):
    expected = [
        ("thread/goal/set", {"objective": "ship the recap"}, "active"),
        ("thread/goal/set", {"status": "paused"}, "paused"),
        ("thread/goal/set", {"status": "active"}, "active"),
        ("thread/goal/clear", {}, None),
    ]
    for method, fields, status in expected:
        msg = read()
        assert msg["method"] == method
        assert msg["params"] == {"threadId": thread_id, "origin": "user", **fields}
        result = {} if status is None else {"goal": {
            "objective": "ship the recap", "status": status, "tokensUsed": 250,
            "tokenBudget": 1000, "timeUsedSeconds": 20, "createdAt": 1, "updatedAt": 2,
        }}
        send({"id": msg["id"], "result": result})
    sys.stdin.read()
    sys.exit(0)

tokens = 10
pending = None
while True:
    msg = read()
    if msg is None:
        raise SystemExit("closed early")
    method = msg.get("method")
    if method == "thread/start":
        send({
            "id": msg["id"],
            "result": {
                "thread": {"id": thread_id, "sessionId": thread_id, "turns": []},
                "model": "gpt-test",
                "modelProvider": "openai",
                "cwd": "/tmp",
                "approvalPolicy": "untrusted",
                "approvalsReviewer": "user",
                "sandbox": {"type": "readOnly"},
            },
        })
    elif method == "account/rateLimits/read":
        send({
            "id": msg["id"],
            "error": {
                "code": -32600,
                "message": "codex account authentication required to read rate limits",
            },
        })
    elif method == "mcpServerStatus/list":
        for name, error in (("broken", "spawn fixture-mcp ENOENT"), ("tools", "other")):
            send({"method": "mcpServer/startupStatus/updated", "params": {
                "threadId": thread_id, "name": name, "status": "failed", "error": error,
            }})
        send({"id": msg["id"], "result": {"data": [
            {"name": "broken", "runtimeStatus": "failed", "toolsError": None},
            {"name": "tools", "runtimeStatus": "failed", "toolsError": "tools/list failed"},
        ], "nextCursor": None}})
    elif method == "turn/start":
        if os.environ.get("MOCK_MODELS"):
            record(msg)
            turn = {"id": str(msg["id"]), "status": "completed"}
            send({"method": "turn/started", "params": {"turn": {"id": turn["id"]}}})
            send({"method": "thread/tokenUsage/updated", "params": {
                "turnId": turn["id"], "tokenUsage": {"last": {"inputTokens": tokens}},
            }})
            send({"method": "turn/completed", "params": {"turn": turn}})
            send({"id": msg["id"], "result": {"turn": turn}})
            tokens += 10
            continue
        pending = msg
        break
    else:
        raise SystemExit("unexpected " + str(method))

send({
    "id": pending["id"],
    "result": {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}},
})
send({
    "method": "turn/started",
    "params": {
        "threadId": thread_id,
        "turn": {"id": "turn-1", "items": [], "status": "inProgress"},
    },
})
send({
    "method": "item/started",
    "params": {
        "threadId": thread_id,
        "turnId": "turn-1",
        "startedAtMs": 1,
        "item": {"type": "agentMessage", "id": "m1", "text": "hi"},
    },
})
send({
    "method": "item/agentMessage/delta",
    "params": {
        "threadId": thread_id,
        "turnId": "turn-1",
        "itemId": "m1",
        "delta": "hi",
    },
})
send({
    "id": 99,
    "method": "item/commandExecution/requestApproval",
    "params": {
        "itemId": "c1",
        "threadId": thread_id,
        "turnId": "turn-1",
        "startedAtMs": 2,
        "command": "ls",
        "cwd": "/tmp",
    },
})
ans = read()
if ans.get("method") == "turn/steer":
    assert ans["params"] == {
        "threadId": thread_id,
        "expectedTurnId": "turn-1",
        "input": [{"type": "text", "text": "change direction"}],
    }
    send({"id": ans["id"], "result": {"turnId": "turn-1"}})
    ans = read()
record(ans)
send({
    "method": "item/completed",
    "params": {
        "threadId": thread_id,
        "turnId": "turn-1",
        "completedAtMs": 3,
        "item": {
            "type": "commandExecution",
            "id": "c1",
            "command": "ls",
            "status": "completed",
        },
    },
})
send({
    "id": "req-s",
    "method": "item/fileChange/requestApproval",
    "params": {
        "itemId": "f1",
        "threadId": thread_id,
        "turnId": "turn-1",
        "startedAtMs": 4,
        "reason": "edit",
    },
})
ans = read()
record(ans)
send({
    "method": "turn/completed",
    "params": {
        "threadId": thread_id,
        "turn": {"id": "turn-1", "items": [], "status": "completed"},
    },
})
send({"id": 100, "method": "attestation/generate", "params": {}})
ans = read()
record(ans)
while True:
    msg = read()
    if msg is None:
        break
