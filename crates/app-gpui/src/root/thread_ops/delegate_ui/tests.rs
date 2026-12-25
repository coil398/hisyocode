use super::*;
use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, TurnOutcome, FakeAdapter, FakeScript, RunStatus, Supervisor, ThreadEvent};
use hisyocode_server::{Loopback, RpcRequest, RpcResponse, backend::MemoryBackend};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

fn receive_replies(
    events: &mpsc::Receiver<ThreadEvent>, parent: &ThreadId, matches: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut replies = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while replies.len() < 2 {
        let event = events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = event.event {
            if event.thread_id == *parent && matches(&text) {
                replies.push(text);
            }
        }
    }
    replies
}

struct TestPeer {
    remote: Remote,
    stop: mpsc::Sender<()>,
    server: std::thread::JoinHandle<Vec<String>>,
}

impl TestPeer {
    fn finish(self) -> Vec<String> {
        drop(self.stop);
        self.server.join().unwrap()
    }
}

fn test_peer(
    id: &str,
    name: &str,
    sup: &Supervisor,
    mut rpc_override: impl FnMut(&RpcRequest) -> Option<RpcResponse> + Send + 'static,
) -> TestPeer {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = mpsc::channel::<()>();
    listener.set_nonblocking(true).unwrap();
    let backend = sup.handle();
    let server = std::thread::spawn(move || {
        let mut rpc = Loopback::new(MemoryBackend::with_supervisor(backend));
        let mut methods = Vec::new();
        while matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" { break; }
                if let Some((header, value)) = line.split_once(':') {
                    if header.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            use hisyocode_server::link_identity::{Challenge, PATH};
            if request_line.starts_with(&format!("POST {PATH} ")) {
                let challenge: Challenge = serde_json::from_slice(&body).unwrap();
                let link = hisyocode_core::text::links::Link {
                    id: "test".into(), name: "Test".into(), created_ms: 0,
                    // SHA-256 digest of the fixture's link token.
                    digest: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
                };
                let body = serde_json::to_vec(&challenge.prove(&[link]).unwrap()).unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(&body).unwrap();
                continue;
            }
            let request: RpcRequest = serde_json::from_slice(&body).unwrap();
            methods.push(request.method.clone());
            let reply = rpc_override(&request).unwrap_or_else(|| rpc.call(request));
            let body = serde_json::to_vec(&reply).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
        }
        methods
    });
    TestPeer { remote: Remote { id: id.into(), name: name.into(), origin, token: "test".into(), routes: Vec::new() }, stop, server }
}

#[test]
fn remote_same_pc_delegation_records_the_route_used_at_launch() {
    use hisyocode_core::text::links::Route;
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let (source, parent, _) = parent_fixture(home.path());
    let supervisor = source.live.supervisor_handle().unwrap();
    let peer = test_peer("lab", "Lab", &supervisor, |request| {
        (request.method == "agent.delegate").then(|| RpcResponse {
            id: request.id.clone(), error: None,
            body: Some(json!({"threadId": "same-pc-child", "cwd": "/project", "branch": null})),
        })
    });
    let mut root = RootView::with_sessions(Vec::new());
    root.set_remotes(vec![peer.remote.clone()]);
    refresh_peer(&mut root.remotes[0], 1_000);
    let expected = root.remotes[0].connected_route().unwrap().clone();
    root.select_remote("lab".into(), parent);
    let parent = root.delegation_parent().unwrap();
    root.desktop_services = true;
    root.launch_delegation(
        parent,
        Target { destination: Destination { remote: Some("lab".into()), location: Location::Native },
            provider: ProviderId("codex".into()), model: None },
        "/project".into(), "delegate".into(), None, None, None, false,
    ).unwrap();

    let key = ThreadKey("@lab:same-pc-child".into());
    let new_route = Route::direct("http://100.64.0.5:17475".into());
    root.remotes[0].switch_route(new_route.clone());
    root.remotes[0].state = crate::remote::RemoteState::Connected;
    assert_eq!(root.remotes[0].connected_route(), Some(&new_route));
    finish_delegate_job(&mut root, "thread.delegate");
    assert_eq!(root.remote_launch_route(&key), Some(&expected));
    root.sidebar.store.save(home.path()).unwrap();
    let stored = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(stored.threads[&key].launch_route, Some(expected));
    assert!(peer.finish().iter().any(|method| method == "agent.delegate"));
}

#[test]
fn remote_failover_switches_live_routes_and_updates_work_destination() {
    use hisyocode_core::text::links::{Route, UrlRouteKind};
    use hisyocode_core::ui_prefs::UiLanguage;
    let supervisor = Supervisor::new(vec![]);
    let lan_peer = test_peer("lab", "Lab", &supervisor, |_| None);
    let tailnet_peer = test_peer("lab", "Lab", &supervisor, |_| None);
    let unavailable = Route::direct("http://127.0.0.1:0".into());
    let lan = Route::direct(lan_peer.remote.origin.clone());
    let tailnet = Route::Url { kind: UrlRouteKind::Tailnet, origin: tailnet_peer.remote.origin.clone() };
    let mut remote = lan_peer.remote.clone();
    remote.routes = vec![unavailable, lan.clone(), tailnet.clone()];
    let mut root = RootView::with_sessions(Vec::new());
    root.fill.prefs.language = UiLanguage::En;
    root.set_remotes(vec![remote]);

    let poll = |root: &mut RootView, now| {
        let panel = &mut root.remotes[0];
        let poll = panel.begin_poll(now, false).unwrap();
        let generation = poll.generation;
        let mut result = poll.fetch();
        panel.restore_sidebar_changes(&mut result);
        assert!(panel.finish_poll(generation, result.snapshot, now, false));
    };
    poll(&mut root, 0);
    assert_eq!(root.fanout_location_label(&Location::Native, Some("lab")), "Lab · Reconnecting");
    assert!(root.fanout_locations().iter().any(|choice| choice.remote.as_deref() == Some("lab")));
    poll(&mut root, 1);
    assert_eq!(root.remotes[0].connected_route(), Some(&lan));
    assert_eq!(root.remotes[0].destination_label(&Location::Native, UiLanguage::En),
        format!("Lab · Connected · LAN · {}", lan.destination()));
    let pending = root.remotes[0].begin_poll(1_001, false).unwrap();
    root.remotes[0].switch_route(tailnet.clone());
    assert_eq!(root.remotes[0].connected_route(), Some(&lan));
    let generation = pending.generation;
    root.remotes[0].finish_poll(generation, pending.fetch().snapshot, 1_001, false);
    poll(&mut root, 1_002);
    assert_eq!(root.remotes[0].connected_route(), Some(&tailnet));
    assert_eq!(root.fanout_location_label(&Location::Native, Some("lab")),
        format!("Lab · Connected · Tailnet · {}", tailnet.destination()));

    assert!(tailnet_peer.finish().iter().any(|method| method == "agent.list"));
    poll(&mut root, 2_002);
    assert_eq!(root.remotes[0].connected_route(), Some(&tailnet));
    poll(&mut root, 2_003);
    poll(&mut root, 2_004);
    assert_eq!(root.remotes[0].connected_route(), Some(&lan));
    assert!(lan_peer.finish().iter().any(|method| method == "agent.list"));
}

