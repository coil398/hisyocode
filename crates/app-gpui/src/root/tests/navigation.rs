use super::*;
use std::{cell::{Cell, RefCell}, rc::Rc, task::Waker};

#[test]
fn pairing_matches_the_registered_token_before_issuing_a_new_link() {
    use hisyocode_server::{
        backend::MemoryBackend,
        pairing::{Issuer, OsIssuer, PairingCode, Ticket},
        ws::Server,
    };
    use std::time::{Duration, SystemTime};

    struct KnownCode;
    impl Issuer for KnownCode {
        fn code(&mut self) -> PairingCode { PairingCode::parse("test-pairing-code").unwrap() }
        fn ticket(&mut self) -> Ticket { OsIssuer.ticket() }
    }

    let _links = crate::remote::LINK_FIXTURES.lock().unwrap();
    let backend = MemoryBackend::with_supervisor(hisyocode_core::agent::Supervisor::new(Vec::new()));
    let server = Server::bind(([127, 0, 0, 1], 0).into(), KnownCode, backend,
        Arc::new(SystemTime::now)).unwrap();
    let original_origin = "http://old-route:17475".to_string();
    let (link_id, token) = links::issue("registered laptop").unwrap();
    let original = Remote {
        id: "registered-pc".into(), name: "Former PC name".into(), origin: original_origin.clone(),
        token, routes: Vec::new(),
    };
    links::add_remote(original.clone()).unwrap();
    let route = links::Route::direct(format!("http://{}", server.local_addr()));
    let code = server.issue_code(Duration::from_secs(30));
    let before = links::list().unwrap().len();
    let pair = |id: &str| {
        let mut root = RootView::with_sessions(Vec::new());
        root.pair_remote(id.into(), route.clone(), "test-pairing-code".into()).unwrap();
        let finish = root.take_remote_job().unwrap()().unwrap();
        finish(&mut root).unwrap();
        root
    };

    let root = pair("new-route");
    let panel = root.remotes.iter().find(|panel| panel.remote.id == original.id).unwrap();
    assert_eq!(panel.remote.token, original.token);
    assert_eq!(panel.remote.routes(), [links::Route::direct(original_origin), route.clone()]);
    assert!(!root.remotes.iter().any(|panel| panel.remote.id == "new-route"));
    assert_eq!(links::list().unwrap().len(), before);
    assert!(server.relay_claimer().check_open(&code).is_ok());
    links::remove_remote(&original.id).unwrap();
    links::revoke(&link_id).unwrap();

    let other_host = tempfile::tempdir().unwrap();
    let (_, other_token) = links::issue_at(&other_host.path().join(".hisyocode/links.json"), "other PC").unwrap();
    let same_name = Remote {
        id: "same-id".into(), name: hisyocode_core::sys::computer_name(), token: other_token,
        ..original
    };
    links::add_remote(same_name.clone()).unwrap();
    let root = pair(&same_name.id);
    let stored = |id: &str| &root.remotes.iter().find(|panel| panel.remote.id == id).unwrap().remote;
    assert_eq!(stored("same-id"), &same_name);
    assert_eq!(stored("same-id-2").name, same_name.name);
    assert_eq!(stored("same-id-2").routes(), [route]);
    assert_eq!(links::list().unwrap().len(), before);
    let new_link = links::verify(&stored("same-id-2").token).unwrap().unwrap();
    links::revoke(&new_link).unwrap();
    links::remove_remote("same-id").unwrap();
    links::remove_remote("same-id-2").unwrap();
}

