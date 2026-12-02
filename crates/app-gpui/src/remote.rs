//! `/rpc` 経由で別 PC の agent を操作するクライアント。

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use hisyocode_core::agent::location::Location;
use hisyocode_core::agent::{
    ApprovalDecision, ApprovalRequest, EventWindow, PromptPart, ProviderId, ProviderInfo,
    StartParams, ThreadEvent, ThreadId, ThreadInfo, UsageState,
};
use hisyocode_core::event_replay::ThreadMeta;
use hisyocode_core::links::Remote;
use hisyocode_core::model_catalog::ModelCatalog;
use hisyocode_core::reconnect::Backoff;
use hisyocode_core::session::Session;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::usage_history::ThreadUsage;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::live::{AgentClient, LivePanel};
use crate::root::TurnProgress;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const IMAGE_IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REMOTE_IMAGE: u64 = 10 * 1024 * 1024;

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

fn origin_parts(origin: &str) -> Result<(&str, &str, &str, u16), String> {
    let (scheme, authority) = origin.split_once("://").ok_or("URL を確認")?;
    if !matches!(scheme, "http" | "https")
        || authority.contains(['/', '@', '?', '#'])
        || authority.contains(|c: char| c.is_whitespace() || c.is_control())
    {
        return Err("URL を確認".into());
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed.split_once(']').ok_or("URL を確認")?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':').ok_or("URL を確認")?)
        };
        (host, port)
    } else if let Some((host, port)) = authority.split_once(':') {
        (host, Some(port))
    } else {
        (authority, None)
    };
    if host.is_empty() {
        return Err("URL を確認".into());
    }
    let port = match port {
        Some(port) => port.parse().map_err(|_| "URL を確認")?,
        None if scheme == "https" => 443,
        None => 80,
    };
    Ok((scheme, authority, host, port))
}

fn connect(origin: &str, timeout: Duration) -> Result<(&str, Box<dyn ReadWrite>), String> {
    let (scheme, authority, host, port) = origin_parts(origin)?;
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("接続先が見つからない")?;
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    if scheme == "http" {
        return Ok((authority, Box::new(stream)));
    }

    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if roots.is_empty() {
        return Err("証明書を読めない".into());
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| e.to_string())?;
    let connection = rustls::ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| e.to_string())?;
    Ok((authority, Box::new(rustls::StreamOwned::new(connection, stream))))
}

