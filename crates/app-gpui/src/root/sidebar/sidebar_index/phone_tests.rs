use super::*;
use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, TurnOutcome};
use hisyocode_core::event_replay::{self, MetaHint};
use hisyocode_server::{backend::Backend, pairing::OsIssuer, phone::phone_sidebar::PhoneSidebar, ws::Server};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

const CHAT: &str = "codex/h-main";
const NOW: u64 = 1_800_000_000_000;

#[test]
fn phone_sidebar_ignores_owned_previews_while_showing_a_new_thread() {
    let preview = super::super::tests::session("h-title-preview", "保存済みタイトル", TurnStatus::Completed);
    let mut started = super::super::tests::session("h-new-thread", "新しい会話", TurnStatus::Running);
    started.parent = Some(preview.id.clone());
    let preview_key = ThreadKey::of(&preview);
    let mut root = RootView::with_sessions(vec![started.clone()]);
    root.refresh.owned_previews.insert(preview_key.clone(), preview);

    let snapshot = root.phone_sidebar_snapshot(&root.compute_sidebar_index());
    let expected = BTreeSet::from([started.id.0.clone()]);
    assert_eq!(snapshot.sessions.iter().map(|session| session.id.0.clone()).collect::<BTreeSet<_>>(), expected);
    let rows = snapshot.sections.iter().flat_map(|section| &section.threads).collect::<Vec<_>>();
    assert_eq!(rows.iter().map(|thread| thread.thread_id.clone()).collect::<BTreeSet<_>>(), expected);
    assert!(rows.iter().all(|thread| thread.depth == 0));

    root.select_key(&preview_key);
    let selected_preview = root.phone_sidebar_snapshot(&root.compute_sidebar_index());
    assert_eq!(selected_preview.sessions.iter().map(|session| session.id.0.clone()).collect::<BTreeSet<_>>(), expected);
    let rows = selected_preview.sections.iter().flat_map(|section| &section.threads).collect::<Vec<_>>();
    assert_eq!(rows.iter().map(|thread| thread.thread_id.clone()).collect::<BTreeSet<_>>(), expected);
    assert!(rows.iter().all(|thread| thread.depth == 0));
}

#[gpui::test]
fn provider_switch_unread_and_phone_rows_belong_to_the_anchor(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::desktop::notify::{Activity, Kind};
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};

    let home = tempfile::tempdir().unwrap();
    let anchor = super::super::tests::session("switch-anchor", "会話", TurnStatus::Completed);
    let mut continuation = super::super::tests::session("switch-tail", "続き", TurnStatus::Completed);
    continuation.agent = AgentKind::Claude;
    let key = ThreadKey::of(&anchor);
    let hidden = ThreadKey::of(&continuation);
    let mut root = RootView::with_sessions(vec![anchor, continuation]);
    root.term_base = Some(home.path().to_owned());
    root.refresh.frame.features.notify = false;
    root.list.select(0);
    root.ensure_provider_switch_home();
    root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
        anchor: key.clone(),
        segments: [(&key, "codex"), (&hidden, "claude")].into_iter().map(|(key, provider)| {
            SwitchSegment { key: key.clone(), provider: provider.into(), model: None, started_at: None }
        }).collect(),
        pending: None,
    });
    root.sync_provider_switch(None);
    let (view, cx) = cx.add_window_view(move |_, _| root);
    let completed = |seq| (hidden.clone(), Some(Activity { at: NOW, seq, kind: Kind::Completed }), "続き".into());
    cx.deactivate_window();
    view.update(cx, |root, cx| {
        root.observe_thread_activity([completed(1)], false, cx);
        assert!(root.unread.thread(&key));
        assert!(!root.unread.thread(&hidden));
        let index = root.compute_sidebar_index();
        assert_eq!(index.unread(&root.unread).total, 1);
        assert!(index.layout.0.iter().all(|(_, _, keys)| !keys.contains(&hidden)));
        let phone = root.phone_sidebar_snapshot(&index);
        assert!(!phone.sessions.iter().any(|session| ThreadKey::of(session) == hidden));
        let rows = phone.sections.iter().flat_map(|section| &section.threads).collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.key == key && row.unread));
        assert!(rows.iter().all(|row| row.key != hidden));
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| view.update(cx, |root, _| root.sync_unread_visibility(window)));
    view.update(cx, |root, cx| {
        root.observe_thread_activity([completed(2)], false, cx);
        assert!(!root.unread.thread(&key));
        assert_eq!(root.compute_sidebar_index().unread(&root.unread).total, 0);
    });
}