#[gpui::test]
fn deep_link_opens_pending_local_and_remote_threads(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::new());
    view.update(cx, |root, cx| {
        let local = session("linked-local", "開く会話", TurnStatus::Completed);
        let key = ThreadKey::of(&local);
        let url = deep_link::thread_url(&key);
        root.open_deep_link(&url).unwrap();
        assert!(root.pending_deep_link.is_some());
        assert!(root.displayed_key().is_none());

        root.list = SessionList::new(vec![local]);
        root.refresh.revision += 1;
        root.sidebar.store.archive(key.clone(), root.sidebar.now_ms);
        root.resolve_pending_deep_link(cx);
        assert!(root.pending_deep_link.is_none());
        assert_eq!(root.displayed_key(), Some(key.clone()));

        root.copy_thread_text(&key, "copy.link", cx).unwrap();
        assert_eq!(cx.read_from_clipboard().unwrap().text().as_deref(), Some(url.as_str()));
        root.open_new_thread().unwrap();
        root.open_deep_link(root.fill.clipboard.clone().unwrap().as_str()).unwrap();
        assert_eq!(root.displayed_key(), Some(key));

        root.set_remotes(vec![Remote {
            id: "http://127.0.0.1:1".into(), name: "Laptop".into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
            routes: Vec::new(),
        }]);
        let origin_key = ThreadKey("@http://127.0.0.1:1:h-1".into());
        let origin_url = deep_link::thread_url(&origin_key);
        root.open_deep_link(&origin_url).unwrap();
        assert!(root.pending_deep_link.is_some());
        let remote = &mut root.remotes[0];
        remote.panel.threads.push(hisyocode_core::agent::ThreadInfo {
            parent: None, delegated: false, thread_id: ThreadId("h-1".into()),
            provider: ProviderId("codex".into()), account_profile: None, native_session_id: None,
            status: hisyocode_core::agent::SessionStatus::Running, pending_approvals_count: 0,
            started_at_ms: 1, location: Location::Native, supports_images: false,
            prompt_title: None, available_commands: None, sidebar: None,
            last_outcome: None,
        });
        remote.has_history = true;
        let remote_key = remote.key(&ThreadId("h-1".into()));
        root.sidebar.store.snooze(remote_key.clone(), root.sidebar.now_ms + 60_000, root.sidebar.now_ms);
        root.resolve_pending_deep_link(cx);
        assert_eq!(root.displayed_key(), Some(remote_key.clone()));
        assert!(root.pending_deep_link.is_none());
        root.copy_thread_text(&remote_key, "copy.link", cx).unwrap();
        assert_eq!(cx.read_from_clipboard().unwrap().text(), Some(deep_link::thread_url(&remote_key)));
        let copied_link = deep_link::thread_url(&remote_key);
        root.open_new_thread().unwrap();
        root.open_deep_link(&copied_link).unwrap();
        assert_eq!(root.displayed_key(), Some(remote_key.clone()));

        root.dispatch("palette.open").unwrap();
        root.type_text("thread.copyLink");
        complete_palette_fixture(root);
        root.confirm_palette_click(cx);
        assert_eq!(cx.read_from_clipboard().unwrap().text(), Some(deep_link::thread_url(&remote_key)));
        assert_eq!(root.open_deep_link(&deep_link::thread_url(&ThreadKey("@http://127.0.0.1:1:missing".into()))).unwrap_err(),
            "指定された会話が見つかりませんでした");
    });
}

#[gpui::test]
fn deep_link_os_delivery_waits_for_a_window_and_resolves_switch_anchor(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};

    let anchor = session("anchor", "切り替え元", TurnStatus::Completed);
    let anchor_key = ThreadKey::of(&anchor);
    let segment_key = ThreadKey("claude/segment".into());
    let mut urls = vec![deep_link::thread_url(&segment_key)];
    cx.update(|cx| open_urls(cx, &mut urls));
    assert_eq!(urls.len(), 1);

    let window = cx.add_window(|_, cx| {
        let mut root = RootView::with_sessions(vec![anchor]);
        root.ensure_provider_switch_home();
        let segment = |key: ThreadKey, provider: &str| SwitchSegment {
            key, provider: provider.into(), model: None, started_at: None,
        };
        root.provider_switch.store.chains.insert(anchor_key.clone(), SwitchChain {
            anchor: anchor_key.clone(),
            segments: vec![segment(anchor_key.clone(), "codex"), segment(segment_key, "claude")],
            pending: None,
        });
        TurnSpinnerWindow::new(cx.new(|_| root), cx)
    });
    cx.update(|cx| open_urls(cx, &mut urls));
    assert!(urls.is_empty());
    cx.read(|cx| {
        let shell = window.read(cx).unwrap();
        assert_eq!(shell.root.read(cx).displayed_key(), Some(anchor_key));
    });
}

#[gpui::test]
fn deep_link_waits_for_remote_draft_and_rejects_unusable_targets(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::new());
    view.update(cx, |root, cx| {
        root.set_remotes(vec![Remote {
            id: "laptop".into(), name: "Laptop".into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
            routes: Vec::new(),
        }]);
        assert!(root.open_deep_link("hisyocode://new?remote=missing").is_err());
        assert!(root.open_deep_link("hisyocode://new?provider=unknown").is_err());
        let folder = tempfile::tempdir().unwrap();
        let mut url = reqwest::Url::parse("hisyocode://new").unwrap();
        url.query_pairs_mut().append_pair("cwd", folder.path().join("missing").to_str().unwrap());
        assert_eq!(root.open_deep_link(url.as_str()).unwrap_err(), "指定された作業フォルダを開けませんでした");

        root.open_deep_link("hisyocode://thread/codex%2Fmissing").unwrap();
        root.pending_deep_link.as_mut().unwrap().1 = Instant::now();
        root.select_key(&ThreadKey("codex/manual-selection".into()));
        assert!(root.pending_deep_link.is_none());
        root.open_deep_link("hisyocode://thread/codex%2Fmissing").unwrap();
        root.pending_deep_link.as_mut().unwrap().1 = Instant::now();
        root.resolve_pending_deep_link(cx);
        assert!(root.pending_deep_link.is_none());
        assert_eq!(root.last_error.as_deref(), Some("指定された会話が見つかりませんでした"));
        assert!(!root.new_thread.open);
        root.open_deep_link("hisyocode://new?remote=Laptop&location=wsl%3AUbuntu&prompt=abc").unwrap();
        assert!(root.pending_deep_link.is_some());
        assert!(!root.new_thread.open);

        root.remotes[0].state = crate::remote::RemoteState::Connected;
        root.resolve_pending_deep_link(cx);
        assert!(root.pending_deep_link.is_none());
        assert!(root.new_thread.open);
        assert_eq!(root.new_thread.remote.as_deref(), Some("laptop"));
        assert_eq!(root.composer_location(), Location::Wsl { distro: "Ubuntu".into() });
        assert_eq!(root.composer.draft, "abc");
        assert!(!root.has_pending_remote_job());
    });
}