fn read_response(stream: &mut dyn ReadWrite, status_error: &str) -> Result<Value, String> {
    stream.flush().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    if line.split_ascii_whitespace().nth(1) != Some("200") {
        return Err(status_error.into());
    }
    let mut length = None;
    let mut chunked = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("応答を読めない".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<u64>().map_err(|_| "応答を読めない")?);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.trim().eq_ignore_ascii_case("chunked");
            }
        }
    }
    let mut body = Vec::new();
    if chunked {
        // プロキシが分割した応答も、終端チャンクまで読めばよい。
        loop {
            line.clear();
            reader.read_line(&mut line).map_err(|e| e.to_string())?;
            let size = line.trim_end().split(';').next().unwrap_or("");
            let size = u64::from_str_radix(size, 16).map_err(|_| "応答を読めない")?;
            if size == 0 {
                break;
            }
            let bytes = reader.by_ref().take(size).read_to_end(&mut body)
                .map_err(|e| e.to_string())?;
            let mut ending = [0; 2];
            if bytes as u64 != size || reader.read_exact(&mut ending).is_err() || ending != *b"\r\n" {
                return Err("応答を読めない".into());
            }
        }
    } else if let Some(length) = length {
        let bytes = reader.take(length).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if bytes as u64 != length {
            return Err("応答を読めない".into());
        }
    } else {
        reader.read_to_end(&mut body).map_err(|e| e.to_string())?;
    }
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, ApprovalKind, SessionStatus};

    #[test]
    fn https_origin_uses_port_443_by_default() {
        assert_eq!(origin_parts("https://h").unwrap(), ("https", "h", "h", 443));
    }

    #[test]
    fn reads_chunked_proxy_response() {
        let bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok\r\n7\r\n\":true}\r\n0\r\n\r\n";
        let mut response = std::io::Cursor::new(bytes.to_vec());
        assert_eq!(read_response(&mut response, "接続に失敗").unwrap(), json!({"ok":true}));
    }

    fn window(
        id: &str,
        pending: usize,
        truncated: bool,
        events: Vec<(u64, AgentEvent)>,
    ) -> (ThreadInfo, EventWindow) {
        let thread_id = ThreadId(id.into());
        let info = ThreadInfo {
            thread_id: thread_id.clone(),
            provider: ProviderId("codex".into()),
            native_session_id: None,
            status: SessionStatus::Idle,
            pending_approvals_count: pending,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: None,
            available_commands: None,
        };
        let events = events
            .into_iter()
            .map(|(seq, event)| ThreadEvent {
                thread_id: thread_id.clone(),
                seq,
                at_ms: seq,
                event,
            })
            .collect();
        (info, EventWindow { events, truncated })
    }

    fn turn(id: &str) -> AgentEvent {
        AgentEvent::TurnStarted { turn_id: id.into() }
    }

    #[gpui::test]
    fn remote_transcript_find_navigates_and_highlights(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{ItemKind, ItemPhase};
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(),
            name: "PC".into(),
            origin: "http://localhost".into(),
            token: String::new(),
        });
        let mut events = vec![(1, turn("turn"))];
        for index in 0..40 {
            let (kind, text) = match index {
                0 => (ItemKind::Reasoning, "最初の検索対象"),
                25 => (ItemKind::AgentMessage, "次の検索対象"),
                _ => (ItemKind::AgentMessage, "別の発言"),
            };
            events.push((index + 2, AgentEvent::Item {
                turn_id: "turn".into(), item_id: index.to_string(), phase: ItemPhase::Completed,
                kind, text: text.into(), exit_code: None, outcome: None,
            }));
        }
        let history = panel.history_worker.lock().unwrap()
            .apply("pc", vec![window("remote-find", 0, false, events)]);
        assert!(panel.finish_poll(panel.generation, Ok(RemoteSnapshot {
            catalog: None, models: None, history, usage: None,
        }), 0, false));
        let thread = ThreadId("remote-find".into());
        let turn = panel.session(&thread).unwrap().turns[0].index;
        let key = panel.key(&thread);
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        root.remotes.push(panel);
        root.select_key(&key);
        crate::root::assert_displayed_transcript_find(cx, root, (turn, 0), (turn, 25));
    }

    fn approval(id: &str) -> AgentEvent {
        AgentEvent::Approval {
            request: ApprovalRequest {
                id: id.into(),
                turn_id: "turn".into(),
                item_id: None,
                kind: ApprovalKind::Command {
                    command: "test".into(),
                    cwd: String::new(),
                },
                detail: None,
            },
        }
    }

    #[test]
    fn history_diffs_keep_thread_and_approval_order_and_replace_truncated_windows() {
        let mut worker = RemoteHistoryWorker::default();
        let a = ThreadId("a".into());
        let b = ThreadId("b".into());
        let initial = worker.apply(
            "pc",
            vec![
                window(
                    "b",
                    2,
                    false,
                    vec![(1, turn("turn")), (2, approval("z")), (3, approval("a"))],
                ),
                window("a", 1, false, vec![(1, approval("middle"))]),
            ],
        );
        assert_eq!(
            initial
                .threads
                .iter()
                .map(|info| &info.thread_id)
                .collect::<Vec<_>>(),
            [&b, &a]
        );
        assert_eq!(
            initial
                .pending
                .iter()
                .map(|(_, request)| request.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "z", "middle"]
        );
        assert_eq!(initial.changed[&b].latest_turn_id.as_deref(), Some("turn"));
        assert_eq!(initial.changed[&b].session.id.0, "@pc:b");
        let activity = initial.changed[&b].activity.unwrap();
        assert_eq!(activity.seq, 3);
        assert_eq!(activity.kind, hisyocode_core::notify::Kind::Approval);
        assert_eq!(worker.cursor(&b), 3);

        let unchanged = worker.apply(
            "pc",
            vec![window("b", 2, false, vec![]), window("a", 1, false, vec![])],
        );
        assert!(unchanged.changed.is_empty());
        assert_eq!(unchanged.pending, initial.pending);

        let appended = worker.apply(
            "pc",
            vec![window(
                "b",
                1,
                false,
                vec![(
                    4,
                    AgentEvent::ApprovalResolved {
                        approval_id: "a".into(),
                        decision: None,
                    },
                )],
            )],
        );
        assert_eq!(appended.removed, [a]);
        assert_eq!(appended.pending[0].1.id, "z");
        assert_eq!(appended.changed[&b].latest_turn_id.as_deref(), Some("turn"));
        assert_eq!(worker.cursor(&b), 4);

        let truncated = worker.apply("pc", vec![window("b", 1, true, vec![(9, turn("tail"))])]);
        assert!(truncated.pending.is_empty());
        assert_eq!(
            truncated.changed[&b].latest_turn_id.as_deref(),
            Some("tail")
        );
        assert_eq!(worker.cursor(&b), 9);
        assert_eq!(worker.threads[&b].events.len(), 1);

        let mut renamed = window("b", 0, false, vec![]);
        renamed.0.prompt_title = Some("名前を変更".into());
        let renamed = worker.apply("pc", vec![renamed]);
        assert_eq!(
            renamed.changed[&b].session.title.as_deref(),
            Some("名前を変更")
        );
        assert_eq!(renamed.changed[&b].latest_turn_id.as_deref(), Some("tail"));

        let empty_window = worker.apply("pc", vec![window("b", 0, true, vec![])]);
        assert!(empty_window.changed[&b].latest_turn_id.is_none());
        assert_eq!(worker.cursor(&b), 0);
    }

    #[test]
    fn reconnect_retains_display_and_cursor_and_relink_rejects_old_poll() {
        let remote = Remote {
            id: "pc".into(),
            name: "PC".into(),
            origin: "http://localhost".into(),
            token: String::new(),
        };
        let mut panel = RemotePanel::new(remote.clone());
        let generation = panel.generation;
        let thread = ThreadId("b".into());
        let poll = panel.begin_poll(0, false).unwrap();
        let history = poll.history_worker.lock().unwrap().apply(
            "pc",
            vec![window(
                "b",
                1,
                false,
                vec![(1, turn("turn")), (2, approval("a"))],
            )],
        );
        assert!(panel.finish_poll(
            generation,
            Ok(RemoteSnapshot {
                catalog: None,
                models: None,
                history,
                usage: None,
            }),
            0,
            false
        ));
        assert!(panel.begin_poll(1_000, false).is_some());
        assert!(panel.finish_poll(generation, Err("切断".into()), 1_000, false));
        assert!(!panel.connected());
        assert_eq!(panel.panel.last_error.as_deref(), Some("切断"));
        let cached = panel.session_ref(&thread).unwrap();
        assert!(panel.begin_poll(1_999, false).is_none());
        let reconnect = panel.begin_poll(2_000, false).unwrap();
        let history = {
            let mut worker = reconnect.history_worker.lock().unwrap();
            assert_eq!(worker.cursor(&thread), 2);
            worker.apply("pc", vec![window("b", 1, false, vec![])])
        };
        let snapshot = RemoteSnapshot {
            catalog: None,
            models: None,
            history,
            usage: None,
        };
        assert!(panel.finish_poll(generation, Ok(snapshot), 2_000, false));
        assert!(panel.connected());
        assert!(panel.panel.last_error.is_none());
        assert!(Arc::ptr_eq(&cached, &panel.session_ref(&thread).unwrap()));
        assert_eq!(panel.panel.pending[0].1.id, "a");

        let mut relinked = RemotePanel::new(remote);
        let current = relinked.begin_poll(0, false).unwrap();
        let stale = poll
            .history_worker
            .lock()
            .unwrap()
            .apply("pc", vec![window("b", 0, false, vec![(3, turn("old"))])]);
        assert!(!relinked.finish_poll(
            generation,
            Ok(RemoteSnapshot {
                catalog: None,
                models: None,
                history: stale,
                usage: None,
            }),
            3_000,
            false
        ));
        assert!(!relinked.finish_poll(generation, Err("old".into()), 3_000, false));
        assert!(relinked.refreshing);
        assert!(relinked.session(&thread).is_none());
        assert!(relinked.panel.last_error.is_none());
        assert_eq!(current.history_worker.lock().unwrap().cursor(&thread), 0);
    }

}

