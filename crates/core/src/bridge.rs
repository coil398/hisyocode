use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

const PORT: u16 = 4747;
const MOBILE: &str = include_str!("../mobile.html");
const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const SESSION_COOKIE: &str = "hisyocode_session";

static ON: AtomicBool = AtomicBool::new(false);

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BridgeInfo {
    pub on: bool,
    pub port: u16,
    pub token: String,
    pub urls: Vec<String>,
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub via: String,
    #[serde(default)]
    pub missing: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub ips: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct FileCfg {
    #[serde(default)]
    on: bool,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    token: String,
}

fn default_port() -> u16 {
    PORT
}

fn cfg_path() -> PathBuf {
    let home = crate::sys::home_dir();
    PathBuf::from(home).join(".hisyocode/bridge.json")
}

fn load_file() -> FileCfg {
    let raw = fs::read_to_string(cfg_path()).unwrap_or_default();
    let mut c: FileCfg = serde_json::from_str(&raw).unwrap_or(FileCfg {
        on: false,
        port: PORT,
        token: String::new(),
    });
    if c.port == 0 {
        c.port = PORT;
    }
    if c.token.len() < 16 {
        c.token = new_token();
        let _ = save_file(&c);
    }
    c
}

fn save_file(c: &FileCfg) -> Result<(), String> {
    let path = cfg_path();
    let dir = path.parent().ok_or_else(|| "設定の保存先がありません".to_string())?;
    crate::events::ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(c).map_err(|e| e.to_string())?;
    crate::events::save_atomic(dir, &path, &bytes).map_err(|e| e.to_string())
}

fn new_token() -> String {
    if let Some(hex) = random_hex(24) {
        return hex;
    }
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    format!("{n:x}{:x}", std::process::id())
}

pub fn start() {
    let _ = std::thread::Builder::new()
        .name("hisyocode-bridge".into())
        .spawn(serve);
}

pub fn info() -> BridgeInfo {
    let c = load_file();
    ON.store(c.on, Ordering::Relaxed);
    let ts = tailscale_status();
    let lan = listen_ips();
    let urls = share_links(c.port, &c.token, &lan, ts.as_ref());
    let via = if ts.is_some() { "tailscale".into() } else { String::new() };
    let missing = if ts.is_none() { "tailscale".into() } else { String::new() };
    let remote = urls.first().cloned().unwrap_or_default();
    BridgeInfo {
        on: c.on,
        port: c.port,
        token: c.token,
        urls,
        remote,
        via,
        missing,
        name: crate::node::computer_name(),
        ips: lan,
    }
}

fn share_links(port: u16, token: &str, lan: &[String], ts: Option<&Ts>) -> Vec<String> {
    let mut urls = Vec::new();
    for ip in lan {
        urls.push(format!("http://{}:{}/#k={}", ip, port, token));
    }
    if let Some(ts) = ts {
        if !ts.dns.is_empty() {
            urls.push(format!("http://{}:{}/#k={}", ts.dns, port, token));
        }
        urls.push(format!("http://{}:{}/#k={}", ts.ip, port, token));
        if !ts.https.is_empty() {
            urls.push(format!("{}/#k={}", ts.https.trim_end_matches('/'), token));
        }
    }
    urls.dedup();
    urls
}

pub fn set_on(on: bool) -> Result<BridgeInfo, String> {
    let mut c = load_file();
    c.on = on;
    save_file(&c)?;
    ON.store(on, Ordering::Relaxed);
    if on {
        let _ = tailscale_serve(c.port);
    }
    Ok(info())
}

pub fn rotate() -> Result<BridgeInfo, String> {
    let mut c = load_file();
    c.token = new_token();
    save_file(&c)?;
    let mut gate = sessions().lock().unwrap_or_else(|err| err.into_inner());
    gate.sessions.clear();
    gate.tag = Some(token_tag(&c.token));
    drop(gate);
    Ok(info())
}

pub fn publish() -> Result<BridgeInfo, String> {
    let mut c = load_file();
    c.on = true;
    save_file(&c)?;
    ON.store(true, Ordering::Relaxed);
    tailscale_serve(c.port)?;
    Ok(info())
}

struct Ts {
    ip: String,
    dns: String,
    https: String,
}

pub fn listen_ips() -> Vec<String> {
    crate::sys::listen_ips()
}

pub fn tailscale_bin() -> Option<PathBuf> {
    for p in [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
    ] {
        let path = PathBuf::from(p);
        if p.contains('/') {
            if path.is_file() {
                return Some(path);
            }
        } else {
            let ok = crate::sys::cmd(p)
                .arg("version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Some(path);
            }
        }
    }
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("ProgramFiles")
        .map(|dir| PathBuf::from(dir).join("Tailscale/tailscale.exe"))
        .filter(|path| path.is_file())
    {
        return Some(path);
    }
    None
}

fn tailscale_status() -> Option<Ts> {
    let bin = tailscale_bin()?;
    let out = crate::sys::cmd(&bin)
        .args(["status", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let state = v.get("BackendState")?.as_str().unwrap_or("");
    if state != "Running" {
        return None;
    }
    let self_ = v.get("Self")?;
    let ip = self_
        .get("TailscaleIPs")?
        .as_array()?
        .iter()
        .filter_map(|x| x.as_str())
        .find(|s| s.contains('.'))
        .unwrap_or("")
        .to_string();
    if ip.is_empty() {
        return None;
    }
    let dns = self_
        .get("DNSName")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim_end_matches('.')
        .to_string();
    let https = if !dns.is_empty() {
        format!("https://{dns}")
    } else {
        String::new()
    };
    Some(Ts { ip, dns, https })
}

fn tailscale_serve(port: u16) -> Result<(), String> {
    let bin = tailscale_bin().ok_or_else(|| "Tailscale がありません".to_string())?;
    let target = format!("http://127.0.0.1:{port}");
    let st = crate::sys::cmd(&bin)
        .args(["serve", "--bg", &target])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .map_err(|e| e.to_string())?;
    if st.success() {
        return Ok(());
    }
    let _ = crate::sys::cmd(&bin)
        .args(["serve", "--bg", &port.to_string()])
        .status();
    Ok(())
}

fn serve() {
    let mut bound: Option<TcpListener> = None;
    for p in [PORT, 4748, 4749] {
        if let Ok(l) = TcpListener::bind(("0.0.0.0", p)) {
            let _ = l.set_nonblocking(false);
            let mut c = load_file();
            c.port = p;
            let _ = save_file(&c);
            bound = Some(l);
            break;
        }
    }
    let Ok(listener) = bound.ok_or(()) else {
        return;
    };
    let c = load_file();
    ON.store(c.on, Ordering::Relaxed);
    if c.on {
        let port = c.port;
        let _ = std::thread::Builder::new()
            .name("hisyocode-ts".into())
            .spawn(move || {
                let _ = tailscale_serve(port);
            });
    }
    for stream in listener.incoming().flatten() {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(8)));
        let _ = std::thread::Builder::new()
            .name("hisyocode-http".into())
            .spawn(move || handle(stream));
    }
}

fn handle(mut stream: TcpStream) {
    let peer_local = stream
        .peer_addr()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false);
    let req = match read_request(&mut stream) {
        ReadReq::Ok(req) => req,
        ReadReq::TooLarge => {
            reply(
                &mut stream,
                413,
                "application/json",
                br#"{"error":"body too large"}"#,
            );
            return;
        }
        ReadReq::Closed => return,
    };
    let raw = String::from_utf8_lossy(&req);
    let Some((head, body)) = raw.split_once("\r\n\r\n") else {
        return;
    };
    let mut lines = head.lines();
    let Some(first) = lines.next() else {
        return;
    };
    let mut it = first.split_whitespace();
    let method = it.next().unwrap_or("GET");
    let target = it.next().unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let mut id_q = String::new();
    for part in query.split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if k == "id" {
                id_q = url_decode(v);
            }
        }
    }
    // loopback は「公開」OFF でも常に通す(token は必須)。
    // コアをAPIとしてローカルのプログラム・デバッグから使えるようにするため。
    // LAN 側は従来どおり ON が要る
    if !ON.load(Ordering::Relaxed) && !peer_local {
        reply(&mut stream, 503, "application/json", br#"{"error":"off"}"#);
        return;
    }
    if method == "OPTIONS" {
        reply(&mut stream, 204, "text/plain", b"");
        return;
    }
    // A `k=` query is rejected before static routes so the token never lands in server logs.
    if query_has_k(query) {
        reply(
            &mut stream,
            400,
            "application/json",
            br#"{"error":"token in url"}"#,
        );
        return;
    }
    if path == "/" || path == "/m" || path == "/index.html" {
        reply(&mut stream, 200, "text/html; charset=utf-8", MOBILE.as_bytes());
        return;
    }
    if path == "/manifest.webmanifest" {
        let man = r##"{"name":"HISYOCODE","short_name":"HISYOCODE","display":"standalone","start_url":"/","background_color":"#0b0c0f","theme_color":"#0b0c0f"}"##;
        reply(&mut stream, 200, "application/manifest+json", man.as_bytes());
        return;
    }
    if let Some((status, err_body)) = check_csrf(method, path, head) {
        reply(&mut stream, status, "application/json", err_body);
        return;
    }
    let token = load_file().token;
    if method == "POST" && path == "/session" {
        let outcome = {
            let mut gate = sessions().lock().unwrap_or_else(|err| err.into_inner());
            begin_session(&mut gate, head, &token, SystemTime::now())
        };
        match outcome.status {
            200 => reply_headers(&mut stream, 200, "application/json", b"{}", outcome.set_cookie.as_deref()),
            401 => reply(&mut stream, 401, "application/json", br#"{"error":"token"}"#),
            _ => reply(&mut stream, 500, "application/json", br#"{"error":"session"}"#),
        }
        return;
    }
    let session_ok = {
        let mut gate = sessions().lock().unwrap_or_else(|err| err.into_inner());
        cookie_session_ok(&mut gate, head, &token, SystemTime::now())
    };
    match authorize(head, target, &token, session_ok) {
        Auth::Allow => {}
        Auth::TokenInUrl => {
            reply(
                &mut stream,
                400,
                "application/json",
                br#"{"error":"token in url"}"#,
            );
            return;
        }
        Auth::Unauthorized => {
            reply(&mut stream, 401, "application/json", br#"{"error":"token"}"#);
            return;
        }
    }
    match (method, path) {
        ("GET", "/api/fleet") => {
            let agents = crate::scan::last_list();
            let body = serde_json::to_vec(&agents).unwrap_or_else(|_| b"[]".to_vec());
            reply(&mut stream, 200, "application/json", &body);
        }
        ("GET", "/api/hello") => {
            let body = serde_json::to_vec(&crate::node::hello_local()).unwrap_or_else(|_| b"{}".to_vec());
            reply(&mut stream, 200, "application/json", &body);
        }
        ("GET", "/api/agent") => {
            let id = if id_q.is_empty() {
                json_str(body, "id").unwrap_or_default()
            } else {
                id_q
            };
            let agent = crate::scan::detail(&id);
            let body = serde_json::to_vec(&agent).unwrap_or_else(|_| b"null".to_vec());
            reply(&mut stream, 200, "application/json", &body);
        }
        ("POST", "/api/send") => {
            let mut req = send_from(body);
            let mut host = String::new();
            // MCP と同じく fleet の複合 id でも送れるようにする
            if req.runtime.is_empty() || req.session_id.is_empty() {
                let id = json_str(body, "id").unwrap_or_default();
                match crate::scan::detail(&id) {
                    Some(s) => {
                        host = s.host_url.clone();
                        if req.runtime.is_empty() {
                            req.runtime = s.runtime;
                        }
                        if req.session_id.is_empty() {
                            req.session_id = s.session_id;
                        }
                        if req.cwd.is_empty() {
                            req.cwd = s.cwd;
                        }
                    }
                    None if !id.is_empty() => {
                        json_result(&mut stream, Err(format!("エージェント {id} はありません")));
                        return;
                    }
                    None => {}
                }
            }
            if req.runtime.is_empty() || req.session_id.is_empty() {
                json_result(&mut stream, Err("runtime と sessionId、または id が必要です".into()));
                return;
            }
            let out = if host.is_empty() {
                crate::send::send(req)
            } else {
                crate::node::proxy_send(&host, req)
            };
            json_result(&mut stream, out);
        }
        ("POST", "/api/halt") => {
            let mut runtime = json_str(body, "runtime").unwrap_or_default();
            let mut session_id = json_str(body, "sessionId").unwrap_or_default();
            let mut cwd = json_str(body, "cwd").unwrap_or_default();
            let mut action = json_str(body, "action").unwrap_or_default();
            let mut host = String::new();
            if runtime.is_empty() || session_id.is_empty() {
                let id = json_str(body, "id").unwrap_or_default();
                match crate::scan::detail(&id) {
                    Some(s) => {
                        host = s.host_url.clone();
                        runtime = s.runtime;
                        session_id = s.session_id;
                        cwd = s.cwd;
                    }
                    None => {
                        json_result(&mut stream, Err(format!("エージェント {id} はありません")));
                        return;
                    }
                }
            }
            if action.is_empty() {
                action = "stop".into();
            }
            let out = if host.is_empty() {
                crate::extra::halt(runtime, session_id, cwd, action)
            } else {
                crate::node::proxy_halt(&host, &runtime, &session_id, &cwd, &action)
            };
            json_result(&mut stream, out);
        }
        ("POST", "/api/permit") => {
            let mut req = permit_from(body);
            let mut host = String::new();
            if req.runtime.is_empty() || req.session_id.is_empty() {
                let id = json_str(body, "id").unwrap_or_default();
                match crate::scan::detail(&id) {
                    Some(s) => {
                        host = s.host_url.clone();
                        // ローカルで承認待ちが無いのに TTY へキーを打たない(MCPと同じガード)
                        if host.is_empty()
                            && s.permit.kind.is_empty()
                            && s.permit.call_id.is_empty()
                        {
                            json_result(&mut stream, Err("承認の要求がありません".into()));
                            return;
                        }
                        req.runtime = s.runtime;
                        req.session_id = s.session_id;
                        req.cwd = s.cwd;
                        if req.call_id.is_empty() {
                            req.call_id = s.permit.call_id;
                        }
                    }
                    None => {
                        json_result(&mut stream, Err(format!("エージェント {id} はありません")));
                        return;
                    }
                }
            }
            let out = if host.is_empty() {
                crate::permit::decide(req)
            } else {
                crate::node::proxy_permit(&host, req)
            };
            json_result(&mut stream, out);
        }
        ("POST", "/api/cancel") => {
            let qid = json_str(body, "id").unwrap_or_default();
            if qid.is_empty() {
                json_result(&mut stream, Err("id が必要です".into()));
            } else if !crate::send::list().iter().any(|p| p.id == qid) {
                json_result(&mut stream, Err(format!("キューに {qid} はありません")));
            } else {
                match crate::send::cancel(&qid) {
                    Ok(q) => {
                        let body = serde_json::to_vec(&serde_json::json!({ "queued": q }))
                            .unwrap_or_else(|_| b"{}".to_vec());
                        reply(&mut stream, 200, "application/json", &body);
                    }
                    Err(e) => json_result(&mut stream, Err(e)),
                }
            }
        }
        ("POST", "/api/inbox") => {
            let name = json_str(body, "name").unwrap_or_else(|| "img.png".into());
            let b64 = json_str(body, "b64").unwrap_or_default();
            match crate::extra::inbox_image(name, b64) {
                Ok(p) => {
                    let body = format!(r#"{{"ok":true,"text":{}}}"#, json_escape(&p));
                    reply(&mut stream, 200, "application/json", body.as_bytes());
                }
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_escape(&e));
                    reply(&mut stream, 400, "application/json", body.as_bytes());
                }
            }
        }
        ("POST", "/api/secretary") => {
            let text = json_str(body, "text").unwrap_or_default();
            let fleet = json_str(body, "fleet").unwrap_or_default();
            let voice = json_bool(body, "voice");
            let out = crate::secretary::ask(text, fleet, voice, vec![]).map(|o| o.text);
            json_result(&mut stream, out);
        }
        ("GET", "/api/secretary") => {
            let st = crate::secretary::state();
            match st {
                Ok(v) => {
                    let body = serde_json::to_vec(&v).unwrap_or_else(|_| b"{}".to_vec());
                    reply(&mut stream, 200, "application/json", &body);
                }
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_escape(&e));
                    reply(&mut stream, 500, "application/json", body.as_bytes());
                }
            }
        }
        _ => reply(&mut stream, 404, "application/json", br#"{"error":"no"}"#),
    }
}

const MAX_REQ_BYTES: usize = 1024 * 1024;

enum ReadReq {
    Ok(Vec<u8>),
    TooLarge,
    Closed,
}

// ヘッダと Content-Length 分のボディを読み切る。1 回の read で来るとは限らない
fn read_request(stream: &mut TcpStream) -> ReadReq {
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut chunk = [0u8; 8192];
    let mut expected_len: Option<usize> = None;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return ReadReq::Closed,
            Ok(m) => {
                buf.extend_from_slice(&chunk[..m]);
                if expected_len.is_none() {
                    if let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let cl = match content_length(&buf[..head_end]) {
                            Ok(len) => len,
                            Err(err) => return err,
                        };
                        if cl > MAX_REQ_BYTES {
                            return ReadReq::TooLarge;
                        }
                        expected_len = Some(head_end + 4 + cl);
                    } else if buf.len() > 64 * 1024 {
                        return ReadReq::TooLarge;
                    }
                }
                if let Some(want) = expected_len {
                    if buf.len() > want.max(MAX_REQ_BYTES + 64 * 1024) {
                        return ReadReq::TooLarge;
                    }
                    if buf.len() >= want {
                        buf.truncate(want);
                        return ReadReq::Ok(buf);
                    }
                }
            }
        }
    }
}

