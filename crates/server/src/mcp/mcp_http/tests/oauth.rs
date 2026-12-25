use super::*;

pub(super) fn registration(client: &Client, name: &str, redirect: &str) -> String {
    let body = json!({"client_name":name,"redirect_uris":[redirect],"token_endpoint_auth_method":"none",
        "grant_types":["authorization_code","refresh_token"],"response_types":["code"]});
    client
        .request(
            "POST",
            "/oauth/register",
            "application/json",
            &body.to_string(),
            &[],
        )
        .ok(201)
        .json()["client_id"]
        .as_str()
        .unwrap()
        .into()
}

pub(super) fn start_consent(client: &Client, id: &str, redirect: &str, challenge: &str) -> Response {
    let query = encode(&[
        ("client_id", id),
        ("redirect_uri", redirect),
        ("response_type", "code"),
        ("code_challenge_method", "S256"),
        ("code_challenge", challenge),
        ("state", "the state"),
        ("resource", &format!("{}/mcp", client.origin())),
    ]);
    client.request("GET", &format!("/oauth/authorize?{query}"), "", "", &[])
}

#[test]
fn oauth_browser_consent_preserves_origin_for_each_listener() {
    let _home = crate::backend::IsolatedHome::new();
    let mut bind_ips = vec![Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED];
    bind_ips.extend(
        hisyocode_core::sys::listen_ips().unwrap_or_default()
            .into_iter()
            .filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
            .filter(|ip| {
                let [first, second, ..] = ip.octets();
                ip.is_private() || (first == 100 && (64..=127).contains(&second))
            }),
    );
    for bind_ip in bind_ips {
        let mut client =
            Client::bind(Authorization::memory(), FakeScript::new("native"), bind_ip);
        let port = client.addr.port();
        for origin in [
            format!("http://127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
            "https://hisyocode.test.ts.net".into(),
        ] {
            client.origin = origin;
            let redirect = "http://127.0.0.1:17001/callback";
            let id = registration(&client, "Browser client", redirect);
            let verifier = "a".repeat(43);
            let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
            let page = start_consent(&client, &id, redirect, &challenge);
            page.ok(200);
            let request = request_id(&page);
            let consent =
                encode(&[("request", request), ("scope", "read"), ("action", "allow")]);
            let post = |origin| {
                client.request(
                    "POST",
                    "/oauth/consent",
                    "application/x-www-form-urlencoded",
                    &consent,
                    &[("Origin", origin)],
                )
            };
            for origin in ["https://foreign.example", "null"] {
                let response = post(origin);
                response.ok(403);
                assert_eq!(response.headers["content-type"], "text/html; charset=utf-8");
                assert!(response
                    .body
                    .contains("このページからは許可できません。hisyocode から開き直してください"));
            }
            // A form navigation under no-referrer sends an opaque Origin.
            let policy = page.headers["referrer-policy"].as_str();
            let browser_origin = if policy == "no-referrer" {
                "null"
            } else {
                client.origin()
            };
            let consent = post(browser_origin);
            assert_eq!(
                consent.status,
                303,
                "bind={bind_ip} origin={} policy={policy} body={}",
                client.origin(),
                consent.body
            );
            assert_eq!(policy, "strict-origin");

            let continuation = &consent.headers["location"];
            client.request("GET", continuation, "", "", &[]).ok(200);
            client.auth.decide(request, true, client.now()).unwrap();
            let callback = client.request("GET", continuation, "", "", &[]);
            callback.ok(302);
            assert_eq!(callback.headers["referrer-policy"], "no-referrer");
            let callback: Fields = Url::parse(&callback.headers["location"])
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect();
            assert_eq!(callback["iss"], client.origin());
            let tokens = client.form(
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &id),
                    ("code", &callback["code"]),
                    ("redirect_uri", redirect),
                    ("code_verifier", &verifier),
                    ("resource", &format!("{}/mcp", client.origin())),
                ],
            );
            assert!(tokens.ok(200).json()["access_token"].is_string());
        }
        if !bind_ip.is_loopback() && !bind_ip.is_unspecified() {
            client.addr = SocketAddr::from((bind_ip, port));
            client.origin = format!("http://{}", client.addr);
            let lan = client.request("GET", SERVER_META, "", "", &[]);
            assert_eq!(lan.ok(404).json()["error"], "https_required");
            let spoofed = client.request(
                "GET",
                SERVER_META,
                "",
                "",
                &[("Host", "hisyocode.test.ts.net")],
            );
            assert_eq!(spoofed.ok(403).json()["error"], "invalid_origin");
        }
    }
}

#[test]
fn oauth_decline_and_revocation_invalidate_an_active_session() {
    let _home = crate::backend::IsolatedHome::new();
    let client = Client::start(Authorization::memory(), FakeScript::new("native"));
    let redirect = "http://localhost:17001/callback";
    let id = registration(&client, "test", redirect);
    let verifier = "a".repeat(43);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
    let consent = |allow| {
        let page = start_consent(&client, &id, redirect, &challenge);
        let request = request_id(&page);
        let response =
            client.form("/oauth/consent", &[("request", request), ("scope", "read")]);
        client.auth.decide(request, allow, client.now()).unwrap();
        let redirect =
            client.request("GET", &response.ok(303).headers["location"], "", "", &[]);
        let uri = Url::parse(&redirect.ok(302).headers["location"]).unwrap();
        uri.query_pairs().into_owned().collect::<Fields>()
    };
    assert_eq!(consent(false)["error"], "access_denied");
    let code = &consent(true)["code"];
    let tokens = client
        .form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &id),
                ("code", code),
                ("redirect_uri", redirect),
                ("code_verifier", &verifier),
            ],
        )
        .ok(200)
        .json();
    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let listed = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    assert_eq!(client.rpc(access, listed.clone()).status, 200);
    assert_eq!(
        client
            .form("/oauth/revoke", &[("client_id", &id), ("token", refresh)])
            .status,
        200
    );
    assert_eq!(client.rpc(access, listed).status, 401);
    assert!(client.auth.grants(client.now()).unwrap().is_empty());
}

#[test]
fn bearer_survives_restart_and_expiry_is_preserved() {
    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let auth = Authorization::persisted(&home);
    let token = auth.issue_bearer("test", Scope::Read, now).unwrap();
    let id = auth.grants(now).unwrap().remove(0).id;
    drop(auth);
    let auth = Authorization::persisted(&home);
    assert_eq!(
        auth.authenticate(&token, "http://127.0.0.1/mcp", now, true)
            .unwrap(),
        Some(Scope::Read)
    );
    assert_eq!(
        auth.authenticate(
            &token,
            "http://127.0.0.1/mcp",
            now + Duration::from_secs(30 * 24 * 3600),
            false
        )
        .unwrap(),
        None
    );
    auth.revoke(&id).unwrap();
    assert_eq!(
        auth.authenticate(&token, "http://127.0.0.1/mcp", now, false)
            .unwrap(),
        None
    );
}