#[gpui::test]
fn deep_link_opens_draft_from_palette_without_start_or_send(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::FakeScript;

    let cwd = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("existing", "会話", TurnStatus::Completed)]);
        let mut script = FakeScript::new("deep-link");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        root.select_key(&ThreadKey("codex/existing".into()));
        root.composer.set_draft("既存の会話の下書き");
        root.open_new_thread().unwrap();
        root.composer.set_draft("新規の下書き");
        root.close_new_thread();
        root
    });
    view.update(cx, |root, cx| {
        let supervisor = root.live.supervisor_handle().unwrap();
        let (send, events) = std::sync::mpsc::channel();
        let _subscription = supervisor.subscribe(Arc::new(move |event| {
            let _ = send.send(event.thread_id.clone());
        }));
        root.dispatch("palette.open").unwrap();
        root.type_text("link.open");
        complete_palette_fixture(root);
        root.confirm_palette_click(cx);
        assert_eq!(root.palette.argument.map(|(id, _)| id), Some("link.open"));
        let mut url = reqwest::Url::parse("hisyocode://new").unwrap();
        url.query_pairs_mut()
            .append_pair("cwd", cwd.path().to_str().unwrap())
            .append_pair("provider", "codex")
            .append_pair("model", "linked-model")
            .append_pair("location", "native")
            .append_pair("pr", "42")
            .append_pair("prompt", "確認して
続き");
        root.type_text(url.as_str());
        root.confirm_palette_click(cx);
        assert!(root.last_error.is_none(), "{:?}", root.last_error);
        assert!(!root.palette.open);
        assert!(root.new_thread.open);
        assert!(root.displayed_key().is_none());
        assert_eq!(root.new_thread.cwd, cwd.path().to_str().unwrap());
        assert_eq!(root.composer_provider(), Some(ProviderId("codex".into())));
        assert_eq!(root.composer_location(), Location::Native);
        assert_eq!(root.composer.model.as_deref(), Some("linked-model"));
        assert_eq!(root.composer.draft, "#42

確認して
続き");
        assert_eq!(root.focus, Focus::Composer);
        root.type_text("。");
        assert!(root.composer.draft.ends_with("続き。"));
        assert_eq!(root.composer.prompt_stashes()[0].draft, "新規の下書き");
        assert!(supervisor.list().is_empty());
        assert!(events.try_recv().is_err());
        assert!(root.fresh_launches.is_empty());
        assert!(root.pending_prompts.is_empty());
        assert!(!root.fresh_starting);

        root.close_new_thread();
        assert_eq!(root.composer.draft, "既存の会話の下書き");
    });
}

#[test]
fn picker_commands_open_their_composer_and_git_surfaces() {
    let mut root = RootView::with_sessions(vec![]);
    root.open_new_thread().unwrap();
    root.dispatch_inner("composer.locationPicker").unwrap();
    assert_eq!(root.composer_menu, Some(ComposerMenu::Location));
    root.dispatch_inner("composer.permissionPicker").unwrap();
    assert_eq!(root.composer_menu, Some(ComposerMenu::Approval));
    let directory = tempfile::tempdir().unwrap();
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(directory.path()).status().unwrap().success());
    assert!(std::process::Command::new("git").args(["config", "core.autocrlf", "false"]).current_dir(directory.path()).status().unwrap().success());
    root.project_git.project = Some(project_terminal::ProjectTarget::Local(
        hisyocode_core::terminal::ProjectDirectory::new(directory.path(), Location::Native).unwrap(),
    ));
    root.dispatch_inner("git.branchPicker").unwrap();
    assert!(root.project_git.picker);
    root.project_git.project = None;
    assert_eq!(root.dispatch_inner("git.branchPicker"), Err("Git リポジトリがありません".into()));
}

#[test]
fn next_attention_selects_attention_and_reports_empty_list() {
    let waiting = session("attention", "要対応", TurnStatus::WaitingApproval);
    let key = ThreadKey::of(&waiting);
    let mut root = RootView::with_sessions(vec![waiting]);
    root.next_attention();
    assert_eq!(root.displayed_key(), Some(key));
    let mut empty = RootView::with_sessions(Vec::new());
    empty.next_attention();
    assert_eq!(empty.fill.status.as_deref(), Some("要対応の会話はありません"));
}

