//! server の全 RPC を MCP ツールとして 1:1 で載せる。
//!
//! 既存 core の `/mcp`（11 ツール、bridge トークン）は残す。
//! こちらはペアリングまたは stdio の親プロセス権限で、書き込みは明示した範囲だけ。

use std::io::{BufRead, Write};

use serde_json::{json, Value};

use crate::backend::Backend;
use crate::pairing::TokenScope;
use crate::{Loopback, RpcRequest, RpcResponse, RPC_METHODS};

const PROTOCOL_VERSION: &str = "2025-06-18";
const READ_ONLY: &str = "read only";

pub fn write_method(method: &str) -> bool {
    matches!(
        method,
        "send"
            | "permit.decide"
            | "threads.pin"
            | "threads.unpin"
            | "threads.rename"
            | "threads.settle"
            | "threads.unsettle"
            | "threads.snooze"
            | "threads.wake"
            | "threads.archive"
            | "threads.unarchive"
            | "threads.delete"
            | "threads.autoSettle"
            | "threads.undo"
            | "agent.start"
            | "agent.delegate"
            | "agent.resume"
            | "agent.send"
            | "agent.sendPrompt"
            | "agent.answerInput"
            | "agent.setGoal"
            | "agent.compact"
            | "agent.revert"
            | "agent.setName"
            | "agent.clear"
            | "agent.approve"
            | "agent.stop"
            | "agent.interrupt"
            | "queue.enqueue"
            | "queue.edit"
            | "queue.remove"
            | "queue.moveUp"
            | "queue.moveDown"
            | "queue.sendNow"
            | "queue.hold"
            | "queue.resume"
            | "queue.holdAll"
            | "pending.enqueue"
            | "pending.flush"
            | "workspace.worktree"
            | "workspace.scratch"
            | "workspace.remove"
    )
}

pub fn tool_name(method: &str) -> String {
    method.replace('.', "_")
}

pub fn method_of(name: &str) -> Option<&'static str> {
    RPC_METHODS
        .iter()
        .copied()
        .find(|method| tool_name(method) == name)
}

/// JSON-RPC の単発または batch。通知だけのときは `None`（HTTP なら 202）。
pub fn rpc<B: Backend>(
    loopback: &mut Loopback<B>,
    scope: TokenScope,
    body: &str,
) -> Option<(u16, Vec<u8>)> {
    let v: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            return Some((
                200,
                to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": "JSON が読めない" },
                })),
            ));
        }
    };
    if let Some(batch) = v.as_array() {
        let out: Vec<Value> = batch
            .iter()
            .filter_map(|item| one(loopback, scope, item))
            .collect();
        if out.is_empty() {
            return None;
        }
        return Some((200, to_vec(&Value::Array(out))));
    }
    one(loopback, scope, &v).map(|r| (200, to_vec(&r)))
}

/// 改行区切りの JSON-RPC。埋め込み改行は持たない（MCP stdio）。
pub fn serve_stdio<B, R, W>(
    loopback: &mut Loopback<B>,
    scope: TokenScope,
    input: R,
    mut output: W,
) -> Result<(), &'static str>
where
    B: Backend,
    R: BufRead,
    W: Write,
{
    for line in input.lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => return Err("io"),
        };
        if line.trim().is_empty() {
            continue;
        }
        if let Some((_, body)) = rpc(loopback, scope, &line) {
            output.write_all(&body).map_err(|_| "io")?;
            output.write_all(b"\n").map_err(|_| "io")?;
            output.flush().map_err(|_| "io")?;
        }
    }
    Ok(())
}

