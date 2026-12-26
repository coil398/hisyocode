use super::*;
use crate::{backend::MemoryBackend, pairing::OsIssuer, ws::Server};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hisyocode_core::agent::{
    AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule, FakeScript, ProviderId,
    RunStatus, StartParams, Supervisor, ThreadId, TurnOutcome,
};
use hisyocode_core::session::PermissionMode;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, UNIX_EPOCH},
};

mod oauth;

use oauth::{registration, start_consent};

enum Listener {
    Server {
        _server: Server<OsIssuer, MemoryBackend>,
    },
    Wildcard(TcpListener),
}

struct Client {
    listener: Listener,
    addr: SocketAddr,
    origin: String,
    auth: Authorization,
    seconds: Arc<AtomicU64>,
}

impl Client {
    fn start(auth: Authorization, script: FakeScript) -> Self {
        Self::bind(auth, script, Ipv4Addr::LOCALHOST)
    }

    fn bind(auth: Authorization, script: FakeScript, ip: Ipv4Addr) -> Self {
        let seconds = Arc::new(AtomicU64::new(1_000_000));
        let clock = Arc::clone(&seconds);
        auth.set_https_origin(Some("https://hisyocode.test.ts.net".into()));
        let (listener, port) = if ip.is_unspecified() {
            // Test the HTTP handler on a wildcard socket without changing the server bind policy.
            let listener = TcpListener::bind((ip, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            (Listener::Wildcard(listener), port)
        } else {
            // A port picked on a non-loopback address can already be taken on 127.0.0.1 by a parallel test.
            let server = loop {
                let clock = Arc::clone(&clock);
                let mut server = Server::bind_with_mcp(
                    SocketAddr::from((ip, 0)),
                    OsIssuer,
                    MemoryBackend::with_supervisor(Supervisor::new(vec![Arc::new(
                        FakeAdapter::new(script.clone()),
                    )])),
                    Arc::new(move || {
                        UNIX_EPOCH + Duration::from_secs(clock.load(Ordering::SeqCst))
                    }),
                    auth.clone(),
                )
                .unwrap();
                match server.listen_on_loopback() {
                    Ok(()) => break server,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
                    Err(error) => panic!("{error}"),
                }
            };
            let port = server.local_addr().port();
            (Listener::Server { _server: server }, port)
        };
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        Self {
            listener,
            addr,
            origin: format!("http://{addr}"),
            auth,
            seconds,
        }
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.seconds.load(Ordering::SeqCst))
    }

    fn origin(&self) -> &str {
        &self.origin
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        content: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> Response {
        let mut stream = TcpStream::connect(self.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_, host) = self.origin.split_once("://").unwrap();
        let host = headers
            .iter()
            .find(|(name, _)| *name == "Host")
            .map_or(host, |(_, value)| *value);
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: {content}\r\nContent-Length: {}\r\n", body.len()).unwrap();
        for (name, value) in headers.iter().filter(|(name, _)| *name != "Host") {
            write!(stream, "{name}: {value}\r\n").unwrap();
        }
        write!(stream, "\r\n{body}").unwrap();
        if let Listener::Wildcard(listener) = &self.listener {
            let (mut socket, peer) = listener.accept().unwrap();
            let request = http::read_request(&mut socket).unwrap();
            serve(
                &mut socket,
                &request,
                peer.ip(),
                &self.auth,
                None,
                None,
                None,
                || self.now(),
                || true,
            );
        }
        let mut bytes = String::new();
        stream.read_to_string(&mut bytes).unwrap();
        let (headers, body) = bytes.split_once("\r\n\r\n").unwrap();
        let mut rows = headers.lines();
        let status = rows
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        Response {
            status,
            headers: rows
                .map(|row| {
                    let (name, value) = row.split_once(':').unwrap();
                    (name.to_ascii_lowercase(), value.trim().into())
                })
                .collect(),
            body: body.into(),
        }
    }

    fn rpc(&self, token: &str, value: Value) -> Response {
        let bearer = format!("Bearer {token}");
        self.request(
            "POST",
            "/mcp",
            "application/json",
            &value.to_string(),
            &[
                ("Authorization", &bearer),
                ("Accept", "application/json, text/event-stream"),
            ],
        )
    }

    fn form(&self, path: &str, fields: &[(&str, &str)]) -> Response {
        self.request(
            "POST",
            path,
            "application/x-www-form-urlencoded",
            &encode(fields),
            &[],
        )
    }

    fn call(&self, token: &str, name: &str, args: Value) -> Value {
        self.rpc(
            token,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":format!("hisyocode_{name}"),"arguments":args}}),
        )
        .json()["result"]
            .clone()
    }
}

struct Response {
    status: u16,
    headers: Fields,
    body: String,
}
impl Response {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
    fn ok(&self, code: u16) -> &Self {
        assert_eq!(self.status, code);
        self
    }
}

fn encode(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

fn request_id(response: &Response) -> &str {
    response
        .body
        .split("name=\"request\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
}

#[test]
fn supervised_bearer_with_caller_suffix_authenticates() {
    let _home = crate::backend::IsolatedHome::new();
    let client = Client::start(Authorization::memory(), FakeScript::new("native"));
    let token = client.auth.issue_bearer("operator", Scope::Supervised, client.now()).unwrap();
    let response = client.rpc(&format!("{token}.anykey"), json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/list"
    }));
    assert_eq!(response.ok(200).json()["result"]["tools"].as_array().unwrap().len(), 29);
}

#[test]
fn oauth_http_registration_pkce_desktop_approval_refresh_revocation_and_expiry() {
    let _home = crate::backend::IsolatedHome::new();
    let client = Client::start(Authorization::memory(), FakeScript::new("native"));
    let unauthed = client.rpc("", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
    assert_eq!(unauthed.status, 401);
    assert!(unauthed.headers["www-authenticate"].contains(RESOURCE_META));
    let metadata = client
        .request("GET", RESOURCE_META, "", "", &[])
        .ok(200)
        .json();
    assert_eq!(metadata["resource"], format!("{}/mcp", client.origin()));
    let issuer = client
        .request("GET", SERVER_META, "", "", &[])
        .ok(200)
        .json();
    assert_eq!(issuer["issuer"], client.origin());
    assert_eq!(issuer["code_challenge_methods_supported"], json!(["S256"]));

    let redirect = "http://127.0.0.1:17001/callback";
    let client_id = registration(&client, "<Hermes>", redirect);
    let verifier = "a".repeat(43);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
    assert_eq!(
        start_consent(
            &client,
            &client_id,
            "https://unexpected.example/callback",
            &challenge
        )
        .status,
        400
    );
    let page = start_consent(&client, &client_id, redirect, &challenge);
    assert_eq!(page.status, 200);
    assert!(page.body.contains("&lt;Hermes&gt;"));
    let request = request_id(&page);
    assert!(client.auth.decide(request, true, client.now()).is_err());
    let consent = client.form(
        "/oauth/consent",
        &[
            ("request", request),
            ("scope", "supervised"),
            ("action", "allow"),
        ],
    );
    let continuation = consent.ok(303).headers["location"].clone();
    assert_eq!(
        client.request("GET", &continuation, "", "", &[]).status,
        200
    );
    assert_eq!(
        client
            .form("/oauth/approve", &[("request", request)])
            .status,
        404
    );
    let pending = client.auth.pending(client.now());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].scope, Scope::Supervised);
    client.auth.decide(request, true, client.now()).unwrap();
    assert!(client.auth.pending(client.now()).is_empty());
    let callback = client
        .request("GET", &continuation, "", "", &[])
        .ok(302)
        .headers["location"]
        .clone();
    let callback: Fields = Url::parse(&callback)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    assert_eq!(callback["state"], "the state");
    assert_eq!(callback["iss"], client.origin());
    assert_eq!(
        client.request("GET", &continuation, "", "", &[]).status,
        400
    );
    let exchange = |verifier: &str, resource: &str| {
        client.form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &callback["code"]),
                ("redirect_uri", redirect),
                ("code_verifier", verifier),
                ("resource", resource),
            ],
        )
    };
    let resource = format!("{}/mcp", client.origin());
    assert_eq!(
        exchange(&"b".repeat(43), &resource).json()["error"],
        "invalid_grant"
    );
    assert_eq!(
        exchange(&verifier, "https://elsewhere.example/mcp").json()["error"],
        "invalid_target"
    );
    let tokens = exchange(&verifier, &resource).ok(200).json();
    assert_eq!(exchange(&verifier, &resource).status, 400);
    assert_eq!(tokens["scope"], "supervised");
    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let list = json!({"jsonrpc":"2.0","id":5,"method":"tools/list"});
    let listed = client.rpc(access, list.clone()).ok(200).json();
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 25);
    let speed = tools.iter().find(|tool| tool["name"] == "hisyocode_thread_set_speed").unwrap();
    assert_eq!(speed["inputSchema"]["required"], json!(["thread_id", "speed"]));
    let wrong_resource = client.request(
        "POST",
        "/mcp",
        "application/json",
        &list.to_string(),
        &[
            ("Host", "hisyocode.test.ts.net"),
            ("Authorization", &format!("Bearer {access}")),
        ],
    );
    assert_eq!(wrong_resource.status, 401);

    let refresh_grant = |token: &str| {
        client.form(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", token),
                ("resource", &resource),
            ],
        )
    };
    client.seconds.fetch_add(3600, Ordering::SeqCst);
    assert_eq!(client.rpc(access, list.clone()).status, 401);
    let renewed = refresh_grant(refresh).ok(200).json();
    assert_eq!(refresh_grant(refresh).status, 400);
    let renewed_access = renewed["access_token"].as_str().unwrap();
    let renewed_refresh = renewed["refresh_token"].as_str().unwrap();
    assert_eq!(client.rpc(renewed_access, list.clone()).status, 200);
    let grants = client.auth.grants(client.now()).unwrap();
    assert_eq!(grants[0].last_used, Some(1_003_600));
    assert_eq!(grants[0].client_name, "<Hermes>");
    client
        .seconds
        .fetch_add(29 * 24 * 3600 + 23 * 3600, Ordering::SeqCst);
    assert_eq!(
        refresh_grant(renewed_refresh).json()["error"],
        "invalid_grant"
    );
    assert!(client.auth.grants(client.now()).unwrap().is_empty());
    let new_token = client
        .auth
        .issue_bearer("script", Scope::Read, client.now())
        .unwrap();
    let grant = client.auth.grants(client.now()).unwrap().remove(0);
    assert_eq!(client.rpc(&new_token, list.clone()).status, 200);
    client.auth.revoke(&grant.id).unwrap();
    assert_eq!(client.rpc(&new_token, list).status, 401);
}

