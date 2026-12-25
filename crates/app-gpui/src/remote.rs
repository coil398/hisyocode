//! `/rpc` 経由で他の PC の agent を操作するクライアント。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use hisyocode_core::agent::location::Location;
use hisyocode_core::agent::{
    ApprovalDecision, ApprovalRequest, EventWindow, PromptPart, ProviderId, ProviderInfo,
    StartParams, ThreadEvent, ThreadId, ThreadInfo, UsageState,
};
use hisyocode_core::event_replay::{EventReplay, ThreadMeta};
use hisyocode_core::links::{Remote, Route};
use hisyocode_core::model_catalog::ModelCatalog;
use hisyocode_core::project_git::{PatchRequest, Refresh, UntrackedPatch};
use hisyocode_core::reconnect::Backoff;
use hisyocode_core::session::Session;
use hisyocode_core::terminal::ShellIo;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::ui_prefs::{Marker, UiLanguage};
use hisyocode_core::usage_history::ThreadUsage;
use hisyocode_core::transfer::{ApplyChangesReport, CreatedWorktree, WorkingTreeChanges, WorkingTreeSummary};
use hisyocode_server::agent_rpc::{
    AgentEventCursor, AgentEventsResult, FolderListing, ProjectFile, ProjectFileListing, RemoteDirectory, SessionHooks, WorkerResult,
};
use hisyocode_server::port_tunnel;
use hisyocode_server::terminal_tunnel::RemoteShell;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::live::{AgentClient, CACHE_COMPACTION_HISTORY_CHANGED, CacheCompactionProgress, LivePanel};
use crate::root::TurnProgress;

const MAX_RPC_RESPONSE: u64 = 32 * 1024 * 1024;
const RPC_RESPONSE_TOO_LARGE: &str = "接続先 PC の応答が大きすぎます";
pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
pub(crate) static LINK_FIXTURES: Mutex<()> = Mutex::new(());
const IMAGE_IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REMOTE_IMAGE: u64 = 10 * 1024 * 1024;

trait ReadWrite: Read + Write + Send {
    fn tcp(&self) -> &TcpStream;
}

impl ReadWrite for TcpStream {
    fn tcp(&self) -> &TcpStream { self }
}

impl ReadWrite for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    fn tcp(&self) -> &TcpStream { &self.sock }
}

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

pub(super) fn route_origin(value: &str) -> Result<String, String> {
    let origin = value.trim().trim_end_matches('/');
    origin_parts(origin).ok().filter(|(_, _, _, port)| *port != 0)
        .ok_or("接続先の URL を読み取れませんでした")?;
    Ok(origin.into())
}

pub(super) fn link_port(origin: &str) -> Result<u16, String> {
    Ok(origin_parts(origin)?.3)
}

fn connect_resolved(addrs: impl Iterator<Item = SocketAddr>) -> Result<TcpStream, String> {
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, IO_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.map_or_else(|| "接続先が見つかりません".into(), |error| error.to_string()))
}

