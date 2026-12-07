//! Authenticated ingress for desktop automation.

use crate::http::{self, HttpRequest};
use hisyocode_core::automation::{Event, Rule, Store, Trigger};
use ring::hmac;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, TcpStream},
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub const MAX_BODY: usize = 64 * 1024;
pub const TOO_LARGE: &str = "automation payload too large";
const REQUESTS_PER_MINUTE: usize = 60;
const WINDOW_MS: u64 = 60_000;

#[derive(Default)]
struct Rate {
    started_ms: u64,
    count: usize,
}

impl Rate {
    fn exhausted(&self, now: u64) -> bool {
        now.saturating_sub(self.started_ms) < WINDOW_MS && self.count >= REQUESTS_PER_MINUTE
    }

    fn allow(&mut self, now: u64) -> bool {
        if now.saturating_sub(self.started_ms) >= WINDOW_MS {
            self.started_ms = now;
            self.count = 0;
        }
        if self.count >= REQUESTS_PER_MINUTE {
            return false;
        }
        self.count += 1;
        true
    }
}

#[derive(Default)]
pub struct IngressRate {
    unauthenticated: HashMap<IpAddr, Rate>,
    deliveries: HashMap<String, Rate>,
    last_cleanup_ms: u64,
}

impl IngressRate {
    fn cleanup(&mut self, now: u64) {
        if now.saturating_sub(self.last_cleanup_ms) >= WINDOW_MS {
            let active = |rate: &mut Rate| now.saturating_sub(rate.started_ms) < WINDOW_MS;
            self.unauthenticated.retain(|_, rate| active(rate));
            self.deliveries.retain(|_, rate| active(rate));
            self.last_cleanup_ms = now;
        }
    }
}

pub fn handles(path: &str) -> bool {
    path.starts_with("/webhook/") || path.starts_with("/slack/")
}

pub fn serve(
    stream: &mut TcpStream,
    request: &HttpRequest,
    home: Option<&Path>,
    rate: &Mutex<IngressRate>,
    peer: IpAddr,
    now: SystemTime,
) {
    let now = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let (code, body) = receive(request, home, rate, peer, now);
    let reason = match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        _ => "Service Unavailable",
    };
    hisyocode_core::dlog::kv(
        "automation.ingress",
        &[
            ("status", &code.to_string()),
            ("bytes", &request.body.len().to_string()),
        ],
    );
    let _ = http::write_response(
        stream,
        code,
        reason,
        "application/json",
        body.to_string().as_bytes(),
    );
}

fn receive(
    request: &HttpRequest,
    home: Option<&Path>,
    rate: &Mutex<IngressRate>,
    peer: IpAddr,
    now: u64,
) -> (u16, Value) {
    let empty = |status| (status, json!({}));
    {
        let rate = rate.lock().unwrap_or_else(|error| error.into_inner());
        if rate.unauthenticated.get(&peer).is_some_and(|entry| entry.exhausted(now)) {
            return empty(429);
        }
    }
    let reject_unauthenticated = |status| {
        let mut rate = rate.lock().unwrap_or_else(|error| error.into_inner());
        rate.cleanup(now);
        let allowed = rate.unauthenticated.entry(peer).or_default().allow(now);
        empty(if allowed { status } else { 429 })
    };
    if request.method != "POST" {
        return reject_unauthenticated(405);
    }
    if request.body.len() > MAX_BODY {
        return empty(413);
    }
    let Some(home) = home else {
        return reject_unauthenticated(404);
    };
    let (prefix, id) = request
        .path
        .trim_start_matches('/')
        .split_once('/')
        .unwrap_or_default();
    if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return reject_unauthenticated(404);
    }
    let trigger = if prefix == "slack" {
        Trigger::SlackEvent
    } else {
        Trigger::Webhook
    };
    let store = Store::new(home);
    let Ok(rules) = store.rules() else {
        return empty(503);
    };
    let Some(rule) = rules.iter()
        .find(|rule| rule.id == id && rule.trigger == trigger && authenticated(rule, request, now))
    else {
        return reject_unauthenticated(401);
    };
    {
        let mut rate = rate.lock().unwrap_or_else(|error| error.into_inner());
        rate.cleanup(now);
        if !rate.deliveries.entry(id.to_owned()).or_default().allow(now) {
            return empty(429);
        }
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&request.body) else {
        return empty(400);
    };
    if !payload.is_object() {
        return empty(400);
    }
    let text = |value: &Value, field: &str, limit| {
        value[field]
            .as_str()
            .map(|text| hisyocode_core::agent::bound(text, limit))
    };
    let (delivery, context) = if trigger == Trigger::SlackEvent {
        if payload["type"] == "url_verification" {
            return match text(&payload, "challenge", 512) {
                Some(challenge) => (200, json!({ "challenge": challenge })),
                None => empty(400),
            };
        }
        let Some(delivery) =
            text(&payload, "event_id", 256).filter(|_| payload["type"] == "event_callback")
        else {
            return empty(400);
        };
        let event = &payload["event"];
        (
            format!(
                "{}:{delivery}",
                text(&payload, "team_id", 128).unwrap_or_default()
            ),
            json!({
                "team": text(&payload, "team_id", 128), "channel": text(event, "channel", 128),
                "sender": text(event, "user", 128).or_else(|| text(event, "bot_id", 128)),
                "type": text(event, "type", 128), "text": text(event, "text", 2000),
            }),
        )
    } else {
        let delivery = request
            .header("x-hisyocode-delivery")
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .map_or_else(
                || format!("body:{:x}", Sha256::digest(&request.body)),
                |id| format!("id:{id}"),
            );
        (
            delivery,
            json!({
                "summary": text(&payload, "summary", 4000).unwrap_or_else(||
                    hisyocode_core::agent::bound(&payload.to_string(), 4000)),
            }),
        )
    };
    let event = Event {
        trigger,
        at_ms: now,
        context,
        manual: false,
    };
    match store.enqueue_rule(id, event, Some(&delivery), |current| {
        current.verify_secret(rule.secret())
    }) {
        Ok(queued) => (202, json!({ "queued": queued })),
        Err(error) if error == "自動化の待機上限に達しました" => empty(429),
        Err(_) => empty(503),
    }
}

