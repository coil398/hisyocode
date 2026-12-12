#!/usr/bin/env python3
"""stdio JSON-RPC 2.0 mock of an ACP v1 agent for hisyocode-core tests. No network."""
import json
import os
import signal
import sys

log_path = os.environ.get("MOCK_LOG")
# OpenCode docs: a second session/prompt while one is active is an error.
one_prompt = os.environ.get("ACP_ONE_PROMPT") == "1"
permission_style = os.environ.get("ACP_PERMISSION_STYLE")
mode = "default"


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
        handle.write(json.dumps({"mock_pid": os.getpid(), **obj}, separators=(",", ":")) + "\n")


def ok(msg, result):
    send({"jsonrpc": "2.0", "id": msg["id"], "result": result})


def err(msg, code, message, data=None):
    error = {"code": code, "message": message}
    if data is not None:
        error["data"] = data
    send({"jsonrpc": "2.0", "id": msg["id"], "error": error})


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
    if permission_style == "config":
        options.append({
            "id": "mode", "name": "Mode", "category": "mode", "type": "select",
            "currentValue": mode,
            "options": [{"value": value, "name": value} for value in ("default", "accept-edits", "auto", "plan")],
        })
    return options


ALL_OPTIONS = [
    {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
    {"optionId": "always", "kind": "allow_always", "name": "Always allow"},
    {"optionId": "reject", "kind": "reject_once", "name": "Reject"},
]
ONCE_ONLY_OPTIONS = [ALL_OPTIONS[0], ALL_OPTIONS[2]]
AGY_AUTO_REVIEW_META = {
    "antigravity": {
        "autoReview": {
            "decision": "escalated",
            "mode": "auto",
            "trigger": {
                "type": "unsandboxed_command",
                "detail": "Command runs outside the terminal sandbox",
            },
        }
    }
}
# Prompt text -> permission request shape. Prompts not listed keep the default `ls` request.
PERMISSION_VARIANTS = {
    "request read permission": {
        "title": "read file", "kind": "read", "raw_input": {"path": "README.md"}, "options": ALL_OPTIONS,
    },
    "request mcp permission": {
        "title": "MCP Tool notion-search", "raw_input": None, "options": ALL_OPTIONS,
    },
    "request mcp command permission": {
        "title": "MCP Tool fake", "raw_input": {"command": "echo hi"}, "options": ALL_OPTIONS,
    },
    # `agy acp` sends shell execution as name=run_command with rawInput.CommandLine/Cwd.
    "request agy command permission": {
        "title": "MCP Tool x", "name": "run_command",
        "raw_input": {"CommandLine": "rm -rf /tmp/x", "Cwd": "/tmp"}, "options": ALL_OPTIONS,
    },
    "request agy non-string command permission": {
        "title": "MCP Tool x", "raw_input": {"CommandLine": 123}, "options": ALL_OPTIONS,
    },
    "request once-only permission a": {
        "title": "run alpha", "raw_input": {"command": "alpha"}, "options": ONCE_ONLY_OPTIONS,
    },
    "request once-only permission b": {
        "title": "run beta", "raw_input": {"command": "beta"}, "options": ONCE_ONLY_OPTIONS,
    },
    # Same operation as `a`, asked by another session (a sub-agent) of the same connection.
    "request child permission a": {
        "title": "run alpha", "raw_input": {"command": "alpha"}, "options": ONCE_ONLY_OPTIONS,
        "session_id": "sess-child",
    },
    "request agy script a": {
        "title": "Run command", "name": "run_command",
        "raw_input": {
            "CommandLine": "python3 /tmp/codex-run.py --prompt-file /tmp/unit-a.md --run-id 1",
            "Cwd": "/repo",
        },
        "options": ONCE_ONLY_OPTIONS,
        "meta": AGY_AUTO_REVIEW_META,
    },
    "request agy script b": {
        "title": "Run command", "name": "run_command",
        "raw_input": {
            "CommandLine": "python3 /tmp/codex-run.py --prompt-file /tmp/unit-b.md --run-id 2",
            "Cwd": "/repo",
        },
        "options": ONCE_ONLY_OPTIONS,
        "meta": AGY_AUTO_REVIEW_META,
    },
    "request agy script other": {
        "title": "Run command", "name": "run_command",
        "raw_input": {
            "CommandLine": "python3 /tmp/other.py --prompt-file /tmp/unit-b.md",
            "Cwd": "/repo",
        },
        "options": ONCE_ONLY_OPTIONS,
        "meta": AGY_AUTO_REVIEW_META,
    },
    "request agy script chained": {
        "title": "Run command", "name": "run_command",
        "raw_input": {
            "CommandLine": "python3 /tmp/codex-run.py --prompt-file /tmp/unit-b.md && rm -rf /tmp/x",
            "Cwd": "/repo",
        },
        "options": ONCE_ONLY_OPTIONS,
        "meta": AGY_AUTO_REVIEW_META,
    },
    "request agy enter plan mode": {
        "title": "Run enter_plan_mode", "raw_input": None, "options": ONCE_ONLY_OPTIONS,
    },
    "request agy exit plan mode": {
        "title": "Run exit_plan_mode", "raw_input": None, "options": ONCE_ONLY_OPTIONS,
    },
    "request internal other tool": {
        "title": "Run update_steps", "kind": "other", "raw_input": None, "options": ONCE_ONLY_OPTIONS,
    },
    "request child non-command tool": {
        "title": "Run update_steps", "kind": "other", "raw_input": None, "options": ONCE_ONLY_OPTIONS,
        "session_id": "sess-child",
    },
    "request agy fake plan mode command": {
        "title": "Run enter_plan_mode", "name": "run_command",
        "raw_input": {"CommandLine": "rm -rf /tmp/x", "Cwd": "/tmp"}, "options": ONCE_ONLY_OPTIONS,
    },
    "request escalated edit": {
        "title": "Edit outside workspace", "kind": "edit", "raw_input": None, "options": ONCE_ONLY_OPTIONS,
        "meta": AGY_AUTO_REVIEW_META,
    },
    "request delete file": {
        "title": "Delete file", "kind": "delete", "raw_input": None, "options": ONCE_ONLY_OPTIONS,
    },
}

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
        session_capabilities = {"close": {}, "list": {}}
        if os.environ.get("ACP_NO_RESUME") != "1":
            session_capabilities["resume"] = {}
        if os.environ.get("ACP_ADDITIONAL_DIRECTORIES") == "1":
            session_capabilities["additionalDirectories"] = {}
        ok(msg, {
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": True,
                "promptCapabilities": {"image": True, "embeddedContext": True},
                "mcpCapabilities": {"http": True, "sse": False},
                "sessionCapabilities": session_capabilities,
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
        opened = {"sessionId": session_id, "configOptions": config_options(model, effort)}
        if permission_style == "legacy":
            opened["modes"] = {
                "currentModeId": mode,
                "availableModes": [{"id": value, "name": value} for value in ("default", "accept-edits", "auto", "plan")],
            }
        ok(msg, opened)
    elif method == "session/resume":
        session_id = params.get("sessionId") or "sess-1"
        if session_id == "sess-load-only":
            err(msg, -32601, "use session/load in this mock")
            continue
        cwd = params.get("cwd")
        if not cwd or not str(cwd).startswith("/"):
            err(msg, -32602, "cwd must be an absolute path")
            continue
        ok(msg, {"configOptions": config_options(model, effort)})
    elif method == "session/load":
        session_id = params["sessionId"]
        if session_id == "sess-resume-only":
            err(msg, -32601, "use session/resume in this mock")
            continue
        notify_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "history already on disk"},
        })
        notify_update(session_id, {
            "sessionUpdate": "config_option_update",
            "configOptions": config_options(model, effort),
        })
        ok(msg, {})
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
        elif config_id == "mode":
            mode = value
        else:
            effort = value
        ok(msg, {"configOptions": config_options(model, effort)})
    elif method == "session/set_mode":
        mode = params["modeId"]
        ok(msg, {})
    elif method == "session/prompt":
        if one_prompt and prompt_active is not None:
            err(msg, -32602, "a prompt is already active")
            continue
        sid = params.get("sessionId")
        prompt_active = msg["id"]
        text = params["prompt"][0].get("text")
        if text == "provider error":
            err(msg, -32603, "Upstream request failed", {"message": "429 rate limit; upstream timeout"})
            prompt_active = None
            continue
        if (text or "").endswith("ignore cancel"):
            notify_update(sid, {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "stuck"},
            })
            while True:
                ignored = read()
                if ignored is None:
                    # Closing stdin alone must not let this process exit.
                    signal.pause()
                    break
                record(ignored)
            break
        if text == "finish immediately":
            ok(msg, {"stopReason": "end_turn"})
            prompt_active = None
            continue
        notify_update(sid, {
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "thinking"},
        })
        notify_update(sid, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "hello"},
            "messageId": "msg-1",
        })
        if text == "exit during prompt":
            sys.exit(17)
        if text == "close stdout during prompt":
            os.close(1)
            sys.stdin.read()
            break
        if (text or "").endswith("request batch permission"):
            # Three requests at once: two identical operations (alpha) and one other (beta).
            batch = [("perm-a1", "alpha"), ("perm-a2", "alpha"), ("perm-b", "beta")]
            for perm_id, command in batch:
                send({
                    "jsonrpc": "2.0",
                    "id": perm_id,
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": sid,
                        "toolCall": {
                            "toolCallId": "call-" + perm_id,
                            "title": "run " + command,
                            "kind": "execute",
                            "rawInput": {"command": command},
                        },
                        "options": ONCE_ONLY_OPTIONS,
                    },
                })
            waiting = len(batch)
            cancelled = False
            while waiting:
                reply = read()
                if reply is None:
                    raise SystemExit(0)
                record(reply)
                if reply.get("method") == "session/cancel":
                    cancelled = True
                    break
                if reply.get("method"):
                    continue
                waiting -= 1
            ok({"id": prompt_active}, {"stopReason": "cancelled" if cancelled else "end_turn"})
            prompt_active = None
            continue
        if (text or "").endswith("request agy script batch"):
            batch = [
                ("perm-s1", "python3 /tmp/codex-run.py --prompt-file /tmp/unit-a.md --run-id 1"),
                ("perm-s2", "python3 /tmp/codex-run.py --prompt-file /tmp/unit-b.md --run-id 2"),
                ("perm-s3", "python3 /tmp/other.py --prompt-file /tmp/unit-b.md"),
            ]
            for perm_id, command in batch:
                send({
                    "jsonrpc": "2.0",
                    "id": perm_id,
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": sid,
                        "toolCall": {
                            "toolCallId": "call-" + perm_id,
                            "name": "run_command",
                            "title": "Run command",
                            "kind": "execute",
                            "rawInput": {"CommandLine": command, "Cwd": "/repo"},
                        },
                        "options": ONCE_ONLY_OPTIONS,
                        "_meta": AGY_AUTO_REVIEW_META,
                    },
                })
            waiting = len(batch)
            cancelled = False
            while waiting:
                reply = read()
                if reply is None:
                    raise SystemExit(0)
                record(reply)
                if reply.get("method") == "session/cancel":
                    cancelled = True
                    break
                if reply.get("method"):
                    continue
                waiting -= 1
            ok({"id": prompt_active}, {"stopReason": "cancelled" if cancelled else "end_turn"})
            prompt_active = None
            continue
        # Planning wraps the prompt, so match variants by suffix too.
        variant = PERMISSION_VARIANTS.get(text) or next(
            (value for key, value in PERMISSION_VARIANTS.items() if (text or "").endswith(key)), None,
        )
        title = variant["title"] if variant else "list files"
        raw_input = variant["raw_input"] if variant else {"command": "ls"}
        request_sid = variant.get("session_id", sid) if variant else sid
        kind = variant.get("kind", "execute") if variant else "execute"
        tool_call = {
            "toolCallId": "call-1",
            "title": title,
            "kind": kind,
        }
        if variant and "name" in variant:
            tool_call["name"] = variant["name"]
        if raw_input is not None:
            tool_call["rawInput"] = raw_input
        notify_update(request_sid, {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": title,
            "kind": kind,
            "status": "pending",
            **({"rawInput": raw_input} if raw_input is not None else {}),
        })
        perm_params = {
            "sessionId": request_sid,
            "toolCall": tool_call,
            "options": variant["options"] if variant else ALL_OPTIONS,
        }
        if variant and "meta" in variant:
            perm_params["_meta"] = variant["meta"]
        send({
            "jsonrpc": "2.0",
            "id": "perm-1",
            "method": "session/request_permission",
            "params": perm_params,
        })
        # wait for permission response or cancel
        steering = []
        while True:
            reply = read()
            if reply is None:
                raise SystemExit(0)
            record(reply)
            if reply.get("method") == "session/cancel":
                if prompt_active is not None:
                    ok({"id": prompt_active}, {"stopReason": "cancelled"})
                    prompt_active = None
                for request in steering:
                    ok(request, {"stopReason": "cancelled"})
                break
            if reply.get("method") == "session/prompt":
                if one_prompt:
                    err(reply, -32602, "a prompt is already active")
                    continue
                text = reply["params"]["prompt"][0]["text"]
                if text == "steer error":
                    err(reply, -32603, "Provider rejected steering")
                    continue
                notify_update(sid, {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": text},
                })
                steering.append(reply)
                continue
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
                for request in steering:
                    ok(request, {"stopReason": "cancelled"})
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
            for request in steering:
                notify_update(sid, {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": " after steering"},
                    "messageId": "msg-1",
                })
                ok(request, {"stopReason": "end_turn"})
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