fn refresh_peer(panel: &mut RemotePanel, now: u64) {
    let poll = panel.begin_poll(now, false).unwrap();
    let generation = poll.generation;
    assert!(panel.finish_poll(generation, poll.fetch().snapshot, now, false));
    assert!(panel.connected());
}

fn finish_delegate_job(root: &mut RootView, expected: &str) {
    let (name, work) = root.local_jobs.pop().unwrap();
    assert_eq!(name, expected);
    std::thread::spawn(work).join().unwrap().unwrap()(root).unwrap();
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !condition() {
        assert!(Instant::now() < deadline, "delegation did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn answer(text: &str) -> AgentEvent {
    AgentEvent::Item {
        turn_id: "first".into(), item_id: text.into(), phase: ItemPhase::Completed,
        kind: ItemKind::AgentMessage, text: text.into(), exit_code: None, outcome: None,
    }
}

fn first_answer(text: &str) -> Vec<AgentEvent> {
    vec![
        AgentEvent::TurnStarted { turn_id: "first".into() },
        answer("途中経過"),
        answer(text),
        AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
        AgentEvent::Status { status: RunStatus::Idle },
    ]
}

fn parent_fixture(home: &Path) -> (RootView, ThreadId, std::sync::mpsc::Receiver<ThreadEvent>) {
    let mut script = FakeScript::new("native-parent");
    script.provider_id = Some("codex".into());
    let mut live = LivePanel::fake(script);
    hisyocode_core::event_replay::persist_supervised(home.to_owned(), &live.supervisor_handle().unwrap());
    let parent = live
        .client()
        .start(
            &ProviderId("codex".into()),
            StartParams {
                project: None,
                side_session: false,
                account_profile: None,
                cwd: home.to_owned(),
                additional_folders: Vec::new(),
                model: Some("parent-model".into()),
                permission_mode: PermissionMode::Supervised,
                initial_prompt: None,
                resume_native_id: None,
                fork_from_native_id: None,
                effort: None,
                service_tier: None,
                location: Location::Native,
            },
        )
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    live.supervisor_handle()
        .unwrap()
        .subscribe(Arc::new(move |event| {
            let _ = tx.send(event.clone());
        }));
    live.refresh();
    let mut row = super::super::tests::session(&parent.0, "親", TurnStatus::Completed);
    row.cwd = Some(home.to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.to_owned());
    root.live = live;
    root.focus_composer();
    (root, parent, rx)
}

#[test]
fn delegate_mention_requires_task_and_defers_to_a_real_file() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    root.composer.set_draft("@CODEX");
    assert!(root.delegation_mention_notice().is_some());
    assert!(root.try_mention_delegation(false).is_none());
    root.composer.set_draft("@codex/ task");
    assert!(root.try_mention_delegation(false).is_none());
    let collision = home.path().join("codex");
    std::fs::write(&collision, "notes").unwrap();
    root.composer.set_draft("@codex task");
    assert!(root.delegation_mention_notice().is_some());
    assert!(root.try_mention_delegation(false).is_none());
    std::fs::remove_file(collision).unwrap();
    let parent_key = root.displayed_key();
    root.send_composer().unwrap();
    assert!(root.composer.draft.is_empty());
    assert_eq!(root.displayed_key(), parent_key);
    let supervisor = root.live.supervisor_handle().unwrap();
    assert_eq!(
        supervisor.start_meta(&parent).unwrap().1.model.as_deref(),
        Some("parent-model")
    );
    let child = supervisor
        .list()
        .into_iter()
        .find(|info| info.parent.as_ref() == Some(&parent))
        .unwrap();
    assert!(child.delegated);
    assert_eq!(
        supervisor
            .start_meta(&child.thread_id)
            .unwrap()
            .1
            .initial_prompt
            .as_deref(),
        Some("task")
    );
}

#[gpui::test]
fn delegate_dialog_accepts_text_tab_escape_and_ctrl_enter(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    root.dispatch("thread.delegate").unwrap();
    let (view, cx) = cx.add_window_view(move |_, _| root);
    cx.simulate_resize(gpui::size(px(1000.), px(760.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("delegate-dialog").is_some());
    cx.simulate_keystrokes("tab escape");
    assert!(view.read_with(cx, |root, _| root.delegate_dialog.is_none()));
    view.update(cx, |root, cx| {
        root.dispatch("thread.delegate").unwrap();
        cx.notify();
    });
    cx.simulate_keystrokes("a b");
    view.update(cx, |root, _| {
        // The platform key path and programmatic action use the same field.
        assert_eq!(root.delegate_dialog.as_ref().unwrap().task, "ab");
    });
    cx.simulate_keystrokes("enter c d");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_keystrokes("up x");
    view.read_with(cx, |root, _| {
        assert_eq!(root.delegate_dialog.as_ref().unwrap().task, "abx\ncd");
    });
    cx.simulate_keystrokes("ctrl-enter");
    view.read_with(cx, |root, _| {
        assert!(root.delegate_dialog.is_none());
        assert!(root.composer.draft.is_empty());
        let supervisor = root.live.supervisor_handle().unwrap();
        let child = supervisor
            .list()
            .into_iter()
            .find(|info| info.parent.as_ref() == Some(&parent))
            .unwrap();
        assert_eq!(
            supervisor
                .start_meta(&child.thread_id)
                .unwrap()
                .1
                .initial_prompt
                .as_deref(),
            Some("abx\ncd")
        );
    });
}

#[test]
fn delegate_cross_pc_mention_chooses_folder_and_returns_first_reply() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, events) = parent_fixture(home.path());
    let folder_name = home.path().file_name().unwrap().to_string_lossy();
    let folder = format!("/first/{folder_name}");
    let other_folder = format!("/second/{folder_name}");
    let listed_folders = serde_json::json!({
        "path": "/",
        "breadcrumbs": [],
        "rows": [
            {"name": folder_name, "path": folder, "git": true},
            {"name": folder_name, "path": other_folder, "git": true},
        ],
    });
    let mut script = FakeScript::new("native-child");
    script.provider_id = Some("claude".into());
    script.after_start = first_answer("接続先の結果");
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let peer = test_peer("peer", "Mac Mini", &supervisor, move |request| {
        (request.method == "agent.folders").then(|| RpcResponse {
            id: request.id.clone(), error: None, body: Some(listed_folders.clone()),
        })
    });
    root.set_remotes(vec![peer.remote.clone()]);
    root.remotes[0].state = crate::remote::RemoteState::Connected;
    use hisyocode_core::providers::model_catalog::{Model, ModelList, ModelState};
    root.remotes[0].models.entries.push(ModelList {
        provider: "claude".into(),
        location: Location::Native,
        state: ModelState::Ready,
        failure: None,
        fetched_at_ms: None,
        models: vec![Model {
            id: "sonnet-test".into(),
            name: "Sonnet test".into(),
            ..Model::default()
        }],
    });
    let key = root.displayed_key().unwrap();
    root.composer.set_draft("@MAC-MINI:sonnet-test 調べて");
    assert!(
        root.delegation_mention_notice()
            .unwrap()
            .contains("Mac Mini")
    );
    root.composer.attachments.push(Attachment { path: home.path().join("image.png"), bytes: 1, is_dir: false });
    assert!(root.send_composer().unwrap_err().contains("添付ファイル"));
    assert_eq!(root.composer.attachments.len(), 1);
    root.composer.attachments.clear();
    root.desktop_services = true;
    root.send_composer().unwrap();
    assert!(root.composer.draft.is_empty());
    root.send_composer().unwrap();
    assert_eq!(root.local_jobs.len(), 1);
    finish_delegate_job(&mut root, "delegate.mention");
    root.close_delegate_dialog();
    assert_eq!(root.composer.draft, "@MAC-MINI:sonnet-test 調べて");
    root.send_composer().unwrap();
    finish_delegate_job(&mut root, "delegate.mention");
    let dialog = root.delegate_dialog.as_mut().unwrap();
    assert_eq!(dialog.target.destination.remote.as_deref(), Some("peer"));
    assert_eq!(dialog.target.provider.as_str(), "claude");
    assert_eq!(dialog.target.model.as_deref(), Some("sonnet-test"));
    assert_eq!(dialog.task, "調べて");
    assert!(dialog.folder.is_empty());
    assert!(dialog.folders.contains(&folder) && dialog.folders.contains(&other_folder));
    dialog.folder = folder.clone();
    root.confirm_delegation().unwrap();
    finish_delegate_job(&mut root, "thread.delegate");
    assert!(root.delegate_dialog.is_none() && root.composer.draft.is_empty());
    let stored = delegate::remote_delegations(home.path()).unwrap();
    let [link] = stored.as_slice() else {
        panic!("expected one delegation")
    };
    assert_eq!(link.parent_key, key);
    assert_eq!(link.parent_thread, parent);
    assert_eq!(link.child_remote.as_deref(), Some("peer"));
    assert_eq!(root.remote_delegations[0].child_key, link.child_key);
    let params = supervisor.start_meta(&link.child_thread).unwrap().1;
    assert_eq!(params.model.as_deref(), Some("sonnet-test"));
    assert_eq!(params.initial_prompt.as_deref(), Some("調べて"));
    assert_eq!(params.cwd, PathBuf::from(folder));

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if event.thread_id != parent {
            continue;
        }
        if let AgentEvent::Item {
            kind: ItemKind::UserMessage,
            text,
            ..
        } = event.event
        {
            if text.contains("接続先の結果") {
                assert!(text.contains("Mac Mini / Claude / sonnet-test"), "{text}");
                assert!(!text.contains("途中経過"), "{text}");
                break;
            }
        }
    }
    wait_until(|| {
        root.drive_delegation_watches();
        root.remote_delegations[0].delivered
    });
    assert!(delegate::remote_delegations(home.path()).unwrap()[0].delivered);
    let methods = peer.finish();
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "agent.startRemoteChild")
            .count(),
        1
    );
    assert!(
        !methods
            .iter()
            .any(|method| method == "agent.sendPrompt" || method == "agent.send")
    );
    assert_eq!(root.displayed_key(), Some(key));
}