fn one<B: Backend>(loopback: &mut Loopback<B>, scope: TokenScope, req: &Value) -> Option<Value> {
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    if method.starts_with("notifications/") {
        return None;
    }
    let id = req.get("id").cloned()?;
    let result = match method {
        "initialize" => json!({
            "protocolVersion": req
                .pointer("/params/protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(PROTOCOL_VERSION),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "hisyocode", "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => return Some(tool_call(loopback, scope, id, req.get("params"))),
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("{method} はない") },
            }));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tool_call<B: Backend>(
    loopback: &mut Loopback<B>,
    scope: TokenScope,
    id: Value,
    params: Option<&Value>,
) -> Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("");
    let args = params
        .and_then(|p| p.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let Some(method) = method_of(name) else {
        return tool_result(id, true, "unknown tool");
    };
    if write_method(method) && !scope.allows_write() {
        return tool_result(id, true, READ_ONLY);
    }
    let body = if args.is_null() { json!({}) } else { args };
    let response = loopback.call(RpcRequest {
        id: "mcp".into(),
        method: method.to_string(),
        body,
    });
    match response {
        RpcResponse { error: Some(error), .. } => tool_result(id, true, &error),
        RpcResponse { body, .. } => {
            let text = match body {
                Some(value) => value.to_string(),
                None => "{}".to_string(),
            };
            tool_result(id, false, &text)
        }
    }
}

fn tool_result(id: Value, is_error: bool, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": is_error,
        },
    })
}

fn tools() -> Value {
    Value::Array(RPC_METHODS.iter().map(|method| tool(*method)).collect())
}

fn tool(method: &str) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": properties(method),
    });
    if let Some(required) = required(method) {
        schema["required"] = json!(required);
    }
    json!({
        "name": tool_name(method),
        "description": description(method),
        "inputSchema": schema,
    })
}

fn description(method: &str) -> String {
    let kind = if write_method(method) {
        "書き込み"
    } else {
        "読み取り"
    };
    format!("{kind}。server RPC `{method}` と同じ引数。")
}

fn properties(method: &str) -> Value {
    match method {
        "agent.models" => json!({
            "after": { "type": ["integer", "null"] },
            "refresh": { "type": "boolean" },
        }),
        "send" => json!({
            "runtime": { "type": "string" },
            "sessionId": { "type": "string" },
            "cwd": { "type": "string" },
            "text": { "type": "string" },
            "mode": { "type": "string" },
            "clientId": { "type": "string" },
        }),
        "permit.decide" => json!({
            "runtime": { "type": "string" },
            "sessionId": { "type": "string" },
            "cwd": { "type": "string" },
            "action": { "type": "string" },
            "callId": { "type": "string" },
        }),
        "threads.rename" => json!({
            "key": { "type": "string" },
            "title": { "type": "string" },
        }),
        "threads.snooze" => json!({
            "key": { "type": "string" },
            "until": { "type": "number" },
        }),
        "threads.autoSettle" => json!({
            "key": { "type": "string" },
            "mode": { "type": "string" },
        }),
        "threads.undo" => json!({
            "key": { "type": "string" },
            "previous": {},
        }),
        "search" => json!({
            "q": { "type": "string" },
        }),
        "queue.enqueue" => json!({
            "key": { "type": "string" },
            "text": { "type": "string" },
        }),
        "queue.edit" => json!({
            "id": { "type": "string" },
            "text": { "type": "string" },
        }),
        "queue.remove" | "queue.moveUp" | "queue.moveDown" | "queue.sendNow" => json!({
            "id": { "type": "string" },
        }),
        "queue.list" | "queue.hold" | "queue.resume" => json!({
            "key": { "type": "string" },
        }),
        "agent.start" => json!({
            "provider": { "type": "string" },
            "cwd": { "type": "string" },
            "model": { "type": "string" },
            "permissionMode": { "type": "string" },
            "initialPrompt": { "type": "string" },
            "resumeNativeId": { "type": "string" },
            "forkFromNativeId": { "type": "string" },
            "effort": { "type": "string" },
            "location": { "type": "object" },
        }),
        "agent.delegate" => json!({
            "parentThreadId": {"type":"string"}, "provider": {"type":"string"},
            "task": {"type":"string"}, "model": {"type":"string"},
            "location": {"type":"object"}, "cwd": {"type":"string"},
            "worktree": {"type":"boolean"}, "branch": {"type":"string"}
        }),
        "agent.resume" => json!({
            "provider": { "type": "string" },
            "resumeNativeId": { "type": "string" },
            "cwd": { "type": "string" },
            "model": { "type": "string" },
            "permissionMode": { "type": "string" },
            "initialPrompt": { "type": "string" },
            "effort": { "type": "string" },
            "location": { "type": "object" },
        }),
        "agent.send" => json!({
            "threadId": { "type": "string" },
            "text": { "type": "string" },
        }),
        "agent.sendPrompt" => json!({
            "threadId": { "type": "string" },
            "parts": { "type": "array", "items": { "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "text" },
                        "text": { "type": "string" },
                    },
                    "required": ["type", "text"],
                },
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "image" },
                        "name": { "type": "string" },
                        "dataBase64": { "type": "string" },
                    },
                    "required": ["type", "name", "dataBase64"],
                },
            ] } },
        }),
        "agent.answerInput" => json!({
            "threadId": { "type": "string" },
            "approvalId": { "type": "string" },
            "answers": {
                "type": "object",
                "additionalProperties": { "type": "array", "items": { "type": "string" } },
            },
        }),
        "agent.setGoal" => json!({
            "threadId": { "type": "string" },
            "objective": { "type": "string" },
        }),
        "agent.revert" => json!({
            "threadId": { "type": "string" },
            "beforeTurnId": { "type": "string" },
        }),
        "agent.setName" => json!({
            "threadId": { "type": "string" },
            "name": { "type": "string" },
        }),
        "agent.approve" => json!({
            "threadId": { "type": "string" },
            "approvalId": { "type": "string" },
            "decision": { "type": "string" },
        }),
        "agent.stop" | "agent.interrupt" | "agent.compact" | "agent.clear" => json!({
            "threadId": { "type": "string" },
        }),
        "agent.events" | "threads.events" => json!({
            "threadId": { "type": "string" },
            "sinceSeq": { "type": "number" },
        }),
        "pending.enqueue" => json!({
            "op": { "type": "object" },
        }),
        "threads.handoff" => json!({
            "key": { "type": "string" },
            "provider": { "type": "string" },
            "maxBytes": { "type": "number" },
            "fork": { "type": "boolean" },
        }),
        "workspace.worktree" => json!({
            "repo": { "type": "string" },
            "branch": { "type": "string" },
        }),
        "workspace.scratch" => json!({
            "id": { "type": "string" },
        }),
        "workspace.remove" => json!({
            "path": { "type": "string" },
        }),
        _ => json!({}),
    }
}

