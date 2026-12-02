use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::scan::Agent;

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub id: String,
    pub name: String,
    pub url: String,
    pub token: String,
    /// ペアした scheme が https なら true。URL は経路のヒントで、このフラグが true のトークンは http に出さない。
    #[serde(default)]
    pub https: bool,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub last_err: String,
    #[serde(default)]
    pub last_ok: u64,
    #[serde(default)]
    pub ms: u64,
    #[serde(default)]
    pub agents: u32,
    #[serde(default)]
    pub running: u32,
    #[serde(default)]
    pub waiting: u32,
    #[serde(default)]
    pub via: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub name: String,
    pub host: String,
    pub ips: Vec<String>,
    pub port: u16,
    pub version: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct FileCfg {
    #[serde(default)]
    nodes: Vec<Node>,
}

fn path() -> PathBuf {
    let home = crate::sys::home_dir();
    PathBuf::from(home).join(".hisyocode/nodes.json")
}

fn load() -> FileCfg {
    let raw = fs::read_to_string(path()).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save(c: &FileCfg) -> Result<(), String> {
    if let Some(d) = path().parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    fs::write(path(), serde_json::to_string_pretty(c).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

pub fn list() -> Vec<Node> {
    load().nodes
}

pub fn hello_local() -> Hello {
    let info = crate::bridge::info();
    Hello {
        name: computer_name(),
        host: crate::sys::host_name(),
        ips: crate::bridge::listen_ips(),
        port: info.port,
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

pub fn add(raw: &str) -> Result<Vec<Node>, String> {
    let (url, token) = parse_target(raw)?;
    if url.is_empty() {
        return Err("URL がありません".into());
    }
    let mut c = load();
    if let Err(msg) = forbid_downgrade(&c.nodes, &url, &token) {
        return Err(msg.into());
    }
    let hello = fetch_hello(&url, &token)?;
    let ip = hello
        .get("ips")
        .and_then(|x| x.as_array())
        .and_then(|a| a.iter().filter_map(|x| x.as_str()).find(|s| !s.starts_with("127.")))
        .or_else(|| hello.get("ips").and_then(|x| x.as_array()).and_then(|a| a.first()).and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();
    let name = hello
        .get("name")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("向こう")
        .to_string();
    let id = hash_id(&url);
    c.nodes.retain(|n| n.id != id && n.url != url);
    let via = via_of(&ip, &url);
    let https = scheme_https(&url);
    c.nodes.insert(
        0,
        Node {
            id,
            name,
            url,
            token,
            https,
            ip,
            last_err: String::new(),
            last_ok: now_ms(),
            ms: 0,
            agents: 0,
            running: 0,
            waiting: 0,
            via,
        },
    );
    if c.nodes.len() > 12 {
        c.nodes.truncate(12);
    }
    save(&c)?;
    Ok(c.nodes)
}

pub fn remove(id: &str) -> Result<Vec<Node>, String> {
    let mut c = load();
    c.nodes.retain(|n| n.id != id && n.url != id);
    save(&c)?;
    Ok(c.nodes)
}

pub fn pull() -> Vec<Agent> {
    let mut out = Vec::new();
    let mut c = load();
    let mut dirty = false;
    for n in &mut c.nodes {
        let t = Instant::now();
        match fetch_fleet(n) {
            Ok(mut agents) => {
                n.last_err.clear();
                n.last_ok = now_ms();
                n.ms = t.elapsed().as_millis() as u64;
                n.agents = agents.len() as u32;
                n.running = agents.iter().filter(|s| s.status == "running").count() as u32;
                n.waiting = agents.iter().filter(|s| s.status == "waiting").count() as u32;
                n.via = via_of(&n.ip, &n.url);
                crate::dlog::kv(
                    "node",
                    &[
                        ("name", &n.name),
                        ("ms", &n.ms.to_string()),
                        ("agents", &n.agents.to_string()),
                        ("via", &n.via),
                    ],
                );
                dirty = true;
                for s in &mut agents {
                    tag_remote(s, n);
                }
                out.extend(agents);
            }
            Err(e) => {
                n.last_err = e;
                n.ms = t.elapsed().as_millis() as u64;
                crate::dlog::kv(
                    "node",
                    &[
                        ("name", &n.name),
                        ("ms", &n.ms.to_string()),
                        ("err", &n.last_err),
                    ],
                );
                dirty = true;
            }
        }
    }
    if dirty {
        let _ = save(&c);
    }
    out
}

pub fn parse_remote(id: &str) -> Option<(String, String)> {
    let rest = id.strip_prefix("n:")?;
    let (nid, orig) = rest.split_once(':')?;
    if nid.is_empty() || orig.is_empty() {
        return None;
    }
    Some((nid.into(), orig.into()))
}

pub fn detail(id: &str) -> Option<Agent> {
    let (nid, orig) = parse_remote(id)?;
    let n = load().nodes.into_iter().find(|x| x.id == nid)?;
    let base = saved_base(&n).ok()?;
    let url = node_http_url(base, "/api/agent", Some(&orig));
    let raw = curl("GET", &url, &n.token, None).ok()?;
    let mut s: Agent = serde_json::from_str(&raw).ok()?;
    tag_remote(&mut s, &n);
    Some(s)
}

pub fn proxy_send(host_url: &str, req: crate::send::SendReq) -> Result<String, String> {
    let n = node_by_url(host_url)?;
    post_ok(&n, "/api/send", send_body(&req))
}

pub fn proxy_halt(host_url: &str, runtime: &str, session_id: &str, cwd: &str, action: &str) -> Result<String, String> {
    let n = node_by_url(host_url)?;
    post_ok(&n, "/api/halt", halt_body(runtime, session_id, cwd, action))
}

pub fn proxy_permit(host_url: &str, req: crate::permit::DecideReq) -> Result<String, String> {
    let n = node_by_url(host_url)?;
    post_ok(&n, "/api/permit", permit_body(&req))
}

fn send_body(req: &crate::send::SendReq) -> Value {
    serde_json::json!({
        "runtime": req.runtime,
        "sessionId": req.session_id,
        "cwd": req.cwd,
        "text": req.text,
        "mode": req.mode,
    })
}

fn halt_body(runtime: &str, session_id: &str, cwd: &str, action: &str) -> Value {
    serde_json::json!({
        "runtime": runtime,
        "sessionId": session_id,
        "cwd": cwd,
        "action": action,
    })
}

fn permit_body(req: &crate::permit::DecideReq) -> Value {
    serde_json::json!({
        "runtime": req.runtime,
        "sessionId": req.session_id,
        "cwd": req.cwd,
        "action": req.action,
        "callId": req.call_id,
    })
}

fn node_by_url(host_url: &str) -> Result<Node, String> {
    let u = host_url.trim().trim_end_matches('/').to_string();
    load()
        .nodes
        .into_iter()
        .find(|n| n.url == u || n.id == host_url || host_url.starts_with(&n.url))
        .ok_or_else(|| "その PC が見つかりません".into())
}

fn post_ok(n: &Node, path: &str, body: Value) -> Result<String, String> {
    let base = saved_base(n)?;
    let url = node_http_url(base, path, None);
    let raw = curl("POST", &url, &n.token, Some(&body.to_string()))?;
    let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    if let Some(e) = v.get("error").and_then(|x| x.as_str()) {
        return Err(e.into());
    }
    Ok(v.get("text")
        .and_then(|x| x.as_str())
        .unwrap_or("ok")
        .to_string())
}

fn fetch_hello(url: &str, token: &str) -> Result<Value, String> {
    let u = node_http_url(url, "/api/hello", None);
    let raw = curl("GET", &u, token, None)?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

fn fetch_fleet(n: &Node) -> Result<Vec<Agent>, String> {
    let base = saved_base(n)?;
    let u = node_http_url(base, "/api/fleet", None);
    let raw = curl("GET", &u, &n.token, None)?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

const HTTP_DOWNGRADE: &str = "https でペアした接続を http では使えません";

fn scheme_https(url: &str) -> bool {
    starts_with_ignore(url, "https://")
}

fn scheme_http(url: &str) -> bool {
    starts_with_ignore(url, "http://")
}

fn starts_with_ignore(url: &str, prefix: &str) -> bool {
    url.len() >= prefix.len() && url.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn paired_over_https(n: &Node) -> bool {
    n.https || scheme_https(&n.url)
}

/// 保存した scheme が https なら、今の URL が http でもトークンは送らない。
fn saved_base(n: &Node) -> Result<&str, &'static str> {
    if paired_over_https(n) && !scheme_https(&n.url) {
        Err(HTTP_DOWNGRADE)
    } else {
        Ok(&n.url)
    }
}

/// 同じトークンを、https で保存したあと http の住所へ出さない。ネットワークの前に判定する。
fn forbid_downgrade(nodes: &[Node], url: &str, token: &str) -> Result<(), &'static str> {
    if token.is_empty() || !scheme_http(url) {
        return Ok(());
    }
    if nodes.iter().any(|n| n.token == token && paired_over_https(n)) {
        Err(HTTP_DOWNGRADE)
    } else {
        Ok(())
    }
}

fn node_http_url(base: &str, path: &str, id: Option<&str>) -> String {
    match id {
        Some(id) => format!("{base}{path}?id={}", enc(id)),
        None => format!("{base}{path}"),
    }
}

fn tag_remote(s: &mut Agent, n: &Node) {
    if !s.id.starts_with("n:") {
        if !s.parent_id.is_empty() && !s.parent_id.starts_with("n:") {
            s.parent_id = format!("n:{}:{}", n.id, s.parent_id);
        }
        s.id = format!("n:{}:{}", n.id, s.id);
    }
    s.host = n.name.clone();
    s.host_ip = n.ip.clone();
    s.host_url = n.url.clone();
}

pub fn parse_target(raw: &str) -> Result<(String, String), String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("アドレスを入れて".into());
    }
    let (before_hash, fragment) = t.split_once('#').unwrap_or((t, ""));
    let (base, query) = before_hash.split_once('?').unwrap_or((before_hash, ""));
    let frag_token = query_param(fragment, "k");
    let query_token = query_param(query, "k");
    let token = if frag_token.is_empty() { query_token } else { frag_token };
    let mut url = base.trim().trim_end_matches('/').to_string();
    if url.starts_with("100.") && !url.contains("://") {
        url = format!("http://{url}:4747");
    } else if looks_like_host(url.trim_start_matches("http://").trim_start_matches("https://")) && !url.contains("://") {
        url = if url.contains(':') {
            format!("http://{url}")
        } else {
            format!("http://{url}:4747")
        };
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("http:// から書いて".into());
    }
    Ok((url, token))
}

fn looks_like_host(s: &str) -> bool {
    let h = s.split('/').next().unwrap_or("");
    h.contains('.') || h == "localhost"
}

fn query_param(query: &str, key: &str) -> String {
    let mut value = String::new();
    for part in query.split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if k == key {
                value = v.to_string();
            }
        }
    }
    value
}

struct CurlCall {
    args: Vec<String>,
    stdin: String,
}

fn curl_call(method: &str, url: &str, token: &str, body: Option<&str>) -> CurlCall {
    let mut stdin = format!("header = {}\n", curl_quote(&format!("Authorization: Bearer {token}")));
    if let Some(body) = body {
        stdin.push_str(&format!("header = {}\n", curl_quote("Content-Type: application/json")));
        stdin.push_str(&format!("data-binary = {}\n", curl_quote(body)));
    }
    CurlCall {
        args: vec![
            "-fsSL".into(),
            "--max-time".into(),
            "3".into(),
            "-X".into(),
            method.into(),
            url.into(),
            "-K".into(),
            "-".into(),
        ],
        stdin,
    }
}

fn curl_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{000B}' => out.push_str("\\v"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn curl(method: &str, url: &str, token: &str, body: Option<&str>) -> Result<String, String> {
    let call = curl_call(method, url, token, body);
    let mut cmd = crate::sys::cmd("curl");
    cmd.args(&call.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let written = child
        .stdin
        .take()
        .map(|mut stdin| stdin.write_all(call.stdin.as_bytes()));
    match written {
        Some(Ok(())) => {}
        Some(Err(e)) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.to_string());
        }
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("curl stdin".into());
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(if err.trim().is_empty() {
            "つながりません".into()
        } else {
            err.trim().chars().take(80).collect()
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn enc(s: &str) -> String {
    crate::oauth::urlenc(s)
}

fn hash_id(s: &str) -> String {
    let mut h: u32 = 2166136261;
    for b in s.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    format!("{h:x}")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn computer_name() -> String {
    crate::sys::computer_name()
}

fn via_of(ip: &str, url: &str) -> String {
    if ip.starts_with("100.") || url.contains("100.") {
        "tailscale".into()
    } else {
        "lan".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_url_and_token() {
        let (u, t) = parse_target("http://192.168.0.10:4747/?k=abc").unwrap();
        assert_eq!(u, "http://192.168.0.10:4747");
        assert_eq!(t, "abc");
        assert!(!u.contains("k="));
        let (u, t) = parse_target("http://192.168.0.10:4747/#k=frag-token").unwrap();
        assert_eq!(u, "http://192.168.0.10:4747");
        assert_eq!(t, "frag-token");
        assert!(!u.contains("frag-token"));
        assert!(!u.contains("k="));
        let (u, t) = parse_target("http://192.168.0.10:4747").unwrap();
        assert_eq!(u, "http://192.168.0.10:4747");
        assert!(t.is_empty());
        let (u, t) = parse_target("192.168.0.11").unwrap();
        assert_eq!(u, "http://192.168.0.11:4747");
        assert!(t.is_empty());
    }

    #[test]
    fn curl_argv_omits_token_stdin_has_auth() {
        let token = "fixed-node-token";
        let get = curl_call("GET", "http://10.0.0.8:4747/api/hello", token, None);
        assert!(!argv_has(&get.args, token), "GET argv contains token");
        assert!(!argv_has(&get.args, "Authorization"), "GET argv contains header");
        assert!(stdin_has_auth(&get.stdin, token), "GET stdin missing Authorization");
        assert!(get.args.iter().any(|a| a == "--max-time") && get.args.iter().any(|a| a == "3"));

        let body = r#"{"runtime":"codex","text":"hi"}"#;
        let post = curl_call("POST", "http://10.0.0.8:4747/api/send", token, Some(body));
        assert!(!argv_has(&post.args, token), "POST argv contains token");
        assert!(!argv_has(&post.args, "Authorization"), "POST argv contains header");
        assert!(!argv_has(&post.args, body), "POST argv contains body");
        assert!(stdin_has_auth(&post.stdin, token), "POST stdin missing Authorization");
        assert!(post.stdin.contains("data-binary = "), "POST stdin missing body");
    }

    #[test]
    fn node_urls_omit_k_query() {
        let base = "http://10.0.0.8:4747";
        let urls = [
            node_http_url(base, "/api/agent", Some("sess-1")),
            node_http_url(base, "/api/fleet", None),
            node_http_url(base, "/api/hello", None),
            node_http_url(base, "/api/send", None),
            node_http_url(base, "/api/halt", None),
            node_http_url(base, "/api/permit", None),
        ];
        for url in &urls {
            assert!(!url.contains("k="), "url contains k=");
            assert!(!url.contains("fixed-node-token"));
        }
        assert!(urls[0].contains("?id=sess-1"));
    }

    #[test]
    fn post_bodies_omit_k_field() {
        let send = send_body(&crate::send::SendReq {
            runtime: "codex".into(),
            session_id: "s".into(),
            cwd: "/tmp".into(),
            text: "hi".into(),
            mode: "ask".into(),
            ..Default::default()
        });
        let halt = halt_body("codex", "s", "/tmp", "stop");
        let permit = permit_body(&crate::permit::DecideReq {
            runtime: "codex".into(),
            session_id: "s".into(),
            cwd: "/tmp".into(),
            action: "allow".into(),
            call_id: "c".into(),
        });
        for body in [send, halt, permit] {
            assert!(body.get("k").is_none(), "body has k field");
        }
    }

    fn saved(url: &str, token: &str, https: bool) -> Node {
        Node {
            url: url.into(),
            token: token.into(),
            https,
            ..Node::default()
        }
    }

    #[test]
    fn https_pairing_refuses_plain_http() {
        let token = "paired-token";
        let https = saved("https://box.example.ts.net", token, true);
        assert_eq!(
            forbid_downgrade(&[https.clone()], "http://192.0.2.10:4747", token),
            Err(HTTP_DOWNGRADE)
        );
        assert_eq!(
            forbid_downgrade(&[https.clone()], "HTTP://192.0.2.10:4747", token),
            Err(HTTP_DOWNGRADE)
        );
        assert!(forbid_downgrade(&[https.clone()], "https://box.example.ts.net", token).is_ok());
        let legacy = saved("https://box.example.ts.net", token, false);
        assert_eq!(
            forbid_downgrade(&[legacy], "http://192.0.2.10:4747", token),
            Err(HTTP_DOWNGRADE)
        );
        assert!(saved_base(&https).is_ok());
        assert!(forbid_downgrade(&[https.clone()], "http://192.0.2.10:4747", "other-token").is_ok());
        let http = saved("http://192.0.2.10:4747", token, false);
        assert!(forbid_downgrade(&[http], "http://192.0.2.11:4747", token).is_ok());
        let mut rewritten = https;
        rewritten.url = "http://box.example.ts.net".into();
        assert_eq!(saved_base(&rewritten), Err(HTTP_DOWNGRADE));
        assert_eq!(HTTP_DOWNGRADE, "https でペアした接続を http では使えません");
    }

    fn argv_has(args: &[String], needle: &str) -> bool {
        args.iter().any(|arg| arg.contains(needle))
    }

    fn stdin_has_auth(stdin: &str, token: &str) -> bool {
        stdin.lines().any(|line| {
            line.starts_with("header = ") && line.contains("Authorization: Bearer ") && line.contains(token)
        })
    }

    #[test]
    fn remote_id_roundtrip() {
        let p = parse_remote("n:dead:codex:abc").unwrap();
        assert_eq!(p.0, "dead");
        assert_eq!(p.1, "codex:abc");
        assert!(parse_remote("codex:abc").is_none());
    }
}