pub struct RemoteAgent {
    origin: String,
    token: String,
}

impl RemoteAgent {
    pub fn new(origin: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            token: token.into(),
        }
    }

    fn call<T: DeserializeOwned>(&self, method: &str, args: Value) -> Result<T, String> {
        self.call_with_timeout(method, args, IO_TIMEOUT)
    }

    fn call_with_timeout<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        timeout: Duration,
    ) -> Result<T, String> {
        let (authority, mut stream) = connect(&self.origin, timeout)?;
        let body = serde_json::to_vec(&hisyocode_server::RpcRequest { id: "1".into(), method: method.into(), body: args })
            .map_err(|e| e.to_string())?;
        write!(stream, "POST /rpc HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", self.token, body.len())
            .and_then(|_| stream.write_all(&body)).map_err(|e| e.to_string())?;
        let payload = read_response(stream.as_mut(), "接続先が要求を受け付けない")?;
        let response: hisyocode_server::RpcResponse = serde_json::from_value(payload).map_err(|e| e.to_string())?;
        if let Some(error) = response.error {
            return Err(if error == "invalid request" { "要求が無効".into() } else { error });
        }
        serde_json::from_value(response.body.unwrap_or(Value::Null)).map_err(|e| e.to_string())
    }

    pub(crate) fn mcp_call(id: &str, scope: hisyocode_server::mcp_auth::Scope, tool: &str, args: Value) -> Result<Value, String> {
        let remote = hisyocode_core::links::remotes()?.into_iter().find(|remote| remote.id == id)
            .ok_or("つないだ PC が見つからない")?;
        let agent = Self::new(remote.origin, remote.token);
        agent.call_with_timeout("mcp.call", json!({"scope":scope,"tool":tool,"arguments":args}), Duration::from_secs(45))
    }

    pub fn host_and_locations(&self) -> Result<(String, Vec<Location>), String> {
        let value: Value = self.call("agent.locations", json!({}))?;
        let host = value
            .get("computerName")
            .and_then(Value::as_str)
            .unwrap_or(self.origin.as_str())
            .to_string();
        let locations =
            serde_json::from_value(value.get("locations").cloned().unwrap_or_else(|| json!([])))
                .map_err(|e| e.to_string())?;
        Ok((host, locations))
    }
    pub fn pair(origin: &str, code: &str, name: &str) -> Result<String, String> {
        if code.contains(['\r', '\n']) || name.contains(['\r', '\n']) {
            return Err("接続用の URL を確認".into());
        }
        let (authority, mut stream) = connect(origin, IO_TIMEOUT)?;
        write!(stream, "GET /pair HTTP/1.1\r\nHost: {authority}\r\nX-Hisyocode-Pairing-Code: {code}\r\nX-Hisyocode-Token-Scope: link\r\nX-Hisyocode-Link-Name: {name}\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
        let value = read_response(
            stream.as_mut(),
            "リンクを発行できない（コードを確認）",
        )?;
        value
            .get("ticket")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or("リンクを発行できない".into())
    }
}