fn content_length(head: &[u8]) -> Result<usize, ReadReq> {
    let head = String::from_utf8_lossy(head);
    let mut found: Option<usize> = None;
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                let parsed = v.trim().parse::<usize>().map_err(|_| ReadReq::Closed)?;
                if found.is_some() {
                    return Err(ReadReq::Closed);
                }
                found = Some(parsed);
            }
        }
    }
    Ok(found.unwrap_or(0))
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name) {
                return Some(v.trim());
            }
        }
    }
    None
}

fn origin_authority(origin: &str) -> Option<&str> {
    let (_, rest) = origin.trim().split_once("://")?;
    let auth = rest.split(['/', '?', '#']).next()?;
    if auth.is_empty() { None } else { Some(auth) }
}

fn check_csrf(method: &str, path: &str, head: &str) -> Option<(u16, &'static [u8])> {
    if method != "POST" {
        return None;
    }
    if let Some(origin) = header_value(head, "origin") {
        let Some(origin_auth) = origin_authority(origin) else {
            return Some((403, br#"{"error":"origin"}"#));
        };
        let Some(host) = header_value(head, "host") else {
            return Some((403, br#"{"error":"origin"}"#));
        };
        if !origin_auth.eq_ignore_ascii_case(host) {
            return Some((403, br#"{"error":"origin"}"#));
        }
    }
    if path.starts_with("/api/") {
        let ct = header_value(head, "content-type").unwrap_or("");
        let media = ct.split(';').next().unwrap_or("").trim();
        if !media.eq_ignore_ascii_case("application/json") {
            return Some((415, br#"{"error":"content-type"}"#));
        }
    }
    None
}

fn send_from(body: &str) -> crate::send::SendReq {
    crate::send::SendReq {
        runtime: json_str(body, "runtime").unwrap_or_default(),
        session_id: json_str(body, "sessionId").unwrap_or_default(),
        cwd: json_str(body, "cwd").unwrap_or_default(),
        text: json_str(body, "text").unwrap_or_default(),
        mode: json_str(body, "mode").unwrap_or_default(),
        client_id: json_str(body, "clientId").unwrap_or_default(),
    }
}

fn permit_from(body: &str) -> crate::permit::DecideReq {
    crate::permit::DecideReq {
        runtime: json_str(body, "runtime").unwrap_or_default(),
        session_id: json_str(body, "sessionId").unwrap_or_default(),
        cwd: json_str(body, "cwd").unwrap_or_default(),
        action: json_str(body, "action").unwrap_or_default(),
        call_id: json_str(body, "callId").unwrap_or_default(),
    }
}

fn json_result(stream: &mut TcpStream, out: Result<String, String>) {
    match out {
        Ok(s) => {
            let body = format!(r#"{{"ok":true,"text":{}}}"#, json_escape(&s));
            reply(stream, 200, "application/json", body.as_bytes());
        }
        Err(e) => {
            let body = format!(r#"{{"error":{}}}"#, json_escape(&e));
            reply(stream, 400, "application/json", body.as_bytes());
        }
    }
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    v.get(key)?.as_str().map(|s| s.to_string())
}

fn json_bool(body: &str, key: &str) -> bool {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::json!({}));
    match v.get(key) {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s == "true" || s == "1",
        _ => false,
    }
}

fn json_escape(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Auth {
    Allow,
    Unauthorized,
    TokenInUrl,
}

/// Decide auth from the request line and headers only.
/// The JSON body is never consulted. A `k=` query is rejected even if a
/// valid Bearer header or session cookie is also present.
/// `session_ok` is the cookie lookup. The header `X-Forwarded-Proto` is not an auth input.
fn authorize(head: &str, target: &str, token: &str, session_ok: bool) -> Auth {
    let query = match target.split_once('?') {
        Some((_, q)) => q,
        None => "",
    };
    if query_has_k(query) {
        return Auth::TokenInUrl;
    }
    let presented = bearer_from_head(head);
    if token_eq(presented.as_bytes(), token.as_bytes()) || session_ok {
        Auth::Allow
    } else {
        Auth::Unauthorized
    }
}

#[derive(Default)]
struct SessionGate {
    /// Fingerprint of the bridge token these sessions belong to. Not the token.
    tag: Option<u128>,
    sessions: HashMap<String, SystemTime>,
}

struct SessionReply {
    status: u16,
    set_cookie: Option<String>,
}

fn sessions() -> &'static Mutex<SessionGate> {
    static GATE: OnceLock<Mutex<SessionGate>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(SessionGate::default()))
}

fn begin_session(gate: &mut SessionGate, head: &str, token: &str, now: SystemTime) -> SessionReply {
    let secure = forwarded_https(head);
    match open_session(gate, &bearer_from_head(head), token, secure, now) {
        SessionOutcome::Issued(cookie) => SessionReply {
            status: 200,
            set_cookie: Some(cookie),
        },
        SessionOutcome::Unauthorized => SessionReply {
            status: 401,
            set_cookie: None,
        },
        SessionOutcome::Unavailable => SessionReply {
            status: 500,
            set_cookie: None,
        },
    }
}

enum SessionOutcome {
    Issued(String),
    Unauthorized,
    Unavailable,
}

fn open_session(
    gate: &mut SessionGate,
    bearer: &str,
    token: &str,
    secure: bool,
    now: SystemTime,
) -> SessionOutcome {
    const MAX_SESSIONS: usize = 64;
    if token.len() < 16 || !token_eq(bearer.as_bytes(), token.as_bytes()) {
        return SessionOutcome::Unauthorized;
    }
    sync_tag(gate, token);
    gate.sessions.retain(|_, exp| *exp > now);
    while gate.sessions.len() >= MAX_SESSIONS {
        let Some(oldest) = gate
            .sessions
            .iter()
            .min_by_key(|(_, exp)| **exp)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        gate.sessions.remove(&oldest);
    }
    let Some(id) = random_id() else {
        return SessionOutcome::Unavailable;
    };
    if id == token {
        return SessionOutcome::Unavailable;
    }
    let exp = now.checked_add(SESSION_TTL).unwrap_or(now);
    gate.sessions.insert(id.clone(), exp);
    SessionOutcome::Issued(session_cookie(&id, secure))
}

fn cookie_session_ok(gate: &mut SessionGate, head: &str, token: &str, now: SystemTime) -> bool {
    let Some(id) = cookie_value(head, SESSION_COOKIE) else {
        return false;
    };
    session_allows(gate, &id, token, now)
}

fn session_allows(gate: &mut SessionGate, id: &str, token: &str, now: SystemTime) -> bool {
    sync_tag(gate, token);
    let Some(exp) = gate.sessions.get(id).copied() else {
        return false;
    };
    if now >= exp {
        gate.sessions.remove(id);
        return false;
    }
    true
}

fn sync_tag(gate: &mut SessionGate, token: &str) {
    let tag = token_tag(token);
    if gate.tag != Some(tag) {
        gate.sessions.clear();
        gate.tag = Some(tag);
    }
}

fn token_tag(token: &str) -> u128 {
    let mut hash = 0x6c62272e07bb0142u128;
    for byte in token.as_bytes() {
        hash ^= *byte as u128;
        hash = hash.wrapping_mul(0x100000001b3).rotate_left(5);
    }
    hash ^ (token.len() as u128)
}

/// The bridge socket is plain HTTP. `X-Forwarded-Proto` sets only the cookie Secure flag.
fn forwarded_https(head: &str) -> bool {
    for line in head.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("x-forwarded-proto") {
            let first = value.split(',').next().unwrap_or("").trim();
            return first.eq_ignore_ascii_case("https");
        }
    }
    false
}

fn cookie_value(head: &str, name: &str) -> Option<String> {
    for line in head.lines().skip(1) {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("cookie") {
            continue;
        }
        for part in value.split(';') {
            let Some((n, val)) = part.trim().split_once('=') else {
                continue;
            };
            if n.trim() == name {
                let val = val.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn session_cookie(id: &str, secure: bool) -> String {
    let max_age = SESSION_TTL.as_secs();
    let mut line = format!("{SESSION_COOKIE}={id}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}");
    if secure {
        line.push_str("; Secure");
    }
    line
}

fn random_hex(len: usize) -> Option<String> {
    let mut bytes = vec![0u8; len];
    read_entropy(&mut bytes)?;
    let mut out = String::with_capacity(bytes.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Some(out)
}

fn random_id() -> Option<String> {
    random_hex(16)
}

pub(crate) fn read_entropy(buf: &mut [u8]) -> Option<()> {
    #[cfg(unix)]
    {
        let mut file = std::fs::File::open("/dev/urandom").ok()?;
        file.read_exact(buf).ok()?;
        return Some(());
    }
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        extern "system" {
            fn SystemFunction036(random_buffer: *mut u8, random_buffer_length: u32) -> u8;
        }
        // SAFETY: `buf` is a valid mutable slice and its length fits in `u32` (callers pass 16 bytes).
        let ok = unsafe { SystemFunction036(buf.as_mut_ptr(), buf.len() as u32) };
        return if ok == 0 { None } else { Some(()) };
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = buf;
        None
    }
}

fn query_has_k(query: &str) -> bool {
    query.split('&').any(|part| {
        let key = part.split_once('=').map(|(k, _)| k).unwrap_or(part);
        key == "k"
    })
}

fn bearer_from_head(head: &str) -> String {
    for line in head.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("authorization") {
            continue;
        }
        let v = v.trim();
        return v
            .strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
            .unwrap_or(v)
            .to_string();
    }
    String::new()
}

fn token_eq(presented: &[u8], expected: &[u8]) -> bool {
    let n = expected.len();
    let mut padded = vec![0u8; n];
    let copy = presented.len().min(n);
    if copy > 0 {
        padded[..copy].copy_from_slice(&presented[..copy]);
    }
    let body_ok = padded.as_slice().ct_eq(expected);
    let len_ok = subtle::Choice::from(u8::from(presented.len() == n));
    bool::from(body_ok & len_ok)
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let h = |c: u8| match c {
                    b'0'..=b'9' => Some(c - b'0'),
                    b'a'..=b'f' => Some(c - b'a' + 10),
                    b'A'..=b'F' => Some(c - b'A' + 10),
                    _ => None,
                };
                if let (Some(a), Some(c)) = (h(b[i + 1]), h(b[i + 2])) {
                    out.push((a << 4) | c);
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reply(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) {
    reply_headers(stream, code, ctype, body, None);
}

fn reply_headers(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8], set_cookie: Option<&str>) {
    let reason = match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        503 => "Off",
        _ => "Error",
    };
    let cookie = match set_cookie {
        Some(value) if !value.is_empty() && !value.bytes().any(|b| b == b'\r' || b == b'\n') => {
            format!("Set-Cookie: {value}\r\n")
        }
        _ => String::new(),
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{cookie}Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
}

#[cfg(test)]
mod tests {
    use super::{authorize, share_links, Auth, Ts};

    const TOKEN: &str = "fixed-bridge-token";
    const OTHER: &str = "other-bridge-token";

    fn head_with_bearer(value: &str) -> String {
        format!("GET /api/fleet HTTP/1.1\r\nAuthorization: Bearer {value}\r\n\r\n")
    }

    fn head_plain() -> String {
        "GET /api/fleet HTTP/1.1\r\n\r\n".into()
    }

    #[test]
    fn bearer_with_the_right_token_is_allowed() {
        assert_eq!(authorize(&head_with_bearer(TOKEN), "/api/fleet", TOKEN, false), Auth::Allow);
    }

    #[test]
    fn missing_or_wrong_header_is_unauthorized() {
        assert_eq!(authorize(&head_plain(), "/api/fleet", TOKEN, false), Auth::Unauthorized);
        assert_eq!(
            authorize(&head_with_bearer(OTHER), "/api/fleet", TOKEN, false),
            Auth::Unauthorized
        );
        // A JSON body field is not an argument to authorize; no header still fails.
        assert_eq!(
            authorize(&head_plain(), "/api/send", TOKEN, false),
            Auth::Unauthorized
        );
    }

    #[test]
    fn query_k_is_rejected_even_with_the_right_token() {
        assert_eq!(
            authorize(&head_plain(), &format!("/api/fleet?k={TOKEN}"), TOKEN, false),
            Auth::TokenInUrl
        );
        assert_eq!(
            authorize(
                &head_with_bearer(TOKEN),
                &format!("/api/fleet?k={TOKEN}"),
                TOKEN,
                true
            ),
            Auth::TokenInUrl
        );
        assert_eq!(
            authorize(&head_plain(), "/api/fleet?id=s&k=", TOKEN, false),
            Auth::TokenInUrl
        );
    }

    #[test]
    fn share_links_use_fragment() {
        let ts = Ts {
            ip: "100.64.0.2".into(),
            dns: "box.example.ts.net".into(),
            https: "https://box.example.ts.net".into(),
        };
        let urls = share_links(4747, TOKEN, &["192.168.0.10".into()], Some(&ts));
        assert!(!urls.is_empty());
        for url in &urls {
            if url.contains("?k=") || !url.contains("#k=") {
                panic!("share url must use #k= and never ?k=");
            }
        }
        assert!(urls.iter().any(|u| u.starts_with("http://192.168.0.10:4747/#k=")));
        assert!(urls.iter().any(|u| u.starts_with("http://box.example.ts.net:4747/#k=")));
        assert!(urls.iter().any(|u| u.starts_with("https://box.example.ts.net/#k=")));
    }

    fn now() -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)
    }

    fn cookie_id(set_cookie: &str) -> String {
        set_cookie
            .split(';')
            .next()
            .unwrap_or("")
            .split_once('=')
            .map(|(_, value)| value.to_string())
            .unwrap_or_default()
    }

    #[test]
    fn session_cookie_is_httponly_and_lax() {
        let mut gate = super::SessionGate::default();
        let head = format!("POST /session HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\n\r\n");
        let reply = super::begin_session(&mut gate, &head, TOKEN, now());
        assert_eq!(reply.status, 200);
        let cookie = reply.set_cookie.expect("cookie");
        assert!(cookie.starts_with("hisyocode_session="), "{cookie}");
        assert!(cookie.contains("HttpOnly"), "{cookie}");
        assert!(cookie.contains("SameSite=Lax"), "{cookie}");
        assert!(cookie.contains("Path=/"), "{cookie}");
        assert!(!cookie.contains("Secure"), "{cookie}");
        assert!(!cookie.contains(TOKEN), "{cookie}");
        let id = cookie_id(&cookie);
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn session_cookie_is_secure_only_for_forwarded_https() {
        let mut gate = super::SessionGate::default();
        let https = format!(
            "POST /session HTTP/1.1\r\nX-Forwarded-Proto: https\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
        );
        let secure = super::begin_session(&mut gate, &https, TOKEN, now()).set_cookie.expect("cookie");
        assert!(secure.contains("Secure"), "{secure}");
        let plain = format!("POST /session HTTP/1.1\r\nX-Forwarded-Proto: http\r\nAuthorization: Bearer {TOKEN}\r\n\r\n");
        let open = super::begin_session(&mut gate, &plain, TOKEN, now()).set_cookie.expect("cookie");
        assert!(!open.contains("Secure"), "{open}");
        let missing = format!("POST /session HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\n\r\n");
        let none = super::begin_session(&mut gate, &missing, TOKEN, now()).set_cookie.expect("cookie");
        assert!(!none.contains("Secure"), "{none}");
    }

    #[test]
    fn session_cookie_is_accepted_for_api_calls() {
        let mut gate = super::SessionGate::default();
        let at = now();
        let head = format!("POST /session HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\n\r\n");
        let reply = super::begin_session(&mut gate, &head, TOKEN, at);
        let id = cookie_id(&reply.set_cookie.expect("cookie"));
        let api = format!("GET /api/fleet HTTP/1.1\r\nCookie: hisyocode_session={id}\r\n\r\n");
        assert!(super::cookie_session_ok(&mut gate, &api, TOKEN, at));
        assert_eq!(authorize(&api, "/api/fleet", TOKEN, true), Auth::Allow);
        assert_eq!(
            authorize(&head_plain(), "/api/fleet", TOKEN, false),
            Auth::Unauthorized
        );
        let later = at + super::SESSION_TTL;
        assert!(!super::session_allows(&mut gate, &id, TOKEN, later));
    }

    #[test]
    fn bad_session_token_is_401_without_a_cookie() {
        let mut gate = super::SessionGate::default();
        let head = "POST /session HTTP/1.1\r\nAuthorization: Bearer nope\r\nX-Forwarded-Proto: https\r\n\r\n";
        let reply = super::begin_session(&mut gate, head, TOKEN, now());
        assert_eq!(reply.status, 401);
        assert!(reply.set_cookie.is_none());
        assert!(gate.sessions.is_empty());
        let rotated = super::begin_session(
            &mut gate,
            &format!("POST /session HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"),
            TOKEN,
            now(),
        );
        let id = cookie_id(&rotated.set_cookie.expect("cookie"));
        assert!(!super::session_allows(&mut gate, &id, OTHER, now()));
        assert!(gate.sessions.is_empty());
    }

    #[test]
    fn check_csrf_blocks_cross_origin_and_non_json_api() {
        let cross_session =
            "POST /session HTTP/1.1\r\nHost: 127.0.0.1:8480\r\nOrigin: https://evil.example\r\n";
        assert!(matches!(
            super::check_csrf("POST", "/session", cross_session),
            Some((403, _))
        ));
        let cross_api = "POST /api/send HTTP/1.1\r\nHost: 127.0.0.1:8480\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\n";
        assert!(matches!(
            super::check_csrf("POST", "/api/send", cross_api),
            Some((403, _))
        ));
        let same_session =
            "POST /session HTTP/1.1\r\nHost: 127.0.0.1:8480\r\nOrigin: http://127.0.0.1:8480\r\n";
        assert_eq!(super::check_csrf("POST", "/session", same_session), None);
        let bad_ct = "POST /api/send HTTP/1.1\r\nHost: 127.0.0.1:8480\r\nOrigin: http://127.0.0.1:8480\r\nContent-Type: text/plain\r\n";
        assert!(matches!(
            super::check_csrf("POST", "/api/send", bad_ct),
            Some((415, _))
        ));
        let ok_ct = "POST /api/send HTTP/1.1\r\nHost: 127.0.0.1:8480\r\nOrigin: http://127.0.0.1:8480\r\nContent-Type: application/json; charset=utf-8\r\n";
        assert_eq!(super::check_csrf("POST", "/api/send", ok_ct), None);
    }

    #[test]
    fn open_session_evicts_oldest_over_cap() {
        let mut gate = super::SessionGate::default();
        let base = now();
        let mut first_id = String::new();
        let mut last_id = String::new();
        for i in 0..65u64 {
            let outcome = super::open_session(
                &mut gate,
                TOKEN,
                TOKEN,
                false,
                base + std::time::Duration::from_secs(i),
            );
            let super::SessionOutcome::Issued(cookie) = outcome else {
                panic!("unexpected outcome at {i}");
            };
            let id = cookie_id(&cookie);
            if i == 0 {
                first_id = id.clone();
            }
            if i == 64 {
                last_id = id;
            }
        }
        assert_eq!(gate.sessions.len(), 64);
        assert!(!gate.sessions.contains_key(&first_id));
        assert!(gate.sessions.contains_key(&last_id));
    }

    #[test]
    fn new_token_is_48_hex_and_unique() {
        let a = super::new_token();
        let b = super::new_token();
        assert_eq!(a.len(), 48);
        assert_eq!(b.len(), 48);
        assert!(a
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(a, b);
    }

    #[test]
    fn read_request_returns_too_large_over_limit() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let writer = std::thread::spawn(move || {
            let mut client = std::net::TcpStream::connect(addr).unwrap();
            let req = format!(
                "POST /api/send HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                super::MAX_REQ_BYTES + 1
            );
            client.write_all(req.as_bytes()).unwrap();
            client.flush().unwrap();
            let mut buf = [0u8; 1];
            let _ = client.read(&mut buf);
        });
        let (mut server, _) = listener.accept().unwrap();
        let got = super::read_request(&mut server);
        drop(server);
        writer.join().unwrap();
        assert!(matches!(got, super::ReadReq::TooLarge));
    }
}