struct TestBackend {
    home: PathBuf,
    sidebar: PhoneSidebar,
    supervisor: hisyocode_core::agent::Supervisor,
}

impl Backend for TestBackend {
    fn sessions(&self) -> Vec<Session> {
        panic!("a phone read must not scan sessions")
    }

    fn send(&mut self, _: hisyocode_core::send::SendReq) -> Result<String, String> {
        unreachable!()
    }

    fn decide(&mut self, _: hisyocode_core::permit::DecideReq) -> Result<String, String> {
        unreachable!()
    }

    fn phone_home(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn phone_sidebar(&self) -> Option<PhoneSidebar> {
        Some(self.sidebar.clone())
    }

    fn supervisor(&self) -> Option<&hisyocode_core::agent::Supervisor> {
        Some(&self.supervisor)
    }

    fn load_threads(&self) -> Result<threads::MetaStore, &'static str> {
        threads::MetaStore::load(&self.home)
    }

    fn update_thread_pin(&mut self, key: ThreadKey, change: threads::ThreadPin) -> Result<(), &'static str> {
        threads::MetaStore::update_pin(&self.home, key, change, NOW)
    }
}

fn write_chat(home: &Path, id: &str, provider: &str, cwd: &str, turns: u64, at: u64) {
    let mut seq = 0;
    let mut persist = |event, hint| {
        seq += 1;
        event_replay::persist(home, &ThreadEvent {
            thread_id: ThreadId(id.into()), seq, at_ms: at + seq, event,
        }, hint).unwrap();
    };
    let hint = MetaHint {
        agent: provider.into(), cwd: Some(cwd.into()), ..Default::default()
    };
    persist(AgentEvent::Started { native_session_id: id.into(), model: "model".into() }, Some(&hint));
    for number in 1..=turns {
        let turn_id = format!("turn-{number}");
        persist(AgentEvent::TurnStarted { turn_id: turn_id.clone() }, None);
        for (kind, text) in [
            (ItemKind::UserMessage, format!("リリース手順を確認します（{number}）")),
            (ItemKind::AgentMessage, "**リリース手順**\n\n- 差分を確認\n- テストを実行".into()),
        ] {
            persist(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: format!("{kind:?}"), phase: ItemPhase::Completed,
                kind, text, exit_code: None, outcome: None,
            }, None);
        }
        persist(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed }, None);
    }
}