#[test]
fn delegate_mention_clears_before_async_start_and_restores_rejected_draft() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    root.desktop_services = true;
    root.composer.set_draft("@codex first");
    root.composer.set_reply("前の返答");
    root.send_composer().unwrap();
    let (name, work) = root.local_jobs.pop().unwrap();
    assert_eq!(name, "thread.delegate");
    assert!(root.manual_jobs.is_empty());
    let (allow, ready) = mpsc::channel();
    let job = std::thread::spawn(move || { ready.recv().unwrap(); work() });
    assert!(root.composer.draft.is_empty());
    root.send_composer().unwrap();
    assert!(root.local_jobs.is_empty());
    allow.send(()).unwrap();
    job.join().unwrap().unwrap()(&mut root).unwrap();
    let sup = root.live.supervisor_handle().unwrap();
    let children: Vec<_> = sup.list().into_iter().filter(|row| row.parent.as_ref() == Some(&parent)).collect();
    assert_eq!(children.len(), 1);
    assert_eq!(sup.start_meta(&children[0].thread_id).unwrap().1.initial_prompt.as_deref(), Some("> 前の返答\n\nfirst"));

    root.composer.set_draft("@codex rejected");
    root.composer.set_reply("引用を戻す");
    root.send_composer().unwrap();
    assert!(root.composer.draft.is_empty());
    sup.shutdown();
    finish_delegate_job(&mut root, "thread.delegate");
    assert_eq!(root.composer.draft, "@codex rejected");
    assert_eq!(root.composer.reply.as_deref(), Some("引用を戻す"));
    root.composer.set_draft("@codex rejected again");
    root.send_composer().unwrap();
    root.composer.set_draft("edited");
    root.composer.set_draft("");
    finish_delegate_job(&mut root, "thread.delegate");
    assert!(root.composer.draft.is_empty());
}