impl AgentClient for RemoteAgent {
    fn providers(&self) -> Result<Vec<ProviderInfo>, String> {
        self.call("agent.providers", json!({}))
    }
    fn locations(&self) -> Result<Vec<Location>, String> {
        Ok(self.host_and_locations()?.1)
    }
    fn start(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, String> {
        let args = json!({
            "provider": provider.0,
            "cwd": params.cwd,
            "additionalFolders": params.additional_folders,
            "model": params.model,
            "permissionMode": params.permission_mode,
            "initialPrompt": params.initial_prompt,
            "resumeNativeId": params.resume_native_id,
            "forkFromNativeId": params.fork_from_native_id,
            "effort": params.effort,
            "location": params.location,
        });
        self.call("agent.start", args).and_then(|v: Value| {
            serde_json::from_value(v.get("threadId").cloned().unwrap_or(Value::Null))
                .map_err(|e| e.to_string())
        })
    }
    fn delegate(
        &self,
        req: hisyocode_core::agent::delegate::DelegateRequest,
    ) -> Result<hisyocode_core::agent::delegate::Delegated, String> {
        #[derive(serde::Deserialize)]
        struct Output {
            #[serde(rename = "threadId")]
            child: ThreadId,
            cwd: std::path::PathBuf,
            branch: Option<String>,
        }
        let output: Output = self.call(
            "agent.delegate",
            json!({
                "parentThreadId": req.parent,
                "provider": req.provider,
                "task": req.task,
                "model": req.model,
                "location": req.location,
                "cwd": req.cwd,
                "worktree": req.worktree.is_some(),
                "branch": req.worktree.and_then(|choice| choice.branch),
            }),
        )?;
        Ok(hisyocode_core::agent::delegate::Delegated {
            child: output.child,
            cwd: output.cwd,
            branch: output.branch,
        })
    }
    fn send(&self, id: &ThreadId, text: &str) -> Result<(), String> {
        self.call::<Value>("agent.send", json!({"threadId":id.0,"text":text}))
            .map(|_| ())
    }
    fn send_prompt_with_options(
        &self, id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        let mut timeout = IO_TIMEOUT;
        let mut encoded = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                PromptPart::Text(text) => encoded.push(json!({"type":"text","text":text})),
                PromptPart::LocalImage { path } => {
                    let name = path.file_name().ok_or("画像名を読めない")?;
                    let mut data = Vec::new();
                    std::fs::File::open(path)
                        .and_then(|file| file.take(MAX_REMOTE_IMAGE + 1).read_to_end(&mut data))
                        .map_err(|_| "画像を読めない")?;
                    if data.len() as u64 > MAX_REMOTE_IMAGE {
                        return Err("画像は 10MB まで".into());
                    }
                    timeout = IMAGE_IO_TIMEOUT;
                    encoded.push(json!({
                        "type": "image",
                        "name": name.to_string_lossy(),
                        "dataBase64": STANDARD.encode(data),
                    }));
                }
            }
        }
        let mut body = json!({"threadId":id.0,"parts":encoded});
        if *options != hisyocode_core::agent::TurnOptions::default() {
            timeout = IMAGE_IO_TIMEOUT;
            body["options"] = json!(options);
        }
        self.call_with_timeout::<Value>(
            "agent.sendPrompt",
            body,
            timeout,
        )
        .map(|_| ())
    }
    fn set_goal(&self, id: &ThreadId, objective: &str) -> Result<(), String> {
        self.call::<Value>("agent.setGoal", json!({"threadId":id.0,"objective":objective}))
            .map(|_| ())
    }
    fn set_permission_mode(&self, id: &ThreadId, mode: &hisyocode_core::session::PermissionMode) -> Result<(), String> {
        self.call_with_timeout::<Value>(
            "agent.setPermissionMode", json!({"threadId":id.0,"mode":mode}), IMAGE_IO_TIMEOUT,
        ).map(|_| ())
    }
    fn compact(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.compact", json!({"threadId":id.0}))
            .map(|_| ())
    }

    fn compact_after_cache_expiry(&self, id: &ThreadId, idle_cutoff_ms: u64) -> Result<Option<u64>, String> {
        #[derive(serde::Deserialize)]
        struct CompactStart {
            cursor: Option<u64>,
        }
        let start: CompactStart =
            self.call("agent.compactAfterCacheExpiry", json!({"threadId": id.0, "idleCutoffMs": idle_cutoff_ms}))?;
        Ok(start.cursor)
    }
    fn revert(&self, id: &ThreadId, before_turn_id: &str) -> Result<(), String> {
        self.call::<Value>("agent.revert", json!({"threadId":id.0,"beforeTurnId":before_turn_id}))
            .map(|_| ())
    }
    fn set_name(&self, id: &ThreadId, name: &str) -> Result<(), String> {
        self.call::<Value>("agent.setName", json!({"threadId":id.0,"name":name}))
            .map(|_| ())
    }
    fn clear(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.clear", json!({"threadId":id.0}))
            .map(|_| ())
    }
    fn answer_input(
        &self,
        id: &ThreadId,
        approval_id: &str,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Result<(), String> {
        self.call::<Value>(
            "agent.answerInput",
            json!({"threadId":id.0,"approvalId":approval_id,"answers":answers}),
        )
        .map(|_| ())
    }
    fn approve(
        &self,
        id: &ThreadId,
        approval: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        self.call::<Value>(
            "agent.approve",
            json!({"threadId":id.0,"approvalId":approval,"decision":decision}),
        )
        .map(|_| ())
    }
    fn stop(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.stop", json!({"threadId":id.0}))
            .map(|_| ())
    }
    fn interrupt(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.interrupt", json!({"threadId":id.0}))
            .map(|_| ())
    }
    fn list(&self) -> Result<Vec<ThreadInfo>, String> {
        self.call("agent.list", json!({}))
    }
    fn usage(&self) -> Result<Vec<(ProviderId, UsageState)>, String> {
        let rows: Vec<Value> = self.call("agent.usage", json!({}))?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    serde_json::from_value(row["provider"].clone()).map_err(|e| e.to_string())?,
                    serde_json::from_value(row["state"].clone()).map_err(|e| e.to_string())?,
                ))
            })
            .collect()
    }
    fn events_since(&self, id: &ThreadId, since: u64) -> Result<EventWindow, String> {
        self.call("agent.events", json!({"threadId":id.0,"sinceSeq":since}))
    }
}

