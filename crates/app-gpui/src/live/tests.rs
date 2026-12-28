use super::*;
use hisyocode_core::session::TokenUsage;
use hisyocode_core::agent::{AgentError, Availability, Capabilities, FakeRule, Live, RateLimitSnapshot, RateWindow};
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    static COMPACTION_WAIT_READY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
}

pub(super) fn cache_compaction_wait_ready() {
    if let Some(ready) = COMPACTION_WAIT_READY.take() {
        ready();
    }
}

pub(crate) fn script() -> FakeScript {
    let mut script = FakeScript::new("native-1");
    script.after_start = vec![
        AgentEvent::RateLimits {
            snapshot: RateLimitSnapshot {
                windows: vec![RateWindow {
                    label: "5h".into(),
                    used_percent: 40.0,
                    window_minutes: Some(300),
                    resets_at_ms: None,
                }],
                plan: Some("plus".into()),
            },
        },
        AgentEvent::Usage { usage: TokenUsage { input: 1200, cached_input: 300, cache_write: 50, output: 200, reasoning: 0 } },
        AgentEvent::ContextWindow { context: ContextWindow { used: 1500, max: Some(200_000), auto_compact_threshold: None } },
    ];
    script.rules.push(FakeRule {
        text: "hello".into(),
        events: vec![
            AgentEvent::Approval {
                request: ApprovalRequest {
                    id: "ap-1".into(),
                    turn_id: "t1".into(),
                    item_id: None,
                    kind: ApprovalKind::Command {
                        command: "ls".into(),
                        cwd: "/tmp/example".into(),
                    },
                    detail: Some("ls".into()), reason: None, diff: None,
                },
            },
            AgentEvent::ApprovalResolved {
                approval_id: "ap-1".into(),
                decision: None,
            },
        ],
    });
    script
}

fn ready_panel() -> LivePanel {
    let mut panel = LivePanel::fake(script());
    panel.cwd = "/tmp/example".into();
    panel
}

fn wait_native(panel: &mut LivePanel) -> ThreadInfo {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        panel.refresh();
        if let Some(thread) = panel.threads.iter().find(|row| row.native_session_id.is_some()) {
            return thread.clone();
        }
        if Instant::now() >= deadline {
            panic!("native session id missing: {:?}", panel.threads);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct CompactionStarted {
    events: mpsc::Sender<AgentEvent>,
    resume: mpsc::Sender<()>,
}

struct CompactionAdapter {
    compacting: mpsc::Sender<CompactionStarted>,
    calls: mpsc::Sender<String>,
    capabilities: Capabilities,
}

impl Adapter for CompactionAdapter {
    fn id(&self) -> ProviderId { ProviderId("claude".into()) }
    fn capabilities(&self) -> Capabilities { self.capabilities }
    fn probe(&self) -> Availability { Availability::Ready { version: "test".into() } }
    fn start(&self, _: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
        Ok(Box::new(CompactionLive {
            compacting: self.compacting.clone(),
            calls: self.calls.clone(),
            events,
        }))
    }
}

struct CompactionLive {
    compacting: mpsc::Sender<CompactionStarted>,
    calls: mpsc::Sender<String>,
    events: mpsc::Sender<AgentEvent>,
}

impl Live for CompactionLive {
    fn native_session_id(&self) -> Option<String> { Some("native-cache-compaction".into()) }
    fn steer(&self, _: &str) -> Result<(), AgentError> { unreachable!() }
    fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> { unreachable!() }
    fn stop(&self) -> Result<(), AgentError> {
        let _ = self.events.send(AgentEvent::Exited { code: Some(0) });
        Ok(())
    }
    fn send(&self, text: &str) -> Result<(), AgentError> {
        self.calls.send(text.into()).unwrap();
        Ok(())
    }
    fn compact(&self) -> Result<(), AgentError> {
        self.events.send(AgentEvent::TurnStarted { turn_id: "compact".into() }).unwrap();
        let (resume, resumed) = mpsc::channel();
        self.compacting.send(CompactionStarted { events: self.events.clone(), resume }).unwrap();
        resumed.recv_timeout(Duration::from_secs(5)).expect("test releases compaction");
        Ok(())
    }
    fn interrupt(&self) -> Result<(), AgentError> {
        self.calls.send("interrupt".into()).unwrap();
        Ok(())
    }
}

#[test]
fn cache_compaction_completion_releases_the_prompt_and_saves_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let repo = project.join("secondary");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    git(&["init"]);
    std::fs::write(repo.join("baseline.txt"), "before send").unwrap();
    hisyocode_core::project::project_repos::save(&project, &hisyocode_core::project::project_repos::ProjectRepos {
        roots: vec!["secondary".into()], exclude: Vec::new(),
    }).unwrap();
    let (result, calls, thread) = send_after_compaction(&project, Some(temp.path()), [
        AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: TurnOutcome::Completed },
    ]);
    assert_eq!(result, Ok(None));
    assert_eq!(calls, ["続きの質問"]);
    hisyocode_core::git::checkpoint::wait_for_background_saves();
    let git_ref = hisyocode_core::git::checkpoint::ref_name(&SessionId(thread.0), 0);
    assert_eq!(git(&["show", &format!("{git_ref}:baseline.txt")]), b"before send");
}