#[test]
fn delegate_mention_send_and_new_launches_child_then_opens_composer() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    root.desktop_services = true;
    root.composer.set_draft("@codex next");
    root.dispatch("composer.sendAndNew").unwrap();
    assert!(root.composer.draft.is_empty());
    assert!(!root.new_thread.open);
    finish_delegate_job(&mut root, "thread.delegate");
    assert!(root.new_thread.open);
    let sup = root.live.supervisor_handle().unwrap();
    assert!(sup.list().iter().any(|row| row.parent.as_ref() == Some(&parent)));
}

fn link_for_child(
    parent_key: ThreadKey, parent_thread: ThreadId, child: ThreadId, remote: Option<&str>,
) -> RemoteDelegation {
    let provider = ProviderId("codex".into());
    RemoteDelegation {
        parent_key, parent_thread, parent_remote: None,
        child_key: child_key(remote, &provider, &child),
        child_thread: child, child_remote: remote.map(str::to_owned),
        provider, target_label: "Child PC".into(), launch_route: None, model: None, cwd: std::env::temp_dir(),
        branch: None, created_at: 0, delivered: false, work_split_attempt: None,
    }
}

fn start_fake(sup: &Supervisor, path: &Path, prompt: &str) -> ThreadId {
    sup.start(&ProviderId("codex".into()), StartParams {
        project: None,
        side_session: false, account_profile: None, cwd: path.to_owned(), additional_folders: Vec::new(),
        model: None, permission_mode: PermissionMode::Supervised, initial_prompt: Some(prompt.into()),
        resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None,
        location: Location::Native,
    }).unwrap()
}

#[test]
fn delegate_watch_restores_two_undelivered_links_and_resumes_stopped_parent() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, events) = parent_fixture(home.path());
    let sup = root.live.supervisor_handle().unwrap();
    sup.send(&parent, "親の依頼").unwrap();
    wait_until(|| hisyocode_core::event_replay::native_session_id(home.path(), &parent.0).is_some());
    sup.stop(&parent).unwrap();
    wait_until(|| sup.status(&parent).is_some_and(SessionStatus::is_exited));

    let mut script = FakeScript::new("native-child");
    script.provider_id = Some("codex".into());
    script.after_start = first_answer("返却本文");
    let child_sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let peer = test_peer("peer", "Child PC", &child_sup, |_| None);
    root.set_remotes(vec![peer.remote.clone()]);
    let parent_key = root.displayed_key().unwrap();
    for i in 0..2 {
        let child = start_fake(&child_sup, home.path(), &format!("child-{i}"));
        let mut link = link_for_child(parent_key.clone(), parent.clone(), child, Some("peer"));
        link.model = Some(format!("reply-{i}"));
        delegate::save_remote_delegation(home.path(), link, &BTreeSet::new()).unwrap();
    }

    root.remote_delegations = delegate::remote_delegations(home.path()).unwrap();
    root.drive_delegation_watches();
    assert!(root.delegation_watches.is_empty());
    refresh_peer(&mut root.remotes[0], 1_000);
    root.drive_delegation_watches();
    root.drive_delegation_watches();
    assert_eq!(root.delegation_watches.len(), 2);
    wait_until(|| {
        root.drive_delegation_watches();
        root.remote_delegations.iter().all(|link| link.delivered)
    });
    assert!(root.thread_errors.get(&parent_key).is_none(), "{:?}", root.thread_errors);
    let received = receive_replies(&events, &parent, |text| text.contains("返却本文"));
    assert!(received.iter().any(|text| text.contains("reply-0")));
    assert!(received.iter().any(|text| text.contains("reply-1")));
    assert!(!sup.status(&parent).unwrap().is_exited());
    assert!(delegate::remote_delegations(home.path()).unwrap().iter().all(|link| link.delivered));
    assert!(root.delegation_watches.is_empty());
    peer.finish();
}

#[test]
fn delegate_waiting_remote_link_protects_unselected_parent_from_hibernation() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let sup = root.live.supervisor_handle().unwrap();
    let key = root.displayed_key().unwrap();
    root.list.selected = None;
    assert!(!root.hibernate_keep_threads().contains(&parent));
    root.remote_delegations.push(link_for_child(key, parent.clone(), ThreadId("child".into()), Some("peer")));
    let now = hisyocode_core::sys::now_ms() + 60_001;
    assert!(sup.hibernate_idle(now, 60_000, &root.hibernate_keep_threads()).unwrap().is_empty());
    root.remote_delegations[0].delivered = true;
    assert_eq!(sup.hibernate_idle(now, 60_000, &root.hibernate_keep_threads()).unwrap(), [parent]);
}