#[test]
fn protocol_handshakes_and_origin_and_link_credential_boundaries() {
    let _home = crate::backend::IsolatedHome::new();
    let client = Client::start(Authorization::memory(), FakeScript::new("native"));
    let token = client
        .auth
        .issue_bearer("script", Scope::Full, client.now())
        .unwrap();
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    assert_eq!(client.rpc(&token,json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}))
        .ok(200).json()["result"]["protocolVersion"],"2025-06-18");
    assert_eq!(
        client
            .rpc(
                &token,
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .status,
        202
    );
    let listed = client.rpc(&token, list.clone()).ok(200).json();
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 27);
    let authorization = format!("Bearer {token}");
    let mut headers = vec![
        ("Authorization", authorization.as_str()),
        ("MCP-Protocol-Version", "2026-07-28"),
        ("Mcp-Method", "server/discover"),
    ];
    let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}});
    let discover = json!({"jsonrpc":"2.0","id":"discover","method":"server/discover","params":{"_meta":meta}});
    let found = client
        .request(
            "POST",
            "/mcp",
            "application/json",
            &discover.to_string(),
            &headers,
        )
        .ok(200)
        .json();
    assert_eq!(found["result"]["supportedVersions"][0], "2026-07-28");
    assert_eq!(found["result"]["resultType"], "complete");
    assert_eq!(
        found["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "hisyocode"
    );
    headers[2].1 = "tools/list";
    assert_eq!(
        client
            .request(
                "POST",
                "/mcp",
                "application/json",
                &discover.to_string(),
                &headers
            )
            .ok(400)
            .json()["error"]["code"],
        -32020
    );
    let list_modern =
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":meta}});
    let tools = client
        .request(
            "POST",
            "/mcp",
            "application/json",
            &list_modern.to_string(),
            &headers,
        )
        .ok(200)
        .json();
    assert_eq!(tools["result"]["cacheScope"], "private");
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 27);
    headers[1].1 = "1900-01-01";
    let denied = client
        .request(
            "POST",
            "/mcp",
            "application/json",
            &list_modern.to_string(),
            &headers,
        )
        .ok(400)
        .json();
    assert_eq!(denied["error"]["code"], -32022);
    assert_eq!(denied["error"]["data"]["supported"][0], "2026-07-28");
    let read = client
        .auth
        .issue_bearer("reader", Scope::Read, client.now())
        .unwrap();
    let read_header = format!("Bearer {read}");
    let call = json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"_meta":meta,"name":"hisyocode_thread_stop","arguments":{"thread_id":"h-missing"}}});
    let challenge = client.request(
        "POST",
        "/mcp",
        "application/json",
        &call.to_string(),
        &[
            ("Authorization", &read_header),
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "hisyocode_thread_stop"),
        ],
    );
    assert!(challenge.ok(403).headers["www-authenticate"].contains("scope=\"supervised\""));
    assert_eq!(
        client
            .request(
                "POST",
                "/mcp",
                "application/json",
                &list.to_string(),
                &[
                    ("Authorization", &authorization),
                    ("Origin", "http://foreign.example")
                ]
            )
            .status,
        403
    );
    assert_eq!(
        client
            .request(
                "POST",
                "/rpc",
                "application/json",
                r#"{"id":"1","method":"agent.list","body":{}}"#,
                &[("Authorization", &authorization)]
            )
            .status,
        401
    );
    assert_eq!(
        client
            .request("GET", SERVER_META, "", "", &[("Host", "bad.example")])
            .status,
        403
    );
    assert_eq!(
        client
            .request(
                "GET",
                SERVER_META,
                "",
                "",
                &[("Host", "hisyocode.test.ts.net")]
            )
            .ok(200)
            .json()["issuer"],
        "https://hisyocode.test.ts.net"
    );
}

