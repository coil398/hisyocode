use super::*;

pub(super) fn http_exchange(port: u16, raw: &str) -> (u16, Vec<u8>) {
    let mut stream = match TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
        Ok(stream) => stream,
        Err(_) => panic!("mismatch"),
    };
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        panic!("mismatch");
    }
    if stream.write_all(raw.as_bytes()).is_err() || stream.flush().is_err() {
        panic!("mismatch");
    }
    let mut buf = Vec::new();
    match stream.read_to_end(&mut buf) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut => {}
        Err(_) => panic!("mismatch"),
    }
    let split = match buf.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(split) => split,
        None => panic!("mismatch: {buf:?}"),
    };
    let head = std::str::from_utf8(&buf[..split]).unwrap_or_else(|_| panic!("mismatch"));
    let status: u16 = match head.split_whitespace().nth(1) {
        Some(status) => status.parse().unwrap_or_else(|_| panic!("mismatch")),
        None => panic!("mismatch"),
    };
    (status, buf[split + 4..].to_vec())
}

#[test]
fn automation_webhook_uses_the_server_http_listener() {
    use hisyocode_core::{agent::location::Location, automation::{Rule, Store, Trigger},
        terminal::ProjectDirectory};
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let store = Store::new(home.path());
    let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
    let mut rule = Rule::new(&project);
    rule.name = "Webhook workflow".into();
    rule.trigger = Trigger::Webhook;
    store.create_rule(rule.clone()).unwrap();
    let (server, _) = started_with(backend);
    let port = server.local_addr().port();
    let path = format!("/webhook/{}", rule.id);
    let failed = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{{}}");
    assert_eq!(http_exchange(port, &failed).0, 401);
    let signed = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\n\r\n{{}}", rule.secret());
    let (status, body) = http_exchange(port, &signed);
    assert_eq!(status, 202);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["queued"], true);
    assert_eq!(http_exchange(port, &signed).0, 202);
    assert_eq!(store.snapshot().unwrap().runs.len(), 1);
    let oversized = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        crate::automation_http::MAX_BODY + 1);
    assert_eq!(http_exchange(port, &oversized).0, 413);
}

pub(super) fn http_pair(port: u16, code: &PairingCode, scope: &str) -> (u16, serde_json::Value) {
    let raw = format!(
        "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {}\r\n{SCOPE_HEADER}: {scope}\r\n\r\n",
        code_text(code)
    );
    let (status, body) = http_exchange(port, &raw);
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => panic!("mismatch status={status} body={}", String::from_utf8_lossy(&body)),
    };
    (status, value)
}

