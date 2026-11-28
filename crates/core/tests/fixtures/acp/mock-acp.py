#!/usr/bin/env python3
"""stdio JSON-RPC 2.0 mock of an ACP v1 agent for hisyocode-core tests. No network."""
import json
import os
import sys

log_path = os.environ.get("MOCK_LOG")
# OpenCode docs: a second session/prompt while one is active is an error.
one_prompt = os.environ.get("ACP_ONE_PROMPT") == "1"


def read():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)


def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def record(obj):
    if not log_path:
        return
    with open(log_path, "a") as handle:
        handle.write(json.dumps(obj, separators=(",", ":")) + "\n")


def ok(msg, result):
    send({"jsonrpc": "2.0", "id": msg["id"], "result": result})


def err(msg, code, message):
    send({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": code, "message": message}})


def notify_update(session_id, update):
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id, "update": update},
    })


def config_options(model, effort=None):
    thinking_id, levels = {
        "default-model": ("effort", [("low", "Light"), ("high", "Deep")]),
        "reasoning-model": ("budget", [("budget=200", "Short"), ("budget=600", "Long")]),
        "plain-model": (None, []),
    }[model]
    options = [{
        "id": "model",
        "name": "Model",
        "category": "model",
        "type": "select",
        "currentValue": model,
        "options": [
            {"value": "default-model", "name": "Default"},
            {"value": "reasoning-model", "name": "Reasoning"},
            {"value": "plain-model", "name": "Plain"},
        ],
    }]
    if thinking_id is not None:
        options.append({
            "id": thinking_id,
            "name": "Thinking level",
            "category": "thought_level",
            "type": "select",
            "currentValue": effort or levels[0][0],
            "options": [{"value": value, "name": name} for value, name in levels],
        })
    return options


model = "default-model"
effort = None
prompt_active = None
session_id = "sess-1"

while True:
    msg = read()
    if msg is None:
        break
    record(msg)
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        version = params.get("protocolVersion")
        if version != 1:
            err(msg, -32602, "unsupported protocol version")
            continue
        ok(msg, {
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": True,
                "promptCapabilities": {"image": True, "embeddedContext": True},
                "mcpCapabilities": {"http": True, "sse": False},
                "sessionCapabilities": {"close": {}, "list": {}, "resume": {}},
            },
            "agentInfo": {"name": "mock-acp", "version": "test"},
            "authMethods": [],
        })
    elif method == "session/new":
        cwd = params.get("cwd")
        if not cwd or not str(cwd).startswith("/"):
            err(msg, -32602, "cwd must be an absolute path")
            continue
        if "mcpServers" not in params:
            err(msg, -32602, "mcpServers is required")
            continue
        session_id = "sess-1"
        ok(msg, {"sessionId": session_id, "configOptions": config_options(model, effort)})
    elif method == "session/resume":
        session_id = params.get("sessionId") or "sess-1"
        cwd = params.get("cwd")
        if not cwd or not str(cwd).startswith("/"):
            err(msg, -32602, "cwd must be an absolute path")
            continue
        ok(msg, {"configOptions": config_options(model, effort)})
    elif method == "session/load":
        err(msg, -32601, "use session/resume in this mock")
    elif method == "session/set_config_option":
        config_id = params.get("configId")
        value = params.get("value")
        current = config_options(model, effort)
        selected = next((option for option in current if option["id"] == config_id), None)
        if selected is None or not any(choice["value"] == value for choice in selected["options"]):
            err(msg, -32602, "option not advertised for current model")
            continue
        if config_id == "model":
            model, effort = value, None
        else:
            effort = value
        ok(msg, {"configOptions": config_options(model, effort)})
    elif method == "session/set_mode":
        ok(msg, {})
    elif method == "session/prompt":
        if one_prompt and prompt_active is not None:
            err(msg, -32602, "a prompt is already active")
            continue
        sid = params.get("sessionId")
        prompt_active = msg["id"]
        notify_update(sid, {
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "thinking"},
        })
        notify_update(sid, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "hello"},
            "messageId": "msg-1",
        })
        notify_update(sid, {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "list files",
            "kind": "execute",
            "status": "pending",
            "rawInput": {"command": "ls"},
        })
        send({
            "jsonrpc": "2.0",
            "id": "perm-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": sid,
                "toolCall": {
                    "toolCallId": "call-1",
                    "title": "list files",
                    "kind": "execute",
                    "rawInput": {"command": "ls"},
                },
                "options": [
                    {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
                    {"optionId": "always", "kind": "allow_always", "name": "Always allow"},
                    {"optionId": "reject", "kind": "reject_once", "name": "Reject"},
                ],
            },
        })
        # wait for permission response or cancel
        while True:
            reply = read()
            if reply is None:
                raise SystemExit(0)
            record(reply)
            if reply.get("method") == "session/cancel":
                if prompt_active is not None:
                    ok({"id": prompt_active}, {"stopReason": "cancelled"})
                    prompt_active = None
                break
            if reply.get("method"):
                # ignore other requests during wait, except cancel already handled
                continue
            # permission response
            outcome = ((reply.get("result") or {}).get("outcome") or {})
            if outcome.get("outcome") == "cancelled" or (
                outcome.get("outcome") == "selected" and outcome.get("optionId") == "reject"
            ):
                notify_update(sid, {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-1",
                    "status": "failed",
                })
                ok({"id": prompt_active}, {"stopReason": "cancelled" if outcome.get("outcome") == "cancelled" else "end_turn"})
                prompt_active = None
                break
            notify_update(sid, {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": "completed",
            })
            notify_update(sid, {
                "sessionUpdate": "session_info_update",
                "title": "example",
            })
            ok({"id": prompt_active}, {"stopReason": "end_turn"})
            prompt_active = None
            break
    elif method == "session/cancel":
        if prompt_active is not None:
            ok({"id": prompt_active}, {"stopReason": "cancelled"})
            prompt_active = None
        # cancel is a notification; no response required
    elif method == "session/close":
        ok(msg, {})
    else:
        if "id" in msg:
            err(msg, -32601, "method not found")