#[test]
fn app_control_tools_share_permissions_takeover_and_history_with_desktop() {
    use hisyocode_core::desktop::app_control::{self, Action, Bounds, Driver, Observation, Target};

    struct FakeDesktop(Vec<Target>);
    impl Driver for FakeDesktop {
        fn windows(&self, check: &dyn Fn() -> Result<(), &'static str>) -> Result<Vec<Target>, &'static str> {
            check()?;
            Ok(self.0.clone())
        }

        fn observe(&self, target: &Target, check: &dyn Fn() -> Result<(), &'static str>) -> Result<Observation, &'static str> {
            check()?;
            Ok(Observation { bounds: target.bounds, png: vec![137, 80, 78, 71], text: Some("Document".into()) })
        }

        fn act(&self, _: &Target, action: &Action, check: &dyn Fn() -> Result<(), &'static str>) -> Result<(), &'static str> {
            check()?;
            assert!(matches!(action, Action::Click { x: 42, y: 18, .. }));
            Ok(())
        }
    }

    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let target = |id, pid, app| Target::new(
        serde_json::from_value(json!({"id":id,"pid":pid,"app":app,"title":"Document","front":true})).unwrap(),
        app, Bounds { x: 23, y: 15, width: 80, height: 60 },
    );
    let editor = target(11, 9001, "Editor");
    let control = app_control::register_driver(&home, FakeDesktop(vec![editor.clone(), target(12, 9002, "Browser")]));
    let client = Client::start(Authorization::memory(), FakeScript::new("native"));
    let read = client.auth.issue_bearer("reader", Scope::Read, client.now()).unwrap();
    let full = client.auth.issue_bearer("owner", Scope::Full, client.now()).unwrap();
    let call = |token: &str, tool: &str, args: Value| client.rpc(token, json!({
        "jsonrpc":"2.0","id":31,"method":"tools/call",
        "params":{"name":tool,"arguments":args},
    })).ok(200).json()["result"].clone();
    let inventory = |token| client.rpc(token, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .ok(200).json()["result"]["tools"].as_array().unwrap().iter()
        .filter_map(|tool| tool["name"].as_str().filter(|name| name.starts_with("hisyocode_app_")).map(str::to_owned))
        .collect::<Vec<_>>();
    assert_eq!(inventory(&read), ["hisyocode_app_windows", "hisyocode_app_observe"]);
    assert_eq!(inventory(&full).len(), 3);
    let windows = || call(&read, "hisyocode_app_windows", json!({}));
    let observe = |id, pid| call(&read, "hisyocode_app_observe", json!({"id":id,"pid":pid}));
    let click = |token, id, pid| call(token, "hisyocode_app_act", json!({
        "id":id,"pid":pid,"action":{"type":"click","button":"left","x":42,"y":18}
    }));

    assert_eq!(windows()["structuredContent"]["windows"], json!([]));
    assert_eq!(click(&full, 11, 9001)["content"][0]["text"], app_control::DENIED);
    control.allow(&editor).unwrap();
    let listing = windows()["structuredContent"].clone();
    assert_eq!(listing["apps"], json!([{"id":"editor","name":"Editor","allowed":true}]));
    assert_eq!(listing["windows"].as_array().unwrap().len(), 1);
    assert_eq!(listing["windows"][0]["window"]["pid"], 9001);
    assert_eq!(listing["windows"][0]["bounds"]["width"], 80);
    assert_eq!(observe(12, 9002)["content"][0]["text"], app_control::DENIED);
    assert_eq!(click(&read, 11, 9001)["content"][0]["text"], "権限がありません");
    let observed = observe(11, 9001);
    assert_eq!(observed["structuredContent"]["text"], "Document");
    assert_eq!(observed["content"][1], json!({"type":"image","mimeType":"image/png","data":"iVBORw=="}));
    let clicked = click(&full, 11, 9001);
    assert_eq!(clicked["isError"], false);
    assert_eq!(clicked["structuredContent"]["operation"]["operation"], "クリック");
    let history = control.history();
    assert_eq!(history[0].operation, "クリック");
    assert_eq!(history[1].operation, "画面の確認");
    assert_eq!(history[2].error, Some(app_control::DENIED));
    assert_eq!(clicked["structuredContent"]["operation"]["image"], json!(history[0].image));
    let png = history[0].image.as_ref().unwrap();
    assert!(png.exists());

    control.set_paused(true).unwrap();
    assert_eq!(click(&full, 11, 9001)["content"][0]["text"], app_control::PAUSED);
    assert_eq!(windows()["content"][0]["text"], app_control::PAUSED);
    assert_eq!(observe(11, 9001)["content"][0]["text"], app_control::PAUSED);
    control.set_paused(false).unwrap();
    assert_eq!(click(&full, 11, 9001)["isError"], false);
    control.clear_history();
    assert!(!png.exists());
}

#[test]
fn browser_tools_enforce_permissions_and_return_preview_results() {
    use hisyocode_core::desktop::browser_automation as browser;

    const SITE: &str = "http://localhost:5173";
    struct Preview {
        browser: browser::Browser,
        url: String,
        input: String,
        clicked: bool,
        scrolls: Vec<(i32, i32)>,
    }
    impl browser::Driver for Preview {
        fn execute(&mut self, request: browser::Request) {
            request.authorize(&self.url).unwrap();
            match &request.action {
                browser::Action::Navigate { url } => {
                    assert_eq!(self.browser.allows_navigation(url, true), Some(true));
                    self.url.clone_from(url);
                }
                browser::Action::Fill { selector, text } => {
                    assert_eq!(selector, "#name");
                    self.input.clone_from(text);
                }
                browser::Action::Click { selector } => {
                    assert_eq!(selector, "button");
                    self.clicked = true;
                }
                browser::Action::Scroll { x, y } => self.scrolls.push((*x, *y)),
                browser::Action::Observe => {
                    assert!(self.clicked);
                    assert_eq!(self.input, "tester");
                }
                _ => panic!("unexpected operation"),
            }
            request.finish(Ok((browser::Observation {
                url: self.url.clone(),
                title: "Local preview".into(),
                console: vec![browser::ConsoleEntry { level: "error".into(), message: "example error".into() }],
                ..browser::Observation::default()
            }, None)));
        }
    }

    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let client = Client::start(Authorization::persisted(&home), FakeScript::new("native"));
    let read = client.auth.issue_bearer("reader", Scope::Read, client.now()).unwrap();
    let write = client.auth.issue_bearer("operator", Scope::Supervised, client.now()).unwrap();
    let browser = browser::Browser::default();
    browser.connect(&home);
    browser.set_sites(browser::Sites::from([(SITE.into(), true)]));

    let state = client.call(&read, "browser_state", json!({}));
    assert_eq!(state["structuredContent"]["sites"][SITE], true);
    assert_eq!(state["structuredContent"]["takeover"], false);
    let listing = client.rpc(&read, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).json();
    let tools = listing["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "hisyocode_browser_logs"));
    assert!(!tools.iter().any(|tool| tool["name"] == "hisyocode_browser_act"));
    for (tool, args) in [
        ("browser_open", json!({"url":SITE})),
        ("browser_act", json!({"action":"observe"})),
    ] {
        let denied = client.call(&read, tool, args);
        assert_eq!(denied["isError"], true);
        assert_eq!(denied["content"][0]["text"], "権限がありません");
    }
    let denied = client.call(&write, "browser_open", json!({"url":"http://localhost:5174"}));
    assert_eq!(denied["content"][0]["text"], browser::NOT_ALLOWED);
    let unsafe_url = client.call(&write, "browser_open", json!({"url":"file:///tmp/test"}));
    assert_eq!(unsafe_url["content"][0]["text"], browser::BAD_URL);
    let arbitrary_script = client.call(&write, "browser_act", json!({"action":"evaluate","script":"1+1"}));
    assert_eq!(arbitrary_script["isError"], true);

    let mut driver = Preview {
        browser: browser.clone(),
        url: SITE.into(),
        input: String::new(),
        clicked: false,
        scrolls: Vec::new(),
    };
    for (tool, args, action) in [
        ("browser_open", json!({"url":SITE}), "navigate"),
        ("browser_act", json!({"action":"fill","selector":"#name","text":"tester"}), "fill"),
        ("browser_act", json!({"action":"click","selector":"button"}), "click"),
        ("browser_act", json!({"action":"scroll","y":600}), "scroll"),
        ("browser_act", json!({"action":"scroll","x":120}), "scroll"),
        ("browser_act", json!({"action":"observe"}), "observe"),
    ] {
        let response = std::thread::scope(|thread| {
            let result = thread.spawn(|| client.call(&write, tool, args));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !browser.state().busy {
                assert!(std::time::Instant::now() < deadline, "MCP request was not queued");
                std::thread::yield_now();
            }
            browser.dispatch(&mut driver);
            result.join().unwrap()
        });
        assert_eq!(response["isError"], false, "{response}");
        let structured = &response["structuredContent"];
        assert_eq!(structured["url"], format!("{SITE}/"));
        assert_eq!(structured["title"], "Local preview");
        assert_eq!(structured["operation"]["action"], action);
        assert_eq!(structured["operation"]["console_errors"], 1);
    }
    assert_eq!(driver.scrolls, [(0, 600), (120, 0)]);
    browser.set_takeover(true);
    assert_eq!(client.call(&write, "browser_act", json!({"action":"observe"}))["content"][0]["text"], browser::TAKEN_OVER);
    let history = client.call(&read, "browser_logs", json!({}));
    let rows = history["structuredContent"]["operations"].as_array().unwrap();
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[0]["action"], "observe");
    assert_eq!(rows[0]["console"][0]["message"], "example error");
    assert!(!history.to_string().contains("tester"));
}

#[test]
fn settings_tools_inventory_validation_and_permissions() {
    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    const JUDGE_KEY_ID: &str = "finish-archive-key";
    const FIXTURE_SECRET: &str = "fixture-finish-archive-credential";
    hisyocode_core::automation::finish_judge::Provider::default().save_key(&home, FIXTURE_SECRET).unwrap();
    let client = Client::start(Authorization::persisted(&home), FakeScript::new("native"));
    let read = client.auth.issue_bearer("reader", Scope::Read, client.now()).unwrap();
    let supervised = client.auth.issue_bearer("operator", Scope::Supervised, client.now()).unwrap();
    let full = client.auth.issue_bearer("owner", Scope::Full, client.now()).unwrap();
    let rpc = |token: &str, tool: &str, args: Value| client.rpc(token, json!({
        "jsonrpc":"2.0","id":31,"method":"tools/call",
        "params":{"name":tool,"arguments":args},
    })).ok(200).json()["result"].clone();
    let list = rpc(&read, "hisyocode_settings_list", json!({}));
    let values = &list["structuredContent"];
    assert_eq!(values["categories"].as_array().unwrap().len(), 11);
    let settings = values["settings"].as_array().unwrap();
    for page in hisyocode_core::settings_catalog::Page::ALL {
        for group in page.groups() {
            if let hisyocode_core::settings_catalog::Group::Settings(_, entries) = group {
                for row in *entries {
                    assert!(settings.iter().any(|setting| setting["id"] == row.0), "missing {}", row.0);
                }
            }
        }
    }
    assert!(settings.iter().all(|row| row["access"] != "writable"));
    let full_inventory = rpc(&full, "hisyocode_settings_list", json!({}));
    let values = &full_inventory["structuredContent"];
    let full_settings = values["settings"].as_array().unwrap();
    for inventory in [settings, full_settings] {
        let key = inventory.iter().find(|row| row["id"] == JUDGE_KEY_ID).unwrap();
        assert_eq!(key["access"], "desktop_only");
        assert_eq!(key["value"], json!({"configured":true}));
        assert!(!serde_json::to_string(inventory).unwrap().contains(FIXTURE_SECRET));
    }
    assert_eq!(rpc(&full, "hisyocode_settings_set", json!({"id":JUDGE_KEY_ID,"value":"replacement"}))["isError"], true);
    let writable = full_settings.iter().filter(|row| row["access"] == "writable").count();
    eprintln!("settings: {} rows, {writable} writable; {}", full_settings.len(), values["coverage"]);
    assert!(writable >= 30);
    assert!(full_settings.iter().any(|row| row["id"] == "mcp" && row["value"]["running"] == true));
    assert!(settings.iter().any(|row| row["id"] == "project.identity" && row["access"] == "requires_workspace"));
    assert!(!list.to_string().contains(&full));
    assert!(!list.to_string().contains(&read));
    let patch = json!({"id":"text-size","value":"large"});
    for token in [&read, &supervised] {
        assert_eq!(rpc(token, "hisyocode_settings_set", patch.clone())["isError"], true);
    }
    assert_eq!(rpc(&full, "hisyocode_settings_set", json!({"id":"text-size","value":"other"}))["isError"], true);
    let result = rpc(&full, "hisyocode_settings_set", patch);
    assert_eq!(result["structuredContent"]["setting"]["value"], "large");
    assert_eq!(hisyocode_core::ui_prefs::load(&home).text_size, hisyocode_core::ui_prefs::TextSize::Large);
    let readback = rpc(&read, "hisyocode_settings_list", json!({"id":"text-size","category":"general"}));
    assert_eq!(readback["structuredContent"]["settings"][0]["value"], "large");
    for id in ["default-permission", "mcp", "listen-scope", "keys.reset", "settings.resetProject"] {
        assert_eq!(rpc(&full, "hisyocode_settings_set", json!({"id":id,"value":true}))["isError"], true);
    }
    assert_eq!(rpc(&full, "hisyocode_settings_list", json!({"remote":"unrequested"}))["isError"], true);
    assert_eq!(rpc(&full, "hisyocode_settings_list", json!({"workspace":9999}))["isError"], true);
    let folder = home.join("project");
    std::fs::create_dir(&folder).unwrap();
    let mut workspaces = hisyocode_core::project::workspaces::Workspaces::default();
    workspaces.put(hisyocode_core::project::workspaces::Workspace {
        name: "Project".into(), folder: folder.to_string_lossy().into_owned(), ..Default::default()
    });
    workspaces.save(&home).unwrap();
    let result = rpc(&full, "hisyocode_settings_set", json!({
        "workspace":1,"id":"features.toggleAutoWorktree","value":true,
    }));
    assert_eq!(result["structuredContent"]["setting"]["value"], true);
    let read_back = rpc(&read, "hisyocode_settings_list", json!({"id":"features.toggleAutoWorktree"}));
    assert_eq!(read_back["structuredContent"]["settings"][0]["value"], false);
    let invalid = rpc(&full, "hisyocode_settings_set", json!({"workspace":1,"id":"text-size","value":"small"}));
    assert_eq!(invalid["isError"], true);
}

#[test]
fn full_access_can_manage_only_the_selected_mcp_connection() {
    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let client = Client::start(Authorization::persisted(&home), FakeScript::new("native"));
    let reader = client.auth.issue_bearer("reader", Scope::Read, client.now()).unwrap();
    let operator = client.auth.issue_bearer("operator", Scope::Supervised, client.now()).unwrap();
    let owner = client.auth.issue_bearer("owner", Scope::Full, client.now()).unwrap();
    let rpc = |token: &str, tool: &str, args: Value| client.rpc(token, json!({
        "jsonrpc":"2.0","id":31,"method":"tools/call",
        "params":{"name":tool,"arguments":args},
    })).ok(200).json()["result"].clone();
    let connections = |token: &str| {
        rpc(token, "hisyocode_settings_list", json!({"id":"mcp"}))
            ["structuredContent"]["settings"][0]["value"]["clients"].clone()
    };
    let public = connections(&reader);
    assert!(public.as_array().unwrap().iter().all(|row| row.get("grant_id").is_none()));
    let inventory = connections(&owner);
    let grant_id = inventory.as_array().unwrap().iter()
        .find(|row| row["name"] == "operator").unwrap()["grant_id"].as_str().unwrap();
    let patch = |scope| json!({"id":"mcp","value":{"grant_id":grant_id,"scope":scope}});
    let revoke = json!({"id":"mcp","value":{"grant_id":grant_id,"revoke":true}});
    for token in [&reader, &operator] {
        assert_eq!(rpc(token, "hisyocode_settings_set", patch("full"))["isError"], true);
        assert_eq!(rpc(token, "hisyocode_settings_set", revoke.clone())["isError"], true);
    }
    assert_eq!(rpc(&owner, "hisyocode_settings_set", json!({"id":"mcp","value":{
        "grant_id":grant_id,"scope":"full","revoke":true
    }}))["isError"], true);
    assert_eq!(rpc(&owner, "hisyocode_settings_set", json!({"id":"mcp","value":{
        "grant_id":"missing","scope":"full"
    }}))["isError"], true);
    let result = rpc(&owner, "hisyocode_settings_set", patch("full"));
    assert_eq!(result["structuredContent"]["setting"]["value"]["scope"], "full");
    assert!(connections(&operator).as_array().unwrap().iter().any(|row| {
        row["name"] == "operator" && row["scope"] == "full" && row["grant_id"] == grant_id
    }));
    let result = rpc(&owner, "hisyocode_settings_set", patch("supervised"));
    assert_eq!(result["isError"], false);
    assert_eq!(rpc(&operator, "hisyocode_settings_set", patch("full"))["isError"], true);
    let removed = rpc(&owner, "hisyocode_settings_set", revoke);
    assert_eq!(removed["structuredContent"]["setting"]["value"]["revoked"], true);
    client.rpc(&operator, json!({"jsonrpc":"2.0","id":32,"method":"tools/list"})).ok(401);
    assert!(!connections(&owner).as_array().unwrap().iter().any(|row| row["grant_id"] == grant_id));
    assert!(connections(&owner).as_array().unwrap().iter().any(|row| {
        row["name"] == "reader" && row["scope"] == "read"
    }));
}

#[test]
fn every_tool_runs_with_fake_owned_threads_and_enforces_scope() {
    let _isolation = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let mut script = FakeScript::new("fake-native");
    script.rules.push(FakeRule {
        text: "begin".into(),
        events: vec![
            AgentEvent::Status {
                status: RunStatus::Running,
            },
            AgentEvent::TurnStarted {
                turn_id: "1".into(),
            },
            AgentEvent::Approval {
                request: ApprovalRequest {
                    id: "approve".into(),
                    turn_id: "1".into(),
                    item_id: None,
                    kind: ApprovalKind::Command {
                        command: "fake command".into(),
                        cwd: "example".into(),
                    },
                    detail: None, reason: None, diff: None,
                },
            },
            AgentEvent::TurnCompleted {
                turn_id: "1".into(),
                outcome: TurnOutcome::Completed,
            },
            AgentEvent::Status {
                status: RunStatus::Idle,
            },
        ],
    });
    script.rules.push(FakeRule {
        text: "again".into(),
        events: vec![
            AgentEvent::Status {
                status: RunStatus::Running,
            },
            AgentEvent::TurnCompleted {
                turn_id: "2".into(),
                outcome: TurnOutcome::Completed,
            },
            AgentEvent::Status {
                status: RunStatus::Idle,
            },
        ],
    });
    script.rules.push(FakeRule {
        text: "failed".into(),
        events: vec![
            AgentEvent::Status { status: RunStatus::Running },
            AgentEvent::TurnStarted { turn_id: "3".into() },
            AgentEvent::TurnCompleted {
                turn_id: "3".into(),
                outcome: TurnOutcome::Failed { message: "x".into() },
            },
            AgentEvent::Status { status: RunStatus::Idle },
        ],
    });
    let client = Client::start(Authorization::memory(), script);
    let mut workspaces = hisyocode_core::project::workspaces::Workspaces::default();
    workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: home.to_string_lossy().into_owned(),
        name: "qa".into(),
        ..Default::default()
    });
    workspaces.save(&home).unwrap();
    let read = client
        .auth
        .issue_bearer("reader", Scope::Read, client.now())
        .unwrap();
    let supervised = client
        .auth
        .issue_bearer("supervised", Scope::Supervised, client.now())
        .unwrap();
    let full = client
        .auth
        .issue_bearer("full", Scope::Full, client.now())
        .unwrap();
    let args = json!({"workspace":1,"provider":"fake","prompt":"begin"});
    let ok = |token: &str, name: &str, args: Value| {
        let out = client.call(token, name, args);
        assert_eq!(out["isError"], false, "{name}: {out}");
        serde_json::from_str::<Value>(out["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(
        ok(&read, "workspace_list", json!({}))["workspaces"][0]["name"],
        "qa"
    );
    assert_eq!(
        ok(&read, "providers_list", json!({}))["providers"][0]["id"],
        "fake"
    );
    assert_eq!(
        client.call(&read, "thread_launch", args.clone())["isError"],
        true
    );
    let bypass = json!({"folder":home,"provider":"fake","prompt":"begin","permission_mode":"full_access"});
    assert_eq!(
        client.call(&supervised, "thread_launch", bypass)["isError"],
        false
    );
    let review = json!({"folder":home,"provider":"codex","prompt":"begin","permission_mode":"auto_review"});
    assert_eq!(client.call(&supervised, "thread_launch", review)["isError"], true);
    let wrong_provider = json!({"folder":home,"provider":"fake","prompt":"begin","permission_mode":"auto_review"});
    assert_eq!(client.call(&full, "thread_launch", wrong_provider)["isError"], false);
    let launched = ok(&supervised, "thread_launch", args);
    let id = launched["thread_id"].as_str().unwrap();
    let split = json!({"thread_id":id,"request":"Ship it","instructions":"Read only",
        "steps":[{"title":"Research","task":"Find the source","provider":"fake","order":1}]});
    assert_eq!(client.call(&read, "work_split_draft", split.clone())["isError"], true);
    let draft = ok(&supervised, "work_split_draft", split);
    assert_eq!(draft["parent"], id);
    let splits = ok(&read, "work_split_list", json!({"thread_id":id}));
    assert_eq!(splits["plans"][0]["plan"]["id"], draft["plan_id"]);
    assert_eq!(splits["plans"][0]["plan"]["started"], false);
    assert_eq!(splits["plans"][0]["plan"]["instructions"], "Read only");
    assert_eq!(splits["plans"][0]["plan"]["steps"][0]["state"], "waiting");
    let waiting = ok(
        &read,
        "thread_wait",
        json!({"thread_id":id,"after_seq":0,"timeout_ms":2000}),
    );
    assert_eq!(waiting["reason"], "approval");
    let listed = ok(
        &read,
        "thread_list",
        json!({"workspace":1,"state":"要対応","limit":1}),
    );
    assert_eq!(listed["threads"][0]["thread_id"], id);
    let history = ok(
        &read,
        "thread_read",
        json!({"thread_id":id,"offset":0,"limit":1}),
    );
    assert_eq!(history["pending_approvals"][0]["id"], "approve");
    assert_eq!(history["turns"].as_array().unwrap().len(), 1);
    let approve = json!({"thread_id":id,"approval_id":"approve","decision":"accept"});
    assert_eq!(
        client.call(&supervised, "approval_respond", approve.clone())["isError"],
        true
    );
    ok(&full, "approval_respond", approve);
    let completed = ok(
        &read,
        "thread_wait",
        json!({"thread_id":id,"after_seq":waiting["next_seq"],"timeout_ms":2000}),
    );
    assert_eq!(completed["reason"], "turn_end");
    let sent = ok(
        &supervised,
        "thread_send",
        json!({"thread_id":id,"prompt":"again"}),
    );
    assert_eq!(
        ok(
            &read,
            "thread_wait",
            json!({"thread_id":id,"after_seq":sent["after_seq"],"timeout_ms":2000})
        )["reason"],
        "turn_end"
    );
    assert_eq!(
        ok(
            &read,
            "thread_wait",
            json!({"thread_id":id,"after_seq":u64::MAX,"timeout_ms":0})
        )["reason"],
        "timeout"
    );
    let failed = ok(&supervised, "thread_launch", json!({"workspace":1,"provider":"fake","prompt":"failed"}));
    let failed_id = failed["thread_id"].as_str().unwrap();
    let failed_wait = ok(&read, "thread_wait", json!({"thread_id":failed_id,"after_seq":0,"timeout_ms":2000}));
    assert_eq!(failed_wait["reason"], "turn_end");
    assert_eq!(failed_wait["last_error"], "x");
    // The history has not been saved yet; the running process already knows.
    for row in ok(&read, "thread_list", json!({"state":"要対応"}))["threads"].as_array().unwrap().iter()
        .filter(|row| row["thread_id"] == failed_id).chain([&ok(&read, "thread_read", json!({"thread_id":failed_id}))])
    {
        assert_eq!((&row["state"], &row["last_error"]), (&json!("要対応"), &json!("x")));
    }
    let saved_id = ThreadId(failed_id.into());
    hisyocode_core::event_replay::persist(
        &home,
        &hisyocode_core::agent::ThreadEvent {
            thread_id: saved_id,
            seq: 1,
            at_ms: 1,
            event: AgentEvent::TurnCompleted {
                turn_id: "3".into(),
                outcome: TurnOutcome::Failed { message: "x".into() },
            },
        },
        Some(&hisyocode_core::event_replay::MetaHint {
            agent: "fake".into(),
            cwd: Some(home.to_string_lossy().into_owned()),
            location: Some(hisyocode_core::agent::location::Location::Native),
            title: Some("failed".into()),
            ..Default::default()
        }),
    ).unwrap();
    let failed_list = ok(&read, "thread_list", json!({"workspace":1,"state":"要対応","limit":10}));
    let failed_row = failed_list["threads"].as_array().unwrap().iter().find(|row| row["thread_id"] == failed_id).unwrap();
    assert_eq!(failed_row["state"], "要対応");
    assert_eq!(failed_row["last_error"], "x");
    let failed_read = ok(&read, "thread_read", json!({"thread_id":failed_id}));
    assert_eq!(failed_read["state"], "要対応");
    assert_eq!(failed_read["last_error"], "x");
    assert_eq!(ok(&supervised, "thread_stop", json!({"thread_id":failed_id}))["ok"], true);
    let restarted = Client::start(Authorization::memory(), FakeScript::new("restarted"));
    let restarted_read = restarted.auth.issue_bearer("reader", Scope::Read, restarted.now()).unwrap();
    let after_restart = restarted.call(&restarted_read, "thread_list", json!({"workspace":1,"limit":10}));
    let rows = &after_restart["structuredContent"]["threads"];
    let saved = rows.as_array().unwrap().iter().find(|row| row["thread_id"] == failed_id).unwrap_or_else(|| panic!("{after_restart}"));
    assert_eq!(saved["state"], "要対応");
    assert_eq!(saved["last_error"], "x");
    assert_eq!(
        client.call(&read, "thread_stop", json!({"thread_id":id}))["isError"],
        true
    );
    assert_eq!(
        ok(&supervised, "thread_stop", json!({"thread_id":id}))["ok"],
        true
    );
}

/// 新しい Claude スレッドの最初の本文は、承認方法を送り直さずに渡す。
/// 既存スレッドへの thread_send は、これまでどおり承認ありを指定して送る。
#[test]
fn mcp_launch_hands_the_first_claude_prompt_over_without_resending_the_permission_mode() {
    let _isolation = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let mut script = FakeScript::new("claude-native");
    // 実物の Claude と同じ名前で動かす。台本アダプタは送信時の承認方法の指定を受け付けないので、
    // 起動直後に承認方法を送ると、修正前と同じく起動が失敗する。
    script.provider_id = Some("claude".into());
    script.rules.push(FakeRule {
        text: "hello".into(),
        events: vec![
            AgentEvent::Status { status: RunStatus::Running },
            AgentEvent::TurnStarted { turn_id: "1".into() },
            AgentEvent::TurnCompleted { turn_id: "1".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Status { status: RunStatus::Idle },
        ],
    });
    let client = Client::start(Authorization::memory(), script);
    let mut workspaces = hisyocode_core::project::workspaces::Workspaces::default();
    workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: home.to_string_lossy().into_owned(),
        name: "qa".into(),
        ..Default::default()
    });
    workspaces.save(&home).unwrap();
    let read = client.auth.issue_bearer("reader", Scope::Read, client.now()).unwrap();
    let supervised = client.auth.issue_bearer("supervised", Scope::Supervised, client.now()).unwrap();
    let launched = client.call(
        &supervised,
        "thread_launch",
        json!({"workspace":1,"provider":"claude","model":"opus","effort":"high","prompt":"hello"}),
    );
    assert_eq!(launched["isError"], false, "{launched}");
    let id = launched["structuredContent"]["thread_id"].as_str().unwrap().to_owned();
    let done = client.call(&read, "thread_wait", json!({"thread_id":id,"after_seq":0,"timeout_ms":2000}));
    let content = |out: &Value| serde_json::from_str::<Value>(out["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(content(&done)["reason"], "turn_end", "{done}");
    let history = client.call(&read, "thread_read", json!({"thread_id":id,"offset":0,"limit":5}));
    let page = content(&history);
    let turns = page["turns"].as_array().unwrap();
    assert!(turns.iter().any(|turn| turn["items"].as_array().unwrap().iter()
        .any(|item| item["UserMessage"]["text"] == "hello")), "{history}");
    // 既存スレッドへの送信は承認ありを指定するので、台本アダプタでは断られる（強制は残っている）。
    let sent = client.call(&supervised, "thread_send", json!({"thread_id":id,"prompt":"hello"}));
    assert_eq!(sent["isError"], true, "{sent}");
}

#[test]
fn mcp_launch_uses_saved_account_unless_account_is_explicit() {
    let _isolation = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    for name in ["new-claude", "work"] {
        std::fs::create_dir_all(home.join(".hisyocode/claude-profiles").join(name)).unwrap();
    }
    hisyocode_core::providers::account_profiles::remember_claude(
        &home, &hisyocode_core::agent::location::Location::Native, Some("new-claude"),
    ).unwrap();
    let mut script = FakeScript::new("claude-native");
    script.provider_id = Some("claude".into());
    let client = Client::start(Authorization::memory(), script);
    let mut workspaces = hisyocode_core::project::workspaces::Workspaces::default();
    workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: home.to_string_lossy().into_owned(),
        name: "qa".into(),
        ..Default::default()
    });
    workspaces.save(&home).unwrap();
    let full = client.auth.issue_bearer("full", Scope::Full, client.now()).unwrap();

    let launch = |account: Option<&str>| {
        let mut args = json!({
            "workspace":1,"provider":"claude","permission_mode":"auto","prompt":"hello"
        });
        if let Some(account) = account {
            args["account"] = json!(account);
        }
        client.call(&full, "thread_launch", args)
    };
    let named = launch(Some("work"));
    assert_eq!(named["isError"], false, "{named}");
    assert_eq!(named["structuredContent"]["account"], "work", "{named}");
    let remembered = launch(None);
    assert_eq!(remembered["isError"], false, "{remembered}");
    assert_eq!(remembered["structuredContent"]["account"], "new-claude", "{remembered}");

    let parent_id = named["structuredContent"]["thread_id"].as_str().unwrap();
    hisyocode_core::event_replay::save_meta(&home, &hisyocode_core::event_replay::ThreadMeta {
        side_session: false,
        account_profile: Some("work".into()), thread_id: parent_id.into(), agent: "claude".into(),
        cwd: Some(home.to_string_lossy().into_owned()),
        location: Some(hisyocode_core::agent::location::Location::Native),
        title: None, native_session_id: None, model: None, parent: None,
    }).unwrap();
    let inherited = client.call(&full, "thread_launch", json!({
        "workspace":1,"provider":"claude","permission_mode":"auto","prompt":"hello",
        "parent_thread_id":parent_id
    }));
    assert_eq!(inherited["isError"], false, "{inherited}");
    assert_eq!(inherited["structuredContent"]["account"], "work", "{inherited}");
    let explicit_wins = client.call(&full, "thread_launch", json!({
        "workspace":1,"provider":"claude","permission_mode":"auto","prompt":"hello",
        "parent_thread_id":parent_id,"account":""
    }));
    assert_eq!(explicit_wins["isError"], false, "{explicit_wins}");
    assert_eq!(explicit_wins["structuredContent"]["account"], Value::Null, "{explicit_wins}");

    hisyocode_core::event_replay::save_meta(&home, &hisyocode_core::event_replay::ThreadMeta {
        side_session: false,
        account_profile: Some("work".into()), thread_id: parent_id.into(), agent: "codex".into(),
        cwd: Some(home.to_string_lossy().into_owned()),
        location: Some(hisyocode_core::agent::location::Location::Native),
        title: None, native_session_id: None, model: None, parent: None,
    }).unwrap();
    let wrong_provider = client.call(&full, "thread_launch", json!({
        "workspace":1,"provider":"claude","permission_mode":"auto","prompt":"hello",
        "parent_thread_id":parent_id
    }));
    assert_eq!(wrong_provider["isError"], true, "{wrong_provider}");
    assert_eq!(wrong_provider["content"][0]["text"], "親スレッドとプロバイダーが違います");

    let default = launch(Some(""));
    assert_eq!(default["isError"], false, "{default}");
    assert_eq!(default["structuredContent"]["account"], Value::Null, "{default}");
    let remembered_default = launch(None);
    assert_eq!(remembered_default["isError"], false, "{remembered_default}");
    assert_eq!(remembered_default["structuredContent"]["account"], "new-claude", "{remembered_default}");

    let missing_parent = client.call(&full, "thread_launch", json!({
        "workspace":1,"provider":"claude","permission_mode":"auto","prompt":"hello",
        "parent_thread_id":"missing-thread"
    }));
    assert_eq!(missing_parent["isError"], true, "{missing_parent}");
    assert_eq!(missing_parent["content"][0]["text"], "親スレッドが見つかりません");
}

/// 最初の送信に失敗した起動では、本文のないスレッドだけを一覧から隠す。
#[test]
fn failed_launch_hides_only_threads_without_a_prompt() {
    let _isolation = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    // 会話ごとに別の native ID にして、一覧のキーが重ならないようにする。
    let supervisor_for = |native: &str| {
        let mut script = FakeScript::new(native);
        script.rules.push(FakeRule {
            text: "hello".into(),
            events: vec![
                AgentEvent::Status { status: RunStatus::Running },
                AgentEvent::TurnStarted { turn_id: "1".into() },
                AgentEvent::TurnCompleted { turn_id: "1".into(), outcome: TurnOutcome::Completed },
                AgentEvent::Status { status: RunStatus::Idle },
            ],
        });
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        hisyocode_core::event_replay::persist_supervised(home.clone(), &supervisor);
        supervisor
    };
    let start = |supervisor: &Supervisor| supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: home.clone(),
        location: Default::default(),
        additional_folders: Vec::new(),
        model: None,
        effort: None,
        permission_mode: PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        service_tier: None,
        fork_from_native_id: None,
    }).unwrap();
    let hidden = |supervisor: &Supervisor, id: &ThreadId| {
        let session = hisyocode_core::event_replay::replay_with_supervisor(&home, &id.0, Some(supervisor)).unwrap();
        let store = hisyocode_core::threads::MetaStore::load(&home).unwrap();
        hisyocode_core::threads::is_deleted(store.threads.get(&hisyocode_core::threads::ThreadKey::of(&session)))
    };

    let with_prompt = supervisor_for("native-sent");
    let sent = start(&with_prompt);
    with_prompt.send(&sent, "hello").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while with_prompt.events_since(&sent, 0).unwrap().events.iter()
        .all(|event| !matches!(event.event, AgentEvent::TurnCompleted { .. }))
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    with_prompt.stop(&sent).unwrap();
    hisyocode_core::agent::launch::hide_if_empty(&with_prompt, &home, &sent);
    assert!(!hidden(&with_prompt, &sent));

    let without_prompt = supervisor_for("native-empty");
    let empty = start(&without_prompt);
    without_prompt.stop(&empty).unwrap();
    hisyocode_core::agent::launch::hide_if_empty(&without_prompt, &home, &empty);
    assert!(hidden(&without_prompt, &empty));
    assert!(!hidden(&with_prompt, &sent));
}