fn fixture(home: &Path) -> RootView {
    let external = home.join(".claude/projects/system32/external.jsonl");
    std::fs::create_dir_all(external.parent().unwrap()).unwrap();
    std::fs::write(external, r#"{"type":"user","sessionId":"external","cwd":"/system32","message":{"role":"user","content":"外部の生ログ"}}"#).unwrap();
    for (id, provider, cwd, turns, at) in [
        ("h-main", "codex", "/projects/app", 27, NOW - 20_000),
        ("h-running", "claude", "/projects/app/tools", 1, NOW - 10_000),
        ("h-approval", "codex", "/projects/app", 1, NOW - 30_000),
        ("h-pinned-first", "claude", "/projects/docs", 1, NOW - 70_000),
        ("h-pinned-second", "codex", "/projects/docs", 1, NOW - 60_000),
        ("h-archive", "codex", "/projects/docs", 1, NOW - 50_000),
        ("h-deleted", "codex", "/projects/docs", 1, NOW - 40_000),
        ("h-hidden-project", "codex", "/projects/hidden", 1, NOW - 35_000),
    ] {
        write_chat(home, id, provider, cwd, turns, at);
    }
    let mut root = RootView::with_sessions(Vec::new());
    root.load_phone_test_home(home.to_owned());
    root.sidebar.now_ms = NOW;
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        name: "アプリ開発".into(), folder: "/projects/app".into(), ..Default::default()
    });
    root.list_mode = ListMode::Project;
    root.refresh.frame.projects = {
        project_meta::set_archived(home, Path::new("/projects/hidden"), true).unwrap();
        project_meta::set_name(home, Path::new("/projects/docs"), "ドキュメント").unwrap();
        project_meta::load(home)
    };
    let meta = &mut root.sidebar.store;
    meta.set_title(ThreadKey(CHAT.into()), "リリース手順", NOW);
    meta.set_title(ThreadKey("claude/h-running".into()), "ビルドを確認", NOW);
    meta.set_title(ThreadKey("codex/h-approval".into()), "公開前の確認", NOW);
    meta.set_title(ThreadKey("claude/h-pinned-first".into()), "運用メモ", NOW);
    meta.set_title(ThreadKey("codex/h-pinned-second".into()), "更新履歴とリリース前のチェック項目をまとめて、次の作業で見直す", NOW);
    meta.set_pins(&[ThreadKey("claude/h-pinned-first".into()), ThreadKey("codex/h-pinned-second".into())], NOW);
    meta.archive(ThreadKey("codex/h-archive".into()), NOW);
    meta.delete(ThreadKey("codex/h-deleted".into()), NOW);
    meta.save(home).unwrap();
    root.mark_thread_unread(&ThreadKey(CHAT.into()), true);
    let running = root.list.index_of(&ThreadKey("claude/h-running".into())).unwrap();
    root.list.sessions[running].turns[0].status = TurnStatus::Running;
    root.list.sessions[running].turns[0].started_at = Some(NOW - 12_000);
    root.list.sessions[running].turns[0].items.push(hisyocode_core::session::TurnItem::FileChange {
        path: "README.md".into(), additions: None, deletions: None,
    });
    let approval = root.list.index_of(&ThreadKey("codex/h-approval".into())).unwrap();
    root.list.sessions[approval].turns[0].status = TurnStatus::WaitingApproval;
    root
}

#[test]
fn phone_launch_projects_exclude_scratch_sessions_and_projects() {
    let home = tempfile::tempdir().unwrap();
    let mut root = fixture(home.path());
    let scratch = home.path().join(".hisyocode/scratch/thread-1");
    std::fs::create_dir_all(&scratch).unwrap();
    let session = root.list.sessions.iter_mut().find(|session| session.id.0 == "h-main").unwrap();
    session.cwd = Some(scratch.clone());
    project_meta::set_name(home.path(), &scratch, "一時作業").unwrap();
    root.refresh.frame.projects = project_meta::load(home.path());

    let snapshot = root.phone_sidebar_snapshot(&root.compute_sidebar_index());
    assert!(snapshot.projects.iter().any(|project| project.cwd == Path::new("/projects/docs")));
    assert!(snapshot.projects.iter().all(|project| !project.cwd.starts_with(&scratch)));
}

fn desktop_rows(root: &RootView) -> Value {
    let index = root.compute_sidebar_index();
    let (sections, parents, children) = &index.layout;
    json!(sections.iter().filter_map(|(id, label, keys)| {
        if id != ARCHIVE_SECTION && !root.section_open(id)
            && workspaces::sidebar_group(id).is_some_and(|group| group != id && !root.sidebar_group_open(group)) {
            return None;
        }
        let group = workspaces::sidebar_group(id).filter(|group| *group != id);
        let label = root.sidebar_section_heading(id, root.section_open(id)).then_some(label.as_str()).unwrap_or("");
        let rows = root.section_rows(id, keys, parents, children, &index.statuses)
            .into_iter().map(|(_, key, _, _, _)| key.0).collect::<Vec<_>>();
        Some(json!([id, group, label, rows]))
    }).collect::<Vec<_>>())
}