#[test]
fn next_attention_cycles_through_local_threads_in_sidebar_order() {
    let sessions = vec![
        session("attention-a", "要対応 A", TurnStatus::WaitingApproval),
        session("attention-b", "要対応 B", TurnStatus::WaitingApproval),
    ];
    let mut root = RootView::with_sessions(sessions);
    let expected: Vec<_> = root.compute_sidebar_index().layout.0.into_iter()
        .flat_map(|(_, _, keys)| keys)
        .filter(|key| root.sidebar_session(key).is_some_and(|row| matches!(root.local_row_status(row), RowStatus::Attention(_))))
        .collect();
    assert_eq!(expected.len(), 2);

    root.next_attention();
    assert_eq!(root.displayed_key(), Some(expected[0].clone()));
    root.next_attention();
    assert_eq!(root.displayed_key(), Some(expected[1].clone()));
    root.next_attention();
    assert_eq!(root.displayed_key(), Some(expected[0].clone()));
}

#[test]
fn next_attention_opens_collapsed_parent_for_waiting_child() {
    let parent = session("attention-parent", "親", TurnStatus::Completed);
    let mut child = session("attention-child", "子", TurnStatus::WaitingApproval);
    child.parent = Some(parent.id.clone());
    let parent_key = ThreadKey::of(&parent);
    let child_key = ThreadKey::of(&child);
    let mut root = RootView::with_sessions(vec![parent, child]);
    root.open_children.insert(parent_key.clone(), false);

    root.next_attention();

    assert_eq!(root.displayed_key(), Some(child_key));
    assert_eq!(root.open_children.get(&parent_key), Some(&true));
}

#[test]
fn next_attention_skips_archived_and_snoozed_threads() {
    let archived = session("attention-archived", "保管", TurnStatus::WaitingApproval);
    let snoozed = session("attention-snoozed", "スヌーズ", TurnStatus::WaitingApproval);
    let active = session("attention-active", "対応", TurnStatus::WaitingApproval);
    let archived_key = ThreadKey::of(&archived);
    let snoozed_key = ThreadKey::of(&snoozed);
    let active_key = ThreadKey::of(&active);
    let mut root = RootView::with_sessions(vec![archived, snoozed, active]);
    let now = root.sidebar.now_ms;
    root.sidebar.store.archive(archived_key, now);
    root.sidebar.store.snooze(snoozed_key, now + 60_000, now);

    root.next_attention();

    assert_eq!(root.displayed_key(), Some(active_key));
}

#[test]
fn next_attention_visits_remote_pc_waiting_for_approval() {
    let mut root = RootView::with_sessions(Vec::new());
    root.set_remotes(vec![hisyocode_core::text::links::Remote {
        id: "laptop".into(), name: "Laptop".into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
        routes: Vec::new(),
    }]);
    let thread = ThreadId("remote-waiting".into());
    root.remotes[0].panel.threads.push(hisyocode_core::agent::ThreadInfo {
        parent: None,
        delegated: false,
        thread_id: thread.clone(), provider: hisyocode_core::agent::ProviderId("codex".into()),
        account_profile: None, native_session_id: None,
        status: hisyocode_core::agent::SessionStatus::WaitingApproval, pending_approvals_count: 1,
        started_at_ms: 1, location: Location::Native, supports_images: false,
        prompt_title: None, available_commands: None, sidebar: None,
        last_outcome: None,
    });

    root.next_attention();

    assert_eq!(root.remote_selected.as_ref(), Some(&("laptop".into(), thread)));
}

#[gpui::test]
fn manual_operations_apply_in_order_and_drop_results_for_previous_selection(cx: &mut gpui::TestAppContext) {
    use std::sync::Mutex;

    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![
            session("manual-a", "A", TurnStatus::Completed),
            session("manual-b", "B", TurnStatus::Completed),
        ]);
        root.desktop_services = true;
        root.list.select(0);
        root
    });
    let order = Arc::new(Mutex::new(Vec::new()));
    view.update(cx, |root, cx| {
        for id in [1, 2] {
            let order = order.clone();
            root.manual_command("test.manual", move || {
                order.lock().unwrap().push(id);
                Ok(id)
            }, |root, id| {
                let applied = root.fill.status.get_or_insert_with(String::new);
                applied.push_str(&id.to_string());
                Ok(())
            }).unwrap();
        }
        root.drive_manual_jobs(cx);
    });
    cx.run_until_parked();
    assert_eq!(*order.lock().unwrap(), [1, 2]);
    assert_eq!(view.read_with(cx, |root, _| root.fill.status.clone()).as_deref(), Some("12"));

    view.update(cx, |root, cx| {
        let order = order.clone();
        root.manual_command("test.manual", move || {
            order.lock().unwrap().push(3);
            Err::<(), _>("old target".into())
        }, |_, ()| unreachable!()).unwrap();
        root.drive_manual_jobs(cx);
        root.list.select(1);
    });
    cx.run_until_parked();
    assert_eq!(*order.lock().unwrap(), [1, 2, 3]);
    assert!(view.read_with(cx, |root, _| root.last_error.is_none()));

    view.update(cx, |root, cx| {
        root.manual_command("test.manual", || Ok("old generation"), |root, text| {
            root.fill.note(text);
            Ok(())
        }).unwrap();
        root.drive_manual_jobs(cx);
        let first = ThreadKey::of(&root.list.sessions[0]);
        let second = ThreadKey::of(&root.list.sessions[1]);
        root.select_key(&first);
        root.select_key(&second);
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |root, _| root.fill.status.is_none()));
}

