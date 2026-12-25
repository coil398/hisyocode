use std::{
    net::{IpAddr, TcpStream},
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use hisyocode_core::{
    remote::guest_links::{self, AccessError, GuestLink, PendingGuestReply},
    providers::provider_switch,
    session::{TurnItem, TurnStatus},
    threads::{self, ThreadKey},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    http::{self, HttpRequest},
    ws::PairFails,
    Backend,
};

const JSON: &str = "application/json";
const COOKIE_PREFIX: &str = "hisyocode_guest_";
const HEADERS: &[(&str, &str)] = &[
    ("Cache-Control", "no-store"),
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
    ("X-Frame-Options", "DENY"),
    ("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"),
];

pub(crate) fn handles(path: &str) -> bool {
    path == "/guest" || path.starts_with("/guest/")
}

fn cookie_name(session: &str) -> Option<String> {
    (session.len() == 36 && session.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
        .then(|| format!("{COOKIE_PREFIX}{session}"))
}

fn browser_credentials(request: &HttpRequest) -> Option<(&str, &str)> {
    let session = request.header("x-hisyocode-guest-session")?;
    let expected = cookie_name(session)?;
    let secret = request.header("cookie")?.split(';').find_map(|cookie| {
        let (name, value) = cookie.trim().split_once('=')?;
        (name == expected).then_some(value)
    })?;
    Some((secret, session))
}

fn session_cookie(name: &str, secret: &str, max_age: u64, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{name}={secret}; Path=/guest/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}")
}

fn write(stream: &mut TcpStream, status: u16, reason: &str, mime: &str, bytes: &[u8]) {
    let _ = http::write_response_headers(stream, status, reason, mime, HEADERS, bytes);
}

pub(crate) fn unauthorized(stream: &mut TcpStream) {
    write(
        stream,
        401,
        "unauthorized",
        JSON,
        br#"{"error":"unauthorized"}"#,
    );
}

fn bad_request(stream: &mut TcpStream) {
    write(
        stream,
        400,
        "bad request",
        JSON,
        br#"{"error":"bad request"}"#,
    );
}

pub(crate) fn rate_limit_peer(peer: IpAddr, request: &HttpRequest) -> IpAddr {
    if !peer.is_loopback() {
        return peer;
    }
    // Use the address supplied by the local proxy, at the end of the forwarded chain.
    request.header("x-forwarded-for")
        .and_then(|value| value.rsplit(',').next())
        .and_then(|value| value.trim().parse::<IpAddr>().ok())
        .map_or(peer, |ip| ip.to_canonical())
}

struct AuthReservation<'a> {
    failures: &'a Mutex<PairFails>,
    peer: IpAddr,
    failed_at: Option<SystemTime>,
}

impl Drop for AuthReservation<'_> {
    fn drop(&mut self) {
        let mut failures = self.failures.lock().unwrap_or_else(|error| error.into_inner());
        failures.release(self.peer);
        if let Some(now) = self.failed_at {
            failures.record(self.peer, now);
        }
    }
}

