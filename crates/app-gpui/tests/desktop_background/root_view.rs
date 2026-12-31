use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use base64::{Engine, engine::general_purpose::STANDARD};
use gpui::{MouseButton, MouseDownEvent, MouseUpEvent, TestAppContext};
use hisyocode_core::agent::{
    Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, Availability,
    Capabilities, FakeAdapter, FakeRule, FakeScript, ItemKind, Live, PromptPart, ProviderId,
    StartParams, SubscriptionGap, Supervisor, TurnOptions, TurnOutcome,
};
use hisyocode_core::agent::location::Location;
use hisyocode_core::mcp_selection::{self, Endpoint, Provider, Source};
use hisyocode_core::{event_replay, text::links};
use hisyocode_server::{
    backend::MemoryBackend, mcp::mcp_auth::Authorization, pairing::OsIssuer, ws::Server,
};

use super::{LivePanel, RootView, ThreadId, ThreadKey};

struct Fixture {
    server: Server<OsIssuer, MemoryBackend>,
    owner: Supervisor,
    launches: mpsc::Receiver<(StartParams, Option<String>)>,
}

impl Fixture {
    fn new(home: &Path) -> Self {
        let mut script = FakeScript::new("native-fixture");
        script.provider_id = Some("codex".into());
        script.capabilities.images = true;
        script.capabilities.mid_turn_prompt = true;
        script.capabilities.steer = false;
        script.rules = vec![
            FakeRule {
                text: "first prompt".into(),
                events: vec![
                    AgentEvent::TurnStarted { turn_id: "first".into() },
                    AgentEvent::Approval {
                        request: ApprovalRequest {
                            id: "review".into(),
                            turn_id: "first".into(),
                            item_id: None,
                            kind: ApprovalKind::Other { summary: "確認".into() },
                            detail: None,
                            reason: None,
                            diff: None,
                        },
                    },
                    AgentEvent::ApprovalResolved { approval_id: "review".into(), decision: Some(ApprovalDecision::Accept) },
                    AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
                ],
            },
            FakeRule {
                text: "queued prompt".into(),
                events: vec![AgentEvent::TurnStarted { turn_id: "second".into() }],
            },
            FakeRule {
                text: "image prompt".into(),
                events: vec![AgentEvent::TurnCompleted { turn_id: "second".into(), outcome: TurnOutcome::Completed }],
            },
            FakeRule { text: "resumed prompt".into(), events: vec![] },
        ];
        let (launches, launch_events) = mpsc::channel();
        let owner = Supervisor::new(vec![Arc::new(AdapterWithoutSendId {
            fake: FakeAdapter::new(script),
            home: home.to_path_buf(),
            launches,
        })]);
        event_replay::persist_supervised(home.to_path_buf(), &owner);
        let (link, token) = links::background_credential().unwrap();
        let server = Server::bind_with_links(
            ([127, 0, 0, 1], 0).into(),
            OsIssuer,
            MemoryBackend::with_supervisor(owner.handle()),
            Arc::new(SystemTime::now),
            Authorization::memory(),
            Some(link),
        ).unwrap();
        links::publish_background_remote(home, server.local_addr(), token).unwrap();
        Self { server, owner, launches: launch_events }
    }
}

struct AdapterWithoutSendId {
    fake: FakeAdapter,
    home: PathBuf,
    launches: mpsc::Sender<(StartParams, Option<String>)>,
}

impl Adapter for AdapterWithoutSendId {
    fn id(&self) -> ProviderId { self.fake.id() }
    fn probe(&self) -> Availability { self.fake.probe() }
    fn capabilities(&self) -> Capabilities { self.fake.capabilities() }

    fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
        let mcp = mcp_selection::session_servers(&self.home, &params.location, Some(&params.cwd), Provider::Codex, params.account_profile.as_deref())
            .unwrap().into_iter().find(|row| row.server.source == Source::Hisyocode).and_then(|row| row.target);
        self.launches.send((params.clone(), mcp)).unwrap();
        self.fake.start(params, events).map(|live| Box::new(LiveWithoutSendId(live)) as Box<dyn Live>)
    }
}

struct LiveWithoutSendId(Box<dyn Live>);

