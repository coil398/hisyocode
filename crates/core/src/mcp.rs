// MCP (Model Context Protocol) の JSON-RPC を bridge の HTTP サーバに載せる。
// streamable HTTP の最小構成: POST /mcp に単発または batch の JSON-RPC。
// SSE ストリームは張らない(GET は 405)。
use serde_json::{json, Value};

/// 返り値は (status, body)。None = 通知だけなので 202 で空を返す。
/// パース失敗は -32700 を返す(通知と混ぜるとクライアントが応答を待ち続ける)
pub fn rpc(body: &str) -> Option<(u16, Vec<u8>)> {
    let v: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            return Some((
                200,
                serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("JSON が読めない: {e}") },
                }))
                .unwrap_or_default(),
            ));
        }
    };
    if let Some(batch) = v.as_array() {
        let out: Vec<Value> = batch.iter().filter_map(one).collect();
        if out.is_empty() {
            return None;
        }
        return Some((200, serde_json::to_vec(&out).unwrap_or_default()));
    }
    one(&v).map(|r| (200, serde_json::to_vec(&r).unwrap_or_default()))
}

fn one(req: &Value) -> Option<Value> {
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
                .unwrap_or("2025-06-18"),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "hisyocode", "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => return Some(tool_call(id, req.get("params"))),
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("{method} はない") },
            }))
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tools() -> Value {
    json!([
        {
            "name": "hisyocode_agents",
            "description": "hisyocode が一覧している AI エージェントのエージェント。状態(running/waiting/idle)・タイトル・ランタイム・モデル・トークン・cwd を返す",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "hisyocode_agent",
            "description": "エージェントの詳細。id は hisyocode_agents の結果から取る",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "エージェント id(例: devin:xxx)" },
                },
                "required": ["id"],
            },
        },
        {
            "name": "hisyocode_send",
            "description": "エージェントにテキストを送る。id は hisyocode_agents の結果から。入力待ちへの回答や追加指示に使う。実行中ならキューに入る",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "エージェント id(例: devin:xxx)" },
                    "text": { "type": "string", "description": "送る本文" },
                },
                "required": ["id", "text"],
            },
        },
        {
            "name": "hisyocode_halt",
            "description": "エージェントのプロセスを止める。action は stop(中断、既定)か kill(強制終了)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "エージェント id(例: devin:xxx)" },
                    "action": { "type": "string", "description": "stop / kill。省略は stop" },
                },
                "required": ["id"],
            },
        },
        {
            "name": "hisyocode_host",
            "description": "このマシンの名前と IP。どの PC の HISYOCODE かを確認する",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "hisyocode_outbox",
            "description": "送信キュー(queued)と最近の送信結果(results: fired/ok/err)を返す。送信が届いているか調べるときに使う",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "hisyocode_cancel",
            "description": "送信キューの項目を取り消す。id は hisyocode_outbox の queued の id(p-で始まる)。取り消し後のキューを返す",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "キュー id(例: p-1790...)" },
                },
                "required": ["id"],
            },
        },
        {
            "name": "hisyocode_permit",
            "description": "承認待ちの操作を承認/拒否する。id は hisyocode_agents の結果から(permit が付いているエージェント)。action はランタイム依存(例: always/once/reject)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "エージェント id(例: devin:xxx)" },
                    "action": { "type": "string", "description": "承認アクション(always / once / reject 等)" },
                    "callId": { "type": "string", "description": "省略時はエージェントが持つ permit.callId" },
                },
                "required": ["id", "action"],
            },
        },
        {
            "name": "hisyocode_debug",
            "description": "デバッグログの末尾と走査で見つけた健全性警告(DB/WAL 肥大など)を返す。不具合調査の入口",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lines": { "type": "number", "description": "ログ行数。省略は 200" },
                },
            },
        },
        {
            "name": "hisyocode_search",
            "description": "エージェントのタイトル・本文を全文検索する。q は必須",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "q": { "type": "string", "description": "検索語" },
                },
                "required": ["q"],
            },
        },
    ])
}

