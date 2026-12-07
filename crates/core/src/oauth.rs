use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// Google Cloud SDK の公開クライアント。Gmail/Calendar ではブロックされる。
const GOOGLE_GCLOUD: &str = "764086051850-6qr4p6gpi6hn506pt8ejuq83di341hur.apps.googleusercontent.com";

pub const GOOGLE_REDIRECT: &str = "http://127.0.0.1:4781/";
pub const NOTION_REDIRECT: &str = "http://127.0.0.1:4782/callback";
pub const SLACK_REDIRECT: &str = "http://127.0.0.1:4783/callback";
pub const GOOGLE_PORT: u16 = 4781;
pub const NOTION_PORT: u16 = 4782;
pub const SLACK_PORT: u16 = 4783;

static LISTEN_CANCEL: AtomicBool = AtomicBool::new(false);

pub fn cancel_listen() {
    LISTEN_CANCEL.store(true, Ordering::SeqCst);
}

pub fn reset_listen() {
    LISTEN_CANCEL.store(false, Ordering::SeqCst);
}

pub fn listen_canceled() -> bool {
    LISTEN_CANCEL.load(Ordering::SeqCst)
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OAuthFile {
    #[serde(default)]
    pub google_client_id: String,
    #[serde(default)]
    pub google_client_secret: String,
    #[serde(default)]
    pub notion_client_id: String,
    #[serde(default)]
    pub notion_client_secret: String,
    #[serde(default)]
    pub slack_client_id: String,
    #[serde(default)]
    pub slack_client_secret: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OAuthApps {
    pub google: bool,
    pub notion: bool,
    pub slack: bool,
    pub google_redirect: String,
    pub notion_redirect: String,
    pub slack_redirect: String,
}

fn oauth_path() -> PathBuf {
    let home = crate::sys::home_dir();
    PathBuf::from(home).join(".hisyocode/oauth.json")
}

pub fn load_file() -> OAuthFile {
    let raw = std::fs::read_to_string(oauth_path()).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_file(f: &OAuthFile) -> Result<(), String> {
    let path = oauth_path();
    let dir = path.parent().ok_or_else(|| "設定の保存先がありません".to_string())?;
    crate::events::ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(f).map_err(|e| e.to_string())?;
    crate::events::save_atomic(dir, &path, &bytes).map_err(|e| e.to_string())
}

fn env_first(runtime: &str, baked: Option<&str>) -> String {
    let a = std::env::var(runtime).unwrap_or_default();
    if !a.trim().is_empty() {
        return a.trim().into();
    }
    baked.unwrap_or("").trim().into()
}

pub fn is_blocked_google_id(id: &str) -> bool {
    let id = id.trim();
    id == GOOGLE_GCLOUD || id.starts_with("764086051850-")
}

fn first_google_id(vals: &[String]) -> (String, usize) {
    for (i, s) in vals.iter().enumerate() {
        let t = s.trim();
        if !t.is_empty() && !is_blocked_google_id(t) {
            return (t.into(), i);
        }
    }
    (String::new(), 0)
}

fn parse_google_json(raw: &str) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = v.get("installed").or_else(|| v.get("web")).unwrap_or(&v);
    let id = obj.get("client_id").and_then(|x| x.as_str()).unwrap_or("").trim();
    if id.is_empty() || is_blocked_google_id(id) {
        return None;
    }
    let secret = obj.get("client_secret").and_then(|x| x.as_str()).unwrap_or("").trim();
    Some((id.into(), secret.into()))
}

fn discover_google_file() -> (String, String) {
    let home = crate::sys::home_dir();
    let mut paths = vec![
        PathBuf::from(&home).join(".hisyocode/google.json"),
        PathBuf::from(&home).join(".hisyocode/client_secret.json"),
    ];
    if let Ok(rd) = fs::read_dir(PathBuf::from(&home).join("Downloads")) {
        let mut extra: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let n = p.file_name().and_then(|x| x.to_str()).unwrap_or("");
                n.starts_with("client_secret") && n.ends_with(".json")
            })
            .collect();
        extra.sort();
        extra.reverse();
        paths.extend(extra);
    }
    for p in paths {
        if let Some(pair) = parse_google_json(&fs::read_to_string(p).unwrap_or_default()) {
            return pair;
        }
    }
    (String::new(), String::new())
}

