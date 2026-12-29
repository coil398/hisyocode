use super::*;

fn guest_post(client: &reqwest::blocking::Client, origin: &str, path: &str, body: serde_json::Value)
    -> reqwest::blocking::RequestBuilder
{
    client.post(format!("{origin}{path}")).header("origin", origin)
        .header("content-type", "application/json").body(body.to_string())
}

fn guest_connect(client: &reqwest::blocking::Client, origin: &str, token: &str) -> (String, String) {
    let response = guest_post(client, origin, "/guest/session", serde_json::json!({ "token": token }))
        .send().unwrap();
    assert_eq!(response.status(), 200);
    let header = response.headers()["set-cookie"].to_str().unwrap();
    assert!(header.contains("Path=/guest/; HttpOnly; SameSite=Strict"));
    let cookie = header.split(';').next().unwrap().to_owned();
    let body: serde_json::Value = serde_json::from_slice(&response.bytes().unwrap()).unwrap();
    let session = body["session"].as_str().unwrap().to_owned();
    assert!(cookie.starts_with(&format!("hisyocode_guest_{session}=hsgs_")));
    assert!(!cookie.contains(token));
    (cookie, session)
}

#[test]
fn guest_link_isolated_from_other_threads_and_device_routes() {
    use hisyocode_core::{remote::guest_links::{self, Lifetime}, providers::provider_switch, session::{Turn, TurnItem, TurnStatus}, threads::ThreadKey};
    use serde_json::json;
    let row = |id, title, agent, items| {
        let mut session = fixture_session(id, title, agent);
        session.turns.push(Turn {
            index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
            items, user_message_sends: Default::default(), user_message_texts: Default::default(), tool_updates: Default::default(),
            event_ids: Default::default(), usage: None, reported_usage: Vec::new(), item_times: Default::default(), checkpoint: None,
        });
        session
    };
    let shared = row("shared", "Shared title", AgentKind::Codex, vec![
        TurnItem::UserMessage { text: "Shared message".into() },
        TurnItem::Attachment { path: "/secret.txt".into() },
    ]);
    let segment = row("segment", "Segment", AgentKind::Claude, vec![
        TurnItem::UserMessage { text: provider_switch::wrap_handoff_prompt("internal handoff", "Continued message") },
        TurnItem::AssistantMessage { text: "New provider reply".into() },
    ]);
    let unrelated = row("private", "Private title", AgentKind::Codex, vec![
        TurnItem::AssistantMessage { text: "Private message".into() },
    ]);
    let anchor = ThreadKey::of(&shared);
    let mut switches = provider_switch::ProviderSwitchStore::default();
    switches.chains.insert(anchor.clone(), provider_switch::SwitchChain {
        anchor: anchor.clone(), pending: None,
        segments: [(anchor.clone(), "codex"), (ThreadKey::of(&segment), "claude")].into_iter()
            .map(|(key, provider)| provider_switch::SwitchSegment {
                key, provider: provider.into(), model: None, started_at: None,
            }).collect(),
    });
    let home = tempfile::tempdir().unwrap();
    provider_switch::save(home.path(), &switches).unwrap();
    let device = crate::phone::phone_auth::issue(home.path(), "Device".into(), "Host".into(), DeviceKind::Web).unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    for row in [shared, segment, unrelated] {
        backend.insert_session(row);
    }
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (link, token) = guest_links::issue(home.path(), &anchor.0, None, Lifetime::Hour, false, now).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    assert_eq!(client.get(format!("{origin}/guest/")).send().unwrap().status(), 200);
    assert_eq!(client.get(format!("{origin}/guest/?g={token}")).send().unwrap().status(), 400);
    assert_eq!(guest_post(&client, &origin, "/guest/session", json!({ "token": device.token })).send().unwrap().status(), 401);
    let (cookie, session) = guest_connect(&client, &origin, &token);
    let rpc = |method, body| guest_post(&client, &origin, "/guest/rpc", json!({ "method": method, "body": body }))
        .header("cookie", &cookie).header("x-hisyocode-guest-session", &session).send().unwrap();
    let view = rpc("guest.thread", json!({}));
    assert_eq!(view.status(), 200);
    assert_eq!(view.headers()["cache-control"], "no-store");
    let body = view.text().unwrap();
    for allowed in ["Shared title", "Shared message", "Continued message", "New provider reply"] {
        assert!(body.contains(allowed), "{allowed}");
    }
    for private in ["Private title", "Private message", "codex/shared", "secret.txt", "internal handoff"] {
        assert!(!body.contains(private), "{private}");
    }
    assert_eq!(rpc("guest.thread", json!({"threadId": "private"})).status(), 400);
    assert_eq!(rpc("sessions.list", json!({})).status(), 400);
    assert_eq!(guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
        .header("cookie", crate::phone::phone_web::cookie(&device.token, false))
        .header("x-hisyocode-guest-session", &session).send().unwrap().status(), 401);
    let lease = std::fs::OpenOptions::new().read(true).write(true)
        .open(home.path().join(".hisyocode/guest-links.lease")).unwrap();
    lease.lock().unwrap();
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
    let cookie_secret = cookie.split_once('=').unwrap().1;
    for path in ["/rpc", "/mcp", "/phone"] {
        assert_eq!(client.post(format!("{origin}{path}")).header("cookie", &cookie)
            .body("{}").send().unwrap().status(), 401, "{path}");
        for credential in [&*token, cookie_secret] {
            assert_eq!(client.post(format!("{origin}{path}")).bearer_auth(credential)
                .body("{}").send().unwrap().status(), 401, "{path}");
            assert_eq!(client.post(format!("{origin}{path}"))
                .header("cookie", format!("device={credential}"))
                .body("{}").send().unwrap().status(), 401, "{path}");
        }
    }
    let code = server.issue_code(Duration::from_secs(30));
    assert_eq!(client.get(format!("{origin}/pair")).bearer_auth(&token)
        .header(PAIR_HEADER, code.as_bytes()).header(SCOPE_HEADER, "read").send().unwrap().status(), 401);
    for path in ["/rpc", crate::terminal_tunnel::PATH] {
        let mut upgrade = format!("ws://{}{path}", server.local_addr()).into_client_request().unwrap();
        upgrade.headers_mut().insert(AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
        let stream = TcpStream::connect(server.local_addr()).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let Err(HandshakeError::Failure(tungstenite::Error::Http(response))) =
            tungstenite::client(upgrade, stream) else {
                panic!("expected HTTP rejection for {path}");
            };
        assert_eq!(response.status(), 401);
    }
    drop(lease);
    clock.store(link.expires_at_ms / 1000, Ordering::SeqCst);
    assert_eq!(rpc("guest.thread", json!({})).status(), 401);
    assert_eq!(guest_post(&client, &origin, "/guest/session", json!({ "token": token })).send().unwrap().status(), 401);
}

#[test]
fn guest_reply_only_enters_review_and_revocation_stops_existing_session() {
    use hisyocode_core::remote::guest_links::{self, Lifetime};
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.insert_session(fixture_session("review", "Review", AgentKind::Codex));
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (link, token) = guest_links::issue(home.path(), "codex/review", None, Lifetime::Day, false, now).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let (cookie, session) = guest_connect(&client, &origin, &token);
    let (other_cookie, other_session) = guest_connect(&client, &origin, &token);
    let rpc = |method, body, cookie: &str, session: &str| {
        guest_post(&client, &origin, "/guest/rpc", json!({ "method": method, "body": body }))
            .header("cookie", cookie).header("x-hisyocode-guest-session", session).send().unwrap()
    };
    let post = || rpc("guest.reply", json!({ "author": "Guest", "text": "Please review" }), &cookie, &session);
    assert_eq!(post().status(), 400);
    guest_links::set_allow_replies(home.path(), &link.id, true, now).unwrap();
    assert_eq!(post().status(), 200);
    let pending = guest_links::list_pending_replies(home.path(), "codex/review").unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "Please review");
    assert_eq!(pending[0].status, guest_links::GuestReplyStatus::Pending);
    assert!(server.with_backend(|backend| backend.recorded_sends().is_empty()
        && backend.load_queue().unwrap().threads.is_empty()));
    let other = rpc("guest.thread", json!({}), &other_cookie, &other_session);
    let other: serde_json::Value = serde_json::from_slice(&other.bytes().unwrap()).unwrap();
    assert_eq!(other["replies"], json!([]));
    guest_links::revoke(home.path(), &link.id, now).unwrap();
    assert_eq!(post().status(), 401);
    assert_eq!(rpc("guest.thread", json!({}), &cookie, &session).status(), 401);
}