fn tool_call(id: Value, params: Option<&Value>) -> Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("");
    let args = params
        .and_then(|p| p.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let out: Result<String, String> = match name {
        "hisyocode_agents" => {
            let mut agents = crate::scan::last_list();
            if agents.is_empty() {
                agents = crate::scan::collect();
            }
            Ok(serde_json::to_string(&agents).unwrap_or_else(|_| "[]".into()))
        }
        "hisyocode_agent" => {
            let sid = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            match crate::scan::detail(sid) {
                Some(s) => Ok(serde_json::to_string(&s).unwrap_or_else(|_| "{}".into())),
                None => Err(format!("エージェント {sid} はない")),
            }
        }
        "hisyocode_send" => {
            let sid = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let text = args.get("text").and_then(|x| x.as_str()).unwrap_or("");
            if text.trim().is_empty() {
                Err("本文が空".into())
            } else {
                match crate::scan::detail(sid) {
                    Some(s) => {
                        let req = crate::send::SendReq {
                            runtime: s.runtime,
                            session_id: s.session_id,
                            cwd: s.cwd,
                            text: text.to_string(),
                            mode: "auto".into(),
                            // 送信ごとに一意にしないと結果が上書きされる
                            client_id: format!(
                                "mcp-{}-{}",
                                sid,
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis())
                                    .unwrap_or(0)
                            ),
                        };
                        if s.host_url.is_empty() {
                            crate::send::send(req)
                        } else {
                            crate::node::proxy_send(&s.host_url, req)
                        }
                    }
                    None => Err(format!("エージェント {sid} はない")),
                }
            }
        }
        "hisyocode_halt" => {
            let sid = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("stop");
            match crate::scan::detail(sid) {
                Some(s) => {
                    if s.host_url.is_empty() {
                        crate::extra::halt(s.runtime, s.session_id, s.cwd, action.to_string())
                    } else {
                        crate::node::proxy_halt(&s.host_url, &s.runtime, &s.session_id, &s.cwd, action)
                    }
                }
                None => Err(format!("エージェント {sid} はない")),
            }
        }
        "hisyocode_host" => {
            let h = crate::node::hello_local();
            Ok(json!({
                "name": h.name,
                "ips": h.ips,
                "version": env!("CARGO_PKG_VERSION"),
            })
            .to_string())
        }
        "hisyocode_outbox" => Ok(json!({
            "queued": crate::send::list(),
            "results": crate::send::results(),
        })
        .to_string()),
        "hisyocode_cancel" => {
            let qid = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if qid.is_empty() {
                Err("id が要る".into())
            } else if !crate::send::list().iter().any(|p| p.id == qid) {
                Err(format!("キューに {qid} はない"))
            } else {
                crate::send::cancel(qid)
                    .map(|q| json!({ "queued": q }).to_string())
            }
        }
        "hisyocode_permit" => {
            let sid = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            if action.is_empty() {
                Err("action が要る".into())
            } else {
                match crate::scan::detail(sid) {
                Some(s) => {
                    let remote = !s.host_url.is_empty();
                    // ローカルでは承認待ちが無いのに TTY へキーを打たない。
                    // リモートは向こうの HISYOCODE が判断する
                    if !remote && s.permit.kind.is_empty() && s.permit.call_id.is_empty() {
                        Err("承認待ちはない".to_string())
                    } else {
                    let call_id = args
                        .get("callId")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let call_id = if call_id.is_empty() {
                        s.permit.call_id
                    } else {
                        call_id
                    };
                    let req = crate::permit::DecideReq {
                        runtime: s.runtime,
                        session_id: s.session_id,
                        cwd: s.cwd,
                        action: action.to_string(),
                        call_id,
                    };
                    if remote {
                        crate::node::proxy_permit(&s.host_url, req)
                    } else {
                        crate::permit::decide(req)
                    }
                    }
                }
                None => Err(format!("エージェント {sid} はない")),
                }
            }
        }
        "hisyocode_debug" => {
            let n = args
                .get("lines")
                .and_then(|x| x.as_u64())
                .unwrap_or(200) as usize;
            Ok(json!({
                "warnings": crate::scan::warnings(),
                "log": crate::dlog::tail(n),
            })
            .to_string())
        }
        "hisyocode_search" => {
            let q = args.get("q").and_then(|x| x.as_str()).unwrap_or("");
            if q.is_empty() {
                Err("q が要る".into())
            } else {
                Ok(serde_json::to_string(&crate::extra::search(q.to_string()))
                    .unwrap_or_else(|_| "[]".into()))
            }
        }
        _ => Err(format!("ツール {name} はない")),
    };
    let (text, err) = match out {
        Ok(t) => (t, false),
        Err(e) => (e, true),
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": err,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_and_tools() {
        let (code, body) = rpc(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#).unwrap();
        assert_eq!(code, 200);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["serverInfo"]["name"], "hisyocode");

        let (_, body) = rpc(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let names: Vec<&str> = v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"hisyocode_agents"));
        assert!(names.contains(&"hisyocode_agent"));
        assert!(names.contains(&"hisyocode_send"));
        assert!(names.contains(&"hisyocode_halt"));
        assert!(names.contains(&"hisyocode_host"));
        assert!(names.contains(&"hisyocode_outbox"));
        assert!(names.contains(&"hisyocode_cancel"));
        assert!(names.contains(&"hisyocode_permit"));
        assert!(names.contains(&"hisyocode_debug"));
        assert!(names.contains(&"hisyocode_search"));
    }

    #[test]
    fn send_unknown_agent_is_error() {
        let (_, body) = rpc(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"hisyocode_send","arguments":{"id":"nope:x","text":"hi"}}}"#).unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
    }

    #[test]
    fn notification_has_no_reply() {
        assert!(rpc(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    }

    #[test]
    fn unknown_tool_is_error() {
        let (_, body) = rpc(r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#).unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
    }

    #[test]
    fn unknown_method_is_error() {
        let (_, body) = rpc(r#"{"jsonrpc":"2.0","id":3,"method":"foo/bar"}"#).unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["code"], -32601);
    }
}