#[test]
fn delegate_watch_truncated_window_uses_saved_first_reply_on_both_pcs() {
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native-child");
    script.provider_id = Some("codex".into());
    script.after_start = first_answer("初回の最終結果");
    script.after_start.extend((0..hisyocode_core::agent::EVENT_RING).map(|_| answer("後続ターン")));
    script.after_start.push(AgentEvent::TurnCompleted { turn_id: "followup".into(), outcome: TurnOutcome::Completed });
    let live = LivePanel::fake(script);
    let sup = live.supervisor_handle().unwrap();
    hisyocode_core::event_replay::persist_supervised(home.path().to_owned(), &sup);
    let child = start_fake(&sup, home.path(), "task");
    wait_until(|| sup.events_since(&child, 0).is_ok_and(|window| window.events.iter().any(|event| {
        matches!(&event.event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "followup")
    })));
    wait_until(|| hisyocode_core::events::load(home.path(), &child.0).is_ok_and(|events| {
        events.iter().any(|event| matches!(&event.event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "followup"))
    }));
    assert!(sup.events_since(&child, 0).unwrap().truncated);
    let mut link = link_for_child(ThreadKey("codex/parent".into()), ThreadId("parent".into()), child, None);
    let body = ReplyWatch::default().read(live.client().as_ref(), None, &link, home.path(), "child", "model").unwrap();
    assert!(body.ends_with("初回の最終結果"), "{body}");
    assert!(!body.contains("途中経過") && !body.contains("後続ターン"));
    let peer = reply_peer(&sup, home.path());
    link.child_remote = Some(peer.remote.id.clone());
    let agent = RemoteAgent::new(&peer.remote.origin, &peer.remote.token);
    let other_home = tempfile::tempdir().unwrap();
    let body = ReplyWatch::default().read(&agent, Some(&agent), &link, other_home.path(), "child", "model").unwrap();
    assert!(body.ends_with("初回の最終結果"), "{body}");
    assert_eq!(peer.finish().iter().filter(|method| *method == "agent.firstReply").count(), 1);

    let missing_peer = reply_peer(&sup, other_home.path());
    let agent = RemoteAgent::new(&missing_peer.remote.origin, &missing_peer.remote.token);
    let missing = ReplyWatch::default().read(&agent, Some(&agent), &link, other_home.path(), "child", "model");
    assert!(missing.is_none(), "一覧にない子は状態不明として監視を継続する");
    missing_peer.finish();
}

#[test]
fn suppress_delegation_cancels_known_watch_when_link_file_cannot_be_read() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let link = link_for_child(root.displayed_key().unwrap(), parent, ThreadId("child".into()), Some("peer"));
    let child_key = link.child_key.clone();
    root.remote_delegations.push(link.clone());
    let cancellation = Arc::new(WatchCancellation::default());
    let job = refresh::ThreadJob::spawn("delegate.cancel.test", || {
        std::thread::sleep(Duration::from_millis(100));
        Ok(None)
    }).unwrap();
    root.delegation_watches.insert(child_key.clone(), DelegationWatch {
        parent_key: link.parent_key.clone(), delivery: Arc::default(), cancellation: cancellation.clone(), job,
    });
    std::fs::create_dir_all(home.path().join(".hisyocode/remote-delegations.json")).unwrap();
    root.suppress_delegation_replies(&BTreeSet::from([(link.child_remote.clone(), link.child_thread.0.clone())])).unwrap();
    assert!(cancellation.cancelled());
    assert!(root.remote_delegations.iter().find(|saved| saved.child_key == child_key).unwrap().delivered);
}

#[test]
fn stopped_delegate_completion_keeps_error_and_does_not_show_success() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, _, _) = parent_fixture(home.path());
    let key = root.displayed_key().unwrap();
    root.thread_errors.insert(key.clone(), "停止しました".into());
    let before = root.fill.status.clone();
    let revision = root.selection_revision;
    show_delegate_success(&mut root, true, revision, &key,
        &Delegated { child: ThreadId("child".into()), cwd: home.path().into(), branch: None }, &None);
    assert_eq!(root.thread_errors.get(&key).map(String::as_str), Some("停止しました"));
    assert_eq!(root.fill.status, before);
}

#[test]
fn stopping_child_from_its_own_screen_suppresses_its_reply() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let link = link_for_child(ThreadKey("codex/upstream".into()), ThreadId("upstream".into()), parent.clone(), None);
    root.remote_delegations.push(link);
    root.control_thread_with_children(true).unwrap();
    assert!(root.remote_delegations[0].delivered);
}

fn reply_peer(sup: &Supervisor, home: &Path) -> TestPeer {
    let home = home.to_owned();
    let history_tail = sup.handle();
    test_peer("peer", "Child PC", sup, move |request| {
        (request.method == "agent.firstReply").then(|| {
            let thread: ThreadId = serde_json::from_value(request.body["threadId"].clone()).unwrap();
            RpcResponse {
                id: request.id.clone(), error: None,
                body: Some(serde_json::to_value(delegate::saved_first_reply(&home, &thread, Some(&history_tail))).unwrap()),
            }
        })
    })
}

#[test]
fn delegate_watch_waits_through_truncation_and_remote_turn_completion() {
    use hisyocode_core::agent::FakeRule;
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native-child");
    script.provider_id = Some("codex".into());
    script.after_start = vec![AgentEvent::TurnStarted { turn_id: "first".into() }];
    script.after_start.extend((0..=hisyocode_core::agent::EVENT_RING).map(|_| answer("処理中")));
    script.after_start.push(AgentEvent::Status { status: RunStatus::Running });
    script.rules.push(FakeRule { text: "finish".into(), events: first_answer("初回の結果") });
    let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    hisyocode_core::event_replay::persist_supervised(home.path().to_owned(), &sup);
    let child = start_fake(&sup, home.path(), "task");
    wait_until(|| sup.events_since(&child, 0).is_ok_and(|window| window.truncated)
        && sup.status(&child) == Some(SessionStatus::Running));
    let peer = reply_peer(&sup, home.path());
    let agent = RemoteAgent::new(&peer.remote.origin, &peer.remote.token);
    let link = link_for_child(ThreadKey("codex/parent".into()), ThreadId("parent".into()), child.clone(), Some("peer"));
    let local = tempfile::tempdir().unwrap();
    let mut watch = ReplyWatch::default();
    assert!(watch.read(&agent, Some(&agent), &link, local.path(), "child", "model").is_none());
    assert!(watch.reply.cursor > 2_000);
    peer.finish();
    assert!(watch.read(&agent, Some(&agent), &link, local.path(), "child", "model").is_none());
    sup.send(&child, "finish").unwrap();
    wait_until(|| delegate::saved_first_reply(home.path(), &child, None).is_some());
    let reconnected = reply_peer(&sup, home.path());
    let agent = RemoteAgent::new(&reconnected.remote.origin, &reconnected.remote.token);
    assert!(watch.read(&agent, Some(&agent), &link, local.path(), "child", "model").unwrap().ends_with("初回の結果"));
    reconnected.finish();
}