fn baked_file() -> OAuthFile {
    serde_json::from_str(include_str!("../hisyocode-oauth.json")).unwrap_or_default()
}

pub fn google_client(cfg_id: &str, cfg_secret: &str) -> (String, String) {
    let f = load_file();
    let baked = baked_file();
    let file = discover_google_file();
    let ids = [
        cfg_id.to_string(),
        f.google_client_id.clone(),
        env_first("HISYOCODE_GOOGLE_CLIENT_ID", option_env!("HISYOCODE_GOOGLE_CLIENT_ID")),
        baked.google_client_id.clone(),
        file.0.clone(),
    ];
    let (id, idx) = first_google_id(&ids);
    if id.is_empty() {
        return (String::new(), String::new());
    }
    let secrets = [
        cfg_secret.to_string(),
        f.google_client_secret.clone(),
        env_first("HISYOCODE_GOOGLE_CLIENT_SECRET", option_env!("HISYOCODE_GOOGLE_CLIENT_SECRET")),
        baked.google_client_secret.clone(),
        file.1,
    ];
    let secret = secrets
        .get(idx)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            secrets
                .iter()
                .map(|s| s.trim())
                .find(|s| !s.is_empty())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    (id, secret)
}

pub fn save_google_client(id: &str, secret: &str) -> Result<(), String> {
    let mut f = load_file();
    f.google_client_id = id.trim().into();
    f.google_client_secret = secret.trim().into();
    save_file(&f)
}

pub fn notion_client() -> (String, String) {
    let f = load_file();
    let baked = baked_file();
    let id = [
        f.notion_client_id,
        env_first("HISYOCODE_NOTION_CLIENT_ID", option_env!("HISYOCODE_NOTION_CLIENT_ID")),
        baked.notion_client_id,
    ]
    .into_iter()
    .map(|s| s.trim().to_string())
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let secret = [
        f.notion_client_secret,
        env_first("HISYOCODE_NOTION_CLIENT_SECRET", option_env!("HISYOCODE_NOTION_CLIENT_SECRET")),
        baked.notion_client_secret,
    ]
    .into_iter()
    .map(|s| s.trim().to_string())
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    (id, secret)
}

pub fn save_notion_oauth(id: &str, secret: &str) -> Result<(), String> {
    let mut f = load_file();
    f.notion_client_id = id.trim().into();
    f.notion_client_secret = secret.trim().into();
    save_file(&f)
}

pub fn slack_client() -> (String, String) {
    let f = load_file();
    let baked = baked_file();
    let id = [
        f.slack_client_id,
        env_first("HISYOCODE_SLACK_CLIENT_ID", option_env!("HISYOCODE_SLACK_CLIENT_ID")),
        baked.slack_client_id,
    ]
    .into_iter()
    .map(|s| s.trim().to_string())
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let secret = [
        f.slack_client_secret,
        env_first("HISYOCODE_SLACK_CLIENT_SECRET", option_env!("HISYOCODE_SLACK_CLIENT_SECRET")),
        baked.slack_client_secret,
    ]
    .into_iter()
    .map(|s| s.trim().to_string())
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    (id, secret)
}

pub fn save_slack_oauth(id: &str, secret: &str) -> Result<(), String> {
    let mut f = load_file();
    f.slack_client_id = id.trim().into();
    f.slack_client_secret = secret.trim().into();
    save_file(&f)
}

pub fn apps(cfg_google_id: &str, cfg_google_secret: &str) -> OAuthApps {
    let (gid, _) = google_client(cfg_google_id, cfg_google_secret);
    let (nid, nsec) = notion_client();
    let (sid, ssec) = slack_client();
    OAuthApps {
        google: !gid.is_empty(),
        notion: !nid.is_empty() && !nsec.is_empty(),
        slack: !sid.is_empty() && !ssec.is_empty(),
        google_redirect: GOOGLE_REDIRECT.into(),
        notion_redirect: NOTION_REDIRECT.into(),
        slack_redirect: SLACK_REDIRECT.into(),
    }
}

