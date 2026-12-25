#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine};
use gpui::TestAppContext;
use hisyocode::live::AgentClient;
use hisyocode::remote::RemoteAgent;
use hisyocode::root::RootView;
use hisyocode::settings::Settings;
use hisyocode_core::agent::location::Location;
use hisyocode_core::agent::{
    AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule, FakeScript, ItemKind,
    ItemPhase, PromptPart, ProviderId, StartParams, Supervisor, ThreadId, TurnOutcome,
};
use hisyocode_core::text::links::{self, Remote};
use hisyocode_core::session::PermissionMode;
use hisyocode_server::{
    rpc::agent_rpc::{AgentEventCursor, AgentEventsResult},
    backend::MemoryBackend,
    pairing::OsIssuer,
    ws::Server,
};

const FIRST_PROMPT: &str = "最初の質問";
const SECOND_PROMPT: &str = "画面から続ける";

struct Fixture {
    server: Server<OsIssuer, MemoryBackend>,
    remote: Remote,
    home: PathBuf,
    previous_home: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Self {
        static HOME_LOCK: Mutex<()> = Mutex::new(());
        let lock = HOME_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("hisyocode-remote-{}-{unique}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);

        let mut script = FakeScript::new("remote-native-thread");
        for (turn, prompt, reply) in [
            ("first", FIRST_PROMPT, "最初の返事"),
            ("second", SECOND_PROMPT, "続きの返事"),
        ] {
            let mut events = vec![AgentEvent::TurnStarted {
                turn_id: turn.into(),
            }];
            if prompt == SECOND_PROMPT {
                events.push(AgentEvent::Approval {
                    request: ApprovalRequest {
                        id: "approval".into(),
                        turn_id: turn.into(),
                        item_id: None,
                        kind: ApprovalKind::Other {
                            summary: "確認".into(),
                        },
                        detail: None, reason: None, diff: None,
                    },
                });
                events.push(AgentEvent::ApprovalResolved {
                    approval_id: "approval".into(),
                    decision: None,
                });
            }
            events.extend([
                AgentEvent::Item {
                    turn_id: turn.into(),
                    item_id: format!("{turn}-reply"),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::AgentMessage,
                    text: reply.into(),
                    exit_code: None,
                    outcome: None,
                },
                AgentEvent::TurnCompleted {
                    turn_id: turn.into(),
                    outcome: TurnOutcome::Completed,
                },
            ]);
            script.rules.push(FakeRule {
                text: prompt.into(),
                events,
            });
        }
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let server = Server::bind(
            ([127, 0, 0, 1], 0).into(),
            OsIssuer,
            MemoryBackend::with_supervisor(supervisor),
            Arc::new(SystemTime::now),
        )
        .unwrap();
        let (_, token) = links::issue("PC A").unwrap();
        let remote = Remote {
            id: "pc-b".into(),
            name: "PC B".into(),
            origin: format!("http://{}", server.local_addr()),
            token,
            routes: Vec::new(),
        };
        Self {
            server,
            remote,
            home,
            previous_home,
            _lock: lock,
        }
    }

    fn agent(&self) -> RemoteAgent {
        RemoteAgent::new(&self.remote.origin, &self.remote.token)
    }

    fn start(&self, agent: &dyn AgentClient) -> ThreadId {
        agent
            .start(
                &ProviderId("fake".into()),
                StartParams {
                    project: None,
                    side_session: false,
                    account_profile: None,
                    cwd: self.home.clone(),
                    additional_folders: Vec::new(),
                    model: None,
                    permission_mode: PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    service_tier: None,
                    fork_from_native_id: None,
                    effort: None,
                    location: Location::Native,
                },
            )
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.shutdown();
        match &self.previous_home {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
    }
}

fn wait_for_event(
    agent: &dyn AgentClient,
    thread: &ThreadId,
    matches: impl Fn(&AgentEvent) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let window = agent.events_since(thread, 0).unwrap();
        if window.events.iter().any(|event| matches(&event.event)) {
            return;
        }
        assert!(Instant::now() < deadline, "台本のイベントが届きません");
    }
}

#[test]
fn remote_agent_starts_sends_lists_and_reads_events() {
    let fixture = Fixture::new();
    let agent: &dyn AgentClient = &fixture.agent();
    assert_eq!(agent.providers().unwrap()[0].id.0, "fake");
    assert!(agent.locations().unwrap().contains(&Location::Native));
    assert_eq!(agent.usage().unwrap()[0].0 .0, "fake");
    let thread = fixture.start(agent);
    assert_eq!(agent.list().unwrap()[0].thread_id, thread);
    agent.send(&thread, FIRST_PROMPT).unwrap();
    wait_for_event(
        agent,
        &thread,
        |event| matches!(event, AgentEvent::Item { kind: ItemKind::AgentMessage, text, .. } if text == "最初の返事"),
    );
    agent.send(&thread, SECOND_PROMPT).unwrap();
    let info = agent.list().unwrap().into_iter().find(|info| info.thread_id == thread).unwrap();
    assert_eq!(info.prompt_title.as_deref(), Some(FIRST_PROMPT));
}

#[test]
fn remote_agent_batch_reads_each_cursor_and_returns_thread_errors() {
    let fixture = Fixture::new();
    let agent = fixture.agent();
    let first = fixture.start(&agent);
    let second = fixture.start(&agent);
    let missing = ThreadId("h-missing".into());
    for id in [&first, &second] {
        agent.send(id, FIRST_PROMPT).unwrap();
        wait_for_event(&agent, id, |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    }
    let first_full = agent.events_since(&first, 0).unwrap();
    let second_full = agent.events_since(&second, 0).unwrap();
    let first_seq = first_full.events.last().unwrap().seq;
    let second_seq = second_full.events[0].seq;
    let results = agent.events_batch(&[
        AgentEventCursor { thread_id: first.clone(), since_seq: first_seq },
        AgentEventCursor { thread_id: missing.clone(), since_seq: 0 },
        AgentEventCursor { thread_id: second.clone(), since_seq: second_seq },
    ]).unwrap();
    assert_eq!(results.len(), 3);
    assert!(matches!(&results[&first], AgentEventsResult::Window(window)
        if window.events.is_empty() && !window.truncated));
    assert!(matches!(&results[&missing], AgentEventsResult::Error(error) if !error.is_empty()));
    assert!(matches!(&results[&second], AgentEventsResult::Window(window)
        if window.events == second_full.events[1..] && !window.truncated));
}

#[test]
fn remote_agent_sends_an_image_and_runs_thread_operations() {
    let fixture = Fixture::new();
    let agent = fixture.agent();
    let thread = fixture.start(&agent);
    let png = STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aif0AAAAASUVORK5CYII=")
        .unwrap();
    let source = fixture.home.join("pixel.png");
    std::fs::write(&source, &png).unwrap();
    agent
        .send_prompt(
            &thread,
            &[
                PromptPart::Text(FIRST_PROMPT.into()),
                PromptPart::LocalImage { path: source.clone() },
            ],
        )
        .unwrap();
    wait_for_event(
        &agent,
        &thread,
        |event| matches!(event, AgentEvent::Item { kind: ItemKind::AgentMessage, text, .. } if text == "最初の返事"),
    );
    let dir = fixture.home.join(".hisyocode").join("remote-images").join(&thread.0);
    let mut images = std::fs::read_dir(dir).unwrap();
    let saved = images.next().unwrap().unwrap().path();
    assert!(images.next().is_none());
    assert_ne!(saved, source);
    assert_eq!(saved.extension().and_then(|ext| ext.to_str()), Some("png"));
    assert_eq!(std::fs::read(saved).unwrap(), png);

    agent.set_name(&thread, "画像の確認").unwrap();
    agent.compact(&thread).unwrap();
    agent
        .answer_input(&thread, "approval", &BTreeMap::from([("question".into(), vec!["はい".into()])]))
        .unwrap();
    agent.set_goal(&thread, "画像を見る").unwrap();
    agent.revert(&thread, "first").unwrap();
    agent.clear(&thread).unwrap();
}

#[gpui::test]
fn in_process_server_shares_the_app_supervisor(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (view, _) = cx.add_window_view(|_window, _cx| RootView::new());
    let mut local_thread = None;
    let pairing = fixture.home.join("app-pairing");
    view.update(cx, |root, _| {
        let mut script = FakeScript::new("app-native");
        script.rules.push(FakeRule {
            text: FIRST_PROMPT.into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "app-turn".into() },
                AgentEvent::Item { turn_id: "app-turn".into(), item_id: "app-reply".into(), phase: ItemPhase::Completed, kind: ItemKind::AgentMessage, text: "アプリの返事".into(), exit_code: None, outcome: None },
                AgentEvent::TurnCompleted { turn_id: "app-turn".into(), outcome: TurnOutcome::Completed },
            ],
        });
        root.live = hisyocode::live::LivePanel::fake(script);
        root.live.cwd = fixture.home.display().to_string();
        local_thread = Some(root.live.start().unwrap());
        root.settings = Settings::with_pairing_file(pairing.clone());
        root.settings.start_on("127.0.0.1:0", root.live.supervisor_handle().unwrap()).unwrap();
    });

    let local_thread = local_thread.unwrap();
    let addr = view.read_with(cx, |root, _| root.settings.addr.clone().unwrap());
    let origin = format!("http://{addr}");
    let code = std::fs::read_to_string(&pairing).unwrap();
    let token = RemoteAgent::pair(&origin, code.trim(), "リンク PC").unwrap();
    let remote = RemoteAgent::new(&origin, token);
    assert!(remote.list().unwrap().iter().any(|thread| thread.thread_id == local_thread));
    remote.send(&local_thread, FIRST_PROMPT).unwrap();
    wait_for_event(&remote, &local_thread, |event| matches!(event, AgentEvent::Item { text, .. } if text == "アプリの返事"));

    let remote_thread = fixture.start(&remote);
    view.update(cx, |root, _| {
        root.live.refresh();
        assert!(root.live.threads.iter().any(|thread| thread.thread_id == remote_thread));
        root.settings.stop().unwrap();
        root.live.refresh();
        assert!(root.live.threads.iter().any(|thread| thread.thread_id == local_thread));
    });
}