fn server(root: &RootView, home: &Path) -> Server<OsIssuer, TestBackend> {
    root.publish_phone_sidebar(&root.compute_sidebar_index());
    let mut script = hisyocode_core::agent::FakeScript::new("webkit-spawn");
    script.provider_id = Some("codex".into());
    Server::bind("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
        home: home.to_owned(), sidebar: root.settings.phone_sidebar.clone(),
        supervisor: hisyocode_core::agent::Supervisor::new(vec![Arc::new(
            hisyocode_core::agent::FakeAdapter::new(script),
        )]),
    }, Arc::new(|| SystemTime::UNIX_EPOCH + Duration::from_millis(NOW))).unwrap()
}

#[test]
fn mcp_can_archive_its_own_running_claude_thread() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
    use hisyocode_server::mcp::mcp_auth::{Authorization, Scope};
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("claude-archive");
    script.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let id = supervisor.start(&ProviderId("claude".into()), serde_json::from_value(json!({
        "cwd": home.path(), "permission_mode": hisyocode_core::session::PermissionMode::Supervised, "initial_prompt": "archive"
    })).unwrap()).unwrap();
    let caller = supervisor.mcp_caller(&id).unwrap();
    let mut session = crate::root::tests::session(&id.0, "自分の会話", TurnStatus::Running);
    session.agent = AgentKind::Claude;
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.set_worktree_test_home(home.path());
    root.sidebar = crate::sidebar::Sidebar::load_from(home.path().into());
    root.sidebar.start_background_saves();
    let auth = Authorization::memory();
    let token = auth.issue_bearer("archive", Scope::Supervised, SystemTime::now()).unwrap();
    let server = Server::bind_with_mcp("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
        home: home.path().into(), sidebar: root.settings.phone_sidebar.clone(), supervisor,
    }, Arc::new(SystemTime::now), auth).unwrap();
    let url = format!("http://{}/mcp", server.local_addr());
    let request = std::thread::spawn(move || {
        reqwest::blocking::Client::new().post(url).bearer_auth(format!("{token}.{caller}"))
            .header("content-type", "application/json").body(json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"hisyocode_thread_archive","arguments":{"thread_id":id.0}}
            }).to_string()).send().unwrap().error_for_status().unwrap().text().unwrap()
    });
    while !request.is_finished() {
        root.apply_phone_sidebar_edits();
        std::thread::park_timeout(Duration::from_millis(1));
    }
    let reply: Value = serde_json::from_str(&request.join().unwrap()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert!(root.is_archived_thread(&key));
    assert!(matches!(threads::MetaStore::load(home.path()).unwrap().threads[&key].placement,
        threads::Placement::Archived { .. }));
}