fn required(method: &str) -> Option<Vec<&'static str>> {
    match method {
        "send" => Some(vec!["runtime", "sessionId", "cwd", "text"]),
        "permit.decide" => Some(vec!["runtime", "sessionId", "cwd", "action"]),
        "threads.rename" => Some(vec!["key", "title"]),
        "threads.snooze" => Some(vec!["key", "until"]),
        "threads.autoSettle" => Some(vec!["key", "mode"]),
        "search" => Some(vec!["q"]),
        "queue.enqueue" => Some(vec!["key", "text"]),
        "queue.edit" => Some(vec!["id", "text"]),
        "queue.remove" | "queue.moveUp" | "queue.moveDown" | "queue.sendNow" => Some(vec!["id"]),
        "queue.hold" | "queue.resume" => Some(vec!["key"]),
        "agent.start" => Some(vec!["provider", "cwd"]),
        "agent.delegate" => Some(vec!["parentThreadId", "provider", "task"]),
        "agent.resume" => Some(vec!["provider", "cwd", "resumeNativeId"]),
        "agent.send" => Some(vec!["threadId", "text"]),
        "agent.sendPrompt" => Some(vec!["threadId", "parts"]),
        "agent.answerInput" => Some(vec!["threadId", "approvalId", "answers"]),
        "agent.setGoal" => Some(vec!["threadId", "objective"]),
        "agent.revert" => Some(vec!["threadId", "beforeTurnId"]),
        "agent.setName" => Some(vec!["threadId", "name"]),
        "agent.approve" => Some(vec!["threadId", "approvalId", "decision"]),
        "agent.stop" | "agent.interrupt" | "agent.compact" | "agent.clear"
        | "agent.events" | "threads.events" => Some(vec!["threadId"]),
        "pending.enqueue" => Some(vec!["op"]),
        "threads.handoff" => Some(vec!["key", "provider"]),
        "workspace.worktree" => Some(vec!["repo", "branch"]),
        "workspace.scratch" => Some(vec!["id"]),
        "workspace.remove" => Some(vec!["path"]),
        m if m.starts_with("threads.") && m != "threads.list" && m != "threads.undo" && m != "threads.events" && m != "threads.handoff" => {
            Some(vec!["key"])
        }
        _ => None,
    }
}