pub(crate) const NOTION_TOKEN_PREFIXES: &[&str] = &["secret_", "ntn_"];

pub fn find_token(kind: &str) -> String {
    let (keys, prefix): (&[&str], &[&str]) = match kind {
        "notion" => (
            &["NOTION_TOKEN", "NOTION_API_KEY", "HISYOCODE_NOTION_TOKEN"],
            NOTION_TOKEN_PREFIXES,
        ),
        "slack" => (
            &["SLACK_TOKEN", "SLACK_USER_TOKEN", "SLACK_BOT_TOKEN", "HISYOCODE_SLACK_TOKEN"],
            &["xoxp-", "xoxb-"],
        ),
        _ => return String::new(),
    };
    for k in keys {
        let v = std::env::var(k).unwrap_or_default();
        if let Some(t) = take_token(v.trim(), prefix) {
            return t;
        }
    }
    let home = crate::sys::home_dir();
    for name in [format!(".hisyocode/{kind}.token"), format!(".hisyocode/{kind}")] {
        let raw = fs::read_to_string(PathBuf::from(&home).join(name)).unwrap_or_default();
        if let Some(t) = take_token(raw.trim(), prefix) {
            return t;
        }
    }
    String::new()
}

pub(crate) fn take_token(s: &str, prefixes: &[&str]) -> Option<String> {
    let t = s.trim().trim_matches(|c| c == '"' || c == '\'');
    for p in prefixes {
        if t.starts_with(p)
            && t.len() >= p.len() + 20
            && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Some(t.into());
        }
    }
    None
}

pub fn pkce() -> (String, String) {
    let mut raw = [0u8; 32];
    if crate::bridge::read_entropy(&mut raw).is_none() {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        raw[..16].copy_from_slice(a.as_bytes());
        raw[16..].copy_from_slice(b.as_bytes());
    }
    let verifier = b64url(&raw);
    let hash = Sha256::digest(verifier.as_bytes());
    let challenge = b64url(&hash);
    (verifier, challenge)
}

pub fn random_state() -> String {
    let mut raw = [0u8; 24];
    if crate::bridge::read_entropy(&mut raw).is_none() {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        raw[..16].copy_from_slice(a.as_bytes());
        raw[16..].copy_from_slice(&b.as_bytes()[..8]);
    }
    b64url(&raw)
}

fn b64url(b: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    let mut i = 0;
    while i < b.len() {
        let n = (b.len() - i).min(3);
        let mut v = 0u32;
        for k in 0..n {
            v |= (b[i + k] as u32) << (16 - 8 * k);
        }
        let chars = match n {
            1 => 2,
            2 => 3,
            _ => 4,
        };
        for k in 0..chars {
            s.push(T[((v >> (18 - 6 * k)) & 63) as usize] as char);
        }
        i += 3;
    }
    s.replace('+', "-").replace('/', "_")
}

pub fn open_url(url: &str) {
    let _ = crate::sys::open_url(url);
}

pub fn listen_code(port: u16, timeout: Duration) -> Result<String, String> {
    listen_code_with_state(port, timeout, None)
}

pub fn listen_code_with_state(
    port: u16,
    timeout: Duration,
    expected_state: Option<&str>,
) -> Result<String, String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            "前のログインが残っています。やめてからやり直してください".into()
        } else {
            e.to_string()
        }
    })?;
    listen_code_on_listener(listener, timeout, expected_state, None)
}

pub(crate) fn listen_mcp_code(
    listener: TcpListener, timeout: Duration, expected_state: &str, language: crate::ui_prefs::UiLanguage,
) -> Result<String, String> {
    listen_code_on_listener(listener, timeout, Some(expected_state), Some(language))
}