#[test]
fn mcp_thread_rename_updates_the_sidebar_from_saved_meta() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
    use hisyocode_server::mcp::mcp_auth::{Authorization, Scope};
    let home = hisyocode_core::sys::home_dir();
    let mut script = FakeScript::new("claude-rename");
    script.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let id = supervisor.start(&ProviderId("claude".into()), serde_json::from_value(json!({
        "cwd": home.clone(), "permission_mode": hisyocode_core::session::PermissionMode::Supervised, "initial_prompt": "rename"
    })).unwrap()).unwrap();
    let caller = supervisor.mcp_caller(&id).unwrap();
    let mut session = crate::root::tests::session(&id.0, "元のタイトル", TurnStatus::Running);
    session.agent = AgentKind::Claude;
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session.clone()]);
    root.set_worktree_test_home(&home);
    root.sidebar = crate::sidebar::Sidebar::load_from(home.clone());
    let auth = Authorization::memory();
    let token = auth.issue_bearer("rename", Scope::Supervised, SystemTime::now()).unwrap();
    let server = Server::bind_with_mcp("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
        home: home.clone(), sidebar: root.settings.phone_sidebar.clone(), supervisor,
    }, Arc::new(SystemTime::now), auth).unwrap();
    let url = format!("http://{}/mcp", server.local_addr());
    let request = std::thread::spawn(move || {
        reqwest::blocking::Client::new().post(url).bearer_auth(format!("{token}.{caller}"))
            .header("content-type", "application/json").body(json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"hisyocode_thread_rename","arguments":{"thread_id":id.0,"title":"変更後のタイトル"}}
            }).to_string()).send().unwrap().error_for_status().unwrap().text().unwrap()
    });
    let reply: Value = serde_json::from_str(&request.join().unwrap()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let stored = threads::MetaStore::load(&home).unwrap();
    assert_eq!(stored.threads.get(&key).and_then(|meta| meta.title.as_deref()), Some("変更後のタイトル"), "reply: {reply}");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while root.sidebar.store.threads.get(&key).and_then(|meta| meta.title.as_deref()) != Some("変更後のタイトル")
        && std::time::Instant::now() < deadline
    {
        root.sidebar.absorb_disk();
        std::thread::park_timeout(Duration::from_millis(10));
    }
    assert_eq!(root.sidebar.store.threads.get(&key).and_then(|meta| meta.title.as_deref()), Some("変更後のタイトル"));
    assert_eq!(root.presented_title(&session), "変更後のタイトル");
    root.sidebar = crate::sidebar::Sidebar::load_from(home);
    assert_eq!(root.sidebar.store.threads[&key].title.as_deref(), Some("変更後のタイトル"));
    assert_eq!(root.presented_title(&session), "変更後のタイトル");
}

#[test]
fn mcp_thread_pin_and_unpin_update_the_sidebar_from_saved_meta() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
    use hisyocode_server::mcp::mcp_auth::{Authorization, Scope};
    let home = hisyocode_core::sys::home_dir();
    let mut script = FakeScript::new("claude-pin");
    script.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let id = supervisor.start(&ProviderId("claude".into()), serde_json::from_value(json!({
        "cwd": home.clone(), "permission_mode": hisyocode_core::session::PermissionMode::Supervised, "initial_prompt": "pin"
    })).unwrap()).unwrap();
    let caller = supervisor.mcp_caller(&id).unwrap();
    let mut session = crate::root::tests::session(&id.0, "ピン", TurnStatus::Running);
    session.agent = AgentKind::Claude;
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session.clone()]);
    root.set_worktree_test_home(&home);
    root.sidebar = crate::sidebar::Sidebar::load_from(home.clone());
    let auth = Authorization::memory();
    let token = auth.issue_bearer("pin", Scope::Supervised, SystemTime::now()).unwrap();
    let server = Server::bind_with_mcp("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
        home: home.clone(), sidebar: root.settings.phone_sidebar.clone(), supervisor,
    }, Arc::new(SystemTime::now), auth).unwrap();
    let url = format!("http://{}/mcp", server.local_addr());
    for (tool, pinned) in [("hisyocode_thread_pin", true), ("hisyocode_thread_unpin", false)] {
        let (url, bearer, thread) = (url.clone(), format!("{token}.{caller}"), id.0.clone());
        let request = std::thread::spawn(move || {
            reqwest::blocking::Client::new().post(url).bearer_auth(bearer)
                .header("content-type", "application/json").body(json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call",
                    "params":{"name":tool,"arguments":{"thread_id":thread}}
                }).to_string()).send().unwrap().error_for_status().unwrap().text().unwrap()
        });
        let reply: Value = serde_json::from_str(&request.join().unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while root.sidebar.store.threads.get(&key).is_some_and(|meta| meta.pin.is_some()) != pinned
            && std::time::Instant::now() < deadline
        {
            root.sidebar.absorb_disk();
            std::thread::park_timeout(Duration::from_millis(10));
        }
        assert_eq!(root.sidebar.store.threads.get(&key).is_some_and(|meta| meta.pin.is_some()), pinned, "{tool}");
    }
}