#[test]
fn guest_storage_failure_preserves_session_and_failure_budget() {
    use hisyocode_core::remote::guest_links::{self, Lifetime};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.insert_session(fixture_session("shared", "Shared", AgentKind::Codex));
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, true, now).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let (cookie, session) = guest_connect(&client, &origin, &token);
    let exchange = || guest_post(&client, &origin, "/guest/session", json!({ "token": token }))
        .send().unwrap();
    let rpc = |method, body| guest_post(&client, &origin, "/guest/rpc", json!({ "method": method, "body": body }))
        .header("cookie", &cookie).header("x-hisyocode-guest-session", &session).send().unwrap();
    let store = home.path().join(".hisyocode/guest-links.json");
    let backup = store.with_extension("backup");
    std::fs::rename(&store, &backup).unwrap();
    std::fs::create_dir(&store).unwrap();
    for _ in 0..PAIR_FAIL_LIMIT {
        for response in [
            exchange(),
            rpc("guest.thread", json!({})),
            rpc("guest.reply", json!({ "text": "Please review" })),
        ] {
            assert_eq!(response.status(), 503);
            assert!(!response.headers().contains_key("set-cookie"));
        }
    }
    std::fs::remove_dir(&store).unwrap();
    std::fs::rename(&backup, &store).unwrap();
    assert_eq!(rpc("guest.thread", json!({})).status(), 200);
    assert_eq!(rpc("guest.reply", json!({ "text": "Please review" })).status(), 200);
    assert_eq!(exchange().status(), 200);
}