pub(crate) enum RemoteState {
    Connected,
    Unreachable { backoff: Backoff, next_try_ms: u64 },
}

pub(crate) struct RemotePanel {
    pub remote: Remote,
    pub panel: LivePanel,
    pub models: ModelCatalog,
    refresh_models: bool,
    pub state: RemoteState,
    pub(super) sidebar_revision: u64,
    pub(super) has_history: bool,
    displays: HashMap<ThreadId, RemoteThreadDisplay>,
    // 履歴を読むのはバックグラウンドの RemotePoll だけ。
    history_worker: Arc<Mutex<RemoteHistoryWorker>>,
    generation: u64,
    refreshing: bool,
    next_poll_ms: u64,
}

#[derive(Default)]
struct RemoteHistory {
    events: Vec<ThreadEvent>,
    title: Option<String>,
    approvals: Option<Vec<ApprovalRequest>>,
}

#[derive(Default)]
struct RemoteHistoryWorker {
    threads: HashMap<ThreadId, RemoteHistory>,
}

struct RemoteThreadDisplay {
    session: Arc<Session>,
    usage: Arc<ThreadUsage>,
    latest_turn_id: Option<String>,
    progress: Option<TurnProgress>,
    plan: crate::session_list::TranscriptPlan,
    activity: Option<hisyocode_core::notify::Activity>,
}