#[test]
fn sidebar_phone_archive_automatically_archives_managed_worktree() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "init"],
    ] {
        let output = hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    let path = hisyocode_core::git::worktrees::create_worktree(&repo, "phone", &home.path().join(".hisyocode")).unwrap();
    std::fs::write(path.join("change.txt"), "phone archive").unwrap();
    write_chat(home.path(), "h-worktree", "codex", path.to_str().unwrap(), 1, NOW - 1_000);
    let mut root = fixture(home.path());
    root.set_worktree_test_home(home.path());
    root.sidebar = crate::sidebar::Sidebar::load_from(home.path().into());
    root.fill.prefs.worktree_cleanup.archive_on_thread_archive = true;
    let server = server(&root, home.path());
    let origin = format!("http://{}", server.local_addr());
    let qr = server.relay_claimer().issue_phone_invite().url(&origin);
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
    let response = client.post(format!("{origin}/pair"))
        .header("origin", &origin)
        .header("x-hisyocode-token-scope", "phone")
        .header("x-hisyocode-pairing-code", qr.split_once("#k=").unwrap().1)
        .header("x-hisyocode-device-name", "Safari")
        .header("content-length", "0")
        .send().unwrap().error_for_status().unwrap();
    let cookie = response.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let key = "codex/h-worktree";
    let rpc = std::thread::spawn(move || {
        let frame = json!({ "id": "archive", "method": "phone.archive", "body": { "key": key } });
        let response = client.post(format!("{origin}/phone")).header("origin", &origin)
            .header("cookie", cookie).header("content-type", "application/json")
            .body(frame.to_string()).send().unwrap().error_for_status().unwrap().text().unwrap();
        serde_json::from_str::<Value>(&response).unwrap()
    });
    while !rpc.is_finished() {
        root.apply_phone_sidebar_edits();
        std::thread::park_timeout(Duration::from_millis(1));
    }
    let response = rpc.join().unwrap();
    assert!(response.get("error").is_none_or(Value::is_null), "{response}");
    assert!(!path.exists());
    let record = hisyocode_core::git::worktrees::load_archived_worktree(home.path(), key).unwrap();
    assert_eq!(record.changed_files, ["change.txt"]);
}