#[test]
fn guest_thread_metadata_failure_returns_503_and_recovers() {
    use hisyocode_core::remote::guest_links::{self, Lifetime};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.insert_session(fixture_session("shared", "Shared", AgentKind::Codex));
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
    let (_, missing) = guest_links::issue(home.path(), "codex/missing", None, Lifetime::Hour, false, now).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let (cookie, session) = guest_connect(&client, &origin, &token);
    let (missing_cookie, missing_session) = guest_connect(&client, &origin, &missing);
    let view = |cookie: &str, session: &str| {
        guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
            .header("cookie", cookie).header("x-hisyocode-guest-session", session).send().unwrap().status()
    };
    server.with_backend(|backend| backend.thread_load_fails = true);
    assert_eq!(view(&cookie, &session), 503);
    server.with_backend(|backend| backend.thread_load_fails = false);
    assert_eq!(view(&cookie, &session), 200);
    assert_eq!(view(&missing_cookie, &missing_session), 404);
}

#[test]
fn guest_simultaneous_exchanges_keep_both_browser_sessions() {
    use hisyocode_core::remote::guest_links::{self, Lifetime};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.insert_session(fixture_session("shared", "Shared", AgentKind::Codex));
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let barrier = std::sync::Barrier::new(2);
    let exchange = || {
        barrier.wait();
        guest_connect(&client, &origin, &token)
    };
    let ((first, first_session), (second, second_session)) = std::thread::scope(|scope| {
        let first = scope.spawn(exchange);
        let second = exchange();
        (first.join().unwrap(), second)
    });
    assert_ne!(first_session, second_session);
    assert_ne!(first.split_once('=').unwrap().0, second.split_once('=').unwrap().0);
    let cookies = format!("{first}; {second}");
    for session in [&first_session, &second_session] {
        let response = guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
            .header("cookie", &cookies).header("x-hisyocode-guest-session", session).send().unwrap();
        assert_eq!(response.status(), 200);
    }
}

#[test]
fn guest_prefix_on_regular_device_token_does_not_block_phone_auth() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    let home = tempfile::tempdir().unwrap();
    let token = format!("hsg_{}", "A".repeat(39));
    assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
    let dir = home.path().join(".hisyocode");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("phone-devices.json"), json!([
        { "id": "device", "name": "Device", "digest": digest }
    ]).to_string()).unwrap();

    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let (server, _) = started_with(backend);
    let body = json!({ "id": "1", "method": "phone.status", "body": {} }).to_string();
    let endpoint = format!("http://{}/phone", server.local_addr());
    let client = reqwest::blocking::Client::new();
    for request in [
        client.post(&endpoint).bearer_auth(&token),
        client.post(&endpoint).header("origin", format!("http://{}", server.local_addr()))
            .header("cookie", crate::phone::phone_web::cookie(&token, false)),
    ] {
        let response = request.body(body.clone()).send().unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = serde_json::from_slice(&response.bytes().unwrap()).unwrap();
        assert!(body["error"].is_null(), "{body}");
    }
}