#[test]
fn thread_keys_jump_step_and_walk_history() {
    let mut root = RootView::with_sessions(vec![
        session("a", "first", TurnStatus::Completed),
        session("b", "second", TurnStatus::Completed),
        session("c", "third", TurnStatus::Completed),
    ]);
    root.list.select(0);
    let order = root.visible_sidebar_keys();
    root.handle_key("ctrl-3").unwrap();
    assert_eq!(root.displayed_key(), Some(order[2].clone()));
    root.handle_key("ctrl-]").unwrap();
    assert_eq!(root.displayed_key(), Some(order[0].clone()));
    root.handle_key("ctrl-[").unwrap();
    assert_eq!(root.displayed_key(), Some(order[2].clone()));
    root.handle_key("ctrl-2").unwrap();
    root.handle_key("ctrl-alt-[").unwrap();
    assert_eq!(root.displayed_key(), Some(order[2].clone()));
    root.handle_key("ctrl-alt-]").unwrap();
    assert_eq!(root.displayed_key(), Some(order[1].clone()));
}

#[test]
fn thread_control_returns_before_slow_provider_and_refreshes_on_exit() {
    use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, FakeAdapter, FakeScript, Live, SessionStatus, StartParams};
    use std::sync::{Arc, mpsc::Sender};
    use std::time::{Duration, Instant};

    struct SlowAdapter(FakeAdapter);
    struct SlowLive(Box<dyn Live>);
    const DELAY: Duration = Duration::from_millis(400);

    impl Adapter for SlowAdapter {
        fn id(&self) -> ProviderId { self.0.id() }
        fn capabilities(&self) -> Capabilities { self.0.capabilities() }
        fn probe(&self) -> Availability { self.0.probe() }
        fn start(&self, params: StartParams, events: Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            self.0.start(params, events).map(|live| Box::new(SlowLive(live)) as Box<dyn Live>)
        }
    }

    impl Live for SlowLive {
        fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
        fn send(&self, text: &str) -> Result<(), AgentError> { self.0.send(text) }
        fn steer(&self, text: &str) -> Result<(), AgentError> { self.0.steer(text) }
        fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.0.respond(id, decision) }
        fn interrupt(&self) -> Result<(), AgentError> {
            std::thread::sleep(DELAY);
            self.0.interrupt()
        }
        fn stop(&self) -> Result<(), AgentError> {
            std::thread::sleep(DELAY);
            self.0.stop()
        }
    }

    let adapter = SlowAdapter(FakeAdapter::new(FakeScript::new("slow-provider")));
    let client = crate::live::LocalAgent::new(vec![Arc::new(adapter)]);
    let mut root = RootView::with_sessions(Vec::new());
    root.live = LivePanel::new(Box::new(client));
    root.live.cwd = "/tmp/example".into();
    let thread = root.live.start().unwrap();
    root.list = SessionList::new(vec![session(&thread.0, "Slow provider", TurnStatus::Running)]);
    root.list.select(0);
    for command in ["thread.interrupt", "thread.stop"] {
        let start = Instant::now();
        root.dispatch(command).unwrap();
        let elapsed = start.elapsed();
        eprintln!("{command} returned in {:.3} ms", elapsed.as_secs_f64() * 1000.);
        assert!(elapsed < DELAY / 2, "{command} took {elapsed:?}");
        assert!(!root.live.thread_info(&thread.0).unwrap().status.is_exited());
        let deadline = start + Duration::from_secs(3);
        while !root.thread_controls.is_empty() {
            assert!(Instant::now() < deadline, "{command} completion missing");
            root.finish_thread_controls();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(start.elapsed() >= DELAY);
        assert!(root.last_error.is_none());
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        root.live.refresh();
        if matches!(root.live.thread_info(&thread.0).unwrap().status, SessionStatus::Exited { .. }) {
            break;
        }
        assert!(Instant::now() < deadline, "provider exit missing");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn window_title_keeps_app_name_prefix() {
    assert_eq!(window_title(None), "hisyocode");
    assert_eq!(window_title(Some("README")), "hisyocode — README");
    assert_eq!(window_title(Some("  ")), "hisyocode");
    assert!(window_title(Some("x")).starts_with("hisyocode"));
}

#[test]
fn window_title_shows_turn_status() {
    use session_list::AttentionReason::{Failure, Pending};
    for (status, label) in [
        (RowStatus::Running, "作業中"),
        (RowStatus::Attention(Pending { approvals: 0, questions: 1 }), "確認が必要"),
        (RowStatus::Completed, "完了"),
        (RowStatus::Attention(Failure), "失敗"),
    ] {
        assert_eq!(window_title_with_status(Some(" README "), Some(status)),
            format!("hisyocode — {label} · README"));
    }
    assert_eq!(window_title_with_status(None, Some(RowStatus::Running)), "hisyocode");
    assert_eq!(window_title_with_status(Some("README"), None), window_title(Some("README")));
}

#[gpui::test]
fn window_title_updates_from_refresh_without_drawing(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor().clone();
    let (view, cx) = cx.add_window_view(|window, cx| {
        let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
        root.list.select(0);
        root.sync_window_title(window);
        start_refresh_tick(window, cx);
        root
    });
    cx.deactivate_window();
    assert_eq!(cx.window_title().as_deref(), Some("hisyocode — 完了 · 作業"));

    view.update(cx, |root, _| {
        root.desktop_services = true;
        root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Running;
    });
    clock.advance_clock(Duration::from_millis(REFRESH_TICK_MS));
    cx.run_until_parked();
    assert_eq!(cx.window_title().as_deref(), Some("hisyocode — 作業中 · 作業"));
}

#[gpui::test]
fn refresh_tick_continues_after_app_is_temporarily_borrowed(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor().clone();
    let (view, cx) = cx.add_window_view(|window, cx| {
        let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
        root.list.select(0);
        root.sync_window_title(window);
        root.desktop_services = true;
        start_refresh_tick(window, cx);
        root
    });
    cx.deactivate_window();
    view.update(cx, |root, _| root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Running);
    let guard = cx.app.borrow_mut();
    clock.advance_clock(Duration::from_millis(REFRESH_TICK_MS));
    cx.run_until_parked();
    drop(guard);
    clock.advance_clock(Duration::from_millis(REFRESH_TICK_MS));
    cx.run_until_parked();
    assert_eq!(cx.window_title().as_deref(), Some("hisyocode — 作業中 · 作業"));
}

#[gpui::test]
fn foreground_spawn_resumes_once_after_app_borrow_is_released(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(vec![]));
    cx.deactivate_window();

    let app_cell = cx.app.clone();
    assert_foreground_spawn_resumes_once(cx, view.clone(), move |view, started, updates, ready, waiting_waker| {
        app_cell.borrow().spawn(async move |app| {
            resume_foreground_update(app, view, started, updates, ready, waiting_waker).await;
        })
    });

    let app = cx.app.borrow().to_async();
    assert_foreground_spawn_resumes_once(cx, view.clone(), move |view, started, updates, ready, waiting_waker| {
        app.spawn(async move |app| {
            resume_foreground_update(app, view, started, updates, ready, waiting_waker).await;
        })
    });

    let window = cx.update(|window, app| window.to_async(app));
    assert_foreground_spawn_resumes_once(cx, view.clone(), move |view, started, updates, ready, waiting_waker| {
        window.spawn(async move |window| {
            resume_foreground_update(window, view, started, updates, ready, waiting_waker).await;
        })
    });

    let updates = Rc::new(Cell::new(0));
    let mut direct_app = cx.app.borrow().to_async();
    let guard = cx.app.borrow_mut();
    assert!(direct_app.update_entity(&view, |_, _| updates.set(updates.get() + 1)).is_err());
    assert_eq!(updates.get(), 0);
    drop(guard);
}

fn assert_foreground_spawn_resumes_once(
    cx: &mut gpui::VisualTestContext,
    view: gpui::Entity<RootView>,
    spawn: impl FnOnce(
        gpui::Entity<RootView>,
        Rc<Cell<usize>>,
        Rc<Cell<usize>>,
        Rc<Cell<bool>>,
        Rc<RefCell<Option<Waker>>>,
    ) -> gpui::Task<()>,
) {
    let started = Rc::new(Cell::new(0));
    let updates = Rc::new(Cell::new(0));
    let ready = Rc::new(Cell::new(false));
    let waiting_waker = Rc::new(RefCell::new(None));
    let _task = spawn(view, started.clone(), updates.clone(), ready.clone(), waiting_waker.clone());

    cx.run_until_parked();
    assert_eq!(started.get(), 1, "the task advances to its suspension point");
    assert_eq!(updates.get(), 0);

    let guard = cx.app.borrow_mut();
    ready.set(true);
    let wake = waiting_waker.borrow_mut().take().expect("the task is waiting");
    wake.wake();
    cx.run_until_parked();
    assert_eq!(started.get(), 1, "a busy app does not repoll the user future");
    assert_eq!(updates.get(), 0, "the update waits for the app borrow");
    drop(guard);

    cx.run_until_parked();
    assert_eq!(started.get(), 1);
    assert_eq!(updates.get(), 1, "the resumed task applies its update exactly once");
}

async fn resume_foreground_update(
    app: &mut gpui::AsyncApp,
    view: gpui::Entity<RootView>,
    started: Rc<Cell<usize>>,
    updates: Rc<Cell<usize>>,
    ready: Rc<Cell<bool>>,
    waiting_waker: Rc<RefCell<Option<Waker>>>,
) {
    started.set(started.get() + 1);
    let wait = ready.clone();
    let wake = waiting_waker.clone();
    std::future::poll_fn(move |cx| {
        if wait.get() {
            std::task::Poll::Ready(())
        } else {
            wake.replace(Some(cx.waker().clone()));
            std::task::Poll::Pending
        }
    }).await;
    let _ = app.update_entity(&view, |_, _| updates.set(updates.get() + 1));
}

#[gpui::test]
fn terminal_tick_resumes_mcp_archive_after_app_is_temporarily_borrowed(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor().clone();
    let home = tempfile::tempdir().unwrap();
    let session = session("mcp-archive-tick", "MCP archive", TurnStatus::Completed);
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.sidebar = Sidebar::load_from(home.path().to_owned());
    root.sidebar.start_background_saves();
    root.settings.phone_sidebar = hisyocode_server::phone::phone_sidebar::PhoneSidebar::default();
    let sidebar = root.settings.phone_sidebar.clone();
    let monitor = ui_diagnostics::Monitor::start();
    let (view, cx) = cx.add_window_view(move |window, cx| {
        start_terminal_tick(&mut root, window, monitor, cx);
        root
    });
    cx.deactivate_window();

    let guard = cx.app.borrow_mut();
    clock.advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    drop(guard);

    let request_key = key.clone();
    let request = std::thread::spawn(move || sidebar.edit_mcp_archive(request_key, false));
    let mut elapsed = Duration::ZERO;
    while !request.is_finished() && elapsed < Duration::from_secs(30) {
        clock.advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        std::thread::park_timeout(Duration::from_millis(1));
        elapsed += Duration::from_millis(1);
    }
    assert!(request.is_finished(), "MCP archive request timed out");
    request.join().unwrap().unwrap();
    assert!(view.read_with(cx, |root, _| root.is_archived_thread(&key)));
}

#[test]
fn announce_local_outcomes_only_from_events_and_read_consecutive_turns() {
    use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind::{Completed, Failed, Started}};
    let notice = |kind, id: &str| TurnNotice::new(kind, Some(id.into()));
    let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
    let key = ThreadKey::of(&root.list.sessions[0]);
    root.fill.prefs.screen_reader_announce = true;
    root.sync_announce();

    root.list.sessions[0].turns[0].status = TurnStatus::Running;
    root.sync_turn_announcements(vec![(key.clone(), (10, 1), notice(Started, "first"))]);
    // The supervisor can become idle while the watcher's failure record is still in flight.
    root.list.sessions[0].turns[0].status = TurnStatus::Completed;
    root.sync_announce();
    root.sync_turn_announcements(vec![(key.clone(), (20, 2), notice(Failed, "first"))]);
    // A stale failed row can also remain visible when the next turn has succeeded.
    root.list.sessions[0].turns[0].status = TurnStatus::Failed(ErrorClass::Unknown);
    root.sync_announce();
    root.list.sessions[0].turns[0].status = TurnStatus::Running;
    root.sync_turn_announcements(vec![(key.clone(), (30, 3), notice(Started, "second"))]);
    root.sync_turn_announcements(vec![
        (key.clone(), (40, 4), notice(Completed, "second")),
        (key.clone(), (41, 5), notice(Started, "third")),
        (key, (45, 6), notice(Completed, "third")),
    ]);
    assert_eq!(root.fill.screen_reader.sent, [
        "作業、作業を始めました", "作業、失敗しました",
        "作業、作業を始めました", "作業、終わりました",
        "作業、作業を始めました", "作業、終わりました",
    ]);
}