pub(super) struct BlockedScan {
    pub(super) home: std::path::PathBuf,
    pub(super) entered: std::sync::mpsc::Sender<()>,
    pub(super) release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Backend for BlockedScan {
    fn sessions(&self) -> Vec<Session> {
        self.entered.send(()).unwrap();
        let _ = lock(&self.release).recv();
        vec![fixture_session("scanned", "Scanned thread", AgentKind::Codex)]
    }

    fn phone_home(&self) -> Option<std::path::PathBuf> {
        Some(self.home.clone())
    }

    fn send(&mut self, _: SendReq) -> Result<String, String> {
        unreachable!()
    }

    fn decide(&mut self, _: DecideReq) -> Result<String, String> {
        unreachable!()
    }
}

#[test]
fn phone_posts_respond_while_session_scan_is_blocked() {
    let home = tempfile::tempdir().unwrap();
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
    let (entered, scanning) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let (server, _) = started_with(BlockedScan {
        home: home.path().to_owned(),
        entered,
        release: Mutex::new(blocked),
    });
    let addr = server.local_addr();
    let origin = format!("http://{addr}");
    let invite = server.relay_claimer().issue_phone_invite();
    let client = reqwest::blocking::Client::builder().timeout(IO_TIMEOUT).build().unwrap();
    let rpc = |body: String| client.post(format!("{origin}/phone"))
        .header("origin", &origin)
        .header("content-type", JSON)
        .header("cookie", format!("hisyocode_web={}", paired.token))
        .body(body).send();
    let list = || rpc(frame("list", "phone.list", serde_json::json!({})));
    let pair = || client.post(format!("{origin}/pair"))
        .header("origin", &origin)
        .header("content-length", "0")
        .header(SCOPE_HEADER, "phone")
        .header(PAIR_HEADER, code_text(&invite.code))
        .header("x-hisyocode-device-name", "iPhone").send();
    let (get, pairs, invalid, status, parallel_list, first_list, release) = thread::scope(|scope| {
        let first_list = scope.spawn(list);
        let release = release;
        scanning.recv_timeout(IO_TIMEOUT).expect("session scan started");
        let get = scope.spawn(|| client.get(&origin).send());
        let pairs = [scope.spawn(pair), scope.spawn(pair)];
        let invalid = scope.spawn(|| rpc("{}".into()));
        let status = scope.spawn(|| rpc(frame("status", "phone.status", serde_json::json!({}))));
        let parallel_list = scope.spawn(list);
        (
            get.join().unwrap(), pairs.map(|pair| pair.join().unwrap()),
            invalid.join().unwrap(), status.join().unwrap(),
            parallel_list.join().unwrap(), first_list.join().unwrap(), release,
        )
    });
    release.send(()).unwrap();
    let observed = |response: &Result<reqwest::blocking::Response, reqwest::Error>| {
        response.as_ref().map(|response| response.status().as_u16())
            .unwrap_or_else(|error| if error.is_timeout() { 0 } else { panic!("{error}") })
    };
    assert_eq!(
        [observed(&get), observed(&invalid), observed(&status), observed(&parallel_list), observed(&first_list)],
        [200; 5], "GET / and four POST /phone responses (0 = timeout)",
    );
    let mut pair_statuses = pairs.each_ref().map(observed);
    pair_statuses.sort_unstable();
    assert_eq!(pair_statuses, [200, 401], "concurrent POST /pair (0 = timeout)");
    assert!(invite.paired());
    assert_eq!(crate::phone::phone_auth::list(home.path()).unwrap().len(), 2);
    for response in [first_list, parallel_list] {
        let reply: RpcResponse = serde_json::from_str(&response.unwrap().text().unwrap()).unwrap();
        assert_eq!(reply.error.as_deref(), Some(PHONE_LIST_LOADING));
    }
    server.shared.call(|_, _| ()).unwrap();

    // An approval forces another scan. Keep that scan blocked while reading
    // the earlier snapshot from a new POST.
    let cached = thread::scope(|scope| {
        let slow = scope.spawn(|| rpc(frame("approval", "phone.approve", serde_json::json!({}))));
        let release = release;
        scanning.recv_timeout(IO_TIMEOUT).expect("approval scan started");
        let cached = rpc(frame("cached", "phone.list", serde_json::json!({})));
        release.send(()).unwrap();
        slow.join().unwrap().unwrap();
        cached
    });
    let reply: RpcResponse = serde_json::from_str(&cached.unwrap().text().unwrap()).unwrap();
    assert_eq!(reply.id, "cached");
    assert!(reply.body.unwrap().to_string().contains("Scanned thread"));
}

#[test]
fn phone_posts_respond_while_a_conversation_is_read() {
    use crate::phone::phone_sidebar::{PhoneSidebar, SidebarSnapshot};
    use hisyocode_core::threads::ThreadKey;
    let home = tempfile::tempdir().unwrap();
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
    let session = fixture_session("long", "Long thread", AgentKind::Codex);
    let key = ThreadKey::of(&session);
    let (entered, reading) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let blocked = Mutex::new(blocked);
    let page = session.clone();
    let sidebar = PhoneSidebar::default();
    sidebar.publish(SidebarSnapshot {
        host_pins: true, collapsed_sections: Default::default(), groups: Vec::new(), sections: Vec::new(),
        projects: Vec::new(), sessions: Arc::new(vec![session]), thread_keys: [key.clone()].into_iter().collect(),
        project_boards: Default::default(),
        history: Some(Arc::new(move |_, before, limit| {
            assert_eq!(before, None);
            assert_eq!(limit, 1, "live reads must not restore older turns");
            entered.send(()).unwrap();
            let _ = lock(&blocked).recv_timeout(Duration::from_secs(20));
            Some((page.clone(), 7))
        })),
    });
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.phone_sidebar = Some(sidebar);
    let (server, _) = started_with(backend);
    let rpc = |method, body| phone_response(
        &server.shared, &paired.token, frame("phone", method, body).as_bytes(), DeviceKind::Web, false,
    );
    let (status, header, detail) = thread::scope(|scope| {
        let detail = scope.spawn(|| rpc("phone.detail", serde_json::json!({ "key": key.0, "web": true })));
        reading.recv_timeout(Duration::from_secs(20)).expect("history read started");
        let status = rpc("phone.status", serde_json::json!({}));
        let header = rpc("phone.detail", serde_json::json!({ "key": key.0, "web": true, "before": 0 }));
        release.send(()).unwrap();
        drop(release);
        (status, header, detail.join().unwrap())
    });
    assert_eq!(status.error, None, "other requests do not wait for the read");
    assert_eq!(detail.error, None);
    let header = header.body.unwrap();
    assert_eq!(header["turns"], serde_json::json!([]));
    assert_eq!(header["canSend"], true);
    assert_eq!(detail.body.unwrap()["totalTurns"], 7);
    assert!(reading.try_recv().is_err(), "one request reads the history once");
}

#[test]
fn phone_settings_requires_pairing_and_only_exposes_shared_settings() {
    use hisyocode_core::{providers::defaults, secretary::extra, project::project_meta, settings::settings_layers, settings::sidebar_plugins, ui_prefs};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("shared-project");
    std::fs::create_dir(&project).unwrap();
    project_meta::set_name(home.path(), &project, "共有フォルダ").unwrap();
    let project_id = hisyocode_core::terminal::ProjectDirectory::new(&project, Default::default()).unwrap().key();
    let mut config = hisyocode_core::settings::plugins::Config::default();
    config.cursor_api_key = Some("private-marker".into());
    hisyocode_core::settings::plugins::save_config(home.path(), &config).unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
    let cookie = format!("hisyocode_web={}", paired.token);
    let request = |method, body, token: Option<&str>, site| {
        let request = client.post(format!("{origin}/phone"))
            .header("origin", &origin)
            .header("sec-fetch-site", site)
            .body(frame("web", method, body));
        if let Some(token) = token { request.header("cookie", token) } else { request }.send().unwrap()
    };
    for method in ["phone.settings", "phone.setSetting"] {
        assert_eq!(request(method, json!({}), None, "same-origin").status(), 401);
        assert_eq!(request(method, json!({}), Some(&cookie), "cross-site").status(), 401);
    }
    let rpc = |method, body| {
        let response = request(method, body, Some(&cookie), "same-origin");
        assert_eq!(response.status(), 200);
        serde_json::from_str::<RpcResponse>(&response.text().unwrap()).unwrap()
    };
    let read = || rpc("phone.settings", json!({ "project": project_id })).body.unwrap();
    let write = |id, value| rpc("phone.setSetting", json!({ "id": id, "value": value, "project": project_id }));
    let field = |snapshot: &serde_json::Value, id: &str| {
        snapshot["categories"].as_array().unwrap().iter()
            .flat_map(|c| c["groups"].as_array().unwrap())
            .flat_map(|group| group["rows"].as_array().unwrap())
            .find(|field| field["id"] == id).cloned()
    };
    let before = read();
    assert_eq!(before["projects"][0]["name"], "共有フォルダ");
    assert!(!before.to_string().contains("private-marker"));
    let group = |page, name| {
        before["categories"].as_array().unwrap().iter()
            .find(|category| category["id"] == page).unwrap()["groups"].as_array().unwrap().iter()
            .find(|group| group["name"] == name).unwrap()["rows"].as_array().unwrap()
            .iter().map(|row| row["id"].as_str().unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(group("plugins", "サイドバー"), ["plugins-visibility", "plugins-position"]);
    assert!(group("general", "新規スレッドと入力").contains(&"default-permission"));
    assert_eq!(group("plugins", "組み込み"), [
        "plugin.chatgpt", "plugin.claude", "plugin.gemini", "plugin.grok-bot",
        "plugin.dot", "plugin.muse", "plugin.hermes",
    ]);
    assert!(group("project", "").contains(&"project-providers.codex"));
    for id in ["theme", "text-size", "features.toggleSendKey", "server", "connection-autostart", "phone-apns",
        "cursor_api_key", "plugin.notion", "provider-status", "provider-versions", "project-actions"] {
        assert!(field(&before, id).is_none(), "{id}");
        assert!(write(id, json!(true)).error.is_some(), "{id}");
    }
    let title = field(&before, "features.toggleAutoTitle").unwrap();
    assert_eq!(title["name"], "タイトルを自動で付ける");
    assert_eq!(title["kind"], "toggle");
    assert_eq!(title["default"], true);
    assert_eq!(title["storage"], ".hisyocode/settings.json");

    let set = |id, value| {
        let response = write(id, value);
        assert!(response.error.is_none(), "{:?}", response.error);
    };
    assert!(write("features.toggleAutoTitle", json!("false")).error.is_some());
    assert!(rpc("phone.setSetting", json!({
        "project": home.path(), "id": "features.toggleAutoTitle", "value": false,
    })).error.is_some());
    set("features.toggleAutoTitle", json!(false));
    assert_eq!(settings_layers::load_patch(&settings_layers::project_path(&project)).auto_title, Some(false));
    assert!(extra::get_in(home.path()).auto_title);
    let override_path = settings_layers::env_path(home.path());
    settings_layers::save_patch(&override_path, &settings_layers::LayerPatch { auto_title: Some(true), ..Default::default() }).unwrap();
    let title = field(&read(), "features.toggleAutoTitle").unwrap();
    assert_eq!(title["value"], false);
    assert_eq!(title["layer"], "フォルダ");
    assert_eq!(title["conflict"], true);
    assert_eq!(title["description"], hisyocode_core::settings_catalog::PROJECT_ONLY);

    set("features.toggleWorking", json!(false));
    assert!(!ui_prefs::load(home.path()).show_working);
    set("default-permission", json!("AutoEdits"));
    assert_eq!(defaults::load(home.path()).permission_mode(), hisyocode_core::session::PermissionMode::AutoEdits);
    set("plugin.chatgpt", json!(true));
    assert!(sidebar_plugins::load_config(home.path()).state("chatgpt").unwrap().enabled);
    set("plugins-visibility", json!(false));
    set("plugins-position", json!("bottom"));
    assert!(write("plugins-position", json!("left")).error.is_some());
    let plugins = sidebar_plugins::load_config(home.path());
    assert!(plugins.hidden);
    assert_eq!(plugins.position, sidebar_plugins::SidebarPosition::Bottom);
    assert!(plugins.state("chatgpt").unwrap().enabled);
    set("project.identity.name", json!("変更した名前"));
    assert_eq!(project_meta::get(&project_meta::load(home.path()), &project).unwrap().name.as_deref(), Some("変更した名前"));
    set("project-providers.codex", json!(false));
    assert!(!hisyocode_core::project::project_providers::ProjectProviders::load(home.path()).is_enabled("shared-project", "codex"));
    std::fs::create_dir_all(home.path().join(".hisyocode/codex-profiles/work")).unwrap();
    set("provider-defaults.codex.account", json!("work"));
    assert_eq!(defaults::load(home.path()).providers["codex"].account.as_deref(), Some("work"));
    assert!(write("provider-defaults.codex.account", json!("../../private")).error.is_some());
    set("settings.resetProject", json!(null));
    assert!(!settings_layers::project_path(&project).exists());
    assert_eq!(field(&read(), "features.toggleAutoTitle").unwrap()["value"], true);
    assert_eq!(hisyocode_core::settings::plugins::load_config(home.path()).cursor_api_key.as_deref(), Some("private-marker"));

    let goodbye = request("phone.revoke", json!({}), Some(&cookie), "same-origin");
    assert!(goodbye.headers()["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(request("phone.settings", json!({}), Some(&cookie), "same-origin").status(), 401);
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_settings_webkit() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("shared-project");
    std::fs::create_dir(&project).unwrap();
    hisyocode_core::project::project_meta::set_name(home.path(), &project, "共有フォルダ").unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let qr = server.relay_claimer().issue_phone_invite().url(&origin);
    let status = hisyocode_core::sys::cmd("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-settings.cjs"))
        .arg(qr)
        .arg(home.path())
        .arg(env!("CARGO_PKG_VERSION"))
        .status()
        .unwrap();
    assert!(status.success(), "WebKit settings failed");
    assert_eq!(hisyocode_core::providers::defaults::load(home.path()).permission_mode(), hisyocode_core::session::PermissionMode::AutoEdits);
    assert!(crate::phone::phone_auth::list(home.path()).unwrap().is_empty());
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_queue_retry_webkit() {
    let home = tempfile::tempdir().unwrap();
    let mut row = fixture_session("web", "送信の確認", AgentKind::Codex);
    row.cwd = Some(home.path().into());
    let dir = home.path().join(".hisyocode");
    std::fs::create_dir(&dir).unwrap();
    let queue = serde_json::json!([{
        "id": "queued", "key": "codex/web", "parts": [{"type": "text", "text": "写真を確認して"}],
        "options": {}, "error": "送信できませんでした"
    }]);
    std::fs::write(dir.join("phone-queue.json"), queue.to_string()).unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().into());
    backend.insert_session(row);
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let qr = server.relay_claimer().issue_phone_invite().url(&origin);
    let script = r##"
            const { devices, webkit } = require("playwright");
            const assert = require("node:assert/strict");
            async function run() {
                const shot = process.env.HISYOCODE_QUEUE_SCREENSHOT;
                const browser = await webkit.launch({ headless: !shot });
                try {
                    const page = await browser.newPage({
                        ...devices["iPhone 13"], viewport: { width: 390, height: 844 },
                        serviceWorkers: "block", colorScheme: "dark"
                    });
                    page.setDefaultTimeout(8000);
                    await page.routeWebSocket("**/phone", socket => socket.close());
                    let busy = true;
                    const sends = [];
                    await page.route("**/phone", async route => {
                        const { method, id, body } = route.request().postDataJSON();
                        if (method === "phone.detail" && busy) {
                            delete body.known;
                            const postData = JSON.stringify({ method, id, body });
                            const reply = await (await route.fetch({ postData })).json();
                            reply.body.thread.status = "running";
                            delete reply.body.etag;
                            return route.fulfill({ json: reply });
                        }
                        if (method === "phone.send") {
                            sends.push(body.sendId);
                            if (sends.length === 1) {
                                const reply = await (await route.fetch()).json();
                                assert.equal(reply.body.queued, false);
                                return route.fulfill({ json: { id, error: "応答がタイムアウトしました" } });
                            }
                        }
                        return route.continue();
                    });
                    await page.goto(process.argv[1]);
                    await page.getByText("送信の確認", { exact: true }).click();
                    const queue = page.locator("#queue");
                    const retry = queue.getByRole("button", { name: "今すぐ送る" });
                    await queue.getByText("送信できませんでした").waitFor();
                    assert.equal(await retry.count(), 0);
                    busy = false;
                    await retry.waitFor();
                    if (shot) await page.screenshot({ path: shot, scale: "css" });
                    await retry.click();
                    await queue.getByText("キュー").waitFor({ state: "detached" });

                    const prompt = page.locator("#prompt");
                    const send = page.locator("#send");
                    await prompt.fill("もう一件");
                    await send.click();
                    const outbox = page.locator("#outbox");
                    await outbox.getByText("応答がタイムアウトしました").waitFor();
                    assert.equal(await prompt.innerText(), "");
                    await outbox.getByRole("button", { name: "再送" }).click();
                    await outbox.getByText("応答がタイムアウトしました").waitFor({ state: "detached" });
                    while (sends.length < 2) await page.waitForTimeout(20);
                    await prompt.fill("もう一件");
                    await send.click();
                    await page.waitForFunction(() => !document.querySelector("#prompt").innerText);
                    while (sends.length < 3) await page.waitForTimeout(20);
                    assert.ok(sends[0]);
                    assert.equal(sends[0], sends[1]);
                    assert.notEqual(sends[1], sends[2]);
                } finally { await browser.close(); }
            }
            run().catch(error => { console.error(error); process.exitCode = 1; });
        "##;
    let result = std::process::Command::new("node").args(["-e", script, &qr]).status().unwrap();
    assert!(result.success(), "WebKit queue retry failed");
}

fn image_session(home: &Path) -> Session {
    use hisyocode_core::{agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, ThreadId, TurnOutcome},
        session::conversation_image::ConversationImage};
    use image::{Rgb, RgbImage};

    for (index, name, accent) in [
        (0, "blue.png", [65, 154, 232]),
        (1, "green.png", [57, 182, 134]),
        (2, "orange.png", [232, 142, 65]),
    ] {
        RgbImage::from_fn(720, 350, |x, y| {
            let bar = (x / 96).saturating_sub(1);
            if x >= 80 && x < 666 && x % 96 < 56 && y > 234 - (bar * 23 + index * 13) && y < 272 {
                Rgb(accent)
            } else if (80..666).contains(&x) && (y + 20) % 55 == 0 {
                Rgb([59, 68, 88])
            } else {
                Rgb([29, 40, 61])
            }
        }).save(home.join(name)).unwrap();
    }
    std::fs::write(home.join("unsafe.svg"), b"<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
    let id = ThreadId("images-test".into());
    let item = |id: &str, kind, text: &str| AgentEvent::Item {
        turn_id: "turn".into(), item_id: id.into(), phase: ItemPhase::Completed, kind,
        text: text.into(), exit_code: None, outcome: None,
    };
    let events = [
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        item("user", ItemKind::UserMessage, "結果を画像で見せて"),
        item("assistant", ItemKind::AgentMessage, "比較結果です。\n\n![青いグラフ](blue.png) ![緑のグラフ][green]\n\n[green]: green.png"),
        item("tool", ItemKind::ToolCall, "スクリーンショット"),
        AgentEvent::OutputImages { turn_id: "turn".into(), item_id: "tool".into(),
            images: vec![ConversationImage::reference("orange.png", "ツール結果")], tool: true },
        item("last", ItemKind::AgentMessage, "ツールは上の画像を返しました。"),
        AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
    ].into_iter().enumerate().map(|(i, event)| ThreadEvent {
        thread_id: id.clone(), seq: i as u64 + 1, at_ms: i as u64 + 1, event,
    }).collect::<Vec<_>>();
    let mut session = fixture_session(&id.0, "画像の確認", AgentKind::Codex);
    session.cwd = Some(home.into());
    session.turns = hisyocode_core::event_replay::session_from_events(&id.0, None, &events).turns;
    session
}

#[test]
fn phone_images_require_a_web_device_and_an_image_from_the_thread() {
    use hisyocode_core::{session::conversation_image::ConversationImage, session::TurnItem, threads::ThreadKey};
    let home = tempfile::tempdir().unwrap();
    let mut row = image_session(home.path());
    row.turns[0].items.push(TurnItem::OutputImages {
        images: vec![ConversationImage::reference("unsafe.svg", "")], tool: true,
    });
    let key = ThreadKey::of(&row).0;
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(row);
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let web = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
    let cookie = format!("hisyocode_web={}", web.token);
    let client = reqwest::blocking::Client::new();
    let reply = client.post(format!("{origin}/phone"))
        .header("origin", &origin).header("cookie", &cookie)
        .body(frame("detail", "phone.detail", serde_json::json!({"key": key})))
        .send().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&reply.bytes().unwrap()).unwrap();
    let items = json.pointer("/body/turns/0/items").unwrap().as_array().unwrap();
    let assistant = items.iter().find(|item| item["kind"] == "assistant").unwrap();
    let text = assistant["text"].as_str().unwrap();
    assert!(!text.contains("blue.png") && !text.contains("green.png") && !text.contains("[green]:"));
    let image_id = assistant["images"][0]["id"].as_str().unwrap();
    let svg = items.last().unwrap()["images"][0]["id"].as_str().unwrap();
    let get = |path: &str, authenticated: bool| {
        let request = client.get(format!("{origin}{path}"));
        if authenticated { request.header("cookie", &cookie).send().unwrap() }
        else { request.send().unwrap() }
    };
    let original = format!("/phone/image/{image_id}");
    assert_eq!(get(&original, false).status(), 401);
    let image = get(&original, true);
    assert_eq!(image.status(), 200);
    assert_eq!(image.headers()["content-type"], "image/png");
    assert_eq!(image.headers()["cache-control"], "private, no-store");
    assert_eq!(image.bytes().unwrap().as_ref(), std::fs::read(home.path().join("blue.png")).unwrap());
    assert_eq!(get(&format!("/phone/thumbnail/{image_id}"), true).status(), 200);
    assert_eq!(get(&format!("/phone/image/{svg}"), true).status(), 404);
    assert_eq!(get("/phone/image/other/blue.png", true).status(), 404);
    assert_eq!(get(&format!("/phone/image/{}", "1".repeat(64)), true).status(), 404);
    crate::phone::phone_auth::revoke(home.path(), &web.device_id).unwrap();
    assert_eq!(get(&original, true).status(), 401);
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_webkit_conversation_images() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.insert_session(image_session(home.path()));
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let invite = server.relay_claimer().issue_phone_invite().url(&origin);
    let status = std::process::Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-images.cjs"))
        .arg(invite).status().unwrap();
    assert!(status.success(), "WebKit conversation images failed");
}

fn workspace_fixture(home: &Path) -> PathBuf {
    let project = home.join("workspace-project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.join("README.md"), "# hello\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["add", "-A"],
        vec!["commit", "-q", "-m", "初期"],
    ] {
        assert!(hisyocode_core::sys::cmd("git").args(args).current_dir(&project).status().unwrap().success());
    }
    std::fs::write(project.join("notes.txt"), "メモ\n").unwrap();
    hisyocode_core::project::project_meta::set_name(home, &project, "作業場所").unwrap();
    project
}

#[test]
fn phone_workspace_files_terminal_and_commit() {
    let home = tempfile::tempdir().unwrap();
    let project = workspace_fixture(home.path());
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
    let rpc = |method, body: serde_json::Value| {
        let response = client.post(format!("{origin}/phone"))
            .header("origin", &origin)
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("hisyocode_web={}", paired.token))
            .body(frame("workspace", method, body))
            .send().unwrap();
        assert_eq!(response.status(), 200);
        serde_json::from_str::<RpcResponse>(&response.text().unwrap()).unwrap()
    };
    let place = serde_json::json!({ "cwd": project });
    let with = |extra: serde_json::Value| {
        let mut body = place.clone();
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };
    let listing = rpc("phone.files", with(serde_json::json!({ "path": "" }))).body.unwrap();
    let names: Vec<_> = listing["entries"].as_array().unwrap().iter().map(|entry| entry["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["src", "notes.txt", "README.md"]);
    let file = rpc("phone.file", with(serde_json::json!({ "path": "src/main.rs" }))).body.unwrap();
    assert_eq!(file["text"], "fn main() {}\n");
    let archive = project.join("archive.zip");
    std::fs::write(&archive, b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").unwrap();
    let opened = rpc("phone.file", with(serde_json::json!({ "path": "archive.zip" })));
    assert_eq!(opened.error.as_deref(), Some("このファイルは開けません"));
    assert!(opened.body.is_none());
    std::fs::remove_file(archive).unwrap();
    for path in ["../outside", "/etc/passwd", "src/../../x"] {
        assert!(rpc("phone.file", with(serde_json::json!({ "path": path }))).error.is_some(), "{path}");
    }
    assert!(rpc("phone.files", serde_json::json!({ "cwd": home.path() })).error.is_some());

    let terminal = rpc("phone.terminal", with(serde_json::json!({ "cols": 60, "rows": 24, "input": "echo shell-$((6*7))\r" }))).body.unwrap();
    assert_eq!(terminal["running"], true);
    let mut text = terminal["text"].as_str().unwrap_or_default().to_owned();
    // PowerShell can take many seconds to start on a busy runner.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !text.contains("shell-42") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        text = rpc("phone.terminal", place.clone()).body.unwrap()["text"].as_str().unwrap_or_default().to_owned();
    }
    assert!(text.contains("shell-42"), "{text}");

    let status = rpc("phone.git", place.clone()).body.unwrap();
    assert_eq!(status["files"][0]["path"], "notes.txt");
    assert!(rpc("phone.commit", with(serde_json::json!({ "message": " " }))).error.is_some());
    assert!(rpc("phone.commit", with(serde_json::json!({ "message": "メモを追加" }))).error.is_none());
    let status = rpc("phone.git", place).body.unwrap();
    assert_eq!(status["files"].as_array().unwrap().len(), 0);
}

#[test]
fn phone_workspace_review_scopes_hunks_and_repository_selection() {
    let home = tempfile::tempdir().unwrap();
    let project = workspace_fixture(home.path());
    let extra_home = tempfile::tempdir().unwrap();
    let extra = workspace_fixture(extra_home.path());
    std::fs::write(extra.join("extra.txt"), "追加\n").unwrap();
    hisyocode_core::project::project_repos::add_root(&project, extra.to_str().unwrap()).unwrap();
    let tracked = project.join("README.md");
    std::fs::write(&tracked, "# staged\n").unwrap();
    assert!(hisyocode_core::sys::cmd("git").args(["add", "--", "README.md"])
        .current_dir(&project).status().unwrap().success());
    std::fs::write(&tracked, "# unstaged\n").unwrap();

    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
    let rpc = |method, fields: serde_json::Value| {
        let mut body = fields;
        body["cwd"] = serde_json::json!(project);
        let response = client.post(format!("{origin}/phone"))
            .header("origin", &origin)
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("hisyocode_web={}", paired.token))
            .body(frame("review", method, body))
            .send().unwrap();
        assert_eq!(response.status(), 200);
        serde_json::from_str::<RpcResponse>(&response.text().unwrap()).unwrap()
    };
    let working = rpc("phone.review", serde_json::json!({})).body.unwrap();
    assert_eq!(working["repositories"].as_array().unwrap().len(), 2);
    let paths: Vec<_> = working["files"].as_array().unwrap().iter()
        .map(|file| file["path"].as_str().unwrap()).collect();
    assert!(paths.contains(&"README.md") && paths.contains(&"notes.txt"));
    let staged = rpc("phone.review", serde_json::json!({ "scope": "staged" })).body.unwrap();
    assert_eq!(staged["files"].as_array().unwrap().len(), 1);
    let mut row = staged["files"][0].clone();
    let file_id = row.as_object_mut().unwrap().remove("id").unwrap();
    assert_eq!(row, serde_json::json!({ "path": "README.md", "added": 1, "removed": 1, "untracked": false }));
    for (scope, old, new) in [
        ("working", "# hello", "# unstaged"),
        ("staged", "# hello", "# staged"),
        ("unstaged", "# staged", "# unstaged"),
    ] {
        let file = rpc("phone.gitFile", serde_json::json!({ "scope": scope, "fileId": file_id })).body.unwrap();
        assert_eq!(file["hunks"][0]["header"], "@@ -1 +1 @@");
        assert_eq!(file["hunks"][0]["lines"], serde_json::json!([
            { "old": 1, "new": null, "mark": "-", "text": old },
            { "old": null, "new": 1, "mark": "+", "text": new },
        ]));
    }
    let other = rpc("phone.review", serde_json::json!({ "repository": working["repositories"][1] })).body.unwrap();
    assert_eq!(other["files"][0]["path"], "extra.txt");
    assert!(rpc("phone.review", serde_json::json!({ "repository": home.path() })).error.is_some());
    assert!(rpc("phone.gitFile", serde_json::json!({ "fileId": "../outside" })).error.is_some());
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_workspace_webkit() {
    let home = tempfile::tempdir().unwrap();
    let project = workspace_fixture(home.path());
    let extra_home = tempfile::tempdir().unwrap();
    let extra = workspace_fixture(extra_home.path());
    std::fs::rename(extra.join("notes.txt"), extra.join("extra.txt")).unwrap();
    hisyocode_core::project::project_repos::add_root(&project, extra.to_str().unwrap()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let mut limits = hisyocode_core::usage::usage_history::LimitCache::default();
    limits.merge(None, &Default::default(), "codex", None, &hisyocode_core::agent::UsageState::Known {
        snapshot: hisyocode_core::agent::RateLimitSnapshot { plan: None, windows: vec![
            hisyocode_core::agent::RateWindow {
                label: "5h".into(), used_percent: 25.0, window_minutes: Some(300), resets_at_ms: Some(now + 3_600_000),
            },
        ] },
        at_ms: now,
    });
    limits.save(home.path()).unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let mut session = fixture_session("workspace", "Workspace thread", AgentKind::Codex);
    session.cwd = Some(project);
    session.turns.push(hisyocode_core::session::Turn {
        index: 0,
        status: hisyocode_core::session::TurnStatus::Completed,
        started_at: None,
        completed_at: None,
        items: vec![
            hisyocode_core::session::TurnItem::UserMessage { text: "見て".into() },
            hisyocode_core::session::TurnItem::AssistantMessage { text: "[main.rs](src/main.rs:1) を直しました".into() },
        ],
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        usage: None,
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    });
    backend.insert_session(session);
    let (server, _) = started_with(backend);
    let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
    let status = hisyocode_core::sys::cmd("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-workspace.cjs"))
        .arg(qr)
        .status()
        .unwrap();
    assert!(status.success(), "WebKit workspace failed");
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_live_updates_webkit() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    for id in ["live", "done"] {
        backend.insert_session(fixture_session(id, id, AgentKind::Codex));
    }
    let (server, _) = started_with(backend);
    let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
    let status = std::process::Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-live.cjs"))
        .arg(qr)
        .status()
        .unwrap();
    assert!(status.success(), "WebKit live updates failed");
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_send_webkit() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    for id in ["send"] {
        backend.insert_session(fixture_session(id, id, AgentKind::Codex));
    }
    let (server, _) = started_with(backend);
    let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
    let status = std::process::Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-send.cjs"))
        .arg(qr)
        .status()
        .unwrap();
    assert!(status.success(), "WebKit send failed");
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_tool_labels_webkit() {
    use hisyocode_core::session::{CommandEnd, Turn, TurnItem, TurnStatus};

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
    for (id, title, complete) in [
        ("tools-running", "進行中のツール", false),
        ("tools-done", "完了したツール", true),
    ] {
        let mut session = fixture_session(id, title, AgentKind::Codex);
        session.updated_at = Some(now);
        session.turns.push(Turn {
            index: 0,
            status: if complete { TurnStatus::Completed } else { TurnStatus::Running },
            started_at: Some(now - 26_000),
            completed_at: complete.then_some(now),
            items: vec![
                TurnItem::UserMessage { text: "テストの結果を見てください".into() },
                TurnItem::OtherTool { name: r#"Monitor {"description":"テストの完了","timeout_ms":1800000}"#.into() },
                TurnItem::Command {
                    command: r#"R=/home/operator/runs; cd "$R"; cargo test --workspace && cat result"#.into(),
                    context: Default::default(),
                    exit_code: complete.then_some(0),
                    output: None,
                    end: if complete { CommandEnd::Succeeded } else { CommandEnd::Unspecified },
                },
            ],
            user_message_sends: Default::default(), user_message_texts: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            usage: None,
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        backend.insert_session(session);
    }
    let (server, _) = started_with(backend);
    let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
    let status = std::process::Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-tools.cjs"))
        .arg(qr)
        .status()
        .unwrap();
    assert!(status.success(), "WebKit tool labels failed");
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_webkit_smoke() {
    let home = tempfile::tempdir().unwrap();
    let slow_home = tempfile::tempdir().unwrap();
    let ip = std::env::var("HISYOCODE_WEBKIT_BIND")
        .unwrap_or_else(|_| "127.0.0.1".into())
        .parse::<IpAddr>()
        .unwrap();
    let addr = SocketAddr::new(ip, 0);
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
    let server = Server::bind(addr, OsIssuer, backend, Arc::new(SystemTime::now)).unwrap();
    let (entered, mut scanning) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let slow = Server::bind(
        addr,
        OsIssuer,
        BlockedScan { home: slow_home.path().to_owned(), entered, release: Mutex::new(blocked) },
        Arc::new(SystemTime::now),
    ).unwrap();
    let qr = |addr: SocketAddr, invite: PhoneInvite| invite.url(&format!("http://{addr}"));
    std::thread::scope(|scope| {
        let scanning = &mut scanning;
        scope.spawn(move || {
            if scanning.recv_timeout(Duration::from_secs(15)).is_ok() {
                thread::sleep(Duration::from_secs(2));
                release.send(()).unwrap();
            }
            drop(release);
        });
        let status = std::process::Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-smoke.cjs"))
            .arg(qr(server.local_addr(), server.relay_claimer().issue_phone_invite()))
            .arg(qr(slow.local_addr(), slow.relay_claimer().issue_phone_invite()))
            .status()
            .unwrap();
        assert!(status.success(), "WebKit smoke failed");
    });
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_webkit_long_thread() {
    use crate::phone::phone_sidebar::{PhoneSidebar, SidebarSection, SidebarSnapshot, SidebarThread};
    use hisyocode_core::session::{ItemTime, Turn, TurnItem, TurnStatus};
    use hisyocode_core::threads::ThreadKey;

    // The page only moves away from addresses other than loopback.
    let ip = std::env::var("HISYOCODE_WEBKIT_BIND").ok().and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        .or_else(|| hisyocode_core::sys::listen_ips().iter().flatten().filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
            .find(|&ip| is_rfc1918(ip) || is_tailnet(ip)))
        .expect("a private address");
    let home = tempfile::tempdir().unwrap();
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
    let turn = |items: Vec<TurnItem>| Turn {
        index: 0, status: TurnStatus::Running, started_at: Some(now - 41 * 3_600_000), completed_at: None, items,
        item_times: Default::default(), user_message_sends: Default::default(), user_message_texts: Default::default(), tool_updates: Default::default(),
        event_ids: Default::default(), usage: None, reported_usage: Vec::new(), checkpoint: None,
    };
    let mut asleep = fixture_session("asleep", "Asleep", AgentKind::Codex);
    let mut items = Vec::new();
    for n in 0..3_000 {
        items.push(TurnItem::Command {
            command: format!("cat {n}"), context: Default::default(), exit_code: Some(0), end: Default::default(),
            output: Some("出力".repeat(if n % 500 == 0 { 200_000 } else { 100 })),
        });
        items.push(TurnItem::AssistantMessage { text: format!("reply {n:05}") });
    }
    items.push(TurnItem::OtherTool { name: "sleep".into() });
    let mut row = turn(items);
    let sleep = row.items.len() - 1;
    let since = now - 46 * 60_000 - 30_000;
    row.item_times.insert(sleep, ItemTime { started_at: since, updated_at: since });
    row.tool_updates.insert(sleep, serde_json::from_value(serde_json::json!({ "order": 1, "finished": false })).unwrap());
    asleep.turns = vec![row];
    let mut unopened = fixture_session("unopened", "Unopened", AgentKind::Codex);
    unopened.turns = vec![turn(vec![TurnItem::AssistantMessage { text: "short reply".into() }])];
    let sessions = Arc::new(vec![asleep, unopened]);
    let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
    let sidebar = PhoneSidebar::default();
    sidebar.publish(SidebarSnapshot {
        host_pins: true, collapsed_sections: Default::default(), groups: Vec::new(),
        sections: vec![SidebarSection {
            id: "working".into(), name: "実行中".into(), group: None, unread_count: 0, collapsed: false,
            threads: sessions.iter().zip(&keys).map(|(session, key)| SidebarThread {
                key: key.clone(), thread_id: session.id.0.clone(), title: session.title.clone().unwrap(),
                provider: "codex".into(), agent: "Codex".into(), subtitle: String::new(),
                status: "running", status_label: "実行中", status_hint: None,
                unread: false, unread_children: 0, pin: None, active: true, depth: 0, children_open: None,
                origin_group: None, origin_kind: "working",
                started_at: session.turns[0].started_at, elapsed: None,
                sleeping_since: hisyocode_core::session::tool_view::sleeping_since(&session.turns[0]), sleeping: None,
                completed_at: None, completed_ago: None,
            }).collect(),
        }],
        projects: Vec::new(), sessions: sessions.clone(), thread_keys: keys.iter().cloned().collect(),
        project_boards: Default::default(),
        history: Some(Arc::new(move |id, before, limit| {
            assert_eq!(limit, 1, "the long turn and its earlier parts stay on the same turn");
            let session = sessions.iter().find(|session| session.id.0 == id)?;
            assert!(before.is_none_or(|end| end == 1));
            Some((session.clone(), 1))
        })),
    });
    // Another host name keeps the cookies of the two addresses apart.
    let https = format!("https://localhost:{}", TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port());
    sidebar.set_https_origin(Some(https.clone()));
    let mut backend = MemoryBackend::new();
    backend.set_now(now);
    backend.phone_home = Some(home.path().to_owned());
    backend.phone_sidebar = Some(sidebar);
    let server = Server::bind(SocketAddr::new(IpAddr::V4(ip), 0), OsIssuer, backend, Arc::new(SystemTime::now)).unwrap();
    let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
    let status = std::process::Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-long-thread.cjs")).args([qr, https]).status().unwrap();
    assert!(status.success(), "WebKit long thread failed");
}

#[test]
fn phone_qr_expires_and_can_only_enroll_one_device() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let (server, _) = started_with(backend);
    let port = server.local_addr().port();
    let codes = server.relay_claimer();
    let enroll = |code: &PairingCode| {
        let request = format!(
            "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {}\r\n{SCOPE_HEADER}: phone\r\nx-hisyocode-device-name: iPhone\r\n\r\n",
            code_text(code),
        );
        http_exchange(port, &request).0
    };
    let expired = codes.issue_phone_invite();
    lock(&server.phone_invite).as_mut().unwrap().expires = std::time::Instant::now();
    assert_eq!(enroll(&expired.code), 401);
    assert!(!expired.paired());

    let invite = codes.issue_phone_invite();
    assert_eq!(http_pair(port, &invite.code, "write").0, 401);
    assert_eq!(enroll(&invite.code), 200);
    assert!(invite.paired());
    assert_eq!(enroll(&invite.code), 401);
    let devices = crate::phone::phone_auth::list(home.path()).unwrap();
    assert_eq!(devices.len(), 1);
    assert!(devices[0].kind == Some(DeviceKind::App));
    assert!(devices[0].last_seen.is_some());
}

#[test]
fn phone_pairing_survives_server_restart_and_revoke_applies_to_open_socket() {
    let home = tempfile::tempdir().unwrap();
    let configured_backend = || {
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(fixture_session("s1", "Review", AgentKind::Codex));
        backend
    };
    let (mut server, _) = started_with(configured_backend());
    let port = server.local_addr().port();
    let share = server.relay_claimer().issue_share_ticket();
    let raw = format!(
        "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {share}\r\n{SCOPE_HEADER}: phone\r\nx-hisyocode-device-name: %E7%A7%98%E6%9B%B8\r\n\r\n"
    );
    let (status, bytes) = http_exchange(port, &raw);
    assert_eq!(status, 200);
    let paired: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let token = paired["token"].as_str().unwrap();
    let id = paired["deviceId"].as_str().unwrap();
    assert_eq!(crate::phone::phone_auth::list(home.path()).unwrap()[0].name, "秘書");
    let devices = std::fs::read_to_string(home.path().join(".hisyocode/phone-devices.json")).unwrap();
    assert!(!devices.contains(token));
    assert_eq!(http_exchange(port, &raw).0, 401);
    let status_reply = frame("list", "phone.list", serde_json::json!({}));
    let http_list = |port: u16, token: &str| http_exchange(port, &format!(
        "POST /phone HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{status_reply}",
        status_reply.len()
    ));
    assert_eq!(http_list(port, &share).0, 401);
    let headers = || Some(header_value(&format!("Bearer {token}")));
    assert!(dial(port, "/", headers()).is_err());
    let legacy = ticket_for(&server);
    let mut browser = dial(port, "/", Some(bearer_header(&legacy))).unwrap();
    send_text(&mut browser, &frame("list", "sessions.list", serde_json::json!({})));
    assert!(read_response(&mut browser).error.is_none());
    drop(browser);
    server.shutdown();

    let (server, _) = started_with(configured_backend());
    let port = server.local_addr().port();
    assert_eq!(http_list(port, token).0, 200);
    let mut socket = dial(port, "/phone", headers()).unwrap();
    send_text(&mut socket, &status_reply);
    assert_eq!(read_response(&mut socket).body.unwrap()[0]["threads"][0]["key"], "codex/s1");
    send_text(&mut socket, &frame("write", "agent.start", serde_json::json!({})));
    assert_eq!(read_response(&mut socket).error.as_deref(), Some("unknown method"));
    crate::phone::phone_auth::revoke(home.path(), id).unwrap();
    send_text(&mut socket, &status_reply);
    assert_eq!(read_response(&mut socket).error.as_deref(), Some("unauthorized"));
    assert_eq!(http_list(port, token).0, 401);
    assert!(matches!(dial(port, "/phone", headers()),
        Err(tungstenite::Error::Http(response)) if response.status() == StatusCode::UNAUTHORIZED));
}

#[test]
fn webapp_serves_anonymous_shell_and_requires_device_auth_for_rpc() {
    let (server, _) = started();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    for (path, mime, prefix) in [
        ("/", "text/html", &b"<!doctype html>"[..]),
        ("/webapp/app.js", "text/javascript", &b"const "[..]),
        (
            "/webapp/markdown.js",
            "text/javascript",
            &b"function node("[..],
        ),
        ("/webapp/app.css", "text/css", &b":root"[..]),
        ("/webapp/manifest.webmanifest", "application/manifest+json", &b"{"[..]),
        ("/webapp/icon-192.png", "image/png", &b"\x89PNG"[..]),
        ("/webapp/icon-512.png", "image/png", &b"\x89PNG"[..]),
        ("/webapp/sw.js", "text/javascript", &b"const CACHE = \"hisyocode-shell-"[..]),
    ] {
        let reply = client.get(format!("{origin}{path}")).send().unwrap();
        assert_eq!(reply.status(), 200, "{path}");
        assert!(reply.headers()["content-type"].to_str().unwrap().starts_with(mime));
        assert!(!reply.headers().contains_key("access-control-allow-origin"));
        if path == "/webapp/sw.js" {
            assert_eq!(reply.headers()["service-worker-allowed"], "/");
        }
        assert!(reply.bytes().unwrap().starts_with(prefix), "{path}");
    }
    for method in [
        "phone.list",
        "phone.options",
        "phone.rename",
        "phone.archive",
        "phone.turnDiff",
    ] {
        let body = frame("web", method, serde_json::json!({}));
        let reply = client
            .post(format!("{origin}/phone"))
            .body(body)
            .send()
            .unwrap();
        assert_eq!(reply.status(), 401, "{method}");
        assert_eq!(reply.headers()["cache-control"], "no-store");
    }
    assert!(dial(server.local_addr().port(), "/phone", None).is_err());
}

#[test]
fn phone_reads_omit_a_body_the_page_already_has() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
    let (server, _) = started_with(backend);
    let web = crate::phone::phone_auth::issue(home.path(), "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
    let detail = |known: Option<&str>| {
        let mut body = serde_json::json!({ "key": "codex/web" });
        if let Some(known) = known {
            body["known"] = known.into();
        }
        let reply = phone_response(&server.shared, &web.token, frame("detail", "phone.detail", body).as_bytes(), DeviceKind::Web, false);
        assert_eq!(reply.error, None);
        reply.body.unwrap()
    };
    let first = detail(None);
    let etag = first["etag"].as_str().unwrap();
    assert_eq!(first["thread"]["title"], "Web thread");
    // Pages that do not send `known` keep receiving the whole body.
    assert_eq!(detail(None), first);
    assert_eq!(detail(Some(etag)), serde_json::json!({ "unchanged": true, "etag": etag }));

    let body = serde_json::json!({ "key": "codex/web", "title": "Renamed" });
    let reply = phone_response(&server.shared, &web.token, frame("rename", "phone.rename", body).as_bytes(), DeviceKind::Web, false);
    assert_eq!(reply.error, None);
    let renamed = detail(Some(etag));
    assert_eq!(renamed["thread"]["title"], "Renamed");
    assert_ne!(renamed["etag"], first["etag"]);
}

#[test]
fn phone_http_compresses_text_for_clients_that_accept_gzip() {
    use std::io::Read;

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    for index in 0..40 {
        backend.insert_session(fixture_session(&format!("web-{index}"), "Web thread", AgentKind::Codex));
    }
    let (server, _) = started_with(backend);
    let token = crate::phone::phone_auth::issue(home.path(), "スマホ".into(), "PC".into(), DeviceKind::App).unwrap().token;
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let unpack = |reply: reqwest::blocking::Response| {
        assert_eq!(reply.headers()["content-encoding"], "gzip");
        assert_eq!(reply.headers()["vary"], "Accept-Encoding");
        let packed = reply.bytes().unwrap();
        let mut text = Vec::new();
        flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut text).unwrap();
        assert!(packed.len() < text.len());
        text
    };
    for path in ["/webapp/app.js", "/webapp/sw.js"] {
        let plain = client.get(format!("{origin}{path}")).send().unwrap();
        assert!(!plain.headers().contains_key("content-encoding"), "{path}");
        let packed = client.get(format!("{origin}{path}")).header("accept-encoding", "gzip, deflate, br").send().unwrap();
        assert_eq!(unpack(packed), plain.bytes().unwrap(), "{path}");
    }
    let icon = client.get(format!("{origin}/webapp/icon-192.png")).header("accept-encoding", "gzip").send().unwrap();
    assert!(!icon.headers().contains_key("content-encoding"));
    let list = client.post(format!("{origin}/phone")).header("accept-encoding", "gzip")
        .bearer_auth(&token).body(frame("list", "phone.list", serde_json::json!({}))).send().unwrap();
    assert!(String::from_utf8(unpack(list)).unwrap().contains("Web thread"));
}

#[test]
fn http_page_moves_its_pairing_to_the_https_origin_once() {
    let home = tempfile::tempdir().unwrap();
    let sidebar = crate::phone::phone_sidebar::PhoneSidebar::default();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    backend.phone_sidebar = Some(sidebar.clone());
    let (server, _) = started_with(backend);
    let base = format!("http://{}", server.local_addr());
    let https_origin = "https://pc.example.ts.net";
    let client = reqwest::blocking::Client::new();
    let device = crate::phone::phone_auth::issue(home.path(), "iPhone".into(), "PC".into(), DeviceKind::Web).unwrap();
    let cookie = format!("hisyocode_web={}", device.token);
    let secure = |origin: &str, site: &str, cookie: &str, body: &'static str| {
        let reply = client.post(format!("{base}/phone/secure")).header("origin", origin)
            .header("sec-fetch-site", site).header("cookie", cookie).body(body).send().unwrap();
        (reply.status().as_u16(), serde_json::from_str::<serde_json::Value>(&reply.text().unwrap()).unwrap())
    };
    let policy = || client.get(&base).send().unwrap().headers()["content-security-policy"].to_str().unwrap().to_owned();

    assert_eq!(secure(&base, "same-origin", &cookie, "{\"move\":true}").1, serde_json::json!({ "origin": null, "code": null }));
    assert!(!policy().contains("https://"));
    sidebar.set_https_origin(Some(https_origin.into()));
    assert!(policy().contains(&format!("connect-src 'self' ws: wss: {https_origin};")));
    assert_eq!(secure("https://other.test", "cross-site", &cookie, "{}").0, 401);
    assert_eq!(secure(https_origin, "same-origin", &cookie, "{}").0, 401, "an HTTPS page has nowhere to move");
    assert_eq!(secure(&base, "same-origin", &cookie, "{}").1["code"], serde_json::Value::Null);
    assert_eq!(secure(&base, "same-origin", "", "{\"move\":true}").1["code"], serde_json::Value::Null);
    let code = secure(&base, "same-origin", &cookie, "{\"move\":true}").1["code"].as_str().unwrap().to_owned();

    let pair = |origin: &str| client.post(format!("{base}/pair")).header("origin", origin)
        .header("sec-fetch-site", "same-origin").header(PAIR_HEADER, &code).header(SCOPE_HEADER, "phone")
        .header("x-hisyocode-device-name", "iPhone").send().unwrap();
    assert_eq!(pair(&base).status(), 401, "the code only works over HTTPS");
    let moved = pair(https_origin);
    assert_eq!(moved.status(), 200);
    let moved_cookie = moved.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(moved_cookie.ends_with("; Secure"));
    assert_eq!(pair(https_origin).status(), 401);

    let devices = crate::phone::phone_auth::list(home.path()).unwrap();
    assert_eq!(devices.len(), 1, "the phone keeps its registration");
    assert_eq!(devices[0].id, device.device_id);
    let token = moved_cookie.split(';').next().unwrap().strip_prefix("hisyocode_web=").unwrap();
    assert!(phone_device(Some(home.path()), token, DeviceKind::Web).is_some());
    assert!(phone_device(Some(home.path()), &device.token, DeviceKind::Web).is_none());
}

#[test]
fn webapp_pairs_with_a_cookie_and_checks_origin_and_revocation() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
    let (server, _) = started_with(backend);
    let addr = server.local_addr();
    let base = format!("http://{addr}");
    let https_origin = "https://pc.example.ts.net";
    let client = reqwest::blocking::Client::new();
    let ticket = server.relay_claimer().issue_share_ticket();
    let pair = |origin, site| client.post(format!("{base}/pair"))
        .header("origin", origin)
        .header("sec-fetch-site", site)
        .header(PAIR_HEADER, &ticket)
        .header(SCOPE_HEADER, "phone")
        .header("x-hisyocode-device-name", "Safari")
        .send().unwrap();
    assert_eq!(pair("https://other.test", "cross-site").status(), 401);
    let paired = pair(https_origin, "same-origin");
    assert_eq!(paired.status(), 200);
    let cookie = paired.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly; SameSite=Strict"));
    assert!(cookie.ends_with("; Secure"));
    let token = cookie.split(';').next().unwrap().to_owned();
    let data: serde_json::Value = serde_json::from_str(&paired.text().unwrap()).unwrap();
    assert!(data.get("token").is_none());
    assert_eq!(pair(https_origin, "same-origin").status(), 401);
    let rpc = |origin: &str, site, method| client.post(format!("{base}/phone"))
        .header("origin", origin)
        .header("sec-fetch-site", site)
        .header("cookie", &token)
        .body(frame("web", method, serde_json::json!({})))
        .send().unwrap();
    assert_eq!(rpc("https://other.test", "cross-site", "phone.list").status(), 401);
    assert_eq!(rpc("https://other.pc.example.ts.net", "same-site", "phone.list").status(), 401);
    assert_eq!(rpc(&base, "same-origin", "phone.webPushStatus").status(), 401);
    assert_eq!(rpc(https_origin, "same-origin", "phone.webPushStatus").status(), 200);
    assert!(rpc(&base, "same-origin", "phone.list").text().unwrap().contains("Web thread"));
    let open = |origin: &str, site: &str| {
        let mut request = format!("ws://{addr}/phone").into_client_request().unwrap();
        request.headers_mut().insert("origin", header_value(origin));
        request.headers_mut().insert("cookie", header_value(&token));
        request.headers_mut().insert("sec-fetch-site", header_value(site));
        tungstenite::connect(request)
    };
    assert!(open("https://other.test", "cross-site").is_err());
    let (mut socket, _) = open(&base, "same-origin").unwrap();
    let list = frame("web", "phone.list", serde_json::json!({}));
    socket.send(Message::text(list.clone())).unwrap();
    assert!(socket.read().unwrap().to_text().unwrap().contains("Web thread"));
    crate::phone::phone_auth::revoke(home.path(), data["deviceId"].as_str().unwrap()).unwrap();
    socket.send(Message::text(list)).unwrap();
    assert!(socket.read().unwrap().to_text().unwrap().contains(UNAUTHORIZED));
    assert_eq!(rpc(&base, "same-origin", "phone.list").status(), 401);
}

#[test]
fn webapp_cookie_requests_restore_missing_device_metadata() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let invite = server.relay_claimer().issue_share_ticket();
    let pair = client.post(format!("{origin}/pair"))
        .header("origin", &origin)
        .header(PAIR_HEADER, invite)
        .header(SCOPE_HEADER, "phone")
        .header("x-hisyocode-device-name", "iPhone%20%C2%B7%20%E3%82%A6%E3%82%A7%E3%83%96%E3%82%A2%E3%83%97%E3%83%AA")
        .send().unwrap();
    assert_eq!(pair.status(), 200);
    let cookie = pair.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    let devices = crate::phone::phone_auth::list(home.path()).unwrap();
    assert_eq!(devices[0].name, "iPhone · ウェブアプリ");
    assert!(devices[0].kind == Some(DeviceKind::Web) && devices[0].last_seen.is_some());

    let path = home.path().join(".hisyocode/phone-devices.json");
    let mut persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let legacy = persisted[0].as_object_mut().unwrap();
    legacy.remove("kind");
    legacy.remove("lastSeen");
    std::fs::write(&path, persisted.to_string()).unwrap();

    let response = client.post(format!("{origin}/phone"))
        .header("origin", &origin)
        .header("cookie", cookie)
        .body(frame("web", "phone.status", serde_json::json!({})))
        .send().unwrap();
    assert_eq!(response.status(), 200);
    let devices = crate::phone::phone_auth::list(home.path()).unwrap();
    assert!(devices[0].kind == Some(DeviceKind::Web) && devices[0].last_seen.unwrap() > 0);
}

#[test]
fn webapp_push_registration_persists_and_can_be_removed() {
    let home = tempfile::tempdir().unwrap();
    let start = || {
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        started_with(backend).0
    };
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), crate::phone::phone_auth::DeviceKind::Web).unwrap();
    let client = reqwest::blocking::Client::new();
    let rpc = |server: &Server<OsIssuer, MemoryBackend>, method, value: serde_json::Value| {
        let base = format!("http://{}", server.local_addr());
        let response = client.post(format!("{base}/phone"))
            .header("origin", "https://pc.example.ts.net")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("hisyocode_web={}", paired.token))
            .body(frame("web", method, value))
            .send().unwrap();
        let status = response.status().as_u16();
        let json: serde_json::Value = serde_json::from_str(&response.text().unwrap()).unwrap();
        (status, json)
    };
    let mut server = start();
    let initial = rpc(&server, "phone.webPushStatus", serde_json::json!({}));
    assert_eq!(initial.0, 200);
    assert_eq!(initial.1["body"]["registered"], false);
    let subscription = crate::phone::web_push::test_subscription();
    let registered = rpc(&server, "phone.webPush", serde_json::json!({ "subscription": subscription }));
    assert_eq!(registered.1["body"]["ok"], true);
    let mut unrelated = subscription.clone();
    unrelated["endpoint"] = "https://web.push.apple.com.example.net/private".into();
    let denied = rpc(&server, "phone.webPush", serde_json::json!({ "subscription": unrelated }));
    assert_eq!(denied.1["error"], "通知の登録に失敗");
    server.shutdown();

    let server = start();
    let current = rpc(&server, "phone.webPushStatus", serde_json::json!({}));
    assert_eq!(current.1["body"]["publicKey"], initial.1["body"]["publicKey"]);
    assert_eq!(current.1["body"]["registered"], true);
    let removed = rpc(&server, "phone.webPush", serde_json::json!({ "subscription": null }));
    assert_eq!(removed.1["body"]["ok"], true);
    assert!(crate::phone::phone_auth::list(home.path()).unwrap()[0].web_push.is_none());
    let current = rpc(&server, "phone.webPushStatus", serde_json::json!({}));
    assert_eq!(current.1["body"]["registered"], false);
}

#[test]
fn webapp_can_send_and_decide_approvals_over_lan_http() {
    use hisyocode_core::session::{ApprovalKind, ApprovalRequest};
    let home = tempfile::tempdir().unwrap();
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), crate::phone::phone_auth::DeviceKind::Web).unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let mut composer = fixture_session("send", "送信する会話", AgentKind::Codex);
    composer.cwd = Some("project".into());
    backend.insert_session(composer);
    let mut pending = fixture_session("review", "承認する会話", AgentKind::Codex);
    pending.cwd = Some("project".into());
    for id in ["safe-a", "safe-b"] {
        pending.pending_approvals.push(ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: "テストの承認".into(),
            requested_at: None,
            call_id: id.into(),
        });
    }
    backend.insert_session(pending);
    let (server, _) = started_with(backend);
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let rpc = |method, payload| {
        let response = client.post(format!("{origin}/phone"))
            .header("origin", &origin)
            .header("cookie", format!("hisyocode_web={}", paired.token))
            .body(frame("web", method, payload))
            .send().unwrap();
        assert_eq!(response.status(), 200);
        let reply: serde_json::Value = serde_json::from_str(&response.text().unwrap()).unwrap();
        assert!(reply["error"].is_null(), "{reply}");
        reply
    };
    let detail = rpc("phone.detail", serde_json::json!({ "key": "codex/review" }));
    assert_eq!(detail["body"]["approvals"].as_array().unwrap().len(), 2);
    for (id, allow) in [("safe-a", true), ("safe-b", false)] {
        rpc("phone.approve", serde_json::json!({ "key": "codex/review", "id": id, "allow": allow }));
    }
    let sent = rpc("phone.send", serde_json::json!({
        "key": "codex/send", "parts": [{ "type": "text", "text": "テスト送信" }], "options": {},
    }));
    assert_eq!(sent["body"]["queued"], false);
    rpc(
        "phone.rename",
        serde_json::json!({ "key": "codex/send", "title": "確認メモ" }),
    );
    let named = rpc("phone.detail", serde_json::json!({ "key": "codex/send" }));
    assert_eq!(named["body"]["thread"]["title"], "確認メモ");
    rpc("phone.archive", serde_json::json!({ "key": "codex/send" }));
    let listed = rpc("phone.list", serde_json::json!({}));
    assert_eq!(listed["body"][0]["threads"].as_array().unwrap().len(), 1);
    server.with_backend(|backend| {
        assert_eq!(backend.recorded_sends()[0].text, "テスト送信");
        let decisions = backend.recorded_decides().iter().map(|item| item.action.as_str()).collect::<Vec<_>>();
        assert_eq!(decisions, ["allow", "deny"]);
        let key = hisyocode_core::threads::ThreadKey("codex/send".into());
        assert!(matches!(
            backend.threads().threads[&key].placement,
            hisyocode_core::threads::Placement::Archived { .. }
        ));
    });
}