fn to_vec(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, MemoryBackend};
    use hisyocode_core::session::AgentKind;
    use std::io::Cursor;

    fn loopback() -> Loopback<MemoryBackend> {
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "fix typo", AgentKind::Codex));
        Loopback::new(backend)
    }

    fn names() -> Vec<String> {
        RPC_METHODS.iter().map(|method| tool_name(method)).collect()
    }

    #[test]
    fn tools_cover_every_rpc_method() {
        let mut loopback = loopback();
        let (_, body) = rpc(
            &mut loopback,
            TokenScope::Read,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let got: Vec<String> = v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        let expected = names();
        assert_eq!(got, expected);
        assert!(got.iter().any(|name| name == "sessions_list"));
        assert!(got.iter().any(|name| name == "agent_start"));
        assert!(got.iter().any(|name| name == "queue_enqueue"));
        assert!(got.iter().any(|name| name == "search"));
        assert_eq!(got.len(), RPC_METHODS.len());
    }

    #[test]
    fn read_scope_lists_and_rejects_write() {
        let mut loopback = loopback();
        let (_, body) = rpc(
            &mut loopback,
            TokenScope::Read,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sessions_list","arguments":{}}}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], false);
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("s1"));

        let (_, body) = rpc(
            &mut loopback,
            TokenScope::Read,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send","arguments":{"runtime":"codex","sessionId":"s1","cwd":"/tmp/example","text":"hi"}}}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert_eq!(v["result"]["content"][0]["text"], READ_ONLY);
        assert!(loopback.backend().recorded_sends().is_empty());
    }

    #[test]
    fn write_scope_sends() {
        let mut loopback = loopback();
        let (_, body) = rpc(
            &mut loopback,
            TokenScope::Write,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"send","arguments":{"runtime":"codex","sessionId":"s1","cwd":"/tmp/example","text":"hi","mode":"queue"}}}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], false, "{v:?}");
        assert_eq!(loopback.backend().recorded_sends().len(), 1);
        assert_eq!(loopback.backend().recorded_sends()[0].text, "hi");
    }

    #[test]
    fn search_and_queue_tools() {
        let mut loopback = loopback();
        let (_, body) = rpc(
            &mut loopback,
            TokenScope::Read,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search","arguments":{"q":"typo"}}}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], false, "{v:?}");
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("s1"));

        let (_, denied) = rpc(
            &mut loopback,
            TokenScope::Read,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"queue_enqueue","arguments":{"key":"codex/s1","text":"later"}}}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&denied).unwrap();
        assert_eq!(v["result"]["content"][0]["text"], READ_ONLY);

        let (_, body) = rpc(
            &mut loopback,
            TokenScope::Write,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"queue_enqueue","arguments":{"key":"codex/s1","text":"later"}}}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], false, "{v:?}");
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("q0"));
    }

    #[test]
    fn stdio_round_trip() {
        let mut loopback = loopback();
        let input = Cursor::new(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#,
        );
        let mut output = Vec::new();
        serve_stdio(&mut loopback, TokenScope::Read, input, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let init: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "hisyocode");
        let listed: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            listed["result"]["tools"].as_array().unwrap().len(),
            RPC_METHODS.len()
        );
    }

    #[test]
    fn unknown_tool_is_error() {
        let mut loopback = loopback();
        let (_, body) = rpc(
            &mut loopback,
            TokenScope::Write,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
    }
}