#[test]
fn cache_compaction_does_not_hold_prompts_the_provider_can_queue() {
    use hisyocode_core::git::checkpoint;

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let repo = project.join("secondary");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap()
    };
    assert!(git(&["init"]).status.success());
    std::fs::write(repo.join("baseline.txt"), "before compaction").unwrap();
    hisyocode_core::project::project_repos::save(&project, &hisyocode_core::project::project_repos::ProjectRepos {
        roots: vec!["secondary".into()], exclude: Vec::new(),
    }).unwrap();
    let (calls, captured) = mpsc::channel();
    let (compacting, started) = mpsc::channel();
    let capabilities = Capabilities { steer: false, ..Capabilities::all() };
    let mut panel = LivePanel::new(Box::new(LocalAgent::new(vec![
        Arc::new(CompactionAdapter { compacting, calls, capabilities }),
    ])));
    panel.cwd = project.display().to_string();
    let thread = panel.start().unwrap();
    let client = panel.client();
    let (target, home) = (thread.clone(), temp.path().to_path_buf());
    let worker = thread::spawn(move || {
        let folders = crate::root::project_terminal::CheckpointFolders::default();
        LivePanel::send_existing_input(
            client.as_ref(), &target, "続きの質問", &[], &Default::default(), Some(0), Some((&home, &folders)),
        )
    });
    let CompactionStarted { events, resume } = started.recv_timeout(Duration::from_secs(5)).unwrap();
    resume.send(()).unwrap();
    assert_eq!(captured.recv_timeout(Duration::from_secs(5)).as_deref(), Ok("続きの質問"));
    assert_eq!(worker.join().unwrap(), Ok(None));

    // The next turn's baseline is taken when compaction ends, not when the prompt is handed over.
    let baseline = checkpoint::ref_name(&SessionId(thread.0.clone()), 1);
    assert!(!git(&["rev-parse", "--verify", &baseline]).status.success());
    std::fs::write(repo.join("baseline.txt"), "edited during compaction").unwrap();
    events.send(AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: TurnOutcome::Completed }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !git(&["rev-parse", "--verify", &baseline]).status.success() {
        assert!(Instant::now() < deadline, "baseline was not saved");
        thread::sleep(Duration::from_millis(20));
    }
    checkpoint::wait_for_background_saves();
    assert_eq!(git(&["show", &format!("{baseline}:baseline.txt")]).stdout, b"edited during compaction");
}