#[test]
fn delegate_pending_child_stop_is_notified_and_runs_after_reconnect() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let mut script = FakeScript::new("native-child");
    script.provider_id = Some("codex".into());
    let child_sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let child = start_fake(&child_sup, home.path(), "child");
    let peer = test_peer("peer", "Child PC", &child_sup, |_| None);
    root.set_remotes(vec![peer.remote.clone()]);
    let key = root.displayed_key().unwrap();
    root.remote_delegations.push(link_for_child(key.clone(), parent.clone(), child.clone(), Some("peer")));
    root.control_thread_with_children(true).unwrap();
    root.stop_all_children().unwrap();
    assert!(root.remote_delegations[0].delivered);
    assert!(root.thread_errors.get(&key).unwrap().contains("再接続時に停止します"));
    assert!(!root.drive_pending_remote_stops());
    assert!(!child_sup.status(&child).unwrap().is_exited());
    wait_until(|| {
        root.finish_thread_controls();
        root.live.supervisor_handle().unwrap().status(&parent).unwrap().is_exited()
    });
    refresh_peer(&mut root.remotes[0], 1_000);
    wait_until(|| root.drive_pending_remote_stops());
    root.drive_delegation_watches();
    assert!(child_sup.status(&child).unwrap().is_exited());
    assert!(root.remote_delegations[0].delivered);
    assert!(!root.thread_errors.contains_key(&key));
    assert_eq!(peer.finish().iter().filter(|method| *method == "agent.stop").count(), 1);
}

#[test]
fn delegate_parent_stop_cancels_watch_before_remote_child_exits() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, events) = parent_fixture(home.path());
    let parent_sup = root.live.supervisor_handle().unwrap();
    parent_sup.send(&parent, "親の依頼").unwrap();
    wait_until(|| hisyocode_core::event_replay::native_session_id(home.path(), &parent.0).is_some());
    let mut script = FakeScript::new("remote");
    script.provider_id = Some("codex".into());
    let child_sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let child = start_fake(&child_sup, home.path(), "task");
    let peer = test_peer("peer", "Child PC", &child_sup, |_| None);
    root.set_remotes(vec![peer.remote.clone()]);
    refresh_peer(&mut root.remotes[0], 1_000);
    let link = link_for_child(root.displayed_key().unwrap(), parent.clone(), child.clone(), Some("peer"));
    delegate::save_remote_delegation(home.path(), link.clone(), &BTreeSet::new()).unwrap();
    root.remote_delegations.push(link.clone());
    root.drive_delegation_watches();
    let cancel = root.delegation_watches[&link.child_key].cancellation.clone();
    root.control_thread_with_children(true).unwrap();
    assert!(cancel.cancelled());
    wait_until(|| {
        root.finish_thread_controls();
        root.drive_pending_remote_stops();
        root.drive_delegation_watches();
        root.delegation_watches.is_empty() && child_sup.status(&child).unwrap().is_exited()
            && parent_sup.status(&parent).unwrap().is_exited()
    });
    root.drive_delegation_watches();
    assert!(root.delegation_watches.is_empty());
    assert!(parent_sup.status(&parent).unwrap().is_exited());
    assert!(delegate::remote_delegations(home.path()).unwrap()[0].delivered);
    assert!(!events.try_iter().any(|ev| matches!(ev.event, AgentEvent::Item { text, .. } if text.contains("子スレッド（"))));
    peer.finish();
}

#[test]
fn stopped_parent_stops_two_local_children_with_distinct_control_keys() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let sup = root.live.supervisor_handle().unwrap();
    let first = start_fake(&sup, home.path(), "first");
    let second = start_fake(&sup, home.path(), "second");
    let parent_key = root.displayed_key().unwrap();
    root.delegation_stop_revisions.insert(parent_key.clone(), 1);
    root.stop_launched_child(None, first.clone(), parent_key.clone());
    root.stop_launched_child(None, second.clone(), parent_key);
    wait_until(|| {
        root.finish_thread_controls();
        sup.status(&first).unwrap().is_exited() && sup.status(&second).unwrap().is_exited()
    });
    assert!(sup.status(&parent).is_some_and(|status| !status.is_exited()));
}

#[test]
fn delegate_reply_lease_allows_one_delivery_for_two_watchers() {
    let home = tempfile::tempdir().unwrap();
    let (root, parent, _) = parent_fixture(home.path());
    let mut script = FakeScript::new("remote");
    script.provider_id = Some("codex".into());
    script.after_start = first_answer("配送本文");
    let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let child = start_fake(&sup, home.path(), "task");
    let peer = test_peer("peer", "Child PC", &sup, |_| None);
    let agent = RemoteAgent::new(&peer.remote.origin, &peer.remote.token);
    let link = link_for_child(root.displayed_key().unwrap(), parent.clone(), child, Some("peer"));
    delegate::save_remote_delegation(home.path(), link.clone(), &BTreeSet::new()).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let parent_peer = test_peer("parent", "Parent PC", &root.live.supervisor_handle().unwrap(), |_| None);
    let parent_agent = RemoteAgent::new(&parent_peer.remote.origin, &parent_peer.remote.token);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..2).map(|_| scope.spawn(|| {
            barrier.wait();
            watch_reply(Arc::new(parent_agent.clone()), Some(parent_agent.clone()), Arc::new(agent.clone()), Some(agent.clone()),
                &link, home.path(), &Mutex::new(()), &WatchCancellation::default())
        })).collect();
        for job in jobs {
            assert_eq!(job.join().unwrap(), Ok(None));
        }
    });
    assert_eq!(parent_peer.finish().iter().filter(|method| *method == "agent.send").count(), 1);
    assert!(delegate::remote_delegations(home.path()).unwrap()[0].delivered);
    peer.finish();
}