fn listen_code_on_listener(
    listener: TcpListener,
    timeout: Duration,
    expected_state: Option<&str>,
    mcp_language: Option<crate::ui_prefs::UiLanguage>,
) -> Result<String, String> {
    let _ = listener.set_nonblocking(true);
    let start = Instant::now();
    let (mut stream, _) = loop {
        if mcp_language.is_none() && LISTEN_CANCEL.load(Ordering::SeqCst) {
            return Err("やめました".into());
        }
        if start.elapsed() > timeout {
            return Err("時間切れです。もう一度やり直してください".into());
        }
        match listener.accept() {
            Ok(x) => break x,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|error| error.to_string())?;
    let remaining = timeout.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return Err("時間切れです。もう一度やり直してください".into());
    }
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|error| error.to_string())?;
    let request_line = read_callback_request_line(&mut stream)
        .map_err(|error| error.to_string())?;
    let first = String::from_utf8_lossy(&request_line);
    let mut request = first.split_whitespace();
    let method = request.next().unwrap_or_default();
    let target = request.next().unwrap_or_default();
    let (path, qs) = target.split_once('?').unwrap_or((target, ""));
    let mut code = String::new();
    let mut state_param = String::new();
    for p in qs.split('&') {
        if let Some(v) = p.strip_prefix("code=") {
            code = v.to_string();
        } else if let Some(v) = p.strip_prefix("state=") {
            state_param = v.to_string();
        }
    }
    let matched = expected_state.is_none_or(|expected| {
        let got = urldec(&state_param);
        got.len() == expected.len() && bool::from(got.as_bytes().ct_eq(expected.as_bytes()))
    });
    let valid_request = mcp_language.is_none() || (method == "GET" && path == "/callback");
    if !matched || !valid_request || (mcp_language.is_some() && code.is_empty()) {
        let message = mcp_language.map_or("状態が一致しません。もう一度やり直してください。", |lang| {
            crate::i18n::ui_label(lang, "MCP のログイン応答を確認できませんでした")
        });
        let _ = write!(stream, "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{message}");
        return Err("状態が一致しません。やり直してください".into());
    }
    let message = mcp_language.map_or("つながりました。このタブを閉じて、hisyocode に戻ってください。", |lang| {
        crate::i18n::ui_label(lang, "MCP のログイン応答を受け取りました。hisyocode に戻ってください")
    });
    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{message}");
    if code.is_empty() {
        return Err("許可されませんでした".into());
    }
    Ok(urldec(&code))
}

fn read_callback_request_line(reader: &mut impl Read) -> std::io::Result<Vec<u8>> {
    const MAX_REQUEST_LINE_BYTES: usize = 8192;
    let mut line = Vec::new();
    let read = std::io::BufReader::new(reader.take(MAX_REQUEST_LINE_BYTES as u64))
        .read_until(b'\n', &mut line)?;
    if read == 0 || line.last() != Some(&b'\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "callback request line is missing or too large",
        ));
    }
    Ok(line)
}

fn urldec(s: &str) -> String {
    fn hexval(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let s = s.replace('+', " ");
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into()
}

pub fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn curl_post(url: &str, headers: &[(&str, &str)], body: &str) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.post(url).body(body.to_string());
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        req = req.header("Content-Type", "application/x-www-form-urlencoded");
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().map_err(|e| e.to_string())?;
    resp.text().map_err(|e| e.to_string())
}

pub fn b64(s: &str) -> String {
    b64_bytes(s.as_bytes())
}