#[cfg(unix)]
#[test]
fn send_existing_input_uses_pre_send_turn_while_checkpoint_worker_is_busy() {
    use hisyocode_core::{git::checkpoint, event_replay};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    let extra = project.join("secondary");
    let git = |repo: &Path, args: &[&str]| {
        hisyocode_core::sys::cmd("git").args(args).current_dir(repo).output().unwrap()
    };
    fs::create_dir_all(&extra).unwrap();
    assert!(git(&extra, &["init", "-q"]).status.success());
    fs::write(extra.join("baseline.txt"), "before send").unwrap();
    hisyocode_core::project::project_repos::save(&project, &hisyocode_core::project::project_repos::ProjectRepos {
        roots: vec!["secondary".into()], exclude: Vec::new(),
    }).unwrap();

    assert!(git(&extra, &["config", "core.hooksPath", ".git/hooks"]).status.success());
    let hook = extra.join(".git/hooks/reference-transaction");
    fs::write(&hook, r#"#!/bin/sh
[ "$1" = prepared ] || exit 0
touch .git/checkpoint-entered
for i in $(seq 400); do
    [ -f .git/checkpoint-release ] && exit 0
    sleep 0.025
done
exit 1
"#).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let (calls, captured) = mpsc::channel();
    let (compacting, _) = mpsc::channel();
    let adapter = CompactionAdapter { compacting, calls, capabilities: Capabilities::all() };
    let mut panel = LivePanel::new(Box::new(LocalAgent::new(vec![Arc::new(adapter)])));
    panel.cwd = project.display().to_string();
    let thread = panel.start().unwrap();
    assert_eq!(panel.client().supervisor_handle().unwrap().status(&thread), Some(SessionStatus::Idle));
    let id = SessionId(thread.0.clone());
    let reference = checkpoint::ref_name(&id, 0);
    assert_eq!(event_replay::next_turn_number(home.path(), &thread.0), Ok(1));

    // Keep this session's next save queued until after TurnStarted is persisted.
    checkpoint::save_for_turn_repos_background_in(
        home.path(), &[project.clone(), extra.clone()], &Location::Native, &id, || Ok(99),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !extra.join(".git/checkpoint-entered").exists() {
        assert!(Instant::now() < deadline, "checkpoint worker did not reach the Git hook");
        thread::sleep(Duration::from_millis(10));
    }

    let (returned, done) = mpsc::channel();
    let client = panel.client();
    thread::scope(|scope| {
        let home_path = home.path();
        let target = &thread;
        scope.spawn(move || {
            let folders = crate::root::project_terminal::CheckpointFolders::default();
            let result = LivePanel::send_existing_input(
                client.as_ref(), target, "send while saving", &[],
                &Default::default(), None, Some((home_path, &folders)),
            );
            returned.send(result).unwrap();
        });
        let result = done.recv_timeout(Duration::from_secs(5));
        let prompt = captured.try_recv();
        let ref_before_release = git(&extra, &["rev-parse", "--verify", &reference]);
        let persisted = event_replay::persist(home.path(), &hisyocode_core::agent::ThreadEvent {
            thread_id: thread.clone(), seq: 1, at_ms: 1,
            event: AgentEvent::TurnStarted { turn_id: "prompt".into() },
        }, None);
        let next = event_replay::next_turn_number(home.path(), &thread.0);
        fs::write(extra.join(".git/checkpoint-release"), "").unwrap();
        assert_eq!(result, Ok(Ok(None)));
        assert_eq!(prompt.as_deref(), Ok("send while saving"));
        assert!(!ref_before_release.status.success());
        persisted.unwrap();
        assert_eq!(next, Ok(2));
    });

    checkpoint::wait_for_background_saves();
    let saved = git(&extra, &["show", &format!("{reference}:baseline.txt")]);
    assert!(saved.status.success(), "{}", String::from_utf8_lossy(&saved.stderr));
    assert_eq!(saved.stdout, b"before send");
    assert!(!git(&extra, &["rev-parse", "--verify", &checkpoint::ref_name(&id, 1)]).status.success());
}

#[test]
fn interrupted_cache_compaction_still_sends_the_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let (result, calls, _) = send_after_compaction(temp.path(), None, [
        AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: TurnOutcome::Interrupted },
    ]);
    assert_eq!(result, Ok(Some("圧縮できませんでした（圧縮が中断されました）".into())));
    assert_eq!(calls, ["続きの質問"]);
}