fn authenticate<T>(
    stream: &mut TcpStream,
    failures: &Mutex<PairFails>,
    peer: IpAddr,
    clock: &impl Fn() -> SystemTime,
    attempt: impl FnOnce() -> Result<T, AccessError>,
) -> Option<T> {
    let reserved = failures.lock().unwrap_or_else(|error| error.into_inner())
        .reserve(peer, clock());
    if !reserved {
        write(stream, 429, "too many attempts", JSON, br#"{"error":"too many attempts"}"#);
        return None;
    }
    let mut reservation = AuthReservation { failures, peer, failed_at: None };
    let result = attempt();
    if matches!(result, Err(AccessError::Unauthorized)) {
        reservation.failed_at = Some(clock());
    }
    drop(reservation);
    match result {
        Ok(value) => return Some(value),
        Err(AccessError::Unauthorized) => unauthorized(stream),
        Err(AccessError::StorageError) => unavailable(stream, "guest.storage", "guest store unavailable"),
        Err(AccessError::Rejected(error)) => write(
            stream, 400, "bad request", JSON, json!({ "error": error }).to_string().as_bytes(),
        ),
    }
    None
}

fn unavailable(stream: &mut TcpStream, event: &str, error: &str) {
    hisyocode_core::dlog::err(event, error);
    write(stream, 503, "service unavailable", JSON, r#"{"error":"一時的に接続できませんでした"}"#.as_bytes());
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionRequest {
    token: String,
}

#[derive(Deserialize)]
#[serde(tag = "method", content = "body")]
enum Rpc {
    #[serde(rename = "guest.thread")]
    Thread(Empty),
    #[serde(rename = "guest.reply")]
    Reply(Reply),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    #[serde(default)]
    author: String,
    text: String,
}

pub(crate) fn serve(
    stream: &mut TcpStream,
    request: &HttpRequest,
    home: Option<&Path>,
    peer: IpAddr,
    failures: &Mutex<PairFails>,
    clock: impl Fn() -> SystemTime,
    load_thread: impl FnOnce(GuestLink) -> Result<Option<Value>, String>,
) {
    if request.has_query {
        return bad_request(stream);
    }
    if request.is_websocket_upgrade() {
        return unauthorized(stream);
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/guest" | "/guest/") => {
            return write(
                stream,
                200,
                "ok",
                "text/html; charset=utf-8",
                include_bytes!("../../webapp/guest.html"),
            )
        }
        ("GET", "/guest/guest.js") => {
            return write(
                stream,
                200,
                "ok",
                "text/javascript; charset=utf-8",
                include_bytes!("../../webapp/guest.js"),
            )
        }
        ("GET", "/guest/guest.css") => {
            return write(
                stream,
                200,
                "ok",
                "text/css; charset=utf-8",
                include_bytes!("../../webapp/guest.css"),
            )
        }
        ("POST", "/guest/session" | "/guest/rpc") => {}
        _ => return unauthorized(stream),
    }
    let Some(home) = home else {
        return unauthorized(stream);
    };
    let Some(secure) = crate::phone::phone_web::secure_origin(
        request.header("origin"),
        request.header("host"),
        request.header("sec-fetch-site"),
    ) else {
        return unauthorized(stream);
    };
    if request.header("content-type") != Some(JSON) || request.body.len() > 32 * 1024 {
        return bad_request(stream);
    }
    let now = || {
        clock()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    };
    let previous = browser_credentials(request);
    if request.path == "/guest/session" {
        let Ok(input) = serde_json::from_slice::<SessionRequest>(&request.body) else {
            return bad_request(stream);
        };
        let Some((secret, session, expiry)) = authenticate(stream, failures, peer, &clock, || {
            guest_links::open_browser(home, &input.token, previous, now)
        }) else {
            return;
        };
        let max_age = expiry.saturating_sub(now()).div_ceil(1000);
        let Some(name) = cookie_name(&session) else {
            return unavailable(stream, "guest.storage", "invalid stored session ID");
        };
        let cookie = session_cookie(&name, &secret, max_age, secure);
        let mut headers = HEADERS.to_vec();
        headers.push(("Set-Cookie", &cookie));
        let _ = http::write_response_headers(
            stream,
            200,
            "ok",
            JSON,
            &headers,
            json!({ "session": session }).to_string().as_bytes(),
        );
        return;
    }

    let Some((cookie, session, link)) = authenticate(stream, failures, peer, &clock, || {
        let (cookie, session) = previous.ok_or(AccessError::Unauthorized)?;
        let (link, _) = guest_links::browser_view(home, cookie, session, now)?;
        Ok((cookie, session, link))
    }) else {
        return;
    };
    match serde_json::from_slice::<Rpc>(&request.body) {
        Ok(Rpc::Thread(_)) => {
            let thread = match load_thread(link) {
                Ok(Some(thread)) => thread,
                Ok(None) => return write(
                    stream, 404, "not found", JSON, br#"{"error":"thread unavailable"}"#,
                ),
                Err(error) => return unavailable(stream, "guest.thread.load", &error),
            };
            // The transcript may take time to load. Recheck before releasing it.
            let Some((link, replies)) = authenticate(stream, failures, peer, &clock, || {
                guest_links::browser_view(home, cookie, session, now)
            }) else {
                return;
            };
            let replies: Vec<_> = replies.iter().map(ReplyView::from).collect();
            let body =
                json!({ "thread": thread, "allowReplies": link.allow_replies, "replies": replies });
            write(stream, 200, "ok", JSON, body.to_string().as_bytes());
        }
        Ok(Rpc::Reply(input)) => {
            if let Some(reply) = authenticate(stream, failures, peer, &clock, || {
                guest_links::submit_reply(home, cookie, session, &input.author, &input.text, now)
            }) {
                write(stream, 200, "ok", JSON, json!(ReplyView::from(&reply)).to_string().as_bytes());
            }
        }
        Err(_) => bad_request(stream),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplyView<'a> {
    id: &'a str,
    author: &'a str,
    text: &'a str,
    created_at_ms: u64,
    status: guest_links::GuestReplyStatus,
}

impl<'a> From<&'a PendingGuestReply> for ReplyView<'a> {
    fn from(reply: &'a PendingGuestReply) -> Self {
        Self {
            id: &reply.id,
            author: &reply.author,
            text: &reply.text,
            created_at_ms: reply.created_at_ms,
            status: reply.status,
        }
    }
}

pub(crate) fn thread(backend: &impl Backend, link: &GuestLink) -> Result<Option<Value>, String> {
    let Some(home) = backend.phone_home() else { return Ok(None) };
    let switches = provider_switch::load(&home);
    let anchor_key = ThreadKey(link.thread_id.clone());
    let meta = backend.load_threads()?;
    if threads::is_deleted(meta.threads.get(&anchor_key)) {
        return Ok(None);
    }
    let Some(anchor) = backend.guest_session(&anchor_key) else { return Ok(None) };
    let conversation = match switches.chains.get(&anchor_key) {
        Some(chain) => {
            let segments: Vec<_> = chain
                .segments
                .iter()
                .map(|segment| {
                    let session = if segment.key == anchor_key {
                        Some(anchor.clone())
                    } else {
                        backend.guest_session(&segment.key)
                    };
                    (segment.clone(), session)
                })
                .collect();
            let inputs: Vec<_> = segments
                .iter()
                .map(|(segment, session)| (segment.clone(), session.as_ref()))
                .collect();
            provider_switch::compose_session(&anchor, &inputs, None).0
        }
        None => anchor.clone(),
    };
    let status = match conversation.turns.last().map(|turn| &turn.status) {
        Some(TurnStatus::Running) => "running",
        Some(TurnStatus::WaitingApproval) => "waitingApproval",
        Some(TurnStatus::Completed) => "completed",
        Some(TurnStatus::Interrupted) => "interrupted",
        Some(TurnStatus::Failed(_)) => "failed",
        _ => "unknown",
    };
    let turns: Vec<_> = conversation
        .turns
        .iter()
        .map(|turn| {
            let messages: Vec<_> = turn
                .items
                .iter()
                .filter_map(|item| match item {
                    TurnItem::UserMessage { text } => Some(json!({
                        "role": "user", "text": provider_switch::strip_handoff_prompt(text)
                    })),
                    TurnItem::AssistantMessage { text } => {
                        Some(json!({ "role": "assistant", "text": text }))
                    }
                    _ => None,
                })
                .collect();
            messages
        })
        .filter(|messages| !messages.is_empty())
        .collect();
    let title = meta
        .threads
        .get(&anchor_key)
        .and_then(|thread| thread.title.as_deref())
        .or(anchor.title.as_deref())
        .or(link.title_hint.as_deref());
    Ok(Some(json!({ "title": title, "status": status, "turns": turns })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_rate_limit_ignores_forwarded_addresses_on_lan() {
        let mut request = HttpRequest {
            method: "POST".to_owned(),
            path: "/guest/session".to_owned(),
            has_query: false,
            query: None,
            headers: vec![
                ("x-forwarded-for".to_owned(), "100.64.0.1".to_owned()),
                ("tailscale-user-login".to_owned(), "guest@example.test".to_owned()),
            ],
            body: Vec::new(),
            raw: Vec::new(),
        };
        let lan = "192.168.1.10".parse().unwrap();
        let local = "127.0.0.1".parse().unwrap();
        assert_eq!(rate_limit_peer(lan, &request), lan);
        assert_eq!(rate_limit_peer(local, &request), "100.64.0.1".parse::<IpAddr>().unwrap());
        request.headers[0].1 = "invalid".to_owned();
        assert_eq!(rate_limit_peer(local, &request), local);
    }

    #[test]
    fn guest_parallel_authentication_reserves_the_last_attempt() {
        use std::{io::Read, net::TcpListener, sync::mpsc, thread};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let make_connection = || {
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, _) = listener.accept().unwrap();
            (client, server)
        };
        let (_first_client, mut first) = make_connection();
        let (mut second_client, mut second) = make_connection();
        let failures = Mutex::new(PairFails::default());
        let peer = listener.local_addr().unwrap().ip();
        let now = SystemTime::now();
        for _ in 1..crate::ws::PAIR_FAIL_LIMIT {
            failures.lock().unwrap().record(peer, now);
        }
        let (entered, waiting) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        thread::scope(|scope| {
            let auth = scope.spawn(|| {
                authenticate::<()>(&mut first, &failures, peer, &|| now, move || {
                    entered.send(()).unwrap();
                    proceed.recv().unwrap();
                    Err(AccessError::Unauthorized)
                })
            });
            waiting.recv().unwrap();
            let mut attempted = false;
            let result = authenticate(&mut second, &failures, peer, &|| now, || {
                attempted = true;
                Ok(())
            });
            release.send(()).unwrap();
            assert_eq!(auth.join().unwrap(), None);
            drop(second);
            let mut response = String::new();
            second_client.read_to_string(&mut response).unwrap();
            assert!(!attempted);
            assert_eq!(result, None);
            assert!(response.starts_with("HTTP/1.1 429"));
            assert!(failures.lock().unwrap().is_blocked(peer, now));
        });
    }

    #[test]
    fn guest_auth_attempt_does_not_hold_failure_mutex() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, peer) = listener.accept().unwrap();
        let failures = Mutex::new(PairFails::default());
        assert_eq!(
            authenticate(&mut server, &failures, peer.ip(), &SystemTime::now, || {
                assert!(failures.try_lock().is_ok());
                Ok("authenticated")
            }),
            Some("authenticated")
        );
    }
}