struct RemoteHistoryDiff {
    threads: Vec<ThreadInfo>,
    changed: HashMap<ThreadId, RemoteThreadDisplay>,
    removed: Vec<ThreadId>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
}

impl RemoteHistoryWorker {
    fn cursor(&self, id: &ThreadId) -> u64 {
        self.threads
            .get(id)
            .and_then(|entry| entry.events.last())
            .map_or(0, |event| event.seq)
    }

    fn apply(
        &mut self,
        remote_id: &str,
        windows: Vec<(ThreadInfo, EventWindow)>,
    ) -> RemoteHistoryDiff {
        let _span = hisyocode_core::dlog::slow("remote.history");
        let mut diff = RemoteHistoryDiff {
            threads: Vec::with_capacity(windows.len()),
            changed: HashMap::new(),
            removed: Vec::new(),
            pending: Vec::new(),
        };
        let mut previous = std::mem::take(&mut self.threads);
        for (info, window) in windows {
            let id = &info.thread_id;
            let old = previous.remove(id);
            let title_changed = info.prompt_title.as_ref().is_some_and(|title| {
                old.as_ref().and_then(|entry| entry.title.as_ref()) != Some(title)
            });
            let events_changed = window.truncated || !window.events.is_empty();
            let rebuild = old.is_none() || events_changed || title_changed;
            let mut entry = old.unwrap_or_default();
            if events_changed {
                if window.truncated {
                    entry.events.clear();
                }
                entry.events.extend(window.events);
                entry.approvals = None;
            }
            if rebuild {
                diff.changed.insert(id.clone(), entry.replay(remote_id, &info));
            }
            if info.pending_approvals_count > 0 {
                let approvals = entry
                    .approvals
                    .get_or_insert_with(|| crate::live::pending_approvals(&entry.events));
                diff.pending
                    .extend(approvals.iter().cloned().map(|request| (id.clone(), request)));
            }
            self.threads.insert(id.clone(), entry);
            diff.threads.push(info);
        }
        diff.removed.extend(previous.into_keys());
        diff
    }
}