#[test]
fn delegate_stop_transport_failure_is_retried_on_reconnection() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let mut script = FakeScript::new("remote");
    script.provider_id = Some("codex".into());
    let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let child = start_fake(&sup, home.path(), "task");
    let first = test_peer("peer", "Child PC", &sup, |_| None);
    root.set_remotes(vec![first.remote.clone()]);
    refresh_peer(&mut root.remotes[0], 1_000);
    let key = root.displayed_key().unwrap();
    root.remote_delegations.push(link_for_child(key.clone(), parent, child.clone(), Some("peer")));
    first.finish();
    assert!(root.remotes[0].connected());
    root.stop_all_children().unwrap();
    wait_until(|| root.drive_pending_remote_stops());
    assert!(root.thread_errors[&key].contains("再接続時に停止します"));
    assert!(!sup.status(&child).unwrap().is_exited());
    let second = test_peer("peer", "Child PC", &sup, |_| None);
    root.set_remotes(vec![second.remote.clone()]);
    refresh_peer(&mut root.remotes[0], 2_000);
    wait_until(|| root.drive_pending_remote_stops());
    assert!(sup.status(&child).unwrap().is_exited());
    assert!(!root.thread_errors.contains_key(&key));
    assert_eq!(second.finish().iter().filter(|method| *method == "agent.stop").count(), 1);
}

#[test]
fn delegate_stop_disconnected_child_and_grandchild_excludes_exited_and_removed() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let mut script = FakeScript::new("remote");
    script.provider_id = Some("codex".into());
    let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let child = start_fake(&sup, home.path(), "child");
    let descendant = |task: &str| delegate::delegate_detailed_in(home.path(), &sup, DelegateRequest {
        parent: child.clone(), provider: ProviderId("codex".into()), task: task.into(), model: None,
        location: Location::Native, cwd: home.path().to_owned(), worktree: None,
    }).unwrap().child;
    let grandchild = descendant("grandchild");
    let exited = descendant("exited");
    sup.stop(&exited).unwrap();
    wait_until(|| sup.status(&exited).unwrap().is_exited());
    let peer = test_peer("peer", "Child PC", &sup, |_| None);
    root.set_remotes(vec![peer.remote.clone()]);
    refresh_peer(&mut root.remotes[0], 1_000);
    let failed_poll = root.remotes[0].begin_poll(2_000, false).unwrap();
    root.remotes[0].finish_poll(failed_poll.generation, Err("切断".into()), 2_000, false);
    let key = root.displayed_key().unwrap();
    root.remote_delegations.push(link_for_child(key.clone(), parent.clone(), child.clone(), Some("peer")));
    root.remote_delegations.push(link_for_child(key.clone(), parent, ThreadId("removed".into()), Some("removed")));
    root.stop_all_children().unwrap();
    let pending = root.pending_remote_stop_ids();
    assert_eq!(pending, BTreeSet::from([("peer".into(), child.0.clone()), ("peer".into(), grandchild.0.clone())]));
    refresh_peer(&mut root.remotes[0], 60_000);
    wait_until(|| {
        root.drive_pending_remote_stops();
        root.pending_remote_stop_ids().is_empty()
    });
    for id in [child, grandchild] {
        assert!(sup.status(&id).unwrap().is_exited());
    }
    assert!(!root.thread_errors.contains_key(&key));
    assert_eq!(peer.finish().iter().filter(|method| *method == "agent.stop").count(), 2);
}

#[test]
fn delegate_local_claude_child_uses_last_account_for_remote_parent() {
    let home = tempfile::tempdir().unwrap();
    let source_home = tempfile::tempdir().unwrap();
    let (source, parent, _) = parent_fixture(source_home.path());
    let sup = source.live.supervisor_handle().unwrap();
    let peer = test_peer("peer", "Parent PC", &sup, |_| None);
    let mut root = RootView::with_sessions(Vec::new());
    root.term_base = Some(home.path().to_owned());
    let mut script = FakeScript::new("claude-child");
    script.provider_id = Some("claude".into());
    root.live = LivePanel::fake(script);
    let accounts = hisyocode_core::providers::account_profiles::AccountHome::for_location(home.path(), &Location::Native).unwrap();
    accounts.create("claude", "work").unwrap();
    hisyocode_core::providers::account_profiles::remember_claude(home.path(), &Location::Native, Some("work")).unwrap();
    root.set_remotes(vec![peer.remote.clone()]);
    refresh_peer(&mut root.remotes[0], 1_000);
    root.select_remote("peer".into(), parent);
    let parent = root.delegation_parent().unwrap();
    root.launch_delegation(parent, Target {
        destination: Destination { remote: None, location: Location::Native },
        provider: ProviderId("claude".into()), model: None,
    }, home.path().to_owned(), "作業".into(), None, None, None, false).unwrap();
    let child = &root.remote_delegations[0].child_thread;
    let params = root.live.supervisor_handle().unwrap().start_meta(child).unwrap().1;
    assert_eq!(params.account_profile.as_deref(), Some("work"));
    root.set_remotes(Vec::new());
    wait_until(|| {
        root.drive_delegation_watches();
        root.delegation_watches.is_empty()
    });
    assert!(!root.remote_delegations[0].delivered);
    peer.finish();
}

#[test]
fn delegate_watch_restarts_on_remote_update_and_cancels_on_removal() {
    let home = tempfile::tempdir().unwrap();
    let (mut root, parent, _) = parent_fixture(home.path());
    let mut script = FakeScript::new("remote");
    script.provider_id = Some("codex".into());
    let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let child = start_fake(&sup, home.path(), "task");
    let first = test_peer("peer", "Child PC", &sup, |_| None);
    let second = test_peer("peer", "New PC", &sup, |_| None);
    let link = link_for_child(root.displayed_key().unwrap(), parent, child, Some("peer"));
    delegate::save_remote_delegation(home.path(), link.clone(), &BTreeSet::new()).unwrap();
    root.remote_delegations.push(link.clone());
    root.set_remotes(vec![first.remote.clone()]);
    refresh_peer(&mut root.remotes[0], 1_000);
    root.drive_delegation_watches();
    let first_watch = root.delegation_watches[&link.child_key].cancellation.clone();
    root.set_remotes(vec![second.remote.clone()]);
    assert!(first_watch.cancelled());
    refresh_peer(&mut root.remotes[0], 1_000);
    wait_until(|| {
        root.drive_delegation_watches();
        root.delegation_watches.get(&link.child_key).is_some_and(|watch| !watch.cancellation.cancelled())
    });
    let second_watch = root.delegation_watches[&link.child_key].cancellation.clone();
    root.set_remotes(Vec::new());
    assert!(second_watch.cancelled());
    wait_until(|| {
        root.drive_delegation_watches();
        root.delegation_watches.is_empty()
    });
    assert!(!delegate::remote_delegations(home.path()).unwrap()[0].delivered);
    first.finish();
    second.finish();
}