#[test]
fn cache_compaction_wait_ends_when_thread_is_forgotten() {
    let temp = tempfile::tempdir().unwrap();
    let (calls, _captured) = mpsc::channel();
    let (compacting, started) = mpsc::channel();
    let supervisor = Supervisor::new(vec![Arc::new(CompactionAdapter { compacting, calls, capabilities: Capabilities::all() })]);
    let mut panel = LivePanel::new(Box::new(LocalAgent { supervisor: Some(supervisor), background: None }));
    panel.cwd = temp.path().display().to_string();
    let thread_id = panel.start().unwrap();
    let client = panel.client();
    let supervisor = client.supervisor_handle().unwrap();
    let target = thread_id.clone();
    let (done, result) = mpsc::channel();
    let worker = thread::spawn(move || {
        let cursor = client.compact_after_cache_expiry(&target, 0).unwrap().unwrap();
        done.send(client.wait_for_cache_compaction(&target, cursor)).unwrap();
    });

    let CompactionStarted { resume, .. } = started.recv_timeout(Duration::from_secs(2)).unwrap();
    resume.send(()).unwrap();
    assert_eq!(result.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Timeout));
    supervisor.forget(&thread_id).unwrap();
    assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(), Err("スレッドが終了しました".into()));
    worker.join().unwrap();
}

#[test]
fn cache_compaction_wait_ends_when_thread_is_forgotten_and_resumed() {
    let temp = tempfile::tempdir().unwrap();
    let (calls, _captured) = mpsc::channel();
    let (compacting, started) = mpsc::channel();
    let supervisor = Supervisor::new(vec![Arc::new(CompactionAdapter { compacting, calls, capabilities: Capabilities::all() })]);
    let mut panel = LivePanel::new(Box::new(LocalAgent { supervisor: Some(supervisor), background: None }));
    panel.cwd = temp.path().display().to_string();
    let thread_id = panel.start().unwrap();
    let client = panel.client();
    let supervisor = client.supervisor_handle().unwrap();
    let (provider, params, _) = supervisor.start_meta(&thread_id).unwrap();
    let generation = supervisor.session_generation(&thread_id).unwrap();
    let target = thread_id.clone();
    let (ready, waiting) = mpsc::channel();
    let (resumed, resume_wait) = mpsc::channel();
    let (done, result) = mpsc::channel();
    let worker = thread::spawn(move || {
        COMPACTION_WAIT_READY.set(Some(Box::new(move || {
            ready.send(()).unwrap();
            resume_wait.recv_timeout(Duration::from_secs(5)).unwrap();
        })));
        let cursor = client.compact_after_cache_expiry(&target, 0).unwrap().unwrap();
        done.send(client.wait_for_cache_compaction(&target, cursor)).unwrap();
    });

    let CompactionStarted { resume, .. } = started.recv_timeout(Duration::from_secs(5)).unwrap();
    resume.send(()).unwrap();
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let seq = supervisor.events_since(&thread_id, 0).unwrap().events.last().unwrap().seq;
    supervisor.forget(&thread_id).unwrap();
    assert_eq!(supervisor.resume_owned(&provider, params, thread_id.clone(), seq).unwrap(), thread_id);
    assert!(supervisor.session_generation(&thread_id).unwrap() > generation);
    resumed.send(()).unwrap();
    let outcome = result.recv_timeout(Duration::from_secs(5));
    supervisor.forget(&thread_id).unwrap();
    worker.join().unwrap();
    assert_eq!(outcome.unwrap(), Err("スレッドが終了しました".into()));
}