#[test]
fn announce_turn_batches_keep_distinct_turns_and_fold_duplicate_failures() {
    use hisyocode_core::agent::{AgentEvent, TurnOutcome};
    use hisyocode_core::desktop::announce::TurnNotice;

    let start = |id: &str| AgentEvent::TurnStarted { turn_id: id.into() };
    let complete = |id: &str| AgentEvent::TurnCompleted {
        turn_id: id.into(), outcome: TurnOutcome::Completed,
    };
    let fail = |id: &str| AgentEvent::TurnCompleted {
        turn_id: id.into(), outcome: TurnOutcome::Failed { message: "test".into() },
    };
    let fatal = || AgentEvent::Error { message: "test".into(), fatal: true };
    let started = "作業、作業を始めました";
    let completed = "作業、終わりました";
    let failed = "作業、失敗しました";

    for (name, batches, expected) in [
        ("queued start", vec![vec![fail("t1"), start("t2")]], vec![failed, started]),
        ("queued turns", vec![vec![fail("t1"), start("t2"), complete("t2"), start("t3"), fail("t3")]],
            vec![failed, started, completed, started, failed]),
        ("Claude exit", vec![vec![fail("t1"), fatal()]], vec![failed]),
        ("queued turn after Claude exit", vec![vec![fail("t1"), fatal(), start("t2"), fail("t2")]],
            vec![failed, started, failed]),
        ("Claude pre-start error", vec![vec![fatal(), start("t1"), fail("t1")]], vec![failed]),
        ("Codex error", vec![vec![fatal(), fail("t1")]], vec![failed]),
        ("duplicate completion", vec![vec![fail("t1"), start("t2"), fail("t2"), fail("t2")]],
            vec![failed, started, failed]),
        ("late terminal event", vec![vec![start("t1"), fatal()], vec![], vec![fail("t1")]],
            vec![started, failed]),
        ("fatal error in previous turn", vec![vec![start("t1"), fatal(), start("t2"), fail("t2")]],
            vec![started, failed, started, failed]),
    ] {
        let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.fill.prefs.screen_reader_announce = true;
        root.sync_announce();

        let mut seq = 0;
        for batch in batches {
            root.sync_turn_announcements(batch.into_iter().map(|event| {
                seq += 1;
                (key.clone(), (seq, seq), TurnNotice::from_event(&event).unwrap())
            }).collect());
        }
        assert_eq!(root.fill.screen_reader.sent, expected, "{name}");
        assert_eq!(root.fill.screen_reader.replace_keys, vec![None; expected.len()], "{name}");
    }
}