#[test]
fn delegate_remote_parent_routes_to_local_and_second_peer_then_resumes_for_both_replies() {
    use hisyocode_core::agent::FakeRule;
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let source_home = tempfile::tempdir().unwrap();
    let (source, parent, events) = parent_fixture(source_home.path());
    let source_sup = source.live.supervisor_handle().unwrap();
    let server_sup = source_sup.handle();
    let save_home = source_home.path().to_owned();
    let mut busy_once = true;
    let peer_a = test_peer("a", "PC A", &source_sup, move |request| {
        let id = request.id.clone();
        match request.method.as_str() {
            "agent.resumeThread" => {
                let thread: ThreadId = serde_json::from_value(request.body["threadId"].clone()).unwrap();
                let session = hisyocode_core::event_replay::replay(&save_home, &thread.0).unwrap();
                let resumed = server_sup.resume_saved(&save_home, thread, &session, PermissionMode::Supervised, &Default::default()).unwrap();
                Some(RpcResponse { id, error: None, body: Some(json!({"threadId": resumed})) })
            }
            "agent.send" if std::mem::take(&mut busy_once) => {
                Some(RpcResponse { id, error: Some("a prompt is already active".into()), body: None })
            }
            _ => None,
        }
    });
    let mut script = FakeScript::new("b-native");
    script.provider_id = Some("codex".into());
    script.rules = vec![FakeRule { text: "finish".into(), events: first_answer("結果 B") }];
    let sup_b = Supervisor::new(vec![Arc::new(FakeAdapter::new(script.clone()))]);
    let folder = format!("/projects/{}", source_home.path().file_name().unwrap().to_string_lossy());
    let folders = json!({"path": "/", "breadcrumbs": [], "rows": [{"name": "project", "path": folder, "git": false}]});
    let peer_b = test_peer("b", "PC B", &sup_b, move |request| {
        (request.method == "agent.folders").then(|| RpcResponse {
            id: request.id.clone(), error: None, body: Some(folders.clone()),
        })
    });

    script.native_session_id = "local-native".into();
    script.rules[0].events = first_answer("手元の結果");
    let (mut root, _, _) = parent_fixture(home.path());
    root.live = LivePanel::fake(script);
    root.set_remotes(vec![peer_a.remote.clone(), peer_b.remote.clone()]);
    for peer in &mut root.remotes {
        refresh_peer(peer, 1_000);
    }
    root.select_remote("a".into(), parent.clone());

    // No same-named local folder is known, so the task continues in the folder dialog.
    root.composer.set_draft("@codex local");
    root.send_composer().unwrap();
    let dialog = root.delegate_dialog.as_mut().unwrap();
    assert_eq!(dialog.task, "local");
    dialog.folder = home.path().display().to_string();
    root.confirm_delegation().unwrap();
    root.composer.set_draft("@b:codex remote");
    root.send_composer().unwrap();
    assert!(root.delegate_dialog.is_none());
    assert_eq!(root.remote_delegations.len(), 2);
    assert!(root.remote_delegations.iter().all(|link| link.parent_remote.as_deref() == Some("a")));
    let local = root.remote_delegations.iter().find(|link| link.child_remote.is_none()).unwrap().child_thread.clone();
    let child_b = root.remote_delegations.iter().find(|link| link.child_remote.as_deref() == Some("b")).unwrap().child_thread.clone();
    assert_eq!(root.live.supervisor_handle().unwrap().start_meta(&local).unwrap().1.initial_prompt.as_deref(), Some("local"));
    let params_b = sup_b.start_meta(&child_b).unwrap().1;
    assert_eq!(params_b.initial_prompt.as_deref(), Some("remote"));
    assert_eq!(params_b.cwd, PathBuf::from(folder));

    source_sup.send(&parent, "親の依頼").unwrap();
    wait_until(|| hisyocode_core::event_replay::native_session_id(source_home.path(), &parent.0).is_some());
    source_sup.stop(&parent).unwrap();
    wait_until(|| source_sup.status(&parent).is_some_and(SessionStatus::is_exited));
    root.live.client().send(&local, "finish").unwrap();
    sup_b.send(&child_b, "finish").unwrap();
    wait_until(|| {
        root.drive_delegation_watches();
        root.remote_delegations.iter().all(|link| link.delivered)
    });
    assert!(root.thread_errors.is_empty(), "{:?}", root.thread_errors);
    let replies = receive_replies(&events, &parent, |text| text.contains("の結果:"));
    assert!(replies.iter().any(|text| text.ends_with("手元の結果")));
    assert!(replies.iter().any(|text| text.ends_with("結果 B")));
    assert!(!source_sup.status(&parent).unwrap().is_exited());
    let methods = peer_a.finish();
    assert_eq!(methods.iter().filter(|method| *method == "agent.resumeThread").count(), 1);
    assert_eq!(methods.iter().filter(|method| *method == "agent.send").count(), 3);
    assert_eq!(peer_b.finish().iter().filter(|method| *method == "agent.startRemoteChild").count(), 1);
}

#[test]
fn delegate_folder_resolution_requires_a_unique_name() {
    let source = Path::new("C:\\projects\\example");
    let folder = "/home/peer/projects/example".to_owned();
    assert_eq!(
        same_folder(std::slice::from_ref(&folder), source),
        Some(folder.clone())
    );
    assert_eq!(
        same_folder(&[folder, "/home/peer/other/example".into()], source),
        None
    );
    assert_eq!(same_folder(&["/home/peer/other".into()], source), None);
}