impl RemoteHistory {
    fn replay(&mut self, remote_id: &str, info: &ThreadInfo) -> RemoteThreadDisplay {
        let _span = hisyocode_core::dlog::slow("remote.history.replay");
        let id = &info.thread_id.0;
        let meta = ThreadMeta {
            thread_id: id.clone(),
            agent: info.provider.0.clone(),
            cwd: None,
            location: Some(info.location.clone()),
            title: info.prompt_title.clone().or_else(|| self.title.clone()),
            native_session_id: None,
            model: None,
            parent: None,
        };
        let (mut session, usage) =
            hisyocode_core::usage_history::from_events(id, Some(&meta), &self.events, 0);
        if session.title.as_deref().is_none_or(|title| title.trim().is_empty()) {
            session.title = hisyocode_core::titles::suggest(&session);
        }
        session.id.0 = format!("@{remote_id}:{id}");
        self.title.clone_from(&session.title);
        let latest_turn_id = hisyocode_core::event_replay::visible_turn_ids(
            &self.events,
            session.agent == hisyocode_core::session::AgentKind::Claude,
        )
        .pop();
        let progress = session.turns.last().filter(|turn| turn.status.is_active())
            .map(TurnProgress::from_turn);
        let plan = crate::session_list::TranscriptPlan::prepare(&session, None);
        RemoteThreadDisplay {
            session: Arc::new(session),
            usage: Arc::new(usage),
            latest_turn_id,
            progress,
            plan,
            activity: self.events.iter().rev()
                .find_map(hisyocode_core::notify::Activity::from_event),
        }
    }
}

pub(crate) struct RemotePoll {
    agent: RemoteAgent,
    catalog: bool,
    models: Option<(Option<u64>, bool)>,
    pub remote_id: String,
    pub generation: u64,
    history_worker: Arc<Mutex<RemoteHistoryWorker>>,
}

pub(crate) struct RemoteSnapshot {
    catalog: Option<(Vec<ProviderInfo>, Vec<Location>)>,
    models: Option<Result<Option<ModelCatalog>, String>>,
    history: RemoteHistoryDiff,
    usage: Option<Vec<(ProviderId, UsageState)>>,
}

impl RemotePoll {
    pub fn fetch(self) -> Result<RemoteSnapshot, String> {
        let mut history = self.history_worker.lock().unwrap();
        let threads = self.agent.list()?;
        let catalog = if self.catalog {
            Some((self.agent.providers()?, self.agent.locations()?))
        } else {
            None
        };
        let threads = threads
            .into_iter()
            .map(|info| {
                let seq = history.cursor(&info.thread_id);
                let window = self.agent.events_since(&info.thread_id, seq)?;
                Ok((info, window))
            })
            .collect::<Result<_, String>>()?;
        let models = self.models.map(|(after, refresh)| {
            self.agent.call("agent.models", json!({ "after": after, "refresh": refresh }))
        });
        let usage = self.agent.usage().ok();
        Ok(RemoteSnapshot {
            catalog,
            models,
            history: history.apply(&self.remote_id, threads),
            usage,
        })
    }
}

impl RemotePanel {
    pub fn new(remote: Remote) -> Self {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
        let panel =
            LivePanel::without_refresh(Box::new(RemoteAgent::new(&remote.origin, &remote.token)));
        Self {
            remote,
            panel,
            models: ModelCatalog { refreshing: true, ..ModelCatalog::default() },
            refresh_models: false,
            state: RemoteState::Unreachable { backoff: Backoff::default(), next_try_ms: 0 },
            sidebar_revision: 0,
            has_history: false,
            displays: HashMap::new(),
            history_worker: Arc::default(),
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            refreshing: false,
            next_poll_ms: 0,
        }
    }

    pub fn agent(&self) -> RemoteAgent {
        RemoteAgent::new(&self.remote.origin, &self.remote.token)
    }

    pub fn connected(&self) -> bool {
        matches!(self.state, RemoteState::Connected)
    }

