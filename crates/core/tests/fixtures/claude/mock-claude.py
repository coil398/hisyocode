#!/usr/bin/env python3
"""stdio stream-json mock of Claude Code for hisyocode-core tests. No network."""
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
if msg is None or msg.get("type") != "user":
    raise SystemExit("expected first user message")

send({
    "type": "system",
    "subtype": "init",
    "cwd": "/tmp",
    "session_id": "sess-1",
    "model": "claude-test",
    "permissionMode": "default",
    "apiKeySource": "none",
    "claude_code_version": "2.1.280",
    "capabilities": ["interrupt_receipt_v1", "interrupt_cancel_queued_v1", "msg_lifecycle_v1"],
    "tools": ["Bash", "Edit"],
})
send({
    "type": "stream_event",
    "session_id": "sess-1",
    "event": {
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "hi"},
    },
})
send({
    "type": "assistant",
    "session_id": "sess-1",
    "message": {
        "id": "msg-1",
        "role": "assistant",
        "content": [{"type": "text", "text": "hi"}],
        "usage": {"input_tokens": 1, "output_tokens": 1},
    },
})
send({
    "type": "control_request",
    "request_id": "req-1",
    "request": {
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "tool_use_id": "toolu-1",
        "input": {"command": "ls", "description": "list"},
        "permission_suggestions": [
            {"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls"}]}
        ],
    },
})
ans = read()
record(ans)
send({
    "type": "control_request",
    "request_id": "req-2",
    "request": {
        "subtype": "can_use_tool",
        "tool_name": "Edit",
        "tool_use_id": "toolu-2",
        "input": {"file_path": "a.rs", "new_string": "x"},
    },
})
ans = read()
record(ans)
send({
    "type": "result",
    "subtype": "success",
    "is_error": False,
    "session_id": "sess-1",
    "result": "done",
    "usage": {
        "input_tokens": 10,
        "cache_read_input_tokens": 2,
        "cache_creation_input_tokens": 1,
        "output_tokens": 5,
        "output_tokens_details": {"thinking_tokens": 3},
    },
})

# handle later control_request interrupt or more user messages until EOF
while True:
    msg = read()
    if msg is None:
        break
    record(msg)
    subtype = (msg.get("request") or {}).get("subtype")
    if msg.get("type") == "control_request" and subtype in {
        "set_model", "set_permission_mode", "apply_flag_settings",
    }:
        send({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": msg["request_id"], "response": {}},
        })
    if msg.get("type") == "control_request" and subtype == "interrupt":
        send({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": msg.get("request_id"), "response": {}},
        })
        send({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": True,
            "session_id": "sess-1",
            "result": "interrupted",
            "errors": ["interrupted"],
        })