#[test]
fn cache_compaction_history_changed_before_subscription_reports_error_and_sends_the_prompt() {
    for clear in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let (calls, captured) = mpsc::channel();
        let (compacting, started) = mpsc::channel();
        let adapter = CompactionAdapter { compacting, calls, capabilities: Capabilities::all() };
        let mut panel = LivePanel::new(Box::new(LocalAgent::new(vec![Arc::new(adapter)])));
        panel.cwd = temp.path().display().to_string();
        let thread_id = panel.start().unwrap();
        let client = panel.client();
        client.set_name(&thread_id, "圧縮前の履歴").unwrap();
        let cursor = client.events_since(&thread_id, 0).unwrap().events.last().unwrap().seq;
        let target = thread_id.clone();
        let (done, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = LivePanel::send_existing_input(
                client.as_ref(), &target, "続きの質問", &[], &Default::default(), Some(0), None,
            );
            done.send(result).unwrap();
        });

        let CompactionStarted { events, resume } = started.recv_timeout(Duration::from_secs(2)).expect("compaction started");
        let client = panel.client();
        if clear {
            client.clear(&thread_id).unwrap();
            let window = client.events_since(&thread_id, cursor).unwrap();
            assert!(window.events.is_empty() && !window.truncated);
        } else {
            let supervisor = client.supervisor_handle().unwrap();
            let (idle, received) = mpsc::channel();
            let subscription = supervisor.subscribe(Arc::new(move |event| {
                if matches!(event.event, AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle }) {
                    let _ = idle.send(());
                }
            }));
            for _ in 0..hisyocode_core::agent::EVENT_RING {
                events.send(AgentEvent::Warning { message: "ring fixture".into() }).unwrap();
            }
            events.send(AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle }).unwrap();
            received.recv_timeout(Duration::from_secs(2)).unwrap();
            supervisor.unsubscribe(subscription);
            assert!(client.events_since(&thread_id, cursor).unwrap().truncated);
        }
        resume.send(()).unwrap();

        let result = result.recv_timeout(Duration::from_secs(2));
        if result.is_err() {
            let _ = client.stop(&thread_id);
        }
        worker.join().unwrap();
        assert_eq!(result.expect("send after history change"), Ok(Some(format!(
            "圧縮できませんでした（{CACHE_COMPACTION_HISTORY_CHANGED}）",
        ))));
        assert_eq!(captured.try_iter().collect::<Vec<_>>(), ["続きの質問"]);
    }
}

#[test]
fn cache_compaction_error_then_exit_returns_the_send_error() {
    let temp = tempfile::tempdir().unwrap();
    let (result, calls, _) = send_after_compaction(temp.path(), None, [
        AgentEvent::Error { message: "圧縮中のエラー".into(), fatal: false },
        AgentEvent::Exited { code: Some(1) },
    ]);
    assert_eq!(result, Err(AgentError::NotRunning.to_string()));
    assert!(calls.is_empty());
}

fn send_after_compaction(
    cwd: &Path, home: Option<&Path>, completion: impl IntoIterator<Item = AgentEvent>,
) -> (Result<Option<String>, String>, Vec<String>, ThreadId) {
    let (calls, captured) = mpsc::channel();
    let (compacting, started) = mpsc::channel();
    let adapter = CompactionAdapter { compacting, calls, capabilities: Capabilities::all() };
    let mut panel = LivePanel::new(Box::new(LocalAgent::new(vec![Arc::new(adapter)])));
    panel.cwd = cwd.display().to_string();
    let thread_id = panel.start().unwrap();
    let client = panel.client();
    let target = thread_id.clone();
    let home = home.map(Path::to_path_buf);
    let (done, result) = mpsc::channel();
    let worker = thread::spawn(move || {
        let folders = crate::root::project_terminal::CheckpointFolders::default();
        let result = LivePanel::send_existing_input(
            client.as_ref(), &target, "続きの質問", &[], &Default::default(),
            Some(0), home.as_deref().map(|home| (home, &folders)),
        );
        done.send(result).unwrap();
    });

    let CompactionStarted { events, resume } = started.recv_timeout(Duration::from_secs(2)).expect("compaction started");
    resume.send(()).unwrap();
    assert_eq!(result.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Timeout));
    assert!(captured.try_recv().is_err(), "send or interrupt during compaction");
    for event in completion {
        events.send(event).unwrap();
    }
    let result = result.recv_timeout(Duration::from_secs(2)).expect("send after compaction");
    worker.join().unwrap();
    (result, captured.try_iter().collect(), thread_id)
}