#[test]
fn announce_intentional_stop_does_not_report_failure() {
    use hisyocode_core::agent::{AgentEvent, SessionStatus, ThreadInfo, TurnOutcome};
    use hisyocode_core::desktop::announce::TurnNotice;
    let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
    root.fill.prefs.screen_reader_announce = true;
    root.live.threads.push(ThreadInfo {
        thread_id: ThreadId("active".into()), parent: None, delegated: false,
        provider: ProviderId("codex".into()), account_profile: None, native_session_id: None,
        status: SessionStatus::Running, pending_approvals_count: 0,
        started_at_ms: 1, location: Location::Native, supports_images: false,
        prompt_title: None, available_commands: None, sidebar: None,
        last_outcome: None,
    });
    root.sync_announce();

    root.live.threads[0].status = SessionStatus::Exited { code: Some(143) };
    assert_eq!(root.local_row_status(&root.list.sessions[0]), RowStatus::Completed);
    root.resources.stopped.insert("active".into(), true);
    assert_eq!(root.local_row_status(&root.list.sessions[0]),
        RowStatus::Attention(session_list::AttentionReason::Stopped));
    assert_eq!(TurnNotice::from_event(&AgentEvent::Exited { code: Some(143) }), None);
    assert_eq!(TurnNotice::from_event(&AgentEvent::TurnCompleted {
        turn_id: "turn".into(), outcome: TurnOutcome::Interrupted,
    }), None);
    root.sync_announce();
    assert!(root.fill.screen_reader.sent.is_empty());
}