#[test]
fn guest_proxy_clients_have_independent_failure_budgets() {
    use hisyocode_core::remote::guest_links::{self, Lifetime};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let exchange = |forwarded, token: &str| {
        guest_post(&client, &origin, "/guest/session", json!({ "token": token }))
            .header("x-forwarded-for", forwarded)
            .send().unwrap().status()
    };
    for _ in 0..PAIR_FAIL_LIMIT {
        assert_eq!(exchange("100.64.0.1", "invalid"), 401);
    }
    assert_eq!(exchange("100.64.0.99, 100.64.0.1", &token), 429);
    assert_eq!(exchange("100.64.0.2", &token), 200);
}

#[test]
fn guest_auth_throttles_before_locking_the_store() {
    use hisyocode_core::remote::guest_links::{self, Lifetime};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
    for _ in 1..PAIR_FAIL_LIMIT {
        let response = guest_post(&client, &origin, "/guest/session", json!({ "token": format!("hsg_{}", "a".repeat(43)) }))
            .send().unwrap();
        assert_eq!(response.status(), 401);
    }
    let response = guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
        .header("cookie", format!("hisyocode_guest=hsgs_{}", "b".repeat(43)))
        .header("x-hisyocode-guest-session", "unknown-session")
        .send().unwrap();
    assert_eq!(response.status(), 401);

    let lease = std::fs::OpenOptions::new().read(true).write(true)
        .open(home.path().join(".hisyocode/guest-links.lease")).unwrap();
    lease.lock().unwrap();
    let response = guest_post(&client, &origin, "/guest/session", json!({ "token": token }))
        .send().unwrap();
    drop(lease);
    assert_eq!(response.status(), 429);
    let body: serde_json::Value = serde_json::from_str(&response.text().unwrap()).unwrap();
    assert_eq!(body, json!({ "error": TOO_MANY }));

    clock.fetch_add(PAIR_FAIL_WINDOW.as_secs(), Ordering::SeqCst);
    guest_connect(&client, &origin, &token);
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn webkit_guest_conversation_and_reply() {
    use hisyocode_core::{remote::guest_links::{self, Lifetime}, session::{Turn, TurnItem, TurnStatus}};
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let mut row = fixture_session("webkit", "Guest WebKit", AgentKind::Codex);
    row.turns.push(Turn {
        index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
        items: vec![TurnItem::AssistantMessage { text: r#"<img src=x onerror="alert(1)">"#.into() }],
        user_message_sends: Default::default(), user_message_texts: Default::default(), tool_updates: Default::default(), event_ids: Default::default(),
        usage: None, reported_usage: Vec::new(), item_times: Default::default(), checkpoint: None,
    });
    backend.insert_session(row);
    let mut next = fixture_session("webkit-next", "Next guest conversation", AgentKind::Codex);
    next.turns.push(Turn {
        index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
        items: vec![TurnItem::AssistantMessage { text: "Next conversation message".into() }],
        user_message_sends: Default::default(), user_message_texts: Default::default(), tool_updates: Default::default(), event_ids: Default::default(),
        usage: None, reported_usage: Vec::new(), item_times: Default::default(), checkpoint: None,
    });
    backend.insert_session(next);
    let (server, clock) = started_with(backend);
    let now = clock.load(Ordering::SeqCst) * 1000;
    let (_, token) = guest_links::issue(home.path(), "codex/webkit", None, Lifetime::Day, true, now).unwrap();
    let (_, next_token) = guest_links::issue(home.path(), "codex/webkit-next", None, Lifetime::Day, false, now).unwrap();
    let status = hisyocode_core::sys::cmd("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-guest.cjs"))
        .arg(format!("http://{}/guest/#g={token}", server.local_addr()))
        .arg(next_token)
        .status().unwrap();
    assert!(status.success());
    assert_eq!(guest_links::list_pending_replies(home.path(), "codex/webkit").unwrap().len(), 1);
}
