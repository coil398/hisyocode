//! `/rpc` 経由で別 PC の agent を操作するクライアント。

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use hisyocode_core::agent::location::Location;
use hisyocode_core::agent::{
    ApprovalDecision, ApprovalRequest, EventWindow, PromptPart, ProviderId, ProviderInfo, StartParams, ThreadEvent,
    ThreadId, ThreadInfo, UsageState,
};
use hisyocode_core::event_replay::ThreadMeta;
use hisyocode_core::links::Remote;
use hisyocode_core::model_catalog::ModelCatalog;
use hisyocode_core::reconnect::Backoff;
use hisyocode_core::session::Session;
use hisyocode_core::threads::ThreadKey;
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
    #[test]
    fn old_remote_poll_does_not_match_a_recreated_connection() {
        use super::*;
        let remote = Remote { id: "pc".into(), name: "PC".into(), origin: "http://localhost".into(), token: String::new() };
        let mut panel = RemotePanel::new(remote.clone());
        let poll = panel.begin_poll(0, false).unwrap();
        assert!(poll.same_connection(&panel));
        assert!(!poll.same_connection(&RemotePanel::new(remote)));
    }
    use super::*;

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
    history: HashMap<ThreadId, Arc<RemoteHistory>>,
    replay: Arc<Mutex<RemoteReplay>>,
    refreshing: bool,
    next_poll_ms: u64,
}

struct RemoteHistory {
    session: Arc<Session>,
    usage: Arc<hisyocode_core::usage_history::ThreadUsage>,
    latest_turn_id: Option<String>,
    progress: Option<TurnProgress>,
    plan: crate::session_list::TranscriptPlan,
}

#[derive(Default)]
struct RemoteReplay {
    threads: HashMap<ThreadId, RemoteEvents>,
}

struct RemoteEvents {
    events: Vec<ThreadEvent>,
    view: Arc<RemoteHistory>,
    pending: Vec<ApprovalRequest>,
}

pub(crate) struct RemotePoll {
    agent: RemoteAgent,
    catalog: bool,
    models: Option<(Option<u64>, bool)>,
    replay: Arc<Mutex<RemoteReplay>>,
    section: String,
}

pub(crate) struct RemoteSnapshot {
    catalog: Option<(Vec<ProviderInfo>, Vec<Location>)>,
    models: Option<Result<Option<ModelCatalog>, String>>,
    threads: Vec<ThreadInfo>,
    history: HashMap<ThreadId, Arc<RemoteHistory>>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    usage: Option<Vec<(ProviderId, UsageState)>>,
}

impl RemotePoll {
    pub(super) fn same_connection(&self, panel: &RemotePanel) -> bool {
        Arc::ptr_eq(&self.replay, &panel.replay)
    }