impl Live for LiveWithoutSendId {
    fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
    fn supports_images(&self) -> bool { true }
    fn send(&self, text: &str) -> Result<(), AgentError> { self.0.send(text) }
    fn send_prompt(&self, parts: &[PromptPart]) -> Result<(), AgentError> { self.0.send_prompt(parts) }
    fn send_prompt_with_options(&self, parts: &[PromptPart], _: &TurnOptions) -> Result<(), AgentError> {
        self.0.send_prompt(parts)
    }
    fn steer(&self, text: &str) -> Result<(), AgentError> { self.0.steer(text) }
    fn interrupt(&self) -> Result<(), AgentError> { self.0.interrupt() }
    fn stop(&self) -> Result<(), AgentError> { self.0.stop() }
    fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.0.respond(id, decision) }
}

fn until(description: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "{description}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_no_legacy_keys(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_legacy_keys(&path);
        } else if matches!(path.extension().and_then(|ext| ext.to_str()), Some("json" | "jsonl")) {
            assert!(!std::fs::read_to_string(&path).unwrap().contains("@local-background:"), "{}", path.display());
        }
    }
}

#[gpui::test]
fn resident_threads_use_the_local_sidebar_composer_and_history(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let project = home.join("repo");
    std::fs::create_dir(&project).unwrap();
    let mut fixture = Fixture::new(home);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.term_base = Some(home.to_owned());
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::desktop_at(home.to_owned())));
        root.start_state_writer(home.to_owned());
        root.start_owned_list(home.to_owned(), Instant::now());
        root.refresh.frame.default_permission = Some(hisyocode_core::session::PermissionMode::Supervised);
        root
    });
    let supervisor = view.read_with(cx, |root, _| root.live.supervisor_handle().unwrap());
    let (gap_tx, gaps) = mpsc::channel();
    supervisor.subscribe_with_gap(Arc::new(|_| {}), Arc::new(move |gap| { let _ = gap_tx.send(gap); }));
    let endpoint = Endpoint {
        url: "http://127.0.0.1:49161/mcp".into(),
        supervised_token: "fixture-supervised".into(),
        full_token: "fixture-full".into(),
    };
    supervisor.set_mcp_endpoint(Some(endpoint.clone())).unwrap();
    until("the resident provider catalog is available", || !supervisor.providers().is_empty());
    view.update(cx, |root, cx| {
        root.live.refresh();
        root.dispatch("thread.new").unwrap();
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.set_fresh_folder(project.display().to_string());
        root.composer.set_draft("first prompt");
        root.dispatch("composer.send").unwrap();
        root.drive_local_jobs(cx);
    });

    until("fresh send waits for approval", || {
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.drive_local_jobs(cx);
            root.live.refresh();
            !root.live.pending.is_empty()
        })
    });
    let (params, mcp) = fixture.launches.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(params.cwd, project);
    assert_eq!(mcp.as_deref(), Some(endpoint.url.as_str()));

    let thread = fixture.owner.list().into_iter().next().unwrap().thread_id;
    let key = ThreadKey::for_runtime("codex", &thread.0);
    until("the fresh launch has settled", || {
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            root.refresh_detail(cx);
            !root.fresh_launch_waiting(&key) && root.list.index_of(&key).is_some()
        })
    });
    view.update(cx, |root, cx| {
        assert_eq!(root.list.sessions.len(), 1);
        assert_eq!(root.visible_sidebar_keys(), vec![key.clone()]);
        assert_eq!(root.selected_key(), Some(key.clone()));
        assert!(key.0.starts_with("codex/h-"));
        assert!(!root.terminal_remote());
        assert_eq!(root.github_project().unwrap().cwd, project);
        cx.notify();
    });
    let row_selector = Box::leak(format!("thread-{}", key.0).into_boxed_str());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let position = cx.debug_bounds(row_selector).expect("local sidebar row").center();
    assert!(cx.debug_bounds("send-mode").is_some());
    cx.simulate_event(MouseDownEvent { position, click_count: 2, button: MouseButton::Left, ..Default::default() });
    cx.simulate_event(MouseUpEvent { position, click_count: 2, button: MouseButton::Left, ..Default::default() });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("thread-rename").is_some());

    view.update(cx, |root, cx| {
        root.handle_key("escape").unwrap();
        root.composer.send_mode = "queue".into();
        root.composer.set_draft("queued prompt");
        root.dispatch("composer.send").unwrap();
        assert_eq!(root.queue.list(&key).len(), 1);
        root.flush_queue_background(cx);
        assert_eq!(root.queue.list(&key).len(), 1);
        root.dispatch("approval.allow").unwrap();
        root.drive_local_jobs(cx);
    });
    until("approval resolves once and the queued prompt starts", || {
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.live.refresh();
            root.poll_owned_list(cx);
            root.refresh_detail(cx);
            root.flush_queue_background(cx);
            root.drive_local_jobs(cx);
            root.queue.list(&key).is_empty()
        }) && has_user_message(&fixture.owner, &thread, "queued prompt")
    });
    let events = fixture.owner.events_since(&thread, 0).unwrap().events;
    assert_eq!(events.iter().filter(|row| matches!(&row.event,
        AgentEvent::ApprovalResolved { approval_id, .. } if approval_id == "review"
    )).count(), 1);
    assert_eq!(events.iter().filter(|row| matches!(&row.event,
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "queued prompt"
    )).count(), 1);

    until("the resident snapshot shows the second turn running", || {
        cx.run_until_parked();
        view.update(cx, |root, _| {
            root.live.refresh();
            root.is_selected_busy()
        })
    });
    let image = home.join("pixel.png");
    std::fs::write(&image, STANDARD.decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aif0AAAAASUVORK5CYII=",
    ).unwrap()).unwrap();
    view.update(cx, |root, _| {
        assert!(root.is_selected_busy());
        root.composer.send_mode = "now".into();
        root.composer.attach(&image).unwrap();
        root.composer.set_draft("image prompt");
        root.dispatch("composer.send").unwrap();
        assert!(root.pending_prompts.contains_key(&key));
    });
    until("the image and the user echo without send_id replace the pending prompt", || {
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.poll_agent_jobs();
            root.poll_owned_list(cx);
            root.refresh_detail(cx);
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| !root.pending_prompts.contains_key(&key))
    });
    let events = fixture.owner.events_since(&thread, 0).unwrap().events;
    assert!(events.iter().any(|row| matches!(&row.event, AgentEvent::Item { item_id, text, .. }
        if text == "image prompt" && !item_id.starts_with("hisyocode-send:"))));
    assert!(events.iter().any(|row| matches!(&row.event, AgentEvent::Attachment { path } if path == &image)));

    // The next process starts with no configured endpoint and no in-memory thread.
    fixture.owner.set_mcp_endpoint(None).unwrap();
    let next = Fixture::new(home);
    fixture.server.shutdown();
    fixture.owner.shutdown();
    assert_eq!(gaps.recv_timeout(Duration::from_secs(30)).unwrap(), SubscriptionGap::Restarted);
    view.update(cx, |root, cx| {
        root.live.refresh();
        root.poll_owned_list(cx);
        root.refresh_detail(cx);
        root.composer.set_draft("resumed prompt");
        root.dispatch("composer.send").unwrap();
        root.drive_local_jobs(cx);
    });
    until("send resumes the same thread on the new server", || {
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            // The restart notice can arrive before the last turn's completion.
            // Drive the same refresh and queue delivery as the desktop tick.
            root.live.refresh();
            root.poll_owned_list(cx);
            root.refresh_detail(cx);
            root.flush_queue_background(cx);
            root.drive_local_jobs(cx);
        });
        has_user_message(&next.owner, &thread, "resumed prompt")
    });
    let (params, mcp) = next.launches.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(params.resume_native_id.as_deref(), Some("native-fixture"));
    assert_eq!(mcp.as_deref(), Some(endpoint.url.as_str()));

    view.update(cx, |root, _| {
        root.save_desktop_view();
        assert_eq!(links::load_background_view(home).as_deref(), Some(thread.0.as_str()));
    });
    supervisor.set_mcp_endpoint(None).unwrap();
    assert!(!mcp_selection::session_servers(home, &Location::Native, Some(&project), Provider::Codex, None)
        .unwrap().iter().any(|entry| entry.server.source == Source::Hisyocode));
    supervisor.shutdown();
    assert_no_legacy_keys(&home.join(".hisyocode"));
}

fn has_user_message(supervisor: &Supervisor, thread: &ThreadId, expected: &str) -> bool {
    supervisor.events_since(thread, 0).is_ok_and(|window| window.events.iter().any(|row| {
        matches!(&row.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == expected)
    }))
}