    pub fn connection_label(&self) -> &'static str {
        if self.connected() { "つながっている" } else { "切断 · 再接続中" }
    }

    pub fn location_label(&self, location: &hisyocode_core::agent::location::Location) -> String {
        use hisyocode_core::agent::location::Location;
        match location {
            Location::Native => self.remote.name.clone(),
            Location::Wsl { distro } => format!("{} · WSL {distro}", self.remote.name),
        }
    }

    pub fn section(&self) -> String {
        format!("@{}", self.remote.id)
    }

    pub fn key(&self, thread: &ThreadId) -> ThreadKey {
        ThreadKey(format!("{}:{}", self.section(), thread.0))
    }

    pub fn session(&self, thread: &ThreadId) -> Option<&Session> {
        self.displays.get(thread).map(|entry| entry.session.as_ref())
    }

    pub(super) fn usage_history(&self, thread: &ThreadId) -> Option<Arc<ThreadUsage>> {
        self.displays.get(thread).map(|entry| entry.usage.clone())
    }

    pub(super) fn progress(&self, thread: &ThreadId) -> Option<&TurnProgress> {
        self.displays.get(thread)?.progress.as_ref()
    }

    pub(super) fn transcript_plan(&self, thread: &ThreadId) -> Option<&crate::session_list::TranscriptPlan> {
        self.displays.get(thread).map(|entry| &entry.plan)
    }

    pub(crate) fn thread_status(&self, thread: &ThreadId) -> crate::session_list::RowStatus {
        use crate::session_list::{row_status, AttentionReason, RowStatus};
        if !self.connected() {
            return RowStatus::Attention(AttentionReason::Disconnected);
        }
        let history = self.session(thread).map(row_status).unwrap_or(RowStatus::Completed);
        let Some(info) = self.panel.threads.iter().find(|info| &info.thread_id == thread) else {
            return history;
        };
        let live = self.panel.thread_status(info);
        // 履歴だけにある利用上限・切断を残す。
        if matches!(history, RowStatus::Attention(AttentionReason::UsageLimit | AttentionReason::Disconnected))
            && matches!(live, RowStatus::Completed | RowStatus::Attention(AttentionReason::Failure))
        {
            history
        } else {
            live
        }
    }

    pub fn session_ref(&self, thread: &ThreadId) -> Option<Arc<Session>> {
        self.displays.get(thread).map(|entry| entry.session.clone())
    }

    pub fn latest_turn_id(&self, thread: &ThreadId) -> Option<String> {
        self.displays.get(thread)?.latest_turn_id.clone()
    }

    pub fn refresh_models(&mut self) {
        self.refresh_models = true;
    }

    pub fn begin_poll(&mut self, now: u64, models_needed: bool) -> Option<RemotePoll> {
        let next = match self.state {
            RemoteState::Connected => self.next_poll_ms,
            RemoteState::Unreachable { next_try_ms, .. } => next_try_ms,
        };
        if self.refreshing || now < next {
            return None;
        }
        self.refreshing = true;
        self.next_poll_ms = now + 1_000;
        let catalog = self.panel.locations.is_empty() || !self.connected();
        let refresh = std::mem::take(&mut self.refresh_models);
        Some(RemotePoll {
            agent: self.agent(),
            catalog,
            models: (models_needed || refresh).then_some((
                (!catalog && self.models.revision != 0).then_some(self.models.revision),
                refresh,
            )),
            remote_id: self.remote.id.clone(),
            generation: self.generation,
            history_worker: self.history_worker.clone(),
        })
    }

    pub(super) fn unread_activity(&self, snapshot: &RemoteSnapshot) -> Vec<(ThreadKey, Option<hisyocode_core::notify::Activity>, String)> {
        snapshot.history.changed.iter().map(|(id, display)| (
            self.key(id),
            display.activity,
            format!("{} · {}", self.remote.name, crate::session_list::display_title(&display.session)),
        )).collect()
    }

    pub fn finish_poll(
        &mut self,
        generation: u64,
        snapshot: Result<RemoteSnapshot, String>,
        now: u64,
        notify: bool,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.sidebar_revision += 1;
        self.refreshing = false;
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(err) => {
                let mut backoff = match self.state {
                    RemoteState::Connected => Backoff::default(),
                    RemoteState::Unreachable { backoff, .. } => backoff,
                };
                let next_try_ms = now + backoff.delay_ms(0);
                backoff.fail();
                self.state = RemoteState::Unreachable {
                    backoff,
                    next_try_ms,
                };
                self.panel.last_error = Some(err);
                self.models.refreshing = false;
                for entry in &mut self.models.entries {
                    entry.state = hisyocode_core::model_catalog::ModelState::Unavailable;
                }
                self.models.revision = 0;
                return true;
            }
        };
        self.state = RemoteState::Connected;
        self.has_history = true;
        self.panel.last_error = None;
        match snapshot.models {
            Some(Ok(Some(models))) => self.models = models,
            Some(Err(_)) => self.models = ModelCatalog::default(),
            _ => {}
        }
        if let Some((providers, locations)) = snapshot.catalog {
            self.panel.providers = providers;
            self.panel.locations = locations;
        }
        if let Some(usage) = snapshot.usage {
            self.panel.usage = usage;
        }
        for id in snapshot.history.removed {
            self.displays.remove(&id);
        }
        self.displays.extend(snapshot.history.changed);
        self.panel.threads = snapshot.history.threads;
        self.panel.pending = snapshot.history.pending;
        self.panel.enable_notify(notify);
        self.panel.emit_notices(&format!("{}: ", self.remote.name));
        true
    }
}