fn connect(origin: &str, timeout: Duration, pinned: Option<SocketAddr>) -> Result<(&str, Box<dyn ReadWrite>), String> {
    let (scheme, authority, host, port) = origin_parts(origin)?;
    let stream = match pinned {
        Some(addr) => connect_resolved(std::iter::once(addr))?,
        None => connect_resolved((host, port).to_socket_addrs().map_err(|e| e.to_string())?)?,
    };
    stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    if scheme == "http" {
        return Ok((authority, Box::new(stream)));
    }

    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if roots.is_empty() {
        return Err("証明書を読めません".into());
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

#[derive(Debug, PartialEq, Eq)]
enum HttpResponseError {
    Status(u16),
    Other(String),
}

impl From<String> for HttpResponseError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for HttpResponseError {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

impl HttpResponseError {
    fn message(self, status_error: &str) -> String {
        match self {
            Self::Status(status) => format!("{status_error}（HTTP {status}）"),
            Self::Other(message) => message,
        }
    }
}

fn read_response(
    stream: &mut (impl Read + Write + ?Sized),
    response_limit: Option<u64>,
) -> Result<Value, HttpResponseError> {
    let read_limit = response_limit.map_or(u64::MAX, |limit| limit + 1);
    stream.flush().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.by_ref().take(read_limit).read_line(&mut line).map_err(|e| e.to_string())?;
    let mut words = line.split_ascii_whitespace();
    let status: u16 = words.next().filter(|version| version.starts_with("HTTP/"))
        .and_then(|_| words.next()?.parse().ok())
        .filter(|_| line.ends_with("\r\n"))
        .ok_or("応答を読めません")?;
    if status != 200 {
        return Err(HttpResponseError::Status(status));
    }
    let mut length = None;
    let mut chunked = false;
    loop {
        line.clear();
        if reader.by_ref().take(read_limit).read_line(&mut line).map_err(|e| e.to_string())? == 0
            || (response_limit.is_some() && !line.ends_with("\r\n"))
        {
            return Err("応答を読めません".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<u64>().map_err(|_| "応答を読めません")?);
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
            reader.by_ref().take(read_limit).read_line(&mut line).map_err(|e| e.to_string())?;
            if response_limit.is_some() && !line.ends_with("\r\n") {
                return Err("応答を読めません".into());
            }
            let size = line.trim_end().split(';').next().unwrap_or("");
            let size = u64::from_str_radix(size, 16).map_err(|_| "応答を読めません")?;
            if size == 0 {
                break;
            }
            if response_limit.is_some_and(|limit| size > limit - body.len() as u64) {
                return Err(RPC_RESPONSE_TOO_LARGE.into());
            }
            let bytes = reader.by_ref().take(size).read_to_end(&mut body)
                .map_err(|e| e.to_string())?;
            let mut ending = [0; 2];
            if bytes as u64 != size || reader.read_exact(&mut ending).is_err() || ending != *b"\r\n" {
                return Err("応答を読めません".into());
            }
        }
    } else if let Some(length) = length {
        if response_limit.is_some_and(|limit| length > limit) {
            return Err(RPC_RESPONSE_TOO_LARGE.into());
        }
        let bytes = reader.take(length).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if bytes as u64 != length {
            return Err("応答を読めません".into());
        }
    } else {
        reader.take(read_limit).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if response_limit.is_some_and(|limit| body.len() as u64 > limit) {
            return Err(RPC_RESPONSE_TOO_LARGE.into());
        }
    }
    Ok(serde_json::from_slice(&body).map_err(|e| e.to_string())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext;
    use hisyocode_core::agent::{
        AgentEvent, ApprovalKind, DeltaStream, RateLimitSnapshot, SessionStatus, TurnOutcome,
    };
    use hisyocode_core::session::{ReportedUsage, TokenUsage};

    #[test]
    fn desktop_update_decision_covers_versions_and_rpc_outcomes() {
        use DesktopUpdate::{Keep, Replace, RequestShutdown};

        let shutdown = [
            None,
            Some(Ok(())),
            Some(Err(RemoteStartError::Rejected("unknown method".into()))),
            Some(Err(RemoteStartError::Rejected("read only".into()))),
            Some(Err(RemoteStartError::Uncertain("unknown method".into()))),
        ];
        let cases = [
            (Some(true), [RequestShutdown, Keep, Replace, Keep, Keep]),
            (Some(false), [Replace, Replace, Replace, Replace, Replace]),
            (None, [Keep, Keep, Replace, Keep, Keep]),
        ];
        for (supervisor, mismatched) in cases {
            for (result, expected) in shutdown.iter().zip(mismatched) {
                assert_eq!(desktop_update("new", "new", result.as_ref(), supervisor), Keep);
                assert_eq!(
                    desktop_update("new", "old", result.as_ref(), supervisor),
                    expected,
                    "shutdown={result:?}, supervisor={supervisor:?}",
                );
            }
        }
    }

    #[test]
    fn desktop_replaces_server_missing_supervisor_even_with_idle_shutdown() {
        use hisyocode_core::{agent::supervisor_rpc::{METHOD, SupervisorCall}, links};
        use hisyocode_server::{DESKTOP_SHUTDOWN_WHEN_IDLE, http, link_identity::{Challenge, PATH}};

        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (link, token) = links::background_credential().unwrap();
        links::publish_background_remote(home.path(), listener.local_addr().unwrap(), token).unwrap();
        let worker = std::thread::spawn(move || {
            let accept = || {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                stream
            };
            let mut stream = accept();
            let identity = http::read_request(&mut stream).unwrap();
            assert_eq!(identity.path, PATH);
            let challenge: Challenge = serde_json::from_slice(&identity.body).unwrap();
            let proof = serde_json::to_vec(&challenge.prove(&[link]).unwrap()).unwrap();
            http::write_response(&mut stream, 200, "OK", "application/json", &proof).unwrap();
            drop(stream);

            let mut methods = Vec::new();
            for _ in 0..2 {
                let mut stream = accept();
                let request = http::read_request(&mut stream).unwrap();
                let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
                let reply = match rpc.method.as_str() {
                    "app.version" => json!({"id": rpc.id, "body": {"version": "0.11.24"}}),
                    "server.capabilities" => json!({"id": rpc.id, "body": {
                        "methods": ["app.version", "server.capabilities", DESKTOP_SHUTDOWN_WHEN_IDLE],
                    }}),
                    DESKTOP_SHUTDOWN_WHEN_IDLE => json!({"id": rpc.id, "body": {"ok": true}}),
                    METHOD => json!({"id": rpc.id, "error": "unknown method"}),
                    method => panic!("unexpected RPC: {method}"),
                }.to_string();
                http::write_response(&mut stream, 200, "OK", "application/json", reply.as_bytes()).unwrap();
                methods.push(rpc.method);
            }
            methods
        });
        let background = Mutex::new(DesktopBackground::default());
        let call = || DesktopBackground::call(
            &background, home.path(), SupervisorCall::List, IO_TIMEOUT,
        );
        assert!(matches!(
            call(),
            Err(hisyocode_core::agent::AgentError::SupervisorUnavailable { message })
                if message == DESKTOP_REPLACING
        ));
        assert_eq!(worker.join().unwrap(), ["app.version", "server.capabilities"]);
        assert!(links::background_endpoint_at(home.path()).unwrap().is_none());
        // The fake endpoint advertises this process, so the next call still has to wait.
        assert!(matches!(
            call(),
            Err(hisyocode_core::agent::AgentError::SupervisorUnavailable { message })
                if message == DESKTOP_REPLACING
        ));
    }

    #[test]
    fn remote_cache_compaction_with_truncated_history_still_sends_the_prompt() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
        let thread_name = "remote-claude";
        let thread = ThreadId(thread_name.into());
        let started = AgentEventsResult::Window(EventWindow {
            events: vec![ThreadEvent {
                thread_id: thread.clone(), seq: 8, at_ms: 1,
                event: AgentEvent::TurnStarted { turn_id: "compact".into() },
            }],
            truncated: false,
        });
        let replaced = AgentEventsResult::Window(EventWindow { events: Vec::new(), truncated: true });
        let expected = [
            ("agent.compactAfterCacheExpiry", json!({"threadId": thread, "idleCutoffMs": 40}), json!({"cursor": 7})),
            ("agent.eventsBatch", json!({"threads": [{"threadId": thread, "sinceSeq": 7}]}), json!({(thread_name): started})),
            ("agent.eventsBatch", json!({"threads": [{"threadId": thread, "sinceSeq": 8}]}), json!({(thread_name): replaced})),
            ("agent.sendPrompt", json!({"threadId": thread, "parts": [{"type": "text", "text": "続きの質問"}]}), json!({})),
        ];
        let server = std::thread::spawn(move || {
            for (method, body, result) in expected {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let request = hisyocode_server::http::read_request(&mut stream).unwrap();
                let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(rpc.method, method);
                assert_eq!(rpc.body, body);
                let reply = json!({"id": rpc.id, "body": result}).to_string();
                hisyocode_server::http::write_response(&mut stream, 200, "OK", "application/json", reply.as_bytes()).unwrap();
            }
        });

        let result = LivePanel::send_existing_input(&agent, &thread, "続きの質問", &[], &Default::default(), Some(40), None);
        assert_eq!(result, Ok(Some(format!("圧縮できませんでした（{CACHE_COMPACTION_HISTORY_CHANGED}）"))));
        server.join().unwrap();
    }

    #[test]
    fn remote_claude_composer_sends_an_id_with_an_image_only_prompt() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(),
            name: "PC".into(),
            origin: format!("http://{}", listener.local_addr().unwrap()),
            token: "test".into(),
            routes: Vec::new(),
        });
        let thread = ThreadId("remote-claude".into());
        let mut row = window(&thread.0, 0, false, vec![(1, turn("running"))]);
        row.0.provider = ProviderId("claude".into());
        row.0.status = SessionStatus::Running;
        row.0.supports_images = true;
        let history = panel.history_worker.lock().unwrap().apply("pc", vec![row]);
        assert!(panel.finish_poll(panel.generation, Ok(RemoteSnapshot {
            agent: None, app_version: None, catalog: None, models: None, history, usage: None,
        }), 0, false));
        let key = panel.key(&thread);
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        root.remotes.push(panel);
        root.select_key(&key);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        std::fs::write(&path, b"image").unwrap();
        root.composer.attachments.push(crate::composer::Attachment { path, bytes: 5, is_dir: false });
        root.dispatch("composer.send").unwrap();
        let send = root.take_remote_job().expect("composer queued a remote send");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let request = hisyocode_server::http::read_request(&mut stream).unwrap();
            let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(rpc.method, "agent.sendPrompt");
            assert_eq!(rpc.body["threadId"], thread.0);
            assert_eq!(rpc.body["parts"], json!([
                {"type": "image", "name": "photo.png", "dataBase64": STANDARD.encode(b"image")},
            ]));
            uuid::Uuid::parse_str(rpc.body["options"]["sendId"].as_str().unwrap()).unwrap();
            let reply = json!({"id": rpc.id, "body": {}}).to_string();
            hisyocode_server::http::write_response(&mut stream, 200, "OK", "application/json", reply.as_bytes()).unwrap();
        });
        send().unwrap()(&mut root).unwrap();
        assert!(root.thread_errors.is_empty(), "{:?}", root.thread_errors);
        server.join().unwrap();
    }

    #[test]
    fn remote_ssh_command_uses_alias_config_and_requires_forward_setup() {
        let log = Path::new("ssh.log");
        let command = ssh_command("lab", 31001, 17475, log).unwrap();
        let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert!(!args.contains(&"-J"));
        assert!(args.windows(2).any(|pair| pair == ["-o", "BatchMode=yes"]));
        assert!(args.windows(2).any(|pair| pair == ["-o", "ExitOnForwardFailure=yes"]));
        assert!(args.ends_with(&["-L", "127.0.0.1:31001:127.0.0.1:17475", "--", "lab"]));
        assert!(ssh_command("-lab", 31001, 17475, log).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn remote_ssh_waits_for_its_own_forward_and_rejects_an_exited_child() {
        let unrelated = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = unrelated.local_addr().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let log = logs.path().join("ssh.log");
        let child = hisyocode_core::sys::cmd("sleep").arg("30").spawn().unwrap();
        let tunnel = Arc::new(SshTunnel { child: Mutex::new(child), _logs: logs });
        std::fs::write(&log, format!("debug1: Local forwarding listening on 127.0.0.1 port {}.\r\n", addr.port())).unwrap();
        assert!(tunnel.wait_ready(&log, addr.port(), Duration::ZERO).is_err());
        std::fs::OpenOptions::new().append(true).open(&log).unwrap()
            .write_all(b"debug1: Entering interactive session.\r\n").unwrap();
        assert!(tunnel.wait_ready(&log, addr.port(), IO_TIMEOUT).is_ok());
        tunnel.close();
        assert!(tunnel.wait_ready(&log, addr.port(), IO_TIMEOUT).is_err());

        let mut agent = RemoteAgent::new(format!("http://{addr}"), "existing-token");
        agent.tunnel = Some(tunnel);
        assert!(agent.connect(IO_TIMEOUT).is_err());
        unrelated.set_nonblocking(true).unwrap();
        assert_eq!(unrelated.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[cfg(unix)]
    #[test]
    fn remote_ssh_switch_and_disconnect_reap_the_old_tunnel_even_with_agent_clones() {
        let ssh = Route::Ssh {
            alias: "lab".into(), hostname: "lab".into(), proxy_jump: None, server_port: 17475,
        };
        let lan = Route::direct("http://127.0.0.1:17475".into());
        let make_panel = || {
            let mut panel = RemotePanel::new(Remote {
                id: "lab".into(), name: "Lab".into(), origin: String::new(),
                token: "token".into(), routes: vec![ssh.clone(), lan.clone()],
            });
            let child = hisyocode_core::sys::cmd("sleep").arg("30").spawn().unwrap();
            let tunnel = Arc::new(SshTunnel { child: Mutex::new(child), _logs: tempfile::tempdir().unwrap() });
            let mut agent = RemoteAgent::new("http://127.0.0.1:12345", "token");
            agent.tunnel = Some(tunnel.clone());
            panel.set_agent(agent);
            panel.state = RemoteState::Connected;
            (panel, tunnel)
        };
        let (mut panel, tunnel) = make_panel();
        let pid = tunnel.check_alive().unwrap();
        let agent = panel.agent();
        panel.switch_route(lan.clone());
        assert!(!panel.uses_route(&ssh));
        assert!(!hisyocode_core::sys::pid_alive(pid));
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(tunnel.child.lock().unwrap().try_wait().unwrap().unwrap().signal(), Some(9));
        assert!(agent.tunnel.is_some());

        let (panel, tunnel) = make_panel();
        let pid = tunnel.check_alive().unwrap();
        drop(panel);
        assert!(!hisyocode_core::sys::pid_alive(pid));
        assert_eq!(tunnel.child.lock().unwrap().try_wait().unwrap().unwrap().signal(), Some(9));
    }

    #[test]
    fn remote_alternate_route_does_not_send_bearer_to_a_different_pc() {
        use hisyocode_server::link_identity::{Challenge, PATH};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let route = Route::direct(format!("http://{}", listener.local_addr().unwrap()));
        let other_home = tempfile::tempdir().unwrap();
        hisyocode_core::links::issue_at(&other_home.path().join(".hisyocode/links.json"), "other link").unwrap();
        let links = hisyocode_core::links::list_at_home(other_home.path()).unwrap();
        let worker = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut head = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" { break; }
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                assert!(head.starts_with(&format!("POST {PATH} ")));
                assert!(!head.to_ascii_lowercase().contains("authorization:"));
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                assert!(!body.windows("existing-token".len()).any(|part| part == b"existing-token"));
                let challenge: Challenge = serde_json::from_slice(&body).unwrap();
                assert!(challenge.prove(&links).is_none());
                stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").unwrap();
            }
        });
        let remote = Remote {
            id: "lab".into(), name: "Lab".into(), origin: String::new(),
            token: "existing-token".into(), routes: vec![route.clone()],
        };
        assert!(RemoteAgent::verify_route(&route, &remote.token).is_err());
        let mut panel = RemotePanel::new(remote);
        let poll = panel.begin_poll(0, false).unwrap();
        assert!(poll.fetch().snapshot.is_err());
        worker.join().unwrap();
    }

    #[test]
    fn remote_verified_route_sends_only_signed_requests_after_identity_check() {
        use hisyocode_server::{http, link_identity::{Challenge, PATH}};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let route = Route::direct(format!("http://{}", listener.local_addr().unwrap()));
        let home = tempfile::tempdir().unwrap();
        let (_, token) = hisyocode_core::links::issue_at(&home.path().join(".hisyocode/links.json"), "linked").unwrap();
        let links = hisyocode_core::links::list_at_home(home.path()).unwrap();
        let secret = token.clone();
        let worker = std::thread::spawn(move || {
            let accepted = || {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                stream
            };
            let mut identity = accepted();
            let request = http::read_request(&mut identity).unwrap();
            assert_eq!(request.path, PATH);
            let challenge: Challenge = serde_json::from_slice(&request.body).unwrap();
            let proof = serde_json::to_vec(&challenge.prove(&links).unwrap()).unwrap();
            http::write_response(&mut identity, 200, "OK", "application/json", &proof).unwrap();
            drop(identity);
            for path in ["/rpc", "/project-terminal", "/dev-port"] {
                let mut stream = accepted();
                let request = http::read_request(&mut stream).unwrap();
                assert_eq!(request.path, path);
                assert!(request.header("authorization").unwrap().starts_with("LinkHmac "));
                assert!(!request.raw.windows(secret.len()).any(|bytes| bytes == secret.as_bytes()));
                http::write_response(&mut stream, 401, "Unauthorized", "application/json", b"{}").unwrap();
            }
        });
        let agent = RemoteAgent::for_route(&route, &token, true).unwrap();
        assert!(agent.host_and_locations().is_err());
        let project = RemoteDirectory { cwd: home.path().into(), location: Location::Native };
        assert!(agent.open_terminal(&project).is_err());
        let browser = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let socket = TcpStream::connect(browser.local_addr().unwrap()).unwrap();
        assert!(agent.forward_port(socket, &ThreadId("test".into()), 8333, &AtomicBool::new(false)).is_err());
        worker.join().unwrap();
    }

    #[test]
    fn connects_to_the_next_resolved_address_after_a_refusal() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let listening = listener.local_addr().unwrap();
        let refused = SocketAddr::new(listening.ip(), 0);
        let stream = connect_resolved([refused, listening].into_iter()).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), listening);
    }

    fn transfer_start_params(cwd: std::path::PathBuf) -> StartParams {
        StartParams {
            project: None,
            cwd,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            side_session: false,
            account_profile: None,
            additional_folders: Vec::new(),
            model: None,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            service_tier: None,
            location: Location::Native,
        }
    }

    #[test]
    fn transfer_rpc_rejects_a_connection_failure_before_sending() {
        let agent = RemoteAgent::new("http://127.0.0.1:0", "test");
        let cwd = std::env::temp_dir();
        let start = agent.start_for_transfer(
            &ProviderId("codex".into()), transfer_start_params(cwd.clone()),
        );
        let create = agent.create_worktree(
            &RemoteDirectory { cwd, location: Location::Native }, "test", None, None,
        );
        assert!(matches!(start, Err(RemoteStartError::Rejected(_))));
        assert!(matches!(create, Err(RemoteStartError::Rejected(_))));
    }

    #[cfg(unix)]
    #[test]
    fn transfer_rpc_rejects_a_path_that_cannot_be_serialized() {
        use std::os::unix::ffi::OsStringExt;

        let agent = RemoteAgent::new("invalid-origin", "test");
        let cwd = std::path::PathBuf::from(std::ffi::OsString::from_vec(vec![0xff]));
        let start = agent.start_for_transfer(
            &ProviderId("codex".into()), transfer_start_params(cwd.clone()),
        );
        let create = agent.create_worktree(
            &RemoteDirectory { cwd, location: Location::Native }, "test", None, None,
        );
        assert!(matches!(start, Err(RemoteStartError::Rejected(error)) if error.contains("UTF-8")));
        assert!(matches!(create, Err(RemoteStartError::Rejected(error)) if error.contains("UTF-8")));
    }

    #[test]
    fn transfer_ui_rpc_read_timeout_leaves_start_outcome_uncertain() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
        std::thread::scope(|scope| {
            let (done, finished) = std::sync::mpsc::channel();
            let server = scope.spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut request = [0; 64];
                assert!(stream.read(&mut request).unwrap() > 0);
                finished.recv().unwrap();
            });
            let result = agent.rpc_with_timeout::<Value>(
                "agent.start", json!({}), Duration::from_millis(100), Some(MAX_RPC_RESPONSE),
            );
            done.send(()).unwrap();
            server.join().unwrap();
            assert!(matches!(result, Err(RemoteStartError::Uncertain(_))));
        });
    }

    #[test]
    fn delegate_rpc_waits_past_normal_timeout_and_marks_missing_response_uncertain() {
        use hisyocode_core::agent::delegate::DelegateRequest;
        use std::io::BufRead;

        for delay in [Some(IO_TIMEOUT + Duration::from_millis(150)), None] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut request = vec![0; length];
                reader.read_exact(&mut request).unwrap();
                let request: hisyocode_server::RpcRequest = serde_json::from_slice(&request).unwrap();
                assert_eq!(request.method, "agent.delegate");
                if let Some(delay) = delay {
                    std::thread::sleep(delay);
                    let body = json!({"id": request.id, "body": {"threadId": "child", "cwd": ".", "branch": null}}).to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            let result = agent.delegate_child(DelegateRequest {
                parent: ThreadId("parent".into()), provider: ProviderId("codex".into()), task: "task".into(),
                model: None, location: Location::Native, cwd: std::path::PathBuf::from("."), worktree: None,
            });
            server.join().unwrap();
            if delay.is_some() {
                assert_eq!(result.unwrap().child, ThreadId("child".into()));
            } else {
                let error = result.unwrap_err();
                assert!(matches!(error, RemoteStartError::Uncertain(_)));
                assert!(error.into_delegation_error().to_string().contains("子スレッドの起動を確認できませんでした"));
            }
        }
    }

    #[test]
    fn https_origin_uses_port_443_by_default() {
        assert_eq!(origin_parts("https://h").unwrap(), ("https", "h", "h", 443));
    }

    #[test]
    fn transfer_ui_rejects_oversize_rpc_responses() {
        let oversized = MAX_RPC_RESPONSE + 1;
        let responses = [
            format!("HTTP/1.1 200 OK\r\nContent-Length: {oversized}\r\n\r\n").into_bytes(),
            format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n{MAX_RPC_RESPONSE:x}\r\n").into_bytes(),
            [b"HTTP/1.1 200 OK\r\n\r\n".as_slice(), &vec![b' '; oversized as usize]].concat(),
        ];
        for response in responses {
            let mut stream = std::io::Cursor::new(response);
            assert_eq!(read_response(&mut stream, Some(MAX_RPC_RESPONSE)).unwrap_err(), HttpResponseError::Other(RPC_RESPONSE_TOO_LARGE.into()));
        }
    }

    #[test]
    fn normal_rpc_can_read_responses_larger_than_the_transfer_limit() {
        let length = MAX_RPC_RESPONSE + 1;
        let mut bytes = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{{}}").into_bytes();
        bytes.resize(bytes.len() + length as usize - 2, b' ');
        let mut response = std::io::Cursor::new(bytes);
        assert_eq!(read_response(&mut response, None).unwrap(), json!({}));
    }

    #[test]
    fn reads_chunked_proxy_response() {
        let bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok\r\n7\r\n\":true}\r\n0\r\n\r\n";
        let mut response = std::io::Cursor::new(bytes.to_vec());
        assert_eq!(read_response(&mut response, None).unwrap(), json!({"ok":true}));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remote_dev_port_skips_conflicting_client_listener() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
        use hisyocode_core::session::PermissionMode;
        use hisyocode_server::{backend::MemoryBackend, pairing::OsIssuer, ws::Server};
        use std::net::Ipv6Addr;
        use std::process::{Child, Stdio};
        use std::time::SystemTime;

        // The fixture needs its own process and working directory for /proc attribution.
        if let Ok(port) = std::env::var("HISYOCODE_TEST_DEV_PORT") {
            let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, port.parse::<u16>().unwrap())).unwrap();
            println!("dev-port-fixture-ready");
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            let mut request = BufReader::new(&mut socket);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            assert_eq!(line, "GET /from-bridge HTTP/1.1\r\n");
            while line != "\r\n" {
                line.clear();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nremote hello").unwrap();
            return;
        }

        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                self.0.wait().expect("reap dev port fixture");
            }
        }

        let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = local.local_addr().unwrap().port();
        let project = tempfile::tempdir().unwrap();
        let mut fixture = Fixture(hisyocode_core::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", "remote::tests::remote_dev_port_skips_conflicting_client_listener", "--nocapture"])
            .env("HISYOCODE_TEST_DEV_PORT", port.to_string())
            .current_dir(project.path()).stdout(Stdio::piped()).spawn().unwrap());
        let mut output = BufReader::new(fixture.0.stdout.take().unwrap());
        assert!(output.by_ref().lines().map(Result::unwrap).any(|line| line.contains("dev-port-fixture-ready")));

        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("remote-dev-port")))]);
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            cwd: project.path().to_path_buf(), additional_folders: Vec::new(), model: None,
            permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
            fork_from_native_id: None, effort: None, location: Location::Native,
            side_session: false,
            account_profile: None, service_tier: None,
        }).unwrap();
        let server = Server::bind((Ipv4Addr::LOCALHOST, 0).into(), OsIssuer,
            MemoryBackend::with_supervisor(supervisor), Arc::new(SystemTime::now)).unwrap();
        let (_, token) = {
            let _links = LINK_FIXTURES.lock().unwrap();
            hisyocode_core::links::issue("dev port test").unwrap()
        };
        let authority = server.local_addr().to_string();
        let socket = TcpStream::connect(server.local_addr()).unwrap();
        assert!(port_tunnel::connect_client(socket, &authority, "invalid-token", &thread.0, port, true).is_err());
        let route = Route::direct(format!("http://{authority}"));
        let query = RemotePortQuery {
            agent: RemoteAgent::for_route(&route, &token, true).unwrap(),
            thread, forwards: Arc::default(),
        };
        let forwards = query.forwards.clone();
        let ports = query.read().unwrap();
        let local_url = &ports[&port];
        assert_ne!(local_url, &format!("http://127.0.0.1:{port}"));
        let mut browser = TcpStream::connect(local_url.strip_prefix("http://").unwrap()).unwrap();
        browser.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        browser.write_all(b"GET /from-bridge HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut response = String::new();
        browser.read_to_string(&mut response).unwrap();
        assert!(response.ends_with("\r\n\r\nremote hello"), "{response:?}");
        assert!(fixture.0.wait().unwrap().success());
        local.set_nonblocking(true).unwrap();
        assert_eq!(local.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        drop(forwards);
    }

    #[test]
    fn remote_sidebar_keeps_one_row_for_a_switched_pin() {
        let mut old = window("old", 0, false, Vec::new()).0;
        let mut current = window("current", 0, false, Vec::new()).0;
        let anchor = ThreadKey::of_agent(&old);
        let mut meta = hisyocode_core::threads::MetaStore::default();
        meta.pin(anchor.clone(), 1);
        old.sidebar = Some(ThreadSidebarState::new(anchor.clone(), &meta, &Default::default(), None, 0));
        current.sidebar = Some(ThreadSidebarState::new(anchor, &meta, &Default::default(), None, 0));
        let other = window("other", 0, false, Vec::new()).0;
        let rows = [old, other, current];
        assert_eq!(sidebar_threads(&rows).map(|info| info.thread_id.0.as_str()).collect::<Vec<_>>(), ["other", "current"]);
    }

    #[gpui::test]
    fn remote_pin_and_read_state_drives_sidebar_and_retries_disconnected_edits(cx: &mut gpui::TestAppContext) {
        use std::io::{BufRead, BufReader};
        use hisyocode_core::threads::MetaStore;
        use hisyocode_core::ui_prefs::ThreadReads;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let remote = Remote { id: "pc".into(), name: "PC".into(),
            origin: format!("http://{address}"), token: "test".into(), routes: Vec::new() };
        let make_info = |id: &str, pin, unread| {
            let mut info = window(id, 0, false, Vec::new()).0;
            let key = ThreadKey::of_agent(&info);
            let mut store = MetaStore::default();
            let mut reads = ThreadReads::default();
            let read = reads.0.entry(key.clone()).or_default();
            read.observed = Some((30, 2));
            read.mark(unread);
            if let Some(pin) = pin {
                store.threads.entry(key.clone()).or_default().pin = Some(pin);
            }
            info.sidebar = Some(ThreadSidebarState::new(key, &store, &reads, None, 0));
            info
        };
        let first = ThreadKey("@pc:a".into());
        let second = ThreadKey("@pc:b".into());
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = crate::root::RootView::with_sessions(Vec::new());
            let mut panel = RemotePanel::new(remote);
            panel.panel.threads = vec![make_info("a", Some(1), true), make_info("b", Some(0), false)];
            panel.panel.locations = vec![Location::Native];
            panel.state = RemoteState::Connected;
            panel.next_version_ms = 100;
            root.remotes.push(panel);
            root.sync_remote_sidebar_reads("pc");
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("thread-unread-@pc:a").is_some());
        view.update(cx, |root, _| {
            assert_eq!(root.visible_sidebar_keys(), [second.clone(), first.clone()]);
            root.move_thread_pin(&first, -1).unwrap();
            root.set_thread_pin(&second, false).unwrap();
            root.mark_thread_unread(&second, true);
            root.select_key(&first);
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let failed_poll = view.update(cx, |root, _| root.remotes[0].begin_poll(0, false).unwrap());
        let generation = failed_poll.generation;
        // Keep the test's port reserved while forcing the first RPC to lose its connection.
        let disconnect = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.shutdown(std::net::Shutdown::Both).unwrap();
            listener
        });
        let mut failed = failed_poll.fetch();
        let listener = disconnect.join().unwrap();
        assert!(failed.snapshot.is_err());
        view.update(cx, |root, _| {
            let panel = &mut root.remotes[0];
            assert_eq!(failed.retry.len(), 4);
            panel.queue_sidebar_change(ThreadId("missing".into()), SidebarChange::Pin(ThreadPin::Pin));
            assert!(panel.restore_sidebar_changes(&mut failed).is_none());
            assert!(panel.finish_poll(generation, failed.snapshot, 0, false));
            assert!(!panel.connected());
            // A stale sidebar cannot overwrite local marks waiting for a retry.
            root.sync_remote_sidebar_reads("pc");
            assert!(!root.thread_unread(&first));
            assert!(root.thread_unread(&second));
        });
        let poll = view.update(cx, |root, _| root.remotes[0].begin_poll(1_000, false).unwrap());
        let expected = [
            ("agent.pinThread", json!({ "threadId": "a", "pin": { "action": "relative", "target": "codex/b", "after": false } }), json!({})),
            ("agent.pinThread", json!({ "threadId": "b", "pin": { "action": "unpin" } }), json!({})),
            ("agent.setThreadRead", json!({ "threadId": "b", "observed": [30, 2], "unread": true }), json!({})),
            ("agent.setThreadRead", json!({ "threadId": "a", "observed": [30, 2], "unread": false }), json!({})),
            ("agent.pinThread", json!({ "threadId": "missing", "pin": { "action": "pin" } }), json!({"error": "corrupt threads file"})),
            ("agent.list", json!({}), json!([make_info("a", Some(0), false), make_info("b", None, true)])),
            ("agent.providers", json!({}), json!([])),
            ("agent.locations", json!({}), json!({ "locations": [Location::Native] })),
            ("agent.eventsBatch", json!(null), json!({})),
            ("agent.usage", json!({}), json!([])),
            ("app.version", json!({}), json!({ "version": "0.9.119", "updatable": false })),
        ];
        let listener_thread = std::thread::spawn(move || {
            for (method, body, result) in expected {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" { break; }
                }
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload).unwrap();
                let request: hisyocode_server::RpcRequest = serde_json::from_slice(&payload).unwrap();
                assert_eq!(request.method, method);
                if !body.is_null() { assert_eq!(request.body, body); }
                let reply = if let Some(error) = result.get("error") {
                    json!({ "id": request.id, "error": error })
                } else {
                    json!({ "id": request.id, "body": result })
                }.to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });
        let generation = poll.generation;
        let mut result = poll.fetch();
        listener_thread.join().unwrap();
        view.update(cx, |root, cx| {
            assert_eq!(root.remotes[0].restore_sidebar_changes(&mut result).as_deref(), Some("corrupt threads file"));
            assert!(root.remotes[0].sidebar_changes.is_empty());
            assert!(root.remotes[0].finish_poll(generation, result.snapshot, 1_000, false));
            root.sync_remote_sidebar_reads("pc");
            assert_eq!(root.remote_sidebar_state(&first).unwrap().pin, Some(0));
            assert_eq!(root.remote_sidebar_state(&second).unwrap().pin, None);
            assert!(!root.thread_unread(&first));
            assert!(root.thread_unread(&second));
            cx.notify();
        });
    }

    #[test]
    fn remote_pin_moves_replay_in_flight_and_queued_edits() {
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
            routes: Vec::new(),
        });
        for (rank, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
            let mut info = window(id, 0, false, Vec::new()).0;
            let key = ThreadKey::of_agent(&info);
            let mut store = hisyocode_core::threads::MetaStore::default();
            store.pin(key.clone(), rank as u64);
            store.threads.get_mut(&key).unwrap().pin = Some(rank as u32);
            info.sidebar = Some(ThreadSidebarState::new(key, &store, &Default::default(), None, 0));
            panel.panel.threads.push(info);
        }
        let keys = panel.effective_pins();
        root.remotes.push(panel);
        root.move_thread_pin(&keys[3], -1).unwrap();
        let mut poll = root.remotes[0].begin_poll(0, false).unwrap();
        root.move_thread_pin(&keys[3], -1).unwrap();
        // The host saved the first move, then the list request failed.
        let panel = &mut root.remotes[0];
        let mut failed = RemotePollResult {
            snapshot: Err("list failed".into()), retry: Vec::new(), rejection: None,
            saved_pin_changes: std::mem::take(&mut poll.sidebar_changes),
        };
        panel.restore_sidebar_changes(&mut failed);
        panel.finish_poll(poll.generation, failed.snapshot, 0, false);
        root.move_thread_pin(&keys[3], -1).unwrap();
        assert_eq!(root.remotes[0].effective_pins(), [keys[3].clone(), keys[0].clone(), keys[1].clone(), keys[2].clone()]);
        assert!(matches!(&root.remotes[0].sidebar_changes[..],
            [(_, SidebarChange::Pin(ThreadPin::Relative { target: b, after: false })),
             (_, SidebarChange::Pin(ThreadPin::Relative { target: a, after: false }))]
             if b.0 == "codex/b" && a.0 == "codex/a"));
    }

    #[gpui::test]
    fn remote_visible_already_read_marker_does_not_clear_manual_unread(cx: &mut gpui::TestAppContext) {
        let id = ThreadId("seen".into());
        let key = ThreadKey("@pc:seen".into());
        let info = |marker, unread| {
            let mut info = window("seen", 0, false, Vec::new()).0;
            let host_key = ThreadKey::of_agent(&info);
            let mut reads = hisyocode_core::ui_prefs::ThreadReads::default();
            let read = reads.0.entry(host_key.clone()).or_default();
            read.observed = Some(marker);
            read.mark(unread);
            info.sidebar = Some(ThreadSidebarState::new(host_key, &Default::default(), &reads, None, 0));
            info
        };
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = crate::root::RootView::with_sessions(Vec::new());
            let mut panel = RemotePanel::new(Remote {
                id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
                routes: Vec::new(),
            });
            panel.panel.threads.push(info((30, 1), false));
            root.remotes.push(panel);
            root.select_key(&key);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, cx| {
            root.sync_remote_sidebar_reads("pc");
            assert!(root.remotes[0].last_sidebar_read(&id).is_none());
            root.remotes[0].panel.threads[0] = info((30, 1), true);
            root.sync_remote_sidebar_reads("pc");
            assert!(root.thread_unread(&key));
            assert!(root.remotes[0].sidebar_changes.is_empty());
            use hisyocode_core::notify::{Activity, Kind};
            let activity = Activity { at: 31, seq: 1, kind: Kind::Completed };
            root.observe_thread_activity([(key.clone(), Some(activity), "会話".into())], false, cx);
            root.sync_remote_sidebar_reads("pc");
            assert!(!root.thread_unread(&key));
            root.remotes[0].panel.threads[0] = info((31, 1), true);
            root.sync_remote_sidebar_reads("pc");
            assert!(root.thread_unread(&key));
            assert!(root.remotes[0].sidebar_changes.is_empty());
        });
    }

    #[gpui::test]
    fn remote_visible_unread_acknowledges_new_poll_and_reconnect_but_keeps_manual_unread(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::threads::MetaStore;
        use hisyocode_core::ui_prefs::ThreadReads;

        let id = ThreadId("opened".into());
        let key = ThreadKey("@pc:opened".into());
        let make_info = |seen, observed, manual| {
            let mut info = window(&id.0, 0, false, Vec::new()).0;
            let key = ThreadKey::of_agent(&info);
            let mut reads = ThreadReads::default();
            let read = reads.0.entry(key.clone()).or_default();
            read.observed = seen;
            read.mark(manual);
            read.observed = observed;
            info.sidebar = Some(ThreadSidebarState::new(key, &MetaStore::default(), &reads, None, 0));
            info
        };
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = crate::root::RootView::with_sessions(Vec::new());
            let mut panel = RemotePanel::new(Remote {
                id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
                routes: Vec::new(),
            });
            panel.panel.threads.push(window(&id.0, 0, false, Vec::new()).0);
            root.remotes.push(panel);
            root.select_key(&key);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, cx| {
            use hisyocode_core::notify::{Activity, Kind};
            root.sync_remote_sidebar_reads("pc");
            assert!(root.remotes[0].sidebar_changes.is_empty());
            let first = Activity { at: 30, seq: 2, kind: Kind::Completed };
            let first_marker = Some(first.marker());
            root.remotes[0].panel.threads[0] = make_info(None, first_marker, false);
            root.observe_thread_activity([(key.clone(), Some(first), "会話".into())], false, cx);
            root.sync_remote_sidebar_reads("pc");
            root.sync_remote_sidebar_reads("pc");
            assert!(!root.thread_unread(&key));
            assert_eq!(root.remotes[0].sidebar_changes.len(), 1);
            assert_eq!(root.remotes[0].last_sidebar_read(&id), Some((false, first_marker)));

            root.remotes[0].sidebar_changes.clear();
            let second = Activity { at: 31, seq: 1, kind: Kind::Completed };
            let second_marker = Some(second.marker());
            root.remotes[0].panel.threads[0] = make_info(second_marker, second_marker, true);
            root.observe_thread_activity([(key.clone(), Some(second), "会話".into())], false, cx);
            root.sync_remote_sidebar_reads("pc");
            assert!(root.thread_unread(&key));
            assert!(root.remotes[0].sidebar_changes.is_empty());
        });
    }

    #[gpui::test]
    fn remote_unread_keeps_client_activity_when_host_marker_is_older(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::notify::{Activity, Kind};
        let key = ThreadKey("@pc:response".into());
        let view = cx.new(|_| {
            let mut root = crate::root::RootView::with_sessions(Vec::new());
            let mut panel = RemotePanel::new(Remote {
                id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
                routes: Vec::new(),
            });
            let mut info = window("response", 0, false, Vec::new()).0;
            info.sidebar = Some(ThreadSidebarState::new(ThreadKey::of_agent(&info), &Default::default(), &Default::default(), None, 0));
            panel.panel.threads.push(info);
            root.remotes.push(panel);
            root
        });
        view.update(cx, |root, cx| {
            root.observe_thread_activity([(key.clone(), None, "会話".into())], true, cx);
            let activity = Activity { at: u64::MAX, seq: 1, kind: Kind::Completed };
            root.observe_thread_activity([(key.clone(), Some(activity), "会話".into())], false, cx);
            root.sync_remote_sidebar_reads("pc");
            assert!(root.thread_unread(&key));
            assert!(!root.remote_sidebar_state(&key).unwrap().unread);
            assert!(root.remotes[0].sidebar_changes.is_empty());
        });
    }

    #[test]
    fn remote_sidebar_drops_auth_rejections_and_keeps_saved_moves_when_list_fails() {
        use std::io::BufRead;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: format!("http://{}", listener.local_addr().unwrap()),
            token: "test".into(),
            routes: Vec::new(),
        });
        panel.queue_sidebar_change(ThreadId("a".into()), SidebarChange::Pin(ThreadPin::Unpin));
        panel.queue_sidebar_change(ThreadId("b".into()), SidebarChange::Pin(ThreadPin::Relative {
            target: ThreadKey("codex/a".into()), after: false,
        }));
        let poll = panel.begin_poll(0, false).unwrap();
        let server = std::thread::spawn(move || {
            for (method, status, response) in [
                ("agent.pinThread", 401, r#"{"error":"unauthorized"}"#),
                ("agent.pinThread", 200, r#"{"id":"1","body":{}}"#),
                ("agent.list", 502, "<h1>Bad Gateway</h1>"),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" { break; }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["method"], method);
                if let Err(error) = write!(socket, "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\n\r\n{response}", response.len()) {
                    assert!(matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted), "unexpected socket write error: {error}");
                }
            }
        });
        let mut result = poll.fetch();
        assert!(result.snapshot.is_err());
        let rejection = panel.restore_sidebar_changes(&mut result).unwrap();
        assert!(rejection.contains("HTTP 401"));
        assert!(panel.sidebar_changes.is_empty());
        assert_eq!(panel.saved_pin_changes.len(), 1);
        server.join().unwrap();
    }

    fn window(
        id: &str,
        pending: usize,
        truncated: bool,
        events: Vec<(u64, AgentEvent)>,
    ) -> (ThreadInfo, Result<EventWindow, String>) {
        let thread_id = ThreadId(id.into());
        let info = ThreadInfo {
            parent: None,
            delegated: false,
            account_profile: None,
            thread_id: thread_id.clone(),
            provider: ProviderId("codex".into()),
            native_session_id: None,
            status: SessionStatus::Idle,
            pending_approvals_count: pending,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: None,
            available_commands: None, sidebar: None,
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
        (info, Ok(EventWindow { events, truncated }))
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
            routes: Vec::new(),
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
            agent: None,
            app_version: None,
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
                detail: None, reason: None, diff: None,
            },
        }
    }

    fn poll_snapshot(history: RemoteHistoryDiff) -> RemoteSnapshot {
        RemoteSnapshot { agent: None, app_version: None, catalog: None, models: None, usage: None, history }
    }

    fn empty_snapshot() -> RemoteSnapshot {
        poll_snapshot(RemoteHistoryWorker::default().apply("pc", Vec::new()))
    }

    fn poll_panel(routes: Vec<Route>) -> RemotePanel {
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: "http://localhost:1".into(), token: "token".into(), routes,
        });
        panel.state = RemoteState::Connected;
        panel
    }

    #[test]
    fn an_unchanged_poll_does_not_invalidate_the_sidebar() {
        let mut panel = poll_panel(Vec::new());
        let mut worker = RemoteHistoryWorker::default();
        let first = worker.apply("pc", vec![window("a", 0, false, vec![(1, turn("turn"))])]);
        assert!(panel.finish_poll(panel.generation, Ok(poll_snapshot(first)), 0, false));
        let revision = panel.sidebar_revision;
        let same = worker.apply("pc", vec![window("a", 0, false, Vec::new())]);
        panel.finish_poll(panel.generation, Ok(poll_snapshot(same)), 1_000, false);
        assert_eq!(panel.sidebar_revision, revision);
        let mut running = window("a", 0, false, Vec::new());
        running.0.status = SessionStatus::Running;
        let running = worker.apply("pc", vec![running]);
        panel.finish_poll(panel.generation, Ok(poll_snapshot(running)), 2_000, false);
        assert_ne!(panel.sidebar_revision, revision);
    }

    #[test]
    fn a_failed_model_read_keeps_the_previous_catalog() {
        let mut panel = poll_panel(Vec::new());
        panel.models.revision = 3;
        panel.models.refreshing = false;
        let models = panel.models.clone();
        let mut snapshot = empty_snapshot();
        snapshot.models = Some(Err("一時的な失敗".into()));
        panel.finish_poll(panel.generation, Ok(snapshot), 0, false);
        assert_eq!(panel.models, models);
    }

    #[test]
    fn a_pc_is_disconnected_only_after_every_route_failed() {
        let route = |port: u16| Route::Url { kind: hisyocode_core::links::UrlRouteKind::Lan, origin: format!("http://127.0.0.1:{port}") };
        let mut panel = poll_panel(vec![route(1), route(2)]);
        let revision = panel.sidebar_revision;
        let first = panel.begin_poll(0, false).unwrap();
        assert!(first.route == route(1));
        panel.finish_poll(panel.generation, Err("切断".into()), 0, false);
        assert!(panel.connected());
        assert_eq!(panel.sidebar_revision, revision);
        assert!(panel.connected_route() == Some(&route(1)));

        let second = panel.begin_poll(0, false).expect("次の経路をすぐ試す");
        assert!(second.route == route(2) && second.reconnect);
        panel.finish_poll(panel.generation, Err("切断".into()), 0, false);
        assert!(!panel.connected());
        assert_ne!(panel.sidebar_revision, revision);

        let mut panel = poll_panel(vec![route(1), route(2)]);
        panel.begin_poll(0, false).unwrap();
        panel.finish_poll(panel.generation, Err("切断".into()), 0, false);
        panel.begin_poll(0, false).unwrap();
        panel.finish_poll(panel.generation, Ok(empty_snapshot()), 0, false);
        assert!(panel.connected() && panel.uses_route(&route(2)));
        assert!(!panel.begin_poll(1_000, false).unwrap().reconnect);
    }

    #[test]
    fn announce_remote_turns_and_confirmation_ids_after_reconnect() {
        use hisyocode_core::agent::TurnOutcome;
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        root.fill.prefs.screen_reader_announce = true;
        root.remotes.push(RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: "http://localhost".into(), token: String::new(),
            routes: Vec::new(),
        }));
        let mut worker = RemoteHistoryWorker::default();
        let mut apply = |root: &mut crate::root::RootView, windows: Vec<(ThreadInfo, _)>| {
            if root.remotes[0].has_history && !root.remotes[0].connected() {
                let threads = windows.iter().map(|(info, _)| info.clone()).collect::<Vec<_>>();
                assert!(worker.cursors(&threads, true).iter().all(|cursor| cursor.since_seq == 0));
            }
            let mut history = worker.apply("pc", windows);
            let notices = std::mem::take(&mut history.turn_notices);
            let panel = &mut root.remotes[0];
            assert!(panel.finish_poll(panel.generation, Ok(RemoteSnapshot {
                agent: None,
                app_version: None, catalog: None, models: None, history, usage: None,
            }), 0, false));
            root.sync_turn_announcements(notices);
        };
        let status = |mut window: (ThreadInfo, Result<EventWindow, String>), status| {
            window.0.status = status;
            window.0.prompt_title = Some(window.0.thread_id.0.clone());
            window
        };
        apply(&mut root, vec![
            status(window("done", 0, false, vec![(1, turn("turn"))]), SessionStatus::Running),
            status(window("failed", 0, false, vec![(1, turn("turn"))]), SessionStatus::Running),
            status(window("same", 1, false, vec![(1, turn("turn")), (2, approval("a"))]), SessionStatus::WaitingApproval),
            status(window("changed", 1, false, vec![(1, turn("turn")), (2, approval("a"))]), SessionStatus::WaitingApproval),
        ]);
        assert!(root.fill.screen_reader.sent.is_empty());

        let panel = &mut root.remotes[0];
        assert!(panel.finish_poll(panel.generation, Err("disconnected".into()), 1, false));
        root.sync_announce();
        assert!(root.fill.screen_reader.sent.is_empty());

        let finish = |outcome| AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome };
        apply(&mut root, vec![
            status(window("done", 0, false, vec![(1, turn("turn")), (2, finish(TurnOutcome::Completed))]), SessionStatus::Idle),
            status(window("failed", 0, false, vec![(1, turn("turn")), (3, finish(TurnOutcome::Failed { message: "test".into() }))]), SessionStatus::Idle),
            status(window("same", 1, false, vec![(1, turn("turn")), (2, approval("a"))]), SessionStatus::WaitingApproval),
            status(window("changed", 1, false, vec![
                (1, turn("turn")), (2, approval("a")),
                (3, AgentEvent::ApprovalResolved { approval_id: "a".into(), decision: None }),
                (4, approval("b")),
            ]), SessionStatus::WaitingApproval),
            status(window("new", 0, false, vec![(4, turn("turn"))]), SessionStatus::Running),
        ]);
        assert_eq!(root.fill.screen_reader.sent, [
            "done、終わりました", "failed、失敗しました",
            "changed、確認が必要です", "new、作業を始めました",
        ]);
    }

    #[test]
    fn announce_first_running_remote_thread_after_empty_listing() {
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        root.fill.prefs.screen_reader_announce = true;
        root.remotes.push(RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: "http://localhost".into(), token: String::new(),
            routes: Vec::new(),
        }));
        root.sync_announce();

        let mut first_thread = window("first", 0, false, vec![(1, turn("t1"))]);
        first_thread.0.status = SessionStatus::Running;
        first_thread.0.prompt_title = Some("最初の会話".into());
        let mut worker = RemoteHistoryWorker::default();
        for (now, windows) in [vec![], vec![first_thread]].into_iter().enumerate() {
            let mut snapshot = RemoteSnapshot {
                agent: None,
                app_version: None, catalog: None, models: None, usage: None,
                history: worker.apply("pc", windows),
            };
            let notices = RemotePanel::take_turn_notices(&mut snapshot);
            let panel = &mut root.remotes[0];
            assert!(panel.finish_poll(panel.generation, Ok(snapshot), now as u64, false));
            root.sync_turn_announcements(notices);
        }
        assert_eq!(root.fill.screen_reader.sent, ["最初の会話、作業を始めました"]);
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
        assert_eq!(truncated.changed[&b].session.turns.len(), 1);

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
    fn reconnect_replays_full_windows_and_relink_rejects_old_poll() {
        let remote = Remote {
            id: "pc".into(),
            name: "PC".into(),
            origin: "http://localhost".into(),
            token: String::new(),
            routes: Vec::new(),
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
                vec![
                    (1, turn("turn")),
                    (2, AgentEvent::Usage { usage: TokenUsage { input: 8, ..TokenUsage::default() } }),
                    (3, approval("a")),
                ],
            )],
        );
        assert!(panel.finish_poll(
            generation,
            Ok(RemoteSnapshot {
                agent: None,
                app_version: None,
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
        assert_eq!(panel.usage_history(&thread).unwrap().tokens().input, 8);
        assert_eq!(panel.panel.pending[0].1.id, "a");
        assert!(panel.begin_poll(1_999, false).is_none());
        let reconnect = panel.begin_poll(2_000, false).unwrap();
        let history = {
            let mut worker = reconnect.history_worker.lock().unwrap();
            assert_eq!(worker.cursor(&thread), 3);
            let replacement = window("b", 0, false, vec![(1, turn("new"))]);
            let cursors = worker.cursors(std::slice::from_ref(&replacement.0), reconnect.reconnect);
            assert_eq!(cursors[0].since_seq, 0);
            worker.apply("pc", vec![replacement])
        };
        let snapshot = RemoteSnapshot {
            agent: None,
            app_version: None,
            catalog: None,
            models: None,
            history,
            usage: None,
        };
        assert!(panel.finish_poll(generation, Ok(snapshot), 2_000, false));
        assert!(panel.connected());
        assert!(panel.panel.last_error.is_none());
        assert!(!Arc::ptr_eq(&cached, &panel.session_ref(&thread).unwrap()));
        assert!(panel.panel.pending.is_empty());
        assert_eq!(panel.usage_history(&thread).unwrap().tokens().input, 0);
        assert_eq!(panel.latest_turn_id(&thread).as_deref(), Some("new"));

        let mut relinked = RemotePanel::new(remote);
        let current = relinked.begin_poll(0, false).unwrap();
        let stale = poll
            .history_worker
            .lock()
            .unwrap()
            .apply("pc", vec![window("b", 0, false, vec![(2, turn("old"))])]);
        assert!(!relinked.finish_poll(
            generation,
            Ok(RemoteSnapshot {
                agent: None,
                app_version: None,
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

    #[test]
    fn remote_plan_resolution_survives_reconnect_and_truncated_history_without_replaying() {
        let thread = ThreadId("plan".into());
        let AgentEvent::Approval { mut request } = approval("exit") else { unreachable!() };
        request.kind = ApprovalKind::Other { summary: "ExitPlanMode".into() };
        let pending = || AgentEvent::Approval { request: request.clone() };
        let accepted = || AgentEvent::ApprovalResolved {
            approval_id: request.id.clone(), decision: Some(ApprovalDecision::AcceptForSession),
        };

        for truncated in [false, true] {
            let mut worker = RemoteHistoryWorker::default();
            let initial = worker.apply("pc", vec![window("plan", 1, false, vec![
                (1, pending()), (2, accepted()), (3, pending()),
            ])]);
            assert!(initial.resolved_exit_plans.is_empty());
            assert_eq!(initial.pending.len(), 1);

            let events = if truncated {
                vec![(5, accepted())]
            } else {
                vec![(1, pending()), (2, accepted()), (3, pending()), (4, accepted())]
            };
            let replay = window("plan", 0, truncated, events);
            assert_eq!(worker.cursors(std::slice::from_ref(&replay.0), true)[0].since_seq, 0);
            let diff = worker.apply("pc", vec![replay.clone()]);
            assert_eq!(diff.resolved_exit_plans, [thread.clone()]);
            assert!(diff.pending.is_empty());
            worker.cursors(std::slice::from_ref(&replay.0), true);
            assert!(worker.apply("pc", vec![replay]).resolved_exit_plans.is_empty());
        }
    }

    #[test]
    fn history_keeps_failed_thread_and_applies_the_other_window() {
        let mut worker = RemoteHistoryWorker::default();
        let a = ThreadId("a".into());
        let b = ThreadId("b".into());
        worker.apply("pc", vec![window("a", 1, false, vec![(1, approval("a1"))])]);
        let mut failed = window("a", 1, false, vec![]);
        failed.1 = Err("履歴を取得できません".into());
        let diff = worker.apply("pc", vec![failed, window("b", 0, false, vec![(1, turn("b1"))])]);
        assert_eq!(diff.threads.iter().map(|info| &info.thread_id).collect::<Vec<_>>(), [&a, &b]);
        assert!(diff.removed.is_empty());
        assert!(!diff.changed.contains_key(&a));
        assert!(diff.changed.contains_key(&b));
        assert_eq!(diff.pending.len(), 1);
        assert_eq!(diff.pending[0].0, a);
        assert_eq!(diff.pending[0].1.id, "a1");
        assert_eq!(worker.cursor(&a), 1);

        let retry = window("a", 0, false, vec![(1, turn("a2"))]);
        assert_eq!(worker.cursors(std::slice::from_ref(&retry.0), true)[0].since_seq, 0);
        let diff = worker.apply("pc", vec![(retry.0.clone(), Err("一時的な失敗".into()))]);
        assert!(diff.changed.is_empty());
        assert_eq!(worker.cursors(std::slice::from_ref(&retry.0), false)[0].since_seq, 0);
        let diff = worker.apply("pc", vec![retry]);
        assert_eq!(diff.changed[&a].latest_turn_id.as_deref(), Some("a2"));
        assert!(diff.pending.is_empty());
    }

    #[test]
    fn history_incremental_append_matches_full_replay() {
        use hisyocode_core::agent::{ApprovalDecision, ItemKind, ItemPhase};

        let cmd = |phase| AgentEvent::Item {
            turn_id: "turn".into(), item_id: "cmd".into(), phase,
            kind: ItemKind::Command, text: "test".into(), exit_code: None, outcome: None,
        };
        let usage = |input| AgentEvent::Usage {
            usage: TokenUsage { input, output: 2, ..TokenUsage::default() },
        };
        let mut request = approval("a");
        if let AgentEvent::Approval { request } = &mut request {
            request.item_id = Some("cmd".into());
        }
        let events = vec![
            AgentEvent::Started { native_session_id: "native".into(), model: "model".into() },
            turn("turn"),
            cmd(ItemPhase::Started),
            AgentEvent::Delta {
                turn_id: "turn".into(), item_id: "cmd".into(),
                stream: DeltaStream::CommandOutput, text: "out".into(),
            },
            usage(5),
            request,
            approval("b"),
            AgentEvent::ApprovalResolved { approval_id: "a".into(), decision: Some(ApprovalDecision::Decline) },
            cmd(ItemPhase::Completed),
            usage(8),
            AgentEvent::ReportedUsage { records: vec![ReportedUsage {
                request: None, model: "reported".into(), usage: TokenUsage { input: 3, ..TokenUsage::default() },
                cost_usd: Some(1.into()), service_tier: None,
            }] },
            AgentEvent::RateLimits { snapshot: RateLimitSnapshot { windows: vec![], plan: Some("plus".into()) } },
            AgentEvent::ApprovalResolved { approval_id: "b".into(), decision: None },
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
            turn("next"),
            usage(13),
            AgentEvent::TurnReverted { before_turn_id: "next".into(), native_session_id: None },
            turn("replacement"),
            usage(21),
        ].into_iter().enumerate().map(|(i, event)| (i as u64 + 1, event)).collect::<Vec<_>>();
        let id = ThreadId("a".into());
        let mut worker = RemoteHistoryWorker::default();
        for (index, event) in events.iter().enumerate() {
            let (info, full) = window("a", 2, false, events[..=index].to_vec());
            let full = full.unwrap();
            let (mut expected, usage) = hisyocode_core::usage_history::from_events(
                &id.0, Some(&ThreadMeta {
                    side_session: false,
                    thread_id: id.0.clone(), agent: info.provider.0.clone(), cwd: None,
                    location: Some(info.location), title: None, native_session_id: None, model: None, parent: None, account_profile: None,
                }), &full.events, 0,
            );
            expected.id.0 = "@pc:a".into();
            let diff = worker.apply("pc", vec![window("a", 2, false, vec![event.clone()])]);
            let display = &diff.changed[&id];
            assert_eq!(*display.session, expected, "seq={}", event.0);
            assert!(display.usage.records == usage.records, "seq={}", event.0);
            assert_eq!(display.usage.limits, usage.limits);
            assert_eq!(display.latest_turn_id,
                hisyocode_core::event_replay::visible_turn_ids(&full.events, false).pop());
            assert_eq!(diff.pending.iter().map(|(_, request)| request.clone()).collect::<Vec<_>>(),
                crate::live::pending_approvals(&full.events));
        }

        let tail = vec![(23, turn("tail")), (24, usage(34)), (25, approval("tail"))];
        let mut fresh = RemoteHistoryWorker::default();
        let expected = fresh.apply("pc", vec![window("a", 1, false, tail.clone())]);
        let replaced = worker.apply("pc", vec![window("a", 1, true, tail)]);
        assert_eq!(replaced.changed[&id].session, expected.changed[&id].session);
        assert!(replaced.changed[&id].usage.records == expected.changed[&id].usage.records);
        assert_eq!(replaced.changed[&id].usage.limits, None);
        assert_eq!(replaced.pending, expected.pending);
        assert_eq!(worker.cursor(&id), 25);
    }
}

struct SshTunnel {
    child: Mutex<std::process::Child>,
    _logs: tempfile::TempDir,
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        self.close();
    }
}

fn ssh_command(alias: &str, local_port: u16, server_port: u16, log: &Path) -> Result<std::process::Command, String> {
    if !hisyocode_core::ssh_config::valid_alias(alias) || server_port == 0 {
        return Err("SSH の接続先を確認できませんでした".into());
    }
    let mut command = hisyocode_core::sys::cmd("ssh");
    command.env("SSH_ASKPASS_REQUIRE", "never");
    command.arg("-E").arg(log);
    command.args([
        "-N", "-T", "-v", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes",
        "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=5",
        "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=2",
        "-o", "ControlPath=none", "-o", "ForkAfterAuthentication=no",
        "-o", "PermitLocalCommand=no",
    ]);
    command.args(["-L", &format!("127.0.0.1:{local_port}:127.0.0.1:{server_port}"), "--", alias]);
    Ok(command)
}

const SSH_OPEN_ERROR: &str = "SSH トンネルを開けませんでした";

impl SshTunnel {
    fn close(&self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }

    fn check_alive(&self) -> Result<u32, String> {
        let mut child = self.child.lock().unwrap();
        match child.try_wait() {
            Ok(None) => Ok(child.id()),
            Ok(Some(status)) => Err(format!("{SSH_OPEN_ERROR}: {status}")),
            Err(error) => Err(format!("{SSH_OPEN_ERROR}: {error}")),
        }
    }

    fn wait_ready(&self, log: &Path, port: u16, timeout: Duration) -> Result<(), String> {
        let started = Instant::now();
        let forward = format!("debug1: Local forwarding listening on 127.0.0.1 port {port}.");
        loop {
            self.check_alive()?;
            // OpenSSH enters its client loop after local bind/listen succeeds
            // with ExitOnForwardFailure. The -E log belongs to this SSH, not a jump.
            let ready = std::fs::read(log).is_ok_and(|bytes| {
                let log = String::from_utf8_lossy(&bytes);
                let mut lines = log.lines();
                lines.any(|line| line == forward)
                    && lines.any(|line| line == "debug1: Entering interactive session.")
            });
            if ready {
                return self.check_alive().map(|_| ());
            }
            if started.elapsed() >= timeout {
                return Err(SSH_OPEN_ERROR.into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn open(alias: &str, server_port: u16) -> Result<(String, Arc<Self>), String> {
        use std::hash::{BuildHasher, RandomState};
        use std::process::Stdio;
        // SSH binds the candidate itself. Never open or probe a listener whose
        // owner we have not verified through SSH's forwarding setup.
        let port = 49152 + (RandomState::new().hash_one(()) % 16384) as u16;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let logs = tempfile::tempdir().map_err(|error| format!("{SSH_OPEN_ERROR}: {error}"))?;
        let log = logs.path().join("ssh.log");
        let mut command = ssh_command(alias, port, server_port, &log)?;
        let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map_err(|error| format!("{SSH_OPEN_ERROR}: {error}"))?;
        let tunnel = Self { child: Mutex::new(child), _logs: logs };
        tunnel.wait_ready(&log, port, IO_TIMEOUT + IO_TIMEOUT)?;
        Ok((format!("http://{addr}"), Arc::new(tunnel)))
    }
}

#[derive(Clone)]
pub struct RemoteAgent {
    origin: String,
    token: String,
    tunnel: Option<Arc<SshTunnel>>,
    pinned: Option<SocketAddr>,
    route: Option<Route>,
}

impl PartialEq for RemoteAgent {
    fn eq(&self, other: &Self) -> bool {
        self.origin == other.origin && self.token == other.token
    }
}
impl Eq for RemoteAgent {}

#[derive(Debug, PartialEq, Eq)]
enum DesktopUpdate {
    Keep,
    RequestShutdown,
    Replace,
}

fn desktop_update(
    current: &str,
    server: &str,
    shutdown: Option<&Result<(), RemoteStartError>>,
    supervisor_supported: Option<bool>,
) -> DesktopUpdate {
    if current == server {
        return DesktopUpdate::Keep;
    }
    match (shutdown, supervisor_supported) {
        (_, Some(false)) => DesktopUpdate::Replace,
        (Some(Err(RemoteStartError::Rejected(error))), _) if error == "unknown method" => {
            DesktopUpdate::Replace
        }
        (None, Some(true)) => DesktopUpdate::RequestShutdown,
        _ => DesktopUpdate::Keep,
    }
}

const DESKTOP_REPLACING: &str = "バックグラウンドサーバーを入れ替え中です";

#[derive(Default)]
pub(super) struct DesktopBackground {
    agent: Option<RemoteAgent>,
    server_version: Option<String>,
    shutdown_requested: bool,
    replacing: Option<hisyocode_core::links::BackgroundEndpoint>,
    mcp_endpoint: Option<hisyocode_core::mcp_selection::Endpoint>,
    mcp_pending: bool,
    closed: bool,
}

impl DesktopBackground {
    pub(super) fn call(
        background: &std::sync::Mutex<Self>, home: &std::path::Path,
        call: hisyocode_core::agent::supervisor_rpc::SupervisorCall, timeout: Duration,
    ) -> Result<Value, hisyocode_core::agent::AgentError> {
        use hisyocode_core::agent::{AgentError, supervisor_rpc::SupervisorCall};

        let mut state = background.lock().unwrap_or_else(|error| error.into_inner());
        let setting_mcp = matches!(&call, SupervisorCall::SetMcpEndpoint { .. });
        if let SupervisorCall::SetMcpEndpoint { endpoint } = &call {
            state.mcp_endpoint = endpoint.clone();
            state.mcp_pending = true;
        }
        let agent = state.connect(home).map_err(|message| AgentError::SupervisorUnavailable { message })?;
        if state.mcp_pending {
            let result = agent.supervisor_call(SupervisorCall::SetMcpEndpoint {
                endpoint: state.mcp_endpoint.clone(),
            }, IO_TIMEOUT);
            state.mcp_pending = result.is_err();
            if setting_mcp {
                return result;
            }
            if let Err(error) = result {
                hisyocode_core::dlog::err("desktop_background.restore_mcp", &error.to_string());
            }
        }
        // Calls can run concurrently. Only discovery, replacement and MCP setup
        // share the connection lock.
        drop(state);
        agent.supervisor_call(call, timeout)
    }

    pub(super) fn stop(&mut self, home: &std::path::Path) -> Result<(), String> {
        self.closed = true;
        hisyocode_core::resident::remove_desktop(home)
    }

    fn connect(&mut self, home: &std::path::Path) -> Result<RemoteAgent, String> {
        use hisyocode_core::resident;
        if self.closed {
            return Err("接続を終了しました".into());
        }
        if let Some(old) = &self.replacing {
            if old.is_running()? {
                return Err(DESKTOP_REPLACING.into());
            }
            self.replacing = None;
        }

        let endpoint = RemoteAgent::desktop_background(home)?;
        let remote = &endpoint.remote;
        if self.agent.as_ref().is_none_or(|agent| agent.origin != remote.origin || agent.token != remote.token) {
            self.agent = Some(RemoteAgent::for_route(&Route::direct(remote.origin.clone()), &remote.token, true)?);
            self.server_version = None;
            self.shutdown_requested = false;
            self.mcp_pending |= self.mcp_endpoint.is_some();
        }
        let agent = self.agent.as_ref().unwrap().clone();
        match self.check_version(&agent, hisyocode_core::version()) {
            Ok(true) => {
                // Capture the process identity before removal clears its publication.
                resident::remove_desktop(home)?;
                self.replacing = Some(endpoint);
                return Err(DESKTOP_REPLACING.into());
            }
            Ok(false) => {}
            Err(error) => hisyocode_core::dlog::err("desktop_background.check_version", &error),
        }
        Ok(agent)
    }

    /// True means the mismatched server lacks a required RPC method.
    fn check_version(&mut self, agent: &RemoteAgent, current: &str) -> Result<bool, String> {
        use hisyocode_core::agent::supervisor_rpc::METHOD;
        use hisyocode_server::DESKTOP_SHUTDOWN_WHEN_IDLE;

        if self.shutdown_requested {
            return Ok(false);
        }
        if self.server_version.is_none() {
            self.server_version = Some(agent.app_version()?.0);
        }
        let server = self.server_version.as_deref().unwrap();
        if current == server {
            return Ok(false);
        }

        #[derive(serde::Deserialize)]
        struct Capabilities {
            methods: Vec<String>,
        }
        let capabilities = agent.call::<Capabilities>("server.capabilities", json!({}));
        let supervisor_supported = capabilities.as_ref().ok()
            .map(|capabilities| capabilities.methods.iter().any(|method| method == METHOD));
        let shutdown = if desktop_update(current, server, None, supervisor_supported) == DesktopUpdate::RequestShutdown {
            Some(agent.rpc_with_timeout::<Value>(
                DESKTOP_SHUTDOWN_WHEN_IDLE, json!({}), IO_TIMEOUT, None,
            ).map(drop))
        } else {
            None
        };

        if desktop_update(current, server, shutdown.as_ref(), supervisor_supported) == DesktopUpdate::Replace {
            let method = if supervisor_supported == Some(false) { METHOD } else { DESKTOP_SHUTDOWN_WHEN_IDLE };
            hisyocode_core::dlog::kv("desktop_background.update_unsupported", &[("app", current), ("server", server), ("method", method)]);
            return Ok(true);
        }
        capabilities?;
        if let Some(result) = shutdown {
            result.map_err(RemoteStartError::into_message)?;
            hisyocode_core::dlog::kv("desktop_background.update_requested", &[("app", current), ("server", server)]);
            self.shutdown_requested = true;
        }
        Ok(false)
    }
}

#[derive(Debug)]
pub(super) enum RemoteStartError {
    Rejected(String),
    Uncertain(String),
}

impl From<String> for RemoteStartError {
    fn from(error: String) -> Self {
        Self::Uncertain(error)
    }
}

impl RemoteStartError {
    fn serialize(value: impl serde::Serialize) -> Result<Value, Self> {
        serde_json::to_value(value).map_err(|error| Self::Rejected(error.to_string()))
    }

    pub(super) fn into_delegation_error(self) -> hisyocode_core::agent::delegate::DelegateError {
        use hisyocode_core::agent::delegate::DelegateError;
        match self {
            Self::Rejected(error) => DelegateError::Message(error),
            Self::Uncertain(error) => DelegateError::Uncertain(format!("子スレッドの起動を確認できませんでした（{error}）")),
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::Rejected(error) | Self::Uncertain(error) => error,
        }
    }
}

impl RemoteAgent {
    pub fn new(origin: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            token: token.into(),
            tunnel: None,
            pinned: None,
            route: None,
        }
    }

    fn open_route(route: &Route) -> Result<Self, String> {
        let (mut agent, effective) = match route {
            Route::Url { origin, .. } => (Self::new(origin, ""), route.clone()),
            Route::Ssh { alias, server_port, .. } => {
                let effective = hisyocode_core::ssh_config::resolve(alias)
                    .map_or_else(|| route.clone(), |host| Route::ssh(&host, *server_port));
                let (origin, tunnel) = SshTunnel::open(alias, *server_port)?;
                let mut agent = Self::new(origin, "");
                agent.tunnel = Some(tunnel);
                (agent, effective)
            }
        };
        agent.route = Some(effective);
        Ok(agent)
    }

    fn connect(&self, timeout: Duration) -> Result<(&str, Box<dyn ReadWrite>), String> {
        if let Some(tunnel) = &self.tunnel {
            tunnel.check_alive()?;
        }
        let connection = connect(&self.origin, timeout, self.pinned)?;
        if let Some(tunnel) = &self.tunnel {
            // A successful connect can race the child's exit and a reused port.
            let _pid = tunnel.check_alive()?;
            #[cfg(windows)]
            if !hisyocode_core::sys::tcp_peer_owned_by(connection.1.tcp(), _pid).unwrap_or(false) {
                return Err(SSH_OPEN_ERROR.into());
            }
        }
        Ok(connection)
    }

    fn for_route(route: &Route, token: &str, verify: bool) -> Result<Self, String> {
        let mut agent = Self::open_route(route)?;
        if verify || agent.uses_signed_auth() {
            agent.pinned = Some(agent.verify_identity(token)?);
        }
        agent.token = token.into();
        Ok(agent)
    }

    fn uses_signed_auth(&self) -> bool {
        self.pinned.is_some() || self.tunnel.is_some()
            || matches!(self.route, Some(Route::Url { kind: hisyocode_core::links::UrlRouteKind::Relay, .. }))
    }

    pub(super) fn route(&self) -> Option<&Route> {
        self.route.as_ref()
    }

    pub(super) fn verify_route(route: &Route, token: &str) -> Result<(), String> {
        Self::open_route(route)?.verify_identity(token).map(|_| ())
    }

    pub(super) fn matches_route_identity(route: &Route, token: &str) -> Result<bool, String> {
        let agent = Self::open_route(route)?;
        agent.probe_identity(token).map(|addr| addr.is_some())
    }

    fn verify_identity(&self, token: &str) -> Result<SocketAddr, String> {
        const MISMATCH: &str = "同じ PC への経路か確認できませんでした";
        match self.probe_identity(token) {
            Ok(Some(addr)) => Ok(addr),
            Ok(None) | Err(_) => Err(MISMATCH.into()),
        }
    }

    fn probe_identity(&self, token: &str) -> Result<Option<SocketAddr>, String> {
        use hisyocode_server::link_identity::{Challenge, Proof, PATH};
        let challenge = Challenge::new(token)?;
        let body = serde_json::to_vec(&challenge).map_err(|error| error.to_string())?;
        let (authority, mut stream) = self.connect(IO_TIMEOUT)?;
        write!(stream, "POST {PATH} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            .and_then(|_| stream.write_all(&body)).map_err(|error| error.to_string())?;
        let value = match read_response(stream.as_mut(), Some(4096)) {
            Ok(value) => value,
            Err(HttpResponseError::Status(401 | 403 | 404)) => return Ok(None),
            Err(error) => return Err(error.message("接続先と確認できませんでした")),
        };
        let Ok(proof) = serde_json::from_value::<Proof>(value) else {
            return Ok(None);
        };
        if !challenge.verifies(token, &proof) {
            return Ok(None);
        }
        stream.tcp().peer_addr().map(Some).map_err(|error| error.to_string())
    }

    pub(super) fn pair_route(route: &Route, code: &str, local_name: &str) -> Result<(String, String), String> {
        let mut agent = Self::open_route(route)?;
        agent.token = agent.pair_on_route(code, local_name)?;
        let (name, _) = agent.host_and_locations()?;
        Ok((name, agent.token))
    }

    pub(super) fn start_for_transfer(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, RemoteStartError> {
        self.start_with_timeout("agent.start", provider, params, Duration::from_secs(60), Some(MAX_RPC_RESPONSE))
    }

    pub(super) fn start_remote_child(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, RemoteStartError> {
        self.start_with_timeout("agent.startRemoteChild", provider, params, Duration::from_secs(60), Some(MAX_RPC_RESPONSE))
    }

    pub(super) fn delegate_child(
        &self,
        req: hisyocode_core::agent::delegate::DelegateRequest,
    ) -> Result<hisyocode_core::agent::delegate::Delegated, RemoteStartError> {
        #[derive(serde::Deserialize)]
        struct Output {
            #[serde(rename = "threadId")]
            child: ThreadId,
            cwd: std::path::PathBuf,
            branch: Option<String>,
        }
        let output: Output = self.rpc_with_timeout(
            "agent.delegate",
            json!({
                "parentThreadId": req.parent,
                "provider": req.provider,
                "task": req.task,
                "model": req.model,
                "location": req.location,
                "cwd": RemoteStartError::serialize(&req.cwd)?,
                "worktree": req.worktree.is_some(),
                "branch": req.worktree.and_then(|choice| choice.branch),
            }),
            Duration::from_secs(240),
            Some(MAX_RPC_RESPONSE),
        )?;
        Ok(hisyocode_core::agent::delegate::Delegated {
            child: output.child,
            cwd: output.cwd,
            branch: output.branch,
        })
    }

    pub(super) fn resume_thread(&self, thread: &ThreadId) -> Result<ThreadId, String> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Resumed { thread_id: ThreadId }
        let result: Resumed = self.call_with_timeout("agent.resumeThread", json!({"threadId": thread}), Duration::from_secs(60))?;
        Ok(result.thread_id)
    }

    fn start_with_timeout(
        &self, method: &str, provider: &ProviderId, params: StartParams, timeout: Duration,
        response_limit: Option<u64>,
    ) -> Result<ThreadId, RemoteStartError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Started {
            thread_id: ThreadId,
        }
        let mut args = json!({
            "provider": provider.0,
            "cwd": RemoteStartError::serialize(&params.cwd)?,
            "additionalFolders": RemoteStartError::serialize(&params.additional_folders)?,
            "accountProfile": params.account_profile,
            "model": params.model,
            "permissionMode": params.permission_mode,
            "initialPrompt": params.initial_prompt,
            "resumeNativeId": params.resume_native_id,
            "forkFromNativeId": params.fork_from_native_id,
            "effort": params.effort,
            "location": params.location,
        });
        if provider.as_str() == "claude" && params.account_profile.is_none()
            && params.resume_native_id.is_none() && params.fork_from_native_id.is_none() {
            args.as_object_mut().unwrap().remove("accountProfile");
        }
        if let Some(speed) = params.service_tier.filter(|_| provider.as_str() == "codex") {
            args["serviceTier"] = json!(speed);
        }
        if let Some(project) = &params.project {
            args["project"] = json!(project);
        }
        let started: Started = self.rpc_with_timeout(method, args, timeout, response_limit)?;
        Ok(started.thread_id)
    }

    pub(super) fn stop_delegated_child(&self, thread: &ThreadId) -> Result<bool, String> {
        let stop = self.rpc::<Value>("agent.stop", json!({"threadId":thread.0}), IO_TIMEOUT, None, RemoteStartError::Uncertain);
        match stop {
            Ok(_) => Ok(true),
            Err(RemoteStartError::Uncertain(error)) => {
                hisyocode_core::dlog::kv("delegate.stop_child.transport", &[("child", &thread.0), ("error", &error)]);
                Ok(false)
            }
            Err(RemoteStartError::Rejected(error)) => match self.list() {
                Err(_) => Ok(false),
                Ok(threads) if threads.iter().all(|info| &info.thread_id != thread || info.status.is_exited()) => Ok(true),
                Ok(_) => Err(error),
            },
        }
    }

    pub(super) fn first_reply(&self, thread: &ThreadId) -> Result<Option<hisyocode_core::agent::delegate::FirstReplyResult>, String> {
        self.call("agent.firstReply", json!({"threadId":thread.0}))
    }

    pub(super) fn send_delegate_reply(&self, thread: &ThreadId, text: &str) -> Result<(), RemoteStartError> {
        self.rpc_with_timeout::<Value>("agent.send", json!({"threadId": thread, "text": text}), IO_TIMEOUT, None).map(drop)
    }

    pub fn events_batch(
        &self,
        cursors: &[AgentEventCursor],
    ) -> Result<HashMap<ThreadId, AgentEventsResult>, String> {
        self.call("agent.eventsBatch", json!({"threads": cursors}))
    }

    pub(super) fn session_mcp(&self, thread: &ThreadId) -> Result<Vec<hisyocode_core::mcp_selection::SessionServer>, String> {
        self.call("agent.sessionMcp", json!({"threadId": thread}))
    }

    pub(super) fn session_hooks(&self, thread: &ThreadId) -> Result<SessionHooks, String> {
        self.call("agent.sessionHooks", json!({"threadId": thread}))
    }

    pub(super) fn folders(&self, location: &Location, path: Option<&str>) -> Result<Option<FolderListing>, String> {
        self.call("agent.folders", json!({"location": location, "path": path}))
    }

    pub(super) fn project_files(
        &self, thread: &ThreadId, directories: &[String], search: bool, show_hidden: bool,
    ) -> Result<ProjectFileListing, String> {
        self.call("agent.projectFiles", json!({"threadId": thread, "directories": directories, "search": search, "showHidden": show_hidden}))
    }

    pub(super) fn project_file(&self, thread: &ThreadId, path: &str) -> Result<ProjectFile, String> {
        self.call("agent.projectFile", json!({"threadId": thread, "path": path}))
    }

    pub(super) fn project_git(
        &self, project: &RemoteDirectory, diff: bool, patches: &[PatchRequest],
    ) -> Result<Option<Refresh>, String> {
        self.call("agent.projectGit", json!({"project": project, "op": "refresh", "diff": diff, "patches": patches}))
    }

    pub(super) fn changes_summary(&self, project: &RemoteDirectory) -> Result<Option<WorkingTreeSummary>, String> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": project, "op": "changesSummary"}),
            Duration::from_secs(20), Some(MAX_RPC_RESPONSE),
        ).map_err(RemoteStartError::into_message)
    }

    pub(super) fn same_working_tree(&self, project: &RemoteDirectory, other: &RemoteDirectory) -> Result<bool, String> {
        self.call("agent.projectGit", json!({"project": project, "op": "sameWorkingTree", "other": other}))
    }

    pub(super) fn capture_changes(&self, project: &RemoteDirectory) -> Result<Option<WorkingTreeChanges>, String> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": project, "op": "captureChanges"}),
            Duration::from_secs(45), Some(MAX_RPC_RESPONSE),
        ).map_err(RemoteStartError::into_message)
    }

    pub(super) fn apply_changes(
        &self, project: &RemoteDirectory, changes: &WorkingTreeChanges, resolve_subdir: Option<&str>,
    ) -> Result<ApplyChangesReport, RemoteStartError> {
        changes.check_json_size().map_err(RemoteStartError::Rejected)?;
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": RemoteStartError::serialize(project)?, "op": "applyChanges", "changes": changes, "resolveSubdir": resolve_subdir}),
            Duration::from_secs(45), Some(MAX_RPC_RESPONSE),
        )
    }

    pub(super) fn create_worktree(
        &self, project: &RemoteDirectory, title: &str, branch: Option<&str>, base: Option<&str>,
    ) -> Result<CreatedWorktree, RemoteStartError> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": RemoteStartError::serialize(project)?, "op": "createWorktree", "title": title, "branch": branch, "base": base}),
            Duration::from_secs(180), Some(MAX_RPC_RESPONSE),
        )
    }

    pub(super) fn cleanup_worktree(&self, project: &RemoteDirectory, path: &Path, delete_branch: Option<&str>) -> Result<(), String> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": project, "op": "cleanupWorktree", "path": path, "deleteBranch": delete_branch}),
            Duration::from_secs(45), Some(MAX_RPC_RESPONSE),
        ).map_err(RemoteStartError::into_message)
    }

    pub(super) fn project_patch(&self, project: &RemoteDirectory, path: &std::path::Path) -> Result<UntrackedPatch, String> {
        self.call("agent.projectGit", json!({"project": project, "op": "patch", "path": path}))
    }

    pub(super) fn switch_branch(&self, project: &RemoteDirectory, name: &str, create: bool) -> Result<(), String> {
        self.call("agent.projectGit", json!({"project": project, "op": "switch", "name": name, "create": create}))
    }

    pub(super) fn open_terminal(&self, project: &RemoteDirectory) -> Result<(Box<dyn ShellIo + Send>, String), String> {
        let (authority, stream) = self.connect(IO_TIMEOUT)?;
        let (shell, title) = RemoteShell::connect(stream, authority, &self.token, project, self.uses_signed_auth())?;
        port_tunnel::prepare_tcp(shell.stream().tcp()).map_err(|error| error.to_string())?;
        Ok((Box::new(shell), title))
    }

    pub(super) fn session_prompts(&self, thread: &ThreadId) -> Result<hisyocode_core::session_prompts::Prompts, String> {
        self.call("agent.sessionPrompts", json!({"threadId": thread}))
    }

    pub(super) fn agy_worker(&self, thread: &ThreadId) -> std::io::Result<Option<Arc<hisyocode_core::subagents::agy::WorkerState>>> {
        let result: WorkerResult = self.call("agent.agyWorker", json!({"threadId": thread}))
            .map_err(std::io::Error::other)?;
        result.map_err(std::io::Error::other)
    }

    fn forward_port(&self, browser: TcpStream, thread: &ThreadId, port: u16, stop: &AtomicBool) -> Result<(), String> {
        let (authority, stream) = self.connect(IO_TIMEOUT)?;
        let socket = port_tunnel::connect_client(stream, authority, &self.token, &thread.0, port, self.uses_signed_auth())?;
        port_tunnel::prepare_tcp(socket.get_ref().tcp()).map_err(|error| error.to_string())?;
        port_tunnel::prepare_tcp(&browser).map_err(|error| error.to_string())?;
        port_tunnel::forward(socket, browser, || !stop.load(Ordering::Relaxed))
            .map_err(|error| error.to_string())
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
        self.rpc_with_timeout(method, args, timeout, None).map_err(RemoteStartError::into_message)
    }

    fn rpc_with_timeout<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        timeout: Duration,
        response_limit: Option<u64>,
    ) -> Result<T, RemoteStartError> {
        self.rpc(method, args, timeout, response_limit, RemoteStartError::Rejected)
    }

    fn rpc<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        timeout: Duration,
        response_limit: Option<u64>,
        connect_error: impl FnOnce(String) -> RemoteStartError,
    ) -> Result<T, RemoteStartError> {
        let body = serde_json::to_vec(&hisyocode_server::RpcRequest { id: "1".into(), method: method.into(), body: args })
            .map_err(|error| RemoteStartError::Rejected(error.to_string()))?;
        let authorization = if self.uses_signed_auth() {
            hisyocode_server::link_identity::authorization(&self.token, "POST", "/rpc", &body)
                .map_err(RemoteStartError::Rejected)?
        } else {
            format!("Bearer {}", self.token)
        };
        let (authority, mut stream) = self.connect(timeout).map_err(connect_error)?;
        write!(stream, "POST /rpc HTTP/1.1\r\nHost: {authority}\r\nAuthorization: {authorization}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            .and_then(|_| stream.write_all(&body)).map_err(|e| e.to_string())?;
        let payload = read_response(stream.as_mut(), response_limit).map_err(|error| {
            let rejected = matches!(error, HttpResponseError::Status(401 | 403));
            let message = error.message("接続先が要求を受け付けません");
            if rejected { RemoteStartError::Rejected(message) } else { RemoteStartError::Uncertain(message) }
        })?;
        let response: hisyocode_server::RpcResponse = serde_json::from_value(payload).map_err(|e| e.to_string())?;
        if response.id != "1" {
            return Err(RemoteStartError::Uncertain("応答を要求と照合できませんでした".into()));
        }
        if let Some(error) = response.error {
            return Err(RemoteStartError::Rejected(if error == "invalid request" { "要求が無効".into() } else { error }));
        }
        Ok(serde_json::from_value(response.body.unwrap_or(Value::Null)).map_err(|e| e.to_string())?)
    }

    fn supervisor_call(
        &self, call: hisyocode_core::agent::supervisor_rpc::SupervisorCall, timeout: Duration,
    ) -> Result<Value, hisyocode_core::agent::AgentError> {
        use hisyocode_core::agent::AgentError;
        let body = RemoteStartError::serialize(call).map_err(|error| AgentError::Rejected {
            message: error.into_message(),
        })?;
        let mut connect_failed = false;
        self.rpc(hisyocode_core::agent::supervisor_rpc::METHOD, body, timeout, None, |error| {
            connect_failed = true;
            RemoteStartError::Rejected(error)
        }).map_err(|error| match error {
            RemoteStartError::Rejected(message) if connect_failed => AgentError::SupervisorUnavailable { message },
            RemoteStartError::Rejected(message) => AgentError::Rejected { message },
            RemoteStartError::Uncertain(message) => AgentError::SupervisorOutcomeUnknown { message },
        })
    }

    fn desktop_background(home: &std::path::Path) -> Result<hisyocode_core::links::BackgroundEndpoint, String> {
        use hisyocode_core::{links, resident};
        let mut endpoint = links::background_endpoint_at(home)?;
        if endpoint.is_none() {
            static STARTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
            // Multiple windows can reach the same cold server together.
            let _starting = STARTING.lock().unwrap_or_else(|error| error.into_inner());
            endpoint = links::background_endpoint_at(home)?;
            if endpoint.is_none() {
                let program = crate::settings::find_server_bin().ok_or("hisyocode-server が見つかりません")?;
                resident::install_desktop(home, &program)?;
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while endpoint.is_none() && std::time::Instant::now() < deadline {
                    endpoint = links::background_endpoint_at(home)?;
                    if endpoint.is_none() {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
        endpoint.ok_or_else(|| "バックグラウンドサーバーに接続できませんでした".into())
    }

    pub(crate) fn mcp_call(id: &str, scope: hisyocode_server::mcp_auth::Scope, tool: &str, args: Value) -> Result<Value, String> {
        let remote = hisyocode_core::links::remotes()?.into_iter().find(|remote| remote.id == id)
            .ok_or("つないだ PC が見つかりません")?;
        // Choose a reachable route with a read-only probe before sending the tool call.
        let mut error = String::new();
        for route in remote.routes() {
            match Self::for_route(&route, &remote.token, !remote.routes.is_empty()).and_then(|agent| {
                agent.host_and_locations().map(|_| agent)
            }) {
                Ok(agent) => return agent.call_with_timeout("mcp.call", json!({"scope":scope,"tool":tool,"arguments":args}), Duration::from_secs(45)),
                Err(reason) => error = reason,
            }
        }
        Err(error)
    }

    /// つないだ PC の hisyocode のバージョンと、アプリ内で更新できるか。
    pub(crate) fn app_version(&self) -> Result<(String, bool, Option<String>), String> {
        let value: Value = self.call("app.version", json!({}))?;
        let version = value.get("version").and_then(Value::as_str).map(str::to_owned).ok_or("バージョンが届きません")?;
        let error = value.get("updateError").and_then(Value::as_str).map(str::to_owned);
        Ok((version, value.get("updatable").and_then(Value::as_bool).unwrap_or(false), error))
    }

    /// つないだ PC の更新を始める。更新があれば新しいバージョンを返す。
    pub(crate) fn app_update(&self) -> Result<Option<String>, String> {
        let value: Value = self.call_with_timeout("app.update", json!({}), Duration::from_secs(60))?;
        Ok(value.get("version").and_then(Value::as_str).map(str::to_owned))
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
        Self::new(origin, "").pair_on_route(code, name)
    }

    fn pair_on_route(&self, code: &str, name: &str) -> Result<String, String> {
        if code.contains(['\r', '\n']) || name.contains(['\r', '\n']) {
            return Err("接続用の URL を確認".into());
        }
        let (authority, mut stream) = self.connect(IO_TIMEOUT)?;
        write!(stream, "GET /pair HTTP/1.1\r\nHost: {authority}\r\nX-Hisyocode-Pairing-Code: {code}\r\nX-Hisyocode-Token-Scope: link\r\nX-Hisyocode-Link-Name: {name}\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
        let value = read_response(stream.as_mut(), None)
            .map_err(|error| error.message("リンクを発行できません（コードを確認）"))?;
        value
            .get("ticket")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or("リンクを発行できません".into())
    }
}

impl RemoteAgent {
    pub(super) fn steer_thread(&self, id: &ThreadId, parts: &[PromptPart]) -> Result<(), String> {
        self.send_remote_prompt(id, parts, &Default::default(), Some("steer"))
    }

    pub(super) fn resume_child_and_send(
        &self, id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        self.send_remote_prompt(id, parts, options, Some("resumeChild"))
    }

    fn send_remote_prompt(
        &self, id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
        mode: Option<&str>,
    ) -> Result<(), String> {
        let mut timeout = if mode == Some("resumeChild") { IMAGE_IO_TIMEOUT } else { IO_TIMEOUT };
        let mut encoded = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                PromptPart::Text(text) => encoded.push(json!({"type":"text","text":text})),
                PromptPart::LocalImage { path } => {
                    let name = path.file_name().ok_or("画像名を読めません")?;
                    let mut data = Vec::new();
                    std::fs::File::open(path)
                        .and_then(|file| file.take(MAX_REMOTE_IMAGE + 1).read_to_end(&mut data))
                        .map_err(|_| "画像を読めません")?;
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
        if let Some(mode) = mode {
            body[mode] = json!(true);
        }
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
}

impl AgentClient for RemoteAgent {
    fn providers(&self) -> Result<Vec<ProviderInfo>, String> {
        self.call("agent.providers", json!({}))
    }
    fn locations(&self) -> Result<Vec<Location>, String> {
        Ok(self.host_and_locations()?.1)
    }
    fn start(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, String> {
        self.start_with_timeout("agent.start", provider, params, IO_TIMEOUT, None).map_err(RemoteStartError::into_message)
    }
    fn delegate(
        &self,
        req: hisyocode_core::agent::delegate::DelegateRequest,
    ) -> Result<hisyocode_core::agent::delegate::Delegated, String> {
        self.delegate_child(req).map_err(RemoteStartError::into_delegation_error).map_err(|error| error.to_string())
    }
    fn send(&self, id: &ThreadId, text: &str) -> Result<(), String> {
        self.call::<Value>("agent.send", json!({"threadId":id.0,"text":text}))
            .map(|_| ())
    }
    fn send_prompt_with_options(
        &self, id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        self.send_remote_prompt(id, parts, options, None)
    }

    fn set_goal(&self, id: &ThreadId, objective: &str) -> Result<(), String> {
        self.call::<Value>("agent.setGoal", json!({"threadId":id.0,"objective":objective}))
            .map(|_| ())
    }
    fn pause_goal(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.pauseGoal", json!({"threadId":id.0})).map(|_| ())
    }
    fn resume_goal(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.resumeGoal", json!({"threadId":id.0})).map(|_| ())
    }
    fn clear_goal(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.clearGoal", json!({"threadId":id.0})).map(|_| ())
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

    fn wait_for_cache_compaction(&self, thread: &ThreadId, cursor: u64) -> Result<&'static str, String> {
        const POLL_INTERVAL: Duration = Duration::from_millis(300);
        let mut progress = CacheCompactionProgress::new(cursor);
        loop {
            let window = self.events_since(thread, progress.cursor)?;
            if window.truncated {
                return Err(CACHE_COMPACTION_HISTORY_CHANGED.into());
            }
            if let Some(outcome) = window.events.into_iter().find_map(|event| progress.observe(event)) {
                return outcome;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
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
    fn usage(&self) -> Result<Vec<(ProviderId, Option<String>, UsageState)>, String> {
        let rows: Vec<Value> = self.call("agent.usage", json!({}))?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    serde_json::from_value(row["provider"].clone()).map_err(|e| e.to_string())?,
                    serde_json::from_value(row["account"].clone()).map_err(|e| e.to_string())?,
                    serde_json::from_value(row["state"].clone()).map_err(|e| e.to_string())?,
                ))
            })
            .collect()
    }
    fn events_since(&self, id: &ThreadId, since: u64) -> Result<EventWindow, String> {
        let mut results = self.events_batch(&[AgentEventCursor {
            thread_id: id.clone(),
            since_seq: since,
        }])?;
        event_window(results.remove(id))
    }
}

pub(crate) enum RemoteState {
    Connected,
    Unreachable { backoff: Backoff, next_try_ms: u64 },
}

use hisyocode_core::threads::{ThreadPin, ThreadSidebarState};

#[derive(Debug, Clone)]
pub(super) enum SidebarChange {
    Pin(ThreadPin),
    Read { unread: bool, observed: Option<Marker> },
}

pub(crate) fn sidebar_threads(threads: &[ThreadInfo]) -> impl Iterator<Item = &ThreadInfo> {
    // The supervisor lists segments in creation order. Only the newest segment
    // represents the conversation in the sidebar, while RPCs still address each ID.
    let latest: HashMap<_, _> = threads.iter().filter_map(|info| {
        Some((&info.sidebar.as_ref()?.key, &info.thread_id))
    }).collect();
    threads.iter().filter(move |info| {
        info.sidebar.as_ref().is_none_or(|state| latest[&state.key] == &info.thread_id)
    })
}

pub(crate) struct RemotePanel {
    pub remote: Remote,
    route: Route,
    requested_route: Option<Route>,
    route_failures: usize,
    /// つながったまま、今の経路の代わりに試している経路。
    trying: Option<Route>,
    agent: RemoteAgent,
    pub panel: LivePanel,
    pub models: ModelCatalog,
    refresh_models: bool,
    sidebar_changes: Vec<(ThreadId, SidebarChange)>,
    last_sidebar_reads: HashMap<ThreadKey, (bool, Option<Marker>)>,
    sending_sidebar_changes: Vec<(ThreadId, SidebarChange)>,
    saved_pin_changes: Vec<(ThreadId, SidebarChange)>,
    pub state: RemoteState,
    /// 一覧に出る内容が変わると増える。
    pub(super) sidebar_revision: u64,
    pub(super) polls_finished: u64,
    pub(super) has_history: bool,
    displays: HashMap<ThreadId, Arc<RemoteThreadDisplay>>,
    // 履歴を読むのはバックグラウンドの RemotePoll だけ。
    history_worker: Arc<Mutex<RemoteHistoryWorker>>,
    pub(super) generation: u64,
    refreshing: bool,
    poll_revision: u64,
    child_queue_waiting: HashMap<ThreadId, u64>,
    port_forwards: Arc<Mutex<PortForwards>>,
    next_poll_ms: u64,
    pub(crate) app_version: Option<(String, bool)>,
    pub(crate) updating: Option<Instant>,
    pub(crate) update_error: Option<String>,
    next_version_ms: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct RemoteThread {
    remote_id: String,
    generation: u64,
    pub(super) thread: ThreadId,
}

type PortForwards = HashMap<(ThreadId, u16), PortForward>;

pub(super) struct RemotePortQuery {
    agent: RemoteAgent,
    thread: ThreadId,
    forwards: Arc<Mutex<PortForwards>>,
}

impl RemotePortQuery {
    pub(super) fn read(self) -> Result<BTreeMap<u16, String>, String> {
        let ports: BTreeSet<u16> = self.agent.call("agent.projectPorts", json!({"threadId": self.thread}))?;
        let mut forwards = self.forwards.lock().unwrap();
        forwards.retain(|(thread, port), _| thread != &self.thread || ports.contains(port));
        ports.into_iter().map(|port| {
            let key = (self.thread.clone(), port);
            let forward = match forwards.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(PortForward::start(self.agent.clone(), self.thread.clone(), port)?)
                }
            };
            Ok((port, format!("http://127.0.0.1:{}", forward.local_port)))
        }).collect()
    }
}

struct PortForward {
    local_port: u16,
    stop: Arc<AtomicBool>,
}

impl PortForward {
    fn start(agent: RemoteAgent, thread: ThreadId, port: u16) -> Result<Self, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|error| error.to_string())?;
        let local_port = listener.local_addr().map_err(|error| error.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        std::thread::spawn(move || {
            for browser in listener.incoming() {
                if stopping.load(Ordering::Relaxed) {
                    break;
                }
                let browser = match browser {
                    Ok(browser) => browser,
                    Err(error) => {
                        hisyocode_core::dlog::err("remote.dev_port.listen", &error.to_string());
                        break;
                    }
                };
                let (agent, thread, stopping) = (agent.clone(), thread.clone(), stopping.clone());
                std::thread::spawn(move || {
                    if let Err(error) = agent.forward_port(browser, &thread, port, &stopping) {
                        hisyocode_core::dlog::err("remote.dev_port.forward", &format!("thread={} port={port} {error}", thread.0));
                    }
                });
            }
        });
        Ok(Self { local_port, stop })
    }
}

impl Drop for PortForward {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the listener blocked in accept.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.local_port));
    }
}

struct RemoteHistory {
    cursor: u64,
    rebuild: bool,
    replay: EventReplay,
    title: Option<String>,
    approvals: BTreeMap<String, ApprovalRequest>,
    activity: Option<hisyocode_core::notify::Activity>,
}

#[derive(Default)]
struct RemoteHistoryWorker {
    threads: HashMap<ThreadId, RemoteHistory>,
    initialized: bool,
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
    turn_notices: Vec<crate::fill::TurnEvent>,
    threads: Vec<ThreadInfo>,
    changed: HashMap<ThreadId, RemoteThreadDisplay>,
    removed: Vec<ThreadId>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    resolved_exit_plans: Vec<ThreadId>,
}

impl RemoteHistoryWorker {
    fn cursor(&self, id: &ThreadId) -> u64 {
        self.threads.get(id).filter(|entry| !entry.rebuild).map_or(0, |entry| entry.cursor)
    }

    fn cursors(&mut self, threads: &[ThreadInfo], reconnect: bool) -> Vec<AgentEventCursor> {
        if reconnect {
            // Keep the last display until each replacement window arrives.
            for entry in self.threads.values_mut() {
                entry.rebuild = true;
            }
        }
        threads
            .iter()
            .map(|info| AgentEventCursor {
                thread_id: info.thread_id.clone(),
                since_seq: self.cursor(&info.thread_id),
            })
            .collect()
    }

    fn apply(
        &mut self,
        remote_id: &str,
        windows: Vec<(ThreadInfo, Result<EventWindow, String>)>,
    ) -> RemoteHistoryDiff {
        let _span = hisyocode_core::dlog::slow("remote.history");
        let mut diff = RemoteHistoryDiff {
            turn_notices: Vec::new(),
            threads: Vec::with_capacity(windows.len()),
            changed: HashMap::new(),
            removed: Vec::new(),
            pending: Vec::new(),
            resolved_exit_plans: Vec::new(),
        };
        let mut previous = std::mem::take(&mut self.threads);
        for (info, window) in windows {
            let id = &info.thread_id;
            let mut entry = previous.remove(id);
            match window {
                Ok(window) => {
                    let rebuild = window.truncated || entry.as_ref().is_none_or(|entry| entry.rebuild);
                    let _replay_span = rebuild.then(|| hisyocode_core::dlog::slow("remote.history.replay"));
                    let known = entry.is_some();
                    let previous_cursor = entry.as_ref().map_or(0, |entry| entry.cursor);
                    // A truncated window can contain the resolution without its approval request.
                    let mut previous_approvals = window.truncated.then(|| {
                        entry.as_mut().map(|entry| std::mem::take(&mut entry.approvals)).unwrap_or_default()
                    });
                    let entry = if rebuild {
                        entry.insert(RemoteHistory::new(&info))
                    } else {
                        entry.as_mut().unwrap()
                    };
                    let title_changed = info.prompt_title.as_ref().is_some_and(|title| {
                        entry.title.as_ref() != Some(title)
                    });
                    if rebuild || title_changed || !window.events.is_empty() {
                        let mut accepted_exit = false;
                        entry.append(&window.events, |event, accepted| {
                            // Initial and reconnect replays also include already handled resolutions.
                            if self.initialized && known && event.seq > previous_cursor {
                                if let Some(notice) = hisyocode_core::announce::TurnNotice::from_event(&event.event) {
                                    diff.turn_notices.push((
                                        ThreadKey(format!("@{remote_id}:{}", id.0)),
                                        (event.at_ms, event.seq),
                                        notice,
                                    ));
                                }
                            }
                            if self.initialized && event.seq > previous_cursor {
                                let accepted_before_truncation = previous_approvals.as_mut().is_some_and(|open| {
                                    crate::live::update_pending_approvals(open, &event.event)
                                });
                                accepted_exit |= accepted || accepted_before_truncation;
                            }
                        });
                        if accepted_exit {
                            diff.resolved_exit_plans.push(id.clone());
                        }
                        diff.changed.insert(id.clone(), entry.display(remote_id, &info));
                    }
                }
                Err(error) => {
                    hisyocode_core::dlog::kv("remote.history.read_failed", &[
                        ("remote", remote_id), ("thread", &id.0), ("error", &error),
                    ]);
                }
            }
            if let Some(entry) = entry {
                if info.pending_approvals_count > 0 {
                    diff.pending.extend(
                        entry.approvals.values().cloned().map(|request| (id.clone(), request)),
                    );
                }
                self.threads.insert(id.clone(), entry);
            }
            diff.threads.push(info);
        }
        self.initialized = true;
        diff.removed.extend(previous.into_keys());
        diff
    }
}

impl RemoteHistory {
    fn new(info: &ThreadInfo) -> Self {
        let id = &info.thread_id.0;
        let meta = ThreadMeta {
            side_session: false,
            account_profile: info.account_profile.clone(),
            thread_id: id.clone(),
            agent: info.provider.0.clone(),
            cwd: None,
            location: Some(info.location.clone()),
            title: info.prompt_title.clone(),
            native_session_id: None,
            model: None,
            parent: info.parent.as_ref().map(|parent| parent.0.clone()),
        };
        Self {
            cursor: 0,
            rebuild: false,
            replay: EventReplay::new(id, &meta),
            title: None,
            approvals: BTreeMap::new(),
            activity: None,
        }
    }

    fn append(&mut self, events: &[ThreadEvent], mut observe: impl FnMut(&ThreadEvent, bool)) {
        self.replay.append(events);
        for event in events {
            observe(event, crate::live::update_pending_approvals(&mut self.approvals, &event.event));
            if let Some(activity) = hisyocode_core::notify::Activity::from_event(event) {
                self.activity = Some(activity);
            }
        }
        if let Some(last) = events.last() {
            self.cursor = last.seq;
        }
    }

    fn display(&mut self, remote_id: &str, info: &ThreadInfo) -> RemoteThreadDisplay {
        let title = info.prompt_title.as_deref().or(self.title.as_deref());
        let mut session = self.replay.snapshot(title);
        if session.title.as_deref().is_none_or(|title| title.trim().is_empty()) {
            session.title = hisyocode_core::titles::suggest(&session);
        }
        session.id.0 = format!("@{remote_id}:{}", info.thread_id.0);
        session.location = Some(info.location.clone());
        session.parent = info.parent.as_ref().map(|parent| hisyocode_core::session::SessionId(parent.0.clone()));
        self.title.clone_from(&session.title);
        let latest_turn_id = self.replay.latest_turn_id().map(str::to_owned);
        let progress = session.turns.last().filter(|turn| turn.status.is_active())
            .map(TurnProgress::from_turn);
        let plan = crate::session_list::TranscriptPlan::prepare(&session, None);
        RemoteThreadDisplay {
            session: Arc::new(session),
            usage: Arc::new(self.replay.usage()),
            latest_turn_id,
            progress,
            plan,
            activity: self.activity,
        }
    }
}

pub(crate) struct RemotePoll {
    agent: RemoteAgent,
    route: Route,
    catalog: bool,
    version: bool,
    reconnect: bool,
    verify: bool,
    token: String,
    models: Option<(Option<u64>, bool)>,
    pub remote_id: String,
    pub generation: u64,
    history_worker: Arc<Mutex<RemoteHistoryWorker>>,
    sidebar_changes: Vec<(ThreadId, SidebarChange)>,
}

pub(crate) struct RemoteSnapshot {
    agent: Option<RemoteAgent>,
    app_version: Option<(String, bool, Option<String>)>,
    catalog: Option<(Vec<ProviderInfo>, Vec<Location>)>,
    models: Option<Result<Option<ModelCatalog>, String>>,
    history: RemoteHistoryDiff,
    usage: Option<Vec<(ProviderId, Option<String>, UsageState)>>,
}

pub(crate) struct RemotePollResult {
    pub snapshot: Result<RemoteSnapshot, String>,
    retry: Vec<(ThreadId, SidebarChange)>,
    saved_pin_changes: Vec<(ThreadId, SidebarChange)>,
    rejection: Option<String>,
}

impl RemoteAgent {
    fn change_sidebar(&self, thread: &ThreadId, change: SidebarChange) -> Result<(), RemoteStartError> {
        let (method, body) = match change {
            SidebarChange::Pin(pin) => ("agent.pinThread", json!({ "threadId": thread, "pin": pin })),
            SidebarChange::Read { unread, observed } => (
                "agent.setThreadRead", json!({ "threadId": thread, "unread": unread, "observed": observed }),
            ),
        };
        self.rpc::<Value>(method, body, IO_TIMEOUT, None, RemoteStartError::Uncertain).map(|_| ())
    }
}

impl RemotePoll {
    pub fn fetch(self) -> RemotePollResult {
        let remote_id = self.remote_id.clone();
        let kind = self.route.kind_label();
        let reconnect = self.reconnect;
        let started = Instant::now();
        let result = self.fetch_route();
        if reconnect || result.snapshot.is_err() {
            hisyocode_core::dlog::kv("remote.route", &[
                ("pc", &remote_id), ("kind", kind),
                ("result", if result.snapshot.is_ok() { "connected" } else { "failed" }),
                ("ms", &started.elapsed().as_millis().to_string()),
                ("error", result.snapshot.as_ref().err().map_or("", String::as_str)),
            ]);
        }
        result
    }

    fn fetch_route(mut self) -> RemotePollResult {
        if self.reconnect {
            match RemoteAgent::for_route(&self.route, &self.token, self.verify) {
                Ok(agent) => self.agent = agent,
                Err(error) => return RemotePollResult {
                    snapshot: Err(error),
                    retry: self.sidebar_changes,
                    rejection: None,
                    saved_pin_changes: Vec::new(),
                },
            }
        }
        // Stop at the first transport failure so subsequent edits retain their order.
        let mut changes = std::mem::take(&mut self.sidebar_changes).into_iter();
        let mut rejection = None;
        let mut saved_pin_changes = Vec::new();
        while let Some((thread, change)) = changes.next() {
            match self.agent.change_sidebar(&thread, change.clone()) {
                Ok(()) => {
                    if matches!(change, SidebarChange::Pin(_)) {
                        saved_pin_changes.push((thread, change));
                    }
                }
                Err(RemoteStartError::Rejected(error)) => {
                    hisyocode_core::dlog::err("remote.thread.sidebar", &error);
                    rejection = Some(error);
                }
                Err(RemoteStartError::Uncertain(error)) => {
                    hisyocode_core::dlog::err("remote.thread.sidebar", &error);
                    return RemotePollResult {
                        snapshot: Err(error),
                        retry: std::iter::once((thread, change)).chain(changes).collect(),
                        rejection,
                        saved_pin_changes,
                    };
                }
            }
        }
        RemotePollResult { snapshot: self.fetch_snapshot(), retry: Vec::new(), rejection, saved_pin_changes }
    }

    fn fetch_snapshot(self) -> Result<RemoteSnapshot, String> {
        let mut history = self.history_worker.lock().unwrap();
        let threads = self.agent.list()?;
        let catalog = if self.catalog {
            Some((self.agent.providers()?, self.agent.locations()?))
        } else {
            None
        };
        let cursors = history.cursors(&threads, self.reconnect);
        let mut results = if cursors.is_empty() {
            HashMap::new()
        } else {
            self.agent.events_batch(&cursors)?
        };
        let windows = threads
            .into_iter()
            .map(|info| {
                let window = event_window(results.remove(&info.thread_id));
                (info, window)
            })
            .collect();
        let models = self.models.map(|(after, refresh)| {
            self.agent.call("agent.models", json!({ "after": after, "refresh": refresh }))
        });
        let usage = self.agent.usage().ok();
        let app_version = self.version.then(|| self.agent.app_version().ok()).flatten();
        Ok(RemoteSnapshot {
            agent: self.reconnect.then_some(self.agent),
            app_version,
            catalog,
            models,
            history: history.apply(&self.remote_id, windows),
            usage,
        })
    }
}

fn event_window(result: Option<AgentEventsResult>) -> Result<EventWindow, String> {
    match result {
        Some(AgentEventsResult::Window(window)) => Ok(window),
        Some(AgentEventsResult::Error(error)) => Err(error),
        None => Err("履歴が届きません".into()),
    }
}

impl Drop for RemotePanel {
    fn drop(&mut self) {
        if let Some(tunnel) = &self.agent.tunnel {
            tunnel.close();
        }
    }
}

impl RemotePanel {
    pub fn new(remote: Remote) -> Self {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
        let route = remote.routes().remove(0);
        let agent = Self::disconnected_agent(&route, &remote);
        let panel = LivePanel::without_refresh(Box::new(agent.clone()));
        Self {
            remote,
            route,
            requested_route: None,
            route_failures: 0,
            trying: None,
            agent,
            panel,
            models: ModelCatalog { refreshing: true, ..ModelCatalog::default() },
            refresh_models: false,
            sidebar_changes: Vec::new(),
            last_sidebar_reads: HashMap::new(),
            sending_sidebar_changes: Vec::new(),
            saved_pin_changes: Vec::new(),
            state: RemoteState::Unreachable { backoff: Backoff::default(), next_try_ms: 0 },
            sidebar_revision: 0,
            polls_finished: 0,
            has_history: false,
            displays: HashMap::new(),
            history_worker: Arc::default(),
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            refreshing: false,
            poll_revision: 0,
            child_queue_waiting: HashMap::new(),
            port_forwards: Arc::default(),
            next_poll_ms: 0,
            app_version: None,
            updating: None,
            update_error: None,
            next_version_ms: 0,
        }
    }

    pub(super) fn sync_conversation(&mut self, source: &Self, thread: &ThreadId) {
        self.state = if source.connected() {
            RemoteState::Connected
        } else {
            RemoteState::Unreachable { backoff: Backoff::default(), next_try_ms: 0 }
        };
        self.panel.threads = source.panel.threads.iter().filter(|info| info.thread_id == *thread).cloned().collect();
        self.panel.pending = source.panel.pending.iter().filter(|(id, _)| id == thread).cloned().collect();
        self.displays.clear();
        if let Some(display) = source.displays.get(thread) {
            self.displays.insert(thread.clone(), display.clone());
        }
    }

    pub fn agent(&self) -> RemoteAgent {
        self.agent.clone()
    }

    fn disconnected_agent(route: &Route, remote: &Remote) -> RemoteAgent {
        let origin = match route {
            Route::Url { origin, .. } if remote.routes.is_empty() => origin.as_str(),
            _ => "",
        };
        let token = if remote.routes.is_empty() { remote.token.as_str() } else { "" };
        RemoteAgent::new(origin, token)
    }

    pub(super) fn replace_routes(&mut self, remote: Remote) {
        let routes = remote.routes();
        let requires_verification = self.remote.routes.is_empty() && !remote.routes.is_empty();
        self.remote = remote;
        self.route_failures = 0;
        let wanted = self.requested_route.as_ref().or(self.trying.as_ref()).unwrap_or(&self.route);
        if requires_verification {
            let route = routes.iter().find(|route| *route == wanted).unwrap_or(&routes[0]).clone();
            // Retire the legacy client now and discard any legacy connection returned by a running poll.
            self.port_forwards = Arc::default();
            self.requested_route = self.refreshing.then(|| route.clone());
            self.try_route(route, Backoff::default(), 0);
        } else if !routes.contains(wanted) {
            self.switch_route(routes[0].clone());
        }
    }

    pub(super) fn switch_route(&mut self, route: Route) {
        self.route_failures = 0;
        if self.refreshing {
            self.requested_route = Some(route);
        } else {
            self.try_route(route, Backoff::default(), 0);
        }
    }

    fn set_agent(&mut self, agent: RemoteAgent) {
        self.panel.set_remote_client(Arc::new(agent.clone()));
        self.agent = agent;
    }

    fn try_route(&mut self, route: Route, backoff: Backoff, next_try_ms: u64) {
        if self.route != route || self.agent.tunnel.is_some() {
            self.port_forwards = Arc::default();
        }
        if let Some(tunnel) = &self.agent.tunnel {
            tunnel.close();
        }
        self.set_agent(Self::disconnected_agent(&route, &self.remote));
        self.route = route;
        self.trying = None;
        self.state = RemoteState::Unreachable { backoff, next_try_ms };
        self.sidebar_revision += 1;
    }

    pub(super) fn connected_route(&self) -> Option<&Route> {
        self.connected().then(|| self.agent.route.as_ref().unwrap_or(&self.route))
    }

    pub(super) fn launch_route(&self) -> Option<&Route> {
        self.connected_route().or_else(|| self.remote.routes.is_empty().then_some(&self.route))
    }

    pub(super) fn uses_route(&self, route: &Route) -> bool {
        self.connected() && &self.route == route
    }

    pub(super) fn connection_summary(&self, lang: UiLanguage) -> String {
        let status = hisyocode_core::i18n::ui_label(lang, self.connection_label());
        match self.connected_route() {
            Some(route) => format!("{status} · {}", route.display(lang)),
            None => status.into(),
        }
    }

    pub(super) fn destination_label(&self, location: &Location, lang: UiLanguage) -> String {
        format!("{} · {}", self.location_label(location), self.connection_summary(lang))
    }

    pub(super) fn thread_source(&self, thread: &ThreadId) -> RemoteThread {
        RemoteThread {
            remote_id: self.remote.id.clone(), generation: self.generation, thread: thread.clone(),
        }
    }

    pub(super) fn owns(&self, source: &RemoteThread) -> bool {
        self.remote.id == source.remote_id && self.generation == source.generation
    }

    pub(super) fn project_ports(&self, source: &RemoteThread) -> RemotePortQuery {
        RemotePortQuery {
            agent: self.agent(), thread: source.thread.clone(), forwards: self.port_forwards.clone(),
        }
    }

    pub fn connected(&self) -> bool {
        matches!(self.state, RemoteState::Connected)
    }

    /// この PC より古いバージョンで動いているか。
    pub(crate) fn outdated(&self) -> bool {
        self.app_version.as_ref().is_some_and(|(version, updatable)| *updatable && hisyocode_core::release_update::is_older(version, hisyocode_core::version()))
    }

    pub(crate) fn is_updating(&self) -> bool {
        self.updating.is_some_and(|at| at.elapsed() < Duration::from_secs(180))
    }

    pub fn connection_label(&self) -> &'static str {
        if self.connected() {
            "接続中"
        } else {
            "再接続中"
        }
    }

    pub fn location_label(&self, location: &hisyocode_core::agent::location::Location) -> String {
        Self::location_label_for(&self.remote.name, location)
    }

    pub(super) fn location_label_for(name: &str, location: &hisyocode_core::agent::location::Location) -> String {
        use hisyocode_core::agent::location::Location;
        match location {
            Location::Native => name.to_owned(),
            Location::Wsl { distro } => format!("{name} · WSL {distro}"),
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

    #[cfg(test)]
    pub(crate) fn insert_test_session(&mut self, thread: ThreadId, session: Session) {
        let plan = crate::session_list::TranscriptPlan::prepare(&session, None);
        let progress = session.turns.last().filter(|turn| turn.status.is_active())
            .map(TurnProgress::from_turn);
        self.displays.insert(thread, Arc::new(RemoteThreadDisplay {
            session: Arc::new(session),
            usage: Arc::default(),
            latest_turn_id: None,
            progress,
            plan,
            activity: None,
        }));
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
        // ターンの失敗理由は、ライブ状態では汎用の失敗や Idle として届く。
        if matches!(history, RowStatus::Attention(AttentionReason::Failure | AttentionReason::UsageLimit | AttentionReason::Disconnected))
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

    pub(super) fn effective_pins(&self) -> Vec<ThreadKey> {
        let mut pins: Vec<_> = sidebar_threads(&self.panel.threads).filter_map(|info| {
            let state = info.sidebar.as_ref()?;
            Some((state.pin?, state.key.clone()))
        }).collect();
        pins.sort_unstable();
        let mut ordered: Vec<_> = pins.into_iter().map(|(_, key)| key).collect();
        for (id, change) in self.saved_pin_changes.iter().chain(&self.sending_sidebar_changes).chain(&self.sidebar_changes) {
            let (Some(state), SidebarChange::Pin(pin)) = (self.sidebar_state(id), change) else { continue };
            match pin {
                ThreadPin::Pin if !ordered.contains(&state.key) => ordered.push(state.key.clone()),
                ThreadPin::Pin => {}
                ThreadPin::Unpin => ordered.retain(|key| key != &state.key),
                ThreadPin::Relative { target, after } => {
                    hisyocode_core::sidebar_layout::move_relative(&mut ordered, &state.key, target, *after);
                }
            }
        }
        let rows: HashMap<_, _> = sidebar_threads(&self.panel.threads).filter_map(|info| {
            Some((&info.sidebar.as_ref()?.key, &info.thread_id))
        }).collect();
        ordered.iter().filter_map(|key| rows.get(key).map(|id| self.key(id))).collect()
    }

    pub(super) fn sidebar_state(&self, thread: &ThreadId) -> Option<&ThreadSidebarState> {
        self.panel.threads.iter().find(|info| &info.thread_id == thread)?.sidebar.as_ref()
    }

    pub(super) fn has_pending_sidebar_read(&self, state: &ThreadSidebarState) -> bool {
        self.sidebar_changes.iter().any(|(id, change)| {
            matches!(change, SidebarChange::Read { .. })
                && self.sidebar_state(id).is_some_and(|queued| queued.key == state.key)
        })
    }

    pub(super) fn last_sidebar_read(&self, thread: &ThreadId) -> Option<(bool, Option<Marker>)> {
        self.last_sidebar_reads.get(&self.sidebar_state(thread)?.key).copied()
    }

    pub(super) fn queue_sidebar_change(&mut self, thread: ThreadId, change: SidebarChange) {
        if let SidebarChange::Read { unread, observed } = &change {
            let request = (*unread, *observed);
            let sending = self.sending_sidebar_changes.iter().chain(&self.sidebar_changes).rev().find_map(|(id, queued)| match queued {
                SidebarChange::Read { unread, observed } if id == &thread => Some((*unread, *observed)),
                _ => None,
            });
            if sending == Some(request) {
                return;
            }
            if let Some(key) = self.sidebar_state(&thread).map(|state| state.key.clone()) {
                self.last_sidebar_reads.insert(key, request);
            }
        }
        self.sidebar_changes.push((thread, change));
        self.poll_soon();
    }

    pub(super) fn restore_sidebar_changes(&mut self, result: &mut RemotePollResult) -> Option<String> {
        if !result.retry.is_empty() {
            result.retry.append(&mut self.sidebar_changes);
            self.sidebar_changes = std::mem::take(&mut result.retry);
        }
        if result.snapshot.is_err() {
            self.saved_pin_changes.append(&mut result.saved_pin_changes);
        }
        result.rejection.take()
    }

    pub(super) fn poll_soon(&mut self) {
        self.next_poll_ms = 0;
    }

    pub(super) fn wait_for_child_queue_poll(&mut self, thread: ThreadId) {
        // A poll already in progress may have read the state before the send completed.
        self.child_queue_waiting.insert(thread, self.poll_revision);
        self.poll_soon();
    }

    pub(super) fn child_queue_waits_for_poll(&self, thread: &ThreadId) -> bool {
        self.child_queue_waiting.contains_key(thread)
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
        self.poll_revision += 1;
        self.next_poll_ms = now + 1_000;
        let reconnect = !self.connected() || self.trying.is_some();
        let catalog = self.panel.locations.is_empty() || reconnect;
        let version = catalog || self.is_updating() || now >= self.next_version_ms;
        if version {
            self.next_version_ms = now + 120_000;
        }
        let refresh = std::mem::take(&mut self.refresh_models);
        let sidebar_changes = std::mem::take(&mut self.sidebar_changes);
        self.sending_sidebar_changes.clone_from(&sidebar_changes);
        Some(RemotePoll {
            agent: self.agent(),
            route: self.trying.as_ref().unwrap_or(&self.route).clone(),
            catalog,
            version,
            reconnect,
            verify: !self.remote.routes.is_empty(),
            token: self.remote.token.clone(),
            models: (models_needed || refresh).then_some((
                (!catalog && self.models.revision != 0).then_some(self.models.revision),
                refresh,
            )),
            remote_id: self.remote.id.clone(),
            generation: self.generation,
            history_worker: self.history_worker.clone(),
            sidebar_changes,
        })
    }

    pub(super) fn take_turn_notices(snapshot: &mut RemoteSnapshot) -> Vec<crate::fill::TurnEvent> {
        std::mem::take(&mut snapshot.history.turn_notices)
    }

    pub(super) fn unread_activity(&self, snapshot: &RemoteSnapshot) -> Vec<(ThreadKey, Option<hisyocode_core::notify::Activity>, String)> {
        snapshot.history.changed.iter().map(|(id, display)| (
            self.key(id),
            display.activity,
            format!("{} · {}", self.remote.name, crate::session_list::display_title(&display.session)),
        )).collect()
    }

    fn route_after_failure(&mut self, routes: &[Route]) -> Route {
        self.route_failures += 1;
        let failed = self.trying.take().unwrap_or_else(|| self.route.clone());
        let next = routes.iter().position(|route| *route == failed)
            .map_or(0, |index| (index + 1) % routes.len());
        routes[next].clone()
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
        self.polls_finished += 1;
        self.refreshing = false;
        let mut changed = !self.connected() || !self.has_history || self.panel.last_error.is_some()
            || !self.sending_sidebar_changes.is_empty() || !self.saved_pin_changes.is_empty();
        self.sending_sidebar_changes.clear();
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(err) => {
                let mut backoff = match self.state {
                    RemoteState::Connected => Backoff::default(),
                    RemoteState::Unreachable { backoff, .. } => backoff,
                };
                let routes = self.remote.routes();
                let next = self.route_after_failure(&routes);
                // 別の経路がすべて失敗するまでは、つながっている表示のまま試す。
                if self.connected() && self.requested_route.is_none() && self.route_failures < routes.len() {
                    self.trying = Some(next);
                    self.next_poll_ms = now;
                    return true;
                }
                let next_try_ms = if self.route_failures >= routes.len() {
                    self.route_failures = 0;
                    let next_try_ms = now + backoff.delay_ms(0);
                    backoff.fail();
                    next_try_ms
                } else {
                    now
                };
                if let Some(route) = self.requested_route.take() {
                    self.try_route(route, Backoff::default(), 0);
                } else {
                    self.try_route(next, backoff, next_try_ms);
                }
                self.panel.last_error = Some(err);
                self.models.refreshing = false;
                for entry in &mut self.models.entries {
                    entry.state = hisyocode_core::model_catalog::ModelState::Unavailable;
                }
                self.models.revision = 0;
                return true;
            }
        };
        if let Some(route) = self.trying.take() {
            self.port_forwards = Arc::default();
            if let Some(tunnel) = &self.agent.tunnel {
                tunnel.close();
            }
            self.route = route;
            changed = true;
        }
        if let Some(agent) = snapshot.agent {
            self.set_agent(agent);
        }
        self.route_failures = 0;
        self.state = RemoteState::Connected;
        self.saved_pin_changes.clear();
        self.has_history = true;
        self.panel.last_error = None;
        match snapshot.models {
            Some(Ok(Some(models))) => {
                changed |= self.models != models;
                self.models = models;
            }
            Some(Err(error)) => {
                hisyocode_core::dlog::err("remote.models", &error);
                changed |= std::mem::take(&mut self.models.refreshing);
            }
            _ => {}
        }
        if let Some((providers, locations)) = snapshot.catalog {
            changed |= self.panel.providers != providers || self.panel.locations != locations;
            self.panel.providers = providers;
            self.panel.locations = locations;
        }
        if let Some(usage) = snapshot.usage {
            changed |= self.panel.usage != usage;
            self.panel.usage = usage;
        }
        if let Some((version, updatable, error)) = snapshot.app_version {
            if self.is_updating() {
                let unchanged = self.app_version.as_ref().is_some_and(|(old, _)| *old == version);
                if !unchanged || error.is_some() {
                    self.updating = None;
                    self.update_error = error;
                    changed = true;
                }
            }
            let version = Some((version, updatable));
            changed |= self.app_version != version;
            self.app_version = version;
        }
        if !snapshot.history.removed.is_empty() {
            self.port_forwards.lock().unwrap().retain(|(thread, _), _| !snapshot.history.removed.contains(thread));
        }
        changed |= !snapshot.history.removed.is_empty() || !snapshot.history.changed.is_empty()
            || self.panel.threads != snapshot.history.threads || self.panel.pending != snapshot.history.pending;
        for id in snapshot.history.removed {
            self.displays.remove(&id);
        }
        self.displays.extend(snapshot.history.changed.into_iter().map(|(id, display)| (id, Arc::new(display))));
        self.panel.threads = snapshot.history.threads;
        let waiting = self.child_queue_waiting.len();
        self.child_queue_waiting.retain(|_, revision| *revision >= self.poll_revision);
        changed |= self.child_queue_waiting.len() != waiting;
        self.panel.pending = snapshot.history.pending;
        self.panel.record_resolved_exit_plans(snapshot.history.resolved_exit_plans);
        self.panel.enable_notify(notify);
        self.panel.emit_notices(&format!("{}: ", self.remote.name));
        self.sidebar_revision += u64::from(changed);
        if let Some(route) = self.requested_route.take() {
            self.try_route(route, Backoff::default(), 0);
        }
        true
    }
}