    pub fn fetch(&self) -> Result<RemoteSnapshot, String> {
        let _span = hisyocode_core::dlog::slow("remote.poll");
        let threads = self.agent.list()?;
        let catalog = if self.catalog {
            Some((self.agent.providers()?, self.agent.locations()?))
        } else {
            None
        };
        let mut replay = self.replay.lock().unwrap();
        let windows = threads
            .into_iter()
            .map(|info| {
                let seq = replay.threads.get(&info.thread_id).and_then(|entry| entry.events.last())
                    .map_or(0, |event| event.seq);
                let window = self.agent.events_since(&info.thread_id, seq)?;
                Ok((info, window))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let models = self.models.map(|(after, refresh)| {
            self.agent.call("agent.models", json!({ "after": after, "refresh": refresh }))
        });
        let mut snapshot = RemoteSnapshot {
            catalog, models, threads: Vec::with_capacity(windows.len()),
            history: HashMap::with_capacity(windows.len()), pending: Vec::new(), usage: self.agent.usage().ok(),
        };
        replay.apply(&self.section, windows, &mut snapshot);
        Ok(snapshot)
    }
}

impl RemoteReplay {
    fn apply(&mut self, section: &str, windows: Vec<(ThreadInfo, EventWindow)>, snapshot: &mut RemoteSnapshot) {
        let _span = hisyocode_core::dlog::slow("remote.replay");
        let mut replayed = HashMap::with_capacity(windows.len());
        for (info, window) in windows {
            let id = &info.thread_id;
            let previous = self.threads.remove(id);
            let entry = match previous {
                Some(entry) if !window.truncated && window.events.is_empty()
                    && info.prompt_title.as_ref().is_none_or(|title| entry.view.session.title.as_ref() == Some(title)) => entry,
                previous => {
                    let (mut events, previous_title) = previous.map(|entry| {
                        (entry.events, entry.view.session.title.clone())
                    }).unwrap_or_default();
                    if window.truncated {
                        events.clear();
                    }
                    events.extend(window.events);
                    let meta = ThreadMeta {
                        thread_id: id.0.clone(), agent: info.provider.0.clone(), cwd: None,
                        location: Some(info.location.clone()), title: info.prompt_title.clone().or(previous_title),
                        native_session_id: None, model: None, parent: None,
                    };
                    let (mut session, usage) = hisyocode_core::usage_history::from_events(&id.0, Some(&meta), &events, 0);
                    if session.title.as_deref().is_none_or(|title| title.trim().is_empty()) {
                        session.title = hisyocode_core::titles::suggest(&session);
                    }
                    session.id.0 = format!("{section}:{}", id.0);
                    let latest_turn_id = hisyocode_core::event_replay::visible_turn_ids(&events,
                        session.agent == hisyocode_core::session::AgentKind::Claude).pop();
                    let progress = session.turns.last().filter(|turn| turn.status.is_active()).map(TurnProgress::from_turn);
                    let plan = crate::session_list::TranscriptPlan::prepare(&session, None);
                    let pending = crate::live::pending_approvals(&events);
                    RemoteEvents { events, pending, view: Arc::new(RemoteHistory {
                        session: Arc::new(session), usage: Arc::new(usage), latest_turn_id, progress, plan,
                    }) }
                }
            };
            if info.pending_approvals_count > 0 {
                snapshot.pending.extend(entry.pending.iter().cloned().map(|request| (id.clone(), request)));
            }
            snapshot.history.insert(id.clone(), entry.view.clone());
            replayed.insert(id.clone(), entry);
            snapshot.threads.push(info);
        }
        self.threads = replayed;
    }
}

impl RemotePanel {
    pub fn new(remote: Remote) -> Self {
        let panel =
            LivePanel::without_refresh(Box::new(RemoteAgent::new(&remote.origin, &remote.token)));
        Self {
            remote,
            panel,
            models: ModelCatalog { refreshing: true, ..ModelCatalog::default() },
            refresh_models: false,
            state: RemoteState::Unreachable { backoff: Backoff::default(), next_try_ms: 0 },
            sidebar_revision: 0,
            history: HashMap::new(),
            replay: Default::default(),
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
        self.history.get(thread).map(|entry| entry.session.as_ref())
    }

    pub(super) fn usage_history(&self, thread: &ThreadId) -> Option<std::sync::Arc<hisyocode_core::usage_history::ThreadUsage>> {
        self.history.get(thread).map(|entry| entry.usage.clone())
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

    pub fn session_ref(&self, thread: &ThreadId) -> Option<std::sync::Arc<Session>> {
        self.history.get(thread).map(|entry| entry.session.clone())
    }

    pub fn latest_turn_id(&self, thread: &ThreadId) -> Option<String> {
        self.history.get(thread)?.latest_turn_id.clone()
    }

    pub(super) fn progress(&self, thread: &ThreadId) -> Option<&TurnProgress> {
        self.history.get(thread)?.progress.as_ref()
    }

    pub(super) fn transcript_plan(&self, thread: &ThreadId) -> Option<&crate::session_list::TranscriptPlan> {
        Some(&self.history.get(thread)?.plan)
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
            replay: self.replay.clone(),
            section: self.section(),
        })
    }

    pub fn finish_poll(
        &mut self,
        snapshot: Result<RemoteSnapshot, String>,
        now: u64,
        notify: bool,
    ) {
        self.refreshing = false;
        self.sidebar_revision += 1;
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
                return;
            }
        };
        self.state = RemoteState::Connected;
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
        self.panel.threads = snapshot.threads;
        self.history = snapshot.history;
        self.panel.pending = snapshot.pending;
        self.panel.enable_os_notify(notify);
        self.panel.emit_notices(&format!("{}: ", self.remote.name));
    }
}