#[test]
fn web_api_matches_desktop_sidebar_and_reads_cached_history() {
    let home = tempfile::tempdir().unwrap();
    let mut root = fixture(home.path());
    let server = server(&root, home.path());
    let origin = format!("http://{}", server.local_addr());
    let qr = server.relay_claimer().issue_phone_invite().url(&origin);
    let client = reqwest::blocking::Client::new();
    let reply = client.post(format!("{origin}/pair"))
        .header("origin", &origin)
        .header("x-hisyocode-token-scope", "phone")
        .header("x-hisyocode-pairing-code", qr.split_once("#k=").unwrap().1)
        .header("x-hisyocode-device-name", "Safari")
        .header("content-length", "0")
        .send().unwrap().error_for_status().unwrap();
    let cookie = reply.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    let rpc = |method: &str, body| -> Value {
        let frame = json!({ "id": "test", "method": method, "body": body });
        let response = client.post(format!("{origin}/phone")).header("origin", &origin)
            .header("cookie", cookie).header("content-type", "application/json")
            .body(frame.to_string()).send().unwrap().error_for_status().unwrap().text().unwrap();
        serde_json::from_str(&response).unwrap()
    };
    for grouped in [true, false] {
        root.workspaces.grouped = Some(grouped);
        root.publish_phone_sidebar(&root.compute_sidebar_index());
        let reply = rpc("phone.list", json!({}));
        let sections = reply["body"]["sections"].as_array().unwrap();
        let actual = json!(sections.iter().map(|section| json!([
            section["id"], section["group"], section["name"],
            section["threads"].as_array().unwrap().iter().map(|row| &row["key"]).collect::<Vec<_>>(),
        ])).collect::<Vec<_>>());
        assert_eq!(actual, desktop_rows(&root));
        assert_eq!(sections.iter().any(|section| section["name"] == "アプリ開発"), grouped);
        let keys = sections.iter().flat_map(|section| section["threads"].as_array().unwrap())
            .map(|row| row["key"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(keys, root.visible_sidebar_keys().iter().map(|key| key.0.as_str()).collect::<Vec<_>>());
    }
    root.workspaces.grouped = Some(true);
    let groups = |response: &Value| {
        response["body"]["sections"].as_array().unwrap().iter()
            .filter(|section| section["group"].is_null())
            .map(|section| section["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    root.publish_phone_sidebar(&root.compute_sidebar_index());
    let before = rpc("phone.list", json!({}));
    let mut order = groups(&before);
    assert_eq!(order[0], "workspace:1");
    let first = order.remove(0);
    order.insert(1, first);
    hisyocode_core::settings::sidebar_layout::save_project_order(home.path(), order.clone()).unwrap();
    root.fill.sidebar = hisyocode_core::settings::sidebar_layout::load(home.path());
    root.publish_phone_sidebar(&root.compute_sidebar_index());
    assert_eq!(groups(&rpc("phone.list", json!({}))), order);
    assert!(rpc("phone.list", json!({}))["body"]["sections"].as_array().unwrap().iter()
        .any(|section| section["id"] == ARCHIVE_SECTION && section["collapsed"] == true && section["threads"] == json!([])));
    let opened = rpc("phone.list", json!({ "open": [ARCHIVE_SECTION] }));
    let archive = opened["body"]["sections"].as_array().unwrap().iter()
        .find(|section| section["id"] == ARCHIVE_SECTION).unwrap();
    assert_eq!(archive["collapsed"], Value::Null);
    assert_eq!(archive["threads"][0]["key"], "codex/h-archive");
    let archived = rpc("phone.detail", json!({"key": "codex/h-archive"}));
    assert_eq!(archived["body"]["archived"], true, "{archived}");
    assert_eq!(archived["body"]["canSend"], false);
    for hidden in ["codex/h-deleted", "codex/h-hidden-project", "claude/external"] {
        assert_eq!(rpc("phone.detail", json!({"key": hidden}))["error"], "スレッドが見つかりません");
    }
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut snapshot = root.phone_sidebar_snapshot(&root.compute_sidebar_index());
    let history = snapshot.history.take().unwrap();
    snapshot.history = Some(Arc::new({
        let reads = reads.clone();
        move |id, before, limit| {
            let page = history(id, before, limit)?;
            reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(page)
        }
    }));
    root.settings.phone_sidebar.publish(snapshot);
    let detail = rpc("phone.detail", json!({"key": CHAT, "web": true}))["body"].clone();
    assert_eq!(detail["thread"]["title"], "リリース手順");
    assert_eq!(detail["totalTurns"], 27);
    assert_eq!(detail["turns"].as_array().unwrap().len(), 1);
    let older = rpc("phone.detail", json!({"key": CHAT, "before": detail["turns"][0]["index"], "web": true}))["body"].clone();
    assert_eq!(older["turns"].as_array().unwrap().len(), 25);
    let first = rpc("phone.detail", json!({"key": CHAT, "before": older["turns"][0]["index"], "web": true}))["body"].clone();
    assert_eq!(first["turns"].as_array().unwrap().len(), 1);
    let turns = [&first, &older, &detail].into_iter().flat_map(|page| page["turns"].as_array().unwrap());
    for (index, turn) in turns.enumerate() {
        assert!(turn.to_string().contains(&format!("リリース手順を確認します（{}）", index + 1)));
    }
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 3);

    root.list_mode = ListMode::Status;
    root.publish_phone_sidebar(&root.compute_sidebar_index());
    let pinned = rpc("phone.list", json!({}))["body"]["sections"].as_array().unwrap().iter()
        .find(|section| section["id"].as_str().unwrap().ends_with("/pinned")).unwrap()["threads"].clone();
    assert_eq!(pinned[0]["key"], "claude/h-pinned-first");
    assert_eq!(pinned[1]["key"], "codex/h-pinned-second");

    root.workspaces.grouped = Some(false);
    let key = ThreadKey("claude/h-running".into());
    root.mark_thread_unread(&key, true);
    root.sidebar.store.pin(key.clone(), NOW);
    root.sidebar.store.save(home.path()).unwrap();
    let index = root.compute_sidebar_index();
    let group = &index.membership[&key].0;
    let working = format!("{group}/working");
    root.publish_phone_sidebar(&index);
    root.workspaces.collapsed_sections.insert(working.clone());
    root.publish_phone_sidebar(&index);

    let unpinned = rpc("phone.pinThread", json!({ "key": key, "pin": { "action": "unpin" } }));
    assert_eq!(unpinned["error"], Value::Null, "{unpinned}");
    let reply = rpc("phone.list", json!({}));
    let sections = reply["body"]["sections"].as_array().unwrap();
    let section = sections.iter().find(|section| section["id"] == working).unwrap();
    assert_eq!(section["threads"], json!([]));
    assert_eq!(section["unreadCount"], 1);
    assert!(sections.iter().flat_map(|section| section["threads"].as_array().unwrap())
        .all(|row| row["key"] != key.0));

    root.sidebar.store = threads::MetaStore::load(home.path()).unwrap();
    root.publish_phone_sidebar(&root.compute_sidebar_index());
    let detail = rpc("phone.detail", json!({ "key": key, "threadId": "h-running" }));
    assert_eq!(detail["error"], Value::Null, "{detail}");
    assert_eq!(detail["body"]["thread"]["key"], key.0);
    let read = rpc("phone.read", json!({ "key": key, "observed": detail["body"]["observed"] }));
    assert_eq!(read["error"], Value::Null, "{read}");
    let sent = rpc("phone.send", json!({
        "key": key, "threadId": "h-running", "parts": [{ "type": "text", "text": "続けて" }]
    }));
    assert_eq!(sent["error"], Value::Null, "{sent}");
    assert_eq!(sent["body"]["queued"], true);
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_archive_preview_webkit() {
    let home = tempfile::tempdir().unwrap();
    let mut root = fixture(home.path());
    let server = server(&root, home.path());
    let origin = format!("http://{}", server.local_addr());
    let rows = desktop_rows(&root).to_string();
    let mut child = hisyocode_core::sys::cmd("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../server/tests/webkit-sidebar.cjs"))
        .arg(server.relay_claimer().issue_phone_invite().url(&origin))
        .args([&rows, &rows, "--archive-preview"])
        .spawn().unwrap();
    let status = loop {
        if root.apply_phone_sidebar_edits() {
            root.publish_phone_sidebar(&root.compute_sidebar_index());
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        std::thread::park_timeout(Duration::from_millis(10));
    };
    assert!(status.success());
    assert!(root.is_archived_thread(&ThreadKey("claude/h-running".into())));
}

#[test]
#[ignore = "requires Node.js and Playwright WebKit"]
fn phone_sidebar_webkit() {
    let home = tempfile::tempdir().unwrap();
    let mut root = fixture(home.path());
    let server = server(&root, home.path());
    let origin = format!("http://{}", server.local_addr());
    let grouped = desktop_rows(&root);
    root.workspaces.grouped = Some(false);
    let ungrouped = desktop_rows(&root);
    let mut child = Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../server/tests/webkit-sidebar.cjs"))
        .arg(server.relay_claimer().issue_phone_invite().url(&origin))
        .arg(grouped.to_string()).arg(ungrouped.to_string())
        .stdout(Stdio::piped()).spawn().unwrap();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        if line == "ungroup" {
            root.publish_phone_sidebar(&root.compute_sidebar_index());
        } else {
            println!("{line}");
        }
    }
    assert!(child.wait().unwrap().success());
}