fn authenticated(rule: &Rule, request: &HttpRequest, now: u64) -> bool {
    if rule.trigger == Trigger::Webhook {
        return request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|secret| rule.verify_secret(secret));
    }
    let Some(timestamp) = request.header("x-slack-request-timestamp") else {
        return false;
    };
    let Some(seconds) = timestamp.parse::<u64>().ok() else {
        return false;
    };
    if (now / 1000).abs_diff(seconds) > 300 {
        return false;
    }
    let Some(signature) = request
        .header("x-slack-signature")
        .and_then(|value| value.strip_prefix("v0="))
        .filter(|value| value.len() == 64 && value.is_ascii())
    else {
        return false;
    };
    let mut tag = [0u8; 32];
    for (index, byte) in tag.iter_mut().enumerate() {
        let Ok(value) = u8::from_str_radix(&signature[index * 2..index * 2 + 2], 16) else {
            return false;
        };
        *byte = value;
    }
    let mut signed = format!("v0:{timestamp}:").into_bytes();
    signed.extend_from_slice(&request.body);
    hmac::verify(
        &hmac::Key::new(hmac::HMAC_SHA256, rule.secret().as_bytes()),
        &signed,
        &tag,
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::{agent::location::Location, terminal::ProjectDirectory};
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    fn rule(home: &Path, trigger: Trigger) -> Rule {
        let project = ProjectDirectory::new(home, Location::Native).unwrap();
        let mut rule = Rule::new(&project);
        rule.name = "Workflow".into();
        rule.trigger = trigger;
        Store::new(home).create_rule(rule.clone()).unwrap();
        rule
    }

    fn request(route: &str, rule: &Rule, body: &[u8]) -> HttpRequest {
        HttpRequest {
            method: "POST".into(),
            path: format!("/{route}/{}", rule.id),
            has_query: false,
            query: None,
            headers: Vec::new(),
            body: body.to_vec(),
            raw: Vec::new(),
        }
    }

    #[test]
    fn webhook_auth_size_limit_dedup_and_rotation() {
        let home = tempfile::tempdir().unwrap();
        let mut rule = rule(home.path(), Trigger::Webhook);
        let rate = Mutex::default();
        let mut request = request("webhook", &rule, br#"{"summary":"changed"}"#);
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, 0).0, 401);
        request
            .headers
            .push(("authorization".into(), format!("Bearer {}", rule.secret())));
        assert_eq!(
            receive(&request, Some(home.path()), &rate, PEER, 0),
            (202, json!({"queued":true}))
        );
        assert_eq!(
            receive(&request, Some(home.path()), &rate, PEER, 0),
            (202, json!({"queued":false}))
        );
        let runs = Store::new(home.path()).snapshot().unwrap().runs;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].event.context["summary"], "changed");
        request.body.resize(MAX_BODY + 1, b' ');
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, 0).0, 413);
        request.body = b"{}".to_vec();
        rule.rotate_secret();
        Store::new(home.path()).update_rule(rule, true).unwrap();
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, 0).0, 401);
    }

    fn sign(rule: &Rule, request: &mut HttpRequest, seconds: u64) {
        let mut input = format!("v0:{seconds}:").into_bytes();
        input.extend_from_slice(&request.body);
        let tag = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, rule.secret().as_bytes()),
            &input,
        );
        let signature: String = tag
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        request.headers = vec![
            ("x-slack-request-timestamp".into(), seconds.to_string()),
            ("x-slack-signature".into(), format!("v0={signature}")),
        ];
    }

    #[test]
    fn slack_signs_raw_bytes_checks_time_and_deduplicates_event_id() {
        let home = tempfile::tempdir().unwrap();
        let rule = rule(home.path(), Trigger::SlackEvent);
        let rate = Mutex::default();
        let now = 900_000;
        let mut challenge = request(
            "slack",
            &rule,
            br#"{"type":"url_verification", "challenge":"abc"}"#,
        );
        sign(&rule, &mut challenge, 900);
        assert_eq!(
            receive(&challenge, Some(home.path()), &rate, PEER, now),
            (200, json!({"challenge":"abc"}))
        );
        let mut event = request("slack", &rule,
            br#"{"type":"event_callback","event_id":"E123","event":{"channel":"C1","user":"U1","text":"message"}}"#);
        sign(&rule, &mut event, 599);
        assert_eq!(receive(&event, Some(home.path()), &rate, PEER, now).0, 401);
        sign(&rule, &mut event, 900);
        event.body.push(b' ');
        assert_eq!(receive(&event, Some(home.path()), &rate, PEER, now).0, 401);
        sign(&rule, &mut event, 900);
        assert_eq!(
            receive(&event, Some(home.path()), &rate, PEER, now).1,
            json!({"queued":true})
        );
        event.body.push(b' ');
        sign(&rule, &mut event, 900);
        assert_eq!(
            receive(&event, Some(home.path()), &rate, PEER, now).1,
            json!({"queued":false})
        );
        let runs = Store::new(home.path()).snapshot().unwrap().runs;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].event.context["channel"], "C1");
        assert_eq!(runs[0].event.context["sender"], "U1");
    }

    #[test]
    fn ip_limit_rejects_before_reading_rules_and_resets() {
        let home = tempfile::tempdir().unwrap();
        let webhook = rule(home.path(), Trigger::Webhook);
        let rate = Mutex::default();
        let now = 900_000;
        let mut request = request("webhook", &webhook, b"{}");
        for _ in 0..REQUESTS_PER_MINUTE {
            assert_eq!(receive(&request, Some(home.path()), &rate, PEER, now).0, 401);
        }

        let rules = home.path().join(".hisyocode/automation-rules.json");
        let saved = std::fs::read(&rules).unwrap();
        std::fs::write(&rules, b"unreadable JSON").unwrap();
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, now).0, 429);
        let other_ip = "127.0.0.2".parse().unwrap();
        assert_eq!(receive(&request, Some(home.path()), &rate, other_ip, now).0, 503);
        std::fs::write(rules, saved).unwrap();

        request.headers.push(("authorization".into(), format!("Bearer {}", webhook.secret())));
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, now).0, 429);
        for _ in 0..REQUESTS_PER_MINUTE {
            assert_eq!(receive(&request, Some(home.path()), &rate, PEER, now + WINDOW_MS).0, 202);
        }
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, now + WINDOW_MS).0, 429);
    }

    #[test]
    fn failed_authentication_does_not_load_run_history() {
        let home = tempfile::tempdir().unwrap();
        let webhook = rule(home.path(), Trigger::Webhook);
        let history = home.path().join(".hisyocode/automation.json");
        std::fs::write(&history, b"unreadable JSON").unwrap();
        let rate = Mutex::default();
        let mut request = request("webhook", &webhook, b"{}");
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, 900_000).0, 401);
        request.headers.push(("authorization".into(), format!("Bearer {}", webhook.secret())));
        assert_eq!(receive(&request, Some(home.path()), &rate, PEER, 900_000).0, 503);
    }

    #[test]
    fn http_parser_rejects_oversize_content_length_and_chunks_before_reading_body() {
        for headers in [
            format!("Content-Length: {}\r\n\r\n", MAX_BODY + 1),
            format!("Transfer-Encoding: chunked\r\n\r\n{:x}\r\n", MAX_BODY + 1),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let worker = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                assert!(matches!(http::read_request(&mut socket), Err(TOO_LARGE)));
                http::write_response(
                    &mut socket,
                    413,
                    "Payload Too Large",
                    "application/json",
                    b"{}",
                )
                .unwrap();
            });
            let mut client = TcpStream::connect(address).unwrap();
            write!(
                client,
                "POST /webhook/rule HTTP/1.1\r\nHost: localhost\r\n{headers}"
            )
            .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 413"));
            worker.join().unwrap();
        }
    }
}