#[test]
fn usage_unknown_is_empty() {
    assert_eq!(usage_label(&UsageState::Unknown), "");
    assert_eq!(
        usage_line(&ProviderId("fake".into()), None, &UsageState::Unknown),
        "fake"
    );
}

#[test]
fn location_labels_name_native_and_wsl2() {
    assert_eq!(location_label(&Location::Native), "この PC");
    assert_eq!(
        location_label(&Location::Wsl {
            distro: "Ubuntu".into()
        }),
        "WSL2 Ubuntu"
    );
    let panel = LivePanel::empty();
    assert_eq!(panel.locations[0], Location::Native);
}

fn usage_lines(panel: &LivePanel) -> Vec<String> {
    panel.usage.iter()
        .map(|(provider, account, state)| usage_line(provider, account.as_deref(), state))
        .collect()
}

#[test]
fn start_send_approve_stop_and_usage() {
    let mut panel = ready_panel();
    assert_eq!(usage_lines(&panel), ["fake".to_string()]);
    let thread_id = panel.start().expect("start");
    assert!(thread_id.0.starts_with("h-"));
    let row = wait_native(&mut panel);
    assert_eq!(row.thread_id, thread_id);
    assert_eq!(row.native_session_id.as_deref(), Some("native-1"));
    assert_eq!(row.location, Location::Native);
    panel.refresh();
    assert_eq!(usage_lines(&panel), ["fake Plus 5 時間 40.0% 使用".to_string()]);

    panel.select_thread(0);
    panel.draft = "hello".into();
    panel.send().expect("send");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        panel.refresh();
        if panel.pending.iter().any(|(_, request)| request.id == "ap-1") {
            break;
        }
        if Instant::now() >= deadline {
            panic!("approval missing: {:?}", panel.pending);
        }
        thread::sleep(Duration::from_millis(10));
    }
    let thread_id = panel.pending[0].0.clone();
    panel.approve(&thread_id, "ap-1", ApprovalDecision::Accept).expect("approve");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        panel.refresh();
        if panel.pending.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            panic!("approval still pending: {:?}", panel.pending);
        }
        thread::sleep(Duration::from_millis(10));
    }
    panel.stop().expect("stop");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        panel.refresh();
        if panel.threads.iter().any(|row| row.status.is_exited()) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("thread still running: {:?}", panel.threads);
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(panel.threads.len(), 1);
    assert!(panel.threads[0].status.is_exited());
}

#[test]
fn resume_uses_native_id() {
    let mut panel = ready_panel();
    panel.resume_native_id = "native-1".into();
    let thread_id = panel.resume().expect("resume");
    let row = wait_native(&mut panel);
    assert_eq!(row.thread_id, thread_id);
    assert_eq!(row.native_session_id.as_deref(), Some("native-1"));
}

#[test]
fn resume_without_id_is_invalid() {
    let mut panel = ready_panel();
    assert_eq!(panel.resume(), Err("再開 ID を入力してください".into()));
}