pub fn b64_bytes(b: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for chunk in b.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gcloud_id_is_blocked() {
        assert!(is_blocked_google_id(
            "764086051850-6qr4p6gpi6hn506pt8ejuq83di341hur.apps.googleusercontent.com"
        ));
        assert!(!is_blocked_google_id("123-abc.apps.googleusercontent.com"));
    }

    #[test]
    fn blocked_id_falls_through() {
        let (id, idx) = first_google_id(&[
            "764086051850-6qr4p6gpi6hn506pt8ejuq83di341hur.apps.googleusercontent.com".into(),
            String::new(),
            "123-abc.apps.googleusercontent.com".into(),
        ]);
        assert_eq!(id, "123-abc.apps.googleusercontent.com");
        assert_eq!(idx, 2);
    }

    #[test]
    fn parse_installed_google_json() {
        let raw = r#"{
          "installed": {
            "client_id": "abc.apps.googleusercontent.com",
            "client_secret": "s"
          }
        }"#;
        assert_eq!(
            parse_google_json(raw),
            Some(("abc.apps.googleusercontent.com".into(), "s".into()))
        );
        let blocked = r#"{"installed":{"client_id":"764086051850-x.apps.googleusercontent.com"}}"#;
        assert!(parse_google_json(blocked).is_none());
    }

    static LISTEN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn cancel_unblocks_listen() {
        let _guard = LISTEN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_listen();
        let h = std::thread::spawn(|| listen_code(4789, Duration::from_secs(8)));
        std::thread::sleep(Duration::from_millis(120));
        cancel_listen();
        let r = h.join().expect("join");
        assert_eq!(r.unwrap_err(), "やめました");
    }

    #[test]
    fn take_token_rejects_short() {
        assert!(take_token("secret_short", &["secret_"]).is_none());
        assert!(take_token(
            "secret_abcdefghijklmnopqrstuvwxyz012345",
            &["secret_"]
        )
        .is_some());
    }

    #[test]
    fn urldec_never_panics_on_multibyte() {
        // % の直後がマルチバイトだと str slice が境界を切って panic していた
        let _ = urldec("%あ");
        let _ = urldec("%");
        let _ = urldec("%2");
        assert_eq!(urldec("%E3%81%82"), "あ");
        assert_eq!(urldec("a+b"), "a b");
    }

    #[test]
    fn callback_request_line_is_read_across_partial_reads() {
        struct Chunked<'a> {
            request: &'a [u8],
            offset: usize,
        }

        impl Read for Chunked<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.offset == self.request.len() {
                    return Ok(0);
                }
                let size = buf.len().min(3).min(self.request.len() - self.offset);
                buf[..size].copy_from_slice(&self.request[self.offset..self.offset + size]);
                self.offset += size;
                Ok(size)
            }
        }

        let mut request =
            b"GET /callback?code=ok-code&state=expected-state HTTP/1.1\r\nHost: localhost\r\nCookie: "
                .to_vec();
        request.extend(std::iter::repeat(b'x').take(10_000));
        request.extend_from_slice(b"\r\n\r\n");
        let mut reader = Chunked {
            request: &request,
            offset: 0,
        };
        assert_eq!(
            read_callback_request_line(&mut reader).unwrap(),
            b"GET /callback?code=ok-code&state=expected-state HTTP/1.1\r\n"
        );
    }

    #[test]
    fn b64_and_pkce_match_rfc4648() {
        assert_eq!(b64(""), "");
        assert_eq!(b64("f"), "Zg==");
        assert_eq!(b64("fo"), "Zm8=");
        assert_eq!(b64("foo"), "Zm9v");
        assert_eq!(b64("foobar"), "Zm9vYmFy");
        let (verifier, challenge) = pkce();
        assert!(verifier.len() >= 43);
        assert!(!verifier.contains(['+', '/', '=']));
        assert!(!challenge.contains(['+', '/', '=']));
        let expected = b64url(&Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, expected);
    }

    #[test]
    fn listen_code_with_state_rejects_mismatch_and_accepts_match() {
        let _guard = LISTEN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        fn start_listener() -> (u16, std::thread::JoinHandle<Result<String, String>>) {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = std::thread::spawn(move || {
                listen_code_on_listener(listener, Duration::from_secs(5), Some("expected-state"), None)
            });
            (port, handle)
        }

        fn send_callback(port: u16, req: &str) -> String {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut stream = loop {
                match std::net::TcpStream::connect(("127.0.0.1", port)) {
                    Ok(s) => break s,
                    Err(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("connect failed: {err}"),
                }
            };
            stream.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            let _ = stream.read_to_string(&mut resp);
            resp
        }

        reset_listen();
        let (bad_port, h_bad) = start_listener();
        let bad_resp = send_callback(
            bad_port,
            "GET /callback?code=bad&state=wrong HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(bad_resp.starts_with("HTTP/1.1 400 "), "{bad_resp}");
        assert!(h_bad.join().unwrap().is_err());

        reset_listen();
        let (ok_port, h_ok) = start_listener();
        let ok_resp = send_callback(
            ok_port,
            "GET /callback?code=ok-code&state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(ok_resp.starts_with("HTTP/1.1 200 "), "{ok_resp}");
        assert_eq!(h_ok.join().unwrap().unwrap(), "ok-code");
    }
}