#[test]
fn announce_new_running_thread_and_apply_thread_mute() {
    use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};
    let mut root = RootView::with_sessions(Vec::new());
    root.fill.prefs.screen_reader_announce = true;
    root.sync_announce();
    let muted = session("muted", "ミュート", TurnStatus::Running);
    let key = ThreadKey::of(&muted);
    root.workspaces.muted_threads.insert(key.clone());
    root.list.push(muted);
    root.list.push(session("new", "新しい会話", TurnStatus::Running));
    root.sync_announce();
    root.sync_turn_announcements(vec![(key, (10, 1), TurnNotice::new(TurnNoticeKind::Completed, Some("turn".into())))]);
    assert_eq!(root.fill.screen_reader.sent, ["新しい会話、作業を始めました"]);
}

#[test]
fn wsl_paths_keep_linux_separators_even_when_components_are_rejoined() {
    use std::path::Path;
    assert_eq!(display_path(Path::new(r"\\wsl.localhost\Ubuntu\home\me")), "/home/me");
    assert_eq!(display_path(Path::new("/home/me")), "/home/me");
    assert_eq!(display_path_with_style(Path::new(r"github.com\coil398"), true), "github.com/coil398");
    assert_eq!(display_path(Path::new(r"C:\Users\me")), r"C:\Users\me");
}

#[test]
fn usage_limit_and_folder_open() {
    let mut limited = session_with_user("lim-1", "help");
    limited.turns[0].status = TurnStatus::Failed(ErrorClass::UsageLimit);
    limited.turns[0].items.push(TurnItem::Error {
        class: ErrorClass::UsageLimit,
        message: "limit".into(),
    });
    limited.usage.input = 10;
    limited.usage.output = 2;
    assert!(usage_limited(&limited));

    let dir = std::env::temp_dir().join(format!(
        "hisyocode-open-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut root = RootView::with_sessions(vec![limited]);
    root.open_folder_path(&dir).unwrap();
    assert!(root.new_thread.open);
    assert_eq!(root.new_thread.cwd, dir.display().to_string());
    assert_eq!(root.open_folder_path(std::path::Path::new("/no-such-hisyocode-dir")).unwrap_err(), "フォルダがありません");
    root.toggle_provider("claude");
    let project = root.current_project();
    assert!(!root.providers.is_enabled(&project, "claude"));
    let _ = std::fs::remove_dir_all(&dir);
}