#[test]
fn resume_saved_uses_supervisor_status_when_live_thread_row_is_stale() {
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native-resume");
    script.provider_id = Some("claude".into());
    let mut panel = LivePanel::fake(script);
    panel.cwd = home.path().display().to_string();
    let id = panel.start().unwrap();
    wait_native(&mut panel);

    let mut session = crate::root::test_session(
        &id.0, "usage limit", hisyocode_core::session::TurnStatus::Failed(
            hisyocode_core::session::ErrorClass::UsageLimit,
        ),
    );
    session.agent = hisyocode_core::session::AgentKind::Claude;
    session.cwd = Some(home.path().to_path_buf());
    hisyocode_core::event_replay::persist(home.path(), &ThreadEvent {
        thread_id: id.clone(),
        seq: 1,
        at_ms: 1,
        event: AgentEvent::Started { native_session_id: "native-resume".into(), model: "test".into() },
    }, Some(&hisyocode_core::event_replay::MetaHint {
        agent: "claude".into(),
        cwd: Some(home.path().display().to_string()),
        native_session_id: Some("native-resume".into()),
        ..Default::default()
    })).unwrap();

    let supervisor = panel.supervisor_handle().unwrap();
    supervisor.stop(&id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !supervisor.status(&id).is_some_and(|status| status.is_exited()) {
        assert!(Instant::now() < deadline, "supervisor did not stop the fake conversation");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(panel.thread_info(&id.0).is_some_and(|row| !row.status.is_exited()),
        "the display copy should still say the conversation is running");

    assert_eq!(panel.resume_session_with_options(
        &home.path(), &session, &hisyocode_core::agent::TurnOptions::default(), PermissionMode::Supervised,
    ).unwrap(), id);
    let deadline = Instant::now() + Duration::from_secs(2);
    while supervisor.status(&id).is_none_or(|status| status.is_exited()) {
        assert!(Instant::now() < deadline, "supervisor did not reopen the fake conversation");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn empty_send_is_rejected() {
    let mut panel = ready_panel();
    panel.start().expect("start");
    wait_native(&mut panel);
    panel.select_thread(0);
    panel.draft.clear();
    assert_eq!(panel.send(), Err("空".into()));
}

#[test]
fn goal_slash_routes_to_owned_client_and_preserves_objective() {
    use hisyocode_core::session::GoalStatus;
    let mut script = script();
    script.capabilities.goal_pause = true;
    let mut panel = LivePanel::fake(script);
    panel.cwd = "/tmp/example".into();
    let id = panel.start().unwrap();
    wait_native(&mut panel);
    panel.select_thread(0);
    for text in ["/goal ship the recap", "/goal pause", "/goal resume", "/goal clear"] {
        panel.draft = text.into();
        panel.send().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let window = panel.events_since(&id, 0).unwrap();
        if window.events.iter().any(|event| matches!(event.event, AgentEvent::GoalCleared)) {
            let statuses: Vec<_> = window.events.iter().filter_map(|event| match &event.event {
                AgentEvent::GoalUpdated { goal } => {
                    assert_eq!(goal.objective, "ship the recap");
                    Some(goal.status)
                }
                _ => None,
            }).collect();
            assert_eq!(statuses, [GoalStatus::Active, GoalStatus::Paused, GoalStatus::Active]);
            break;
        }
        assert!(Instant::now() < deadline, "goal clear event missing");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn claude_goal_clear_slash_uses_set_goal() {
    let mut script = script();
    script.provider_id = Some("claude".into());
    script.capabilities.goal_pause = false;
    let mut panel = LivePanel::fake(script);
    panel.cwd = "/tmp/example".into();
    let id = panel.start().unwrap();
    wait_native(&mut panel);
    panel.select_thread(0);
    panel.draft = "/goal clear".into();
    panel.send().expect("Claude accepts /goal clear through set_goal");
    assert!(panel.draft.is_empty());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let window = panel.events_since(&id, 0).unwrap();
        if window.events.iter().any(|event| {
            matches!(&event.event, AgentEvent::GoalUpdated { goal } if goal.objective == "clear")
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "set_goal did not receive clear");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn slash_and_image_go_through_owned_client() {
    let mut panel = ready_panel();
    panel.start().expect("start");
    wait_native(&mut panel);
    panel.select_thread(0);
    panel.draft = "/compact".into();
    panel.send().expect("compact");
    assert!(panel.draft.is_empty());
    panel.draft = "/goal ship the recap".into();
    panel.send().expect("goal");
    assert!(panel.draft.is_empty());
    let before = panel.threads[0].thread_id.clone();
    panel.draft = "/clear".into();
    panel.send().expect("clear");
    assert!(panel.draft.is_empty());
    assert_eq!(panel.threads.len(), 1);
    assert_eq!(panel.threads[0].thread_id, before);
    let image = std::path::PathBuf::from("/tmp/example/shot.png");
    assert_eq!(
        panel.send_parts("/compact", &[image.clone()]),
        Err("スラッシュ操作に画像は付けられません".into())
    );
    panel.send_parts("see this", &[image]).expect("image");
    assert!(panel.draft.is_empty());
}
