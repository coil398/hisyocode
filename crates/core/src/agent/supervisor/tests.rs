use super::*;
use crate::agent::fake::{FakeAdapter, FakeOp, FakeRule, FakeScript};
use crate::agent::{
    AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, Availability, Capabilities,
    DeltaStream, ItemKind, ItemPhase, Live, RateLimitSnapshot, RateWindow, RunStatus,
    TurnOutcome, EVENT_RING,
};
use crate::agent::location::{HostOs, Location};
use crate::session::PermissionMode;
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

mod project;

const WAIT: Duration = Duration::from_secs(5);

fn provider() -> ProviderId {
    ProviderId("fake".to_string())
}

fn params() -> StartParams {
    StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: PathBuf::from("."),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        service_tier: None,
        fork_from_native_id: None,
        effort: None,
        location: Location::Native,
    }
}

fn approval(id: &str) -> ApprovalRequest {
    ApprovalRequest {
        id: id.to_string(),
        turn_id: "t1".to_string(),
        item_id: Some("i1".to_string()),
        kind: ApprovalKind::Command {
            command: "ls".to_string(),
            cwd: ".".to_string(),
        },
        detail: None, reason: None, diff: None,
    }
}

fn tap(sup: &Supervisor) -> Receiver<ThreadEvent> {
    let (tx, rx) = mpsc::channel();
    sup.subscribe(Arc::new(move |event| {
        let _ = tx.send(event.clone());
    }));
    rx
}

fn wait_until(rx: &Receiver<ThreadEvent>, mut pred: impl FnMut(&ThreadEvent) -> bool) -> Vec<ThreadEvent> {
    let deadline = Instant::now() + WAIT;
    let mut out = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            panic!("timed out after {} events", out.len());
        }
        match rx.recv_timeout(left) {
            Ok(event) => {
                let done = pred(&event);
                out.push(event);
                if done {
                    return out;
                }
            }
            Err(RecvTimeoutError::Timeout) => panic!("timed out after {} events", out.len()),
            Err(RecvTimeoutError::Disconnected) => {
                panic!("subscriber disconnected after {} events", out.len())
            }
        }
    }
}

fn boot(script: FakeScript) -> (Arc<FakeAdapter>, Supervisor) {
    let fake = Arc::new(FakeAdapter::new(script));
    let sup = Supervisor::new(vec![fake.clone()]);
    (fake, sup)
}

#[test]
fn supervisor_payloads_round_trip_through_json() {
    fn round_trip<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(value: T) {
        let json = serde_json::to_vec(&value).unwrap();
        assert_eq!(serde_json::from_slice::<T>(&json).unwrap(), value);
    }

    round_trip(vec![super::super::PromptPart::Text("本文".into()),
        super::super::PromptPart::LocalImage { path: "画像.png".into() }]);
    round_trip(super::super::McpServerStatus {
        name: "example".into(),
        connection: Some(super::super::McpConnection::Failed),
        error: Some("接続失敗".into()),
        server: Some(crate::mcp_selection::Server {
            source: crate::mcp_selection::Source::Hisyocode, name: "example".into(),
        }),
    });
    round_trip(crate::desktop::resources::AgentProcess {
        pid: 10, provider: provider(), thread: ThreadId("h-process".into()),
        title: Some("会話".into()), native_session_id: Some("native".into()),
        location: Location::Wsl { distro: "Ubuntu".into() }, guest_pid: Some(20),
    });
    let endpoint = crate::mcp_selection::Endpoint {
        url: "http://127.0.0.1:1234/mcp".into(),
        supervised_token: "test-supervised".into(),
        full_token: "test-full".into(),
    };
    let json = serde_json::to_vec(&endpoint).unwrap();
    let back: crate::mcp_selection::Endpoint = serde_json::from_slice(&json).unwrap();
    assert_eq!(back.url, endpoint.url);
    assert_eq!(back.supervised_token, endpoint.supervised_token);
    assert_eq!(back.full_token, endpoint.full_token);

    round_trip(StartParams { side_session: true, ..params() });
    let json = serde_json::to_value(params()).unwrap();
    assert!(json.get("side_session").is_none());
    assert!(!serde_json::from_value::<StartParams>(json).unwrap().side_session);
}

#[test]
fn startup_exit_is_delivered_without_waiting_for_another_exit() {
    let mut script = FakeScript::new("early-exit");
    script.after_start.push(AgentEvent::Exited { code: Some(3) });
    let (_, sup) = boot(script);
    let id = sup.start(&provider(), params()).unwrap();
    assert!(matches!(sup.events_since(&id, 0).unwrap().events.last().unwrap().event,
        AgentEvent::Exited { code: Some(3) }));
    assert!(find(&sup.lock().sessions, &id).unwrap().pump.is_none());
    sup.shutdown();
}

#[test]
fn exited_history_hides_only_threads_without_a_prompt() {
    use crate::event_replay;

    fn wait_hidden(home: &std::path::Path, id: &ThreadId) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(session) = event_replay::replay(home, &id.0) {
                if let Ok(store) = crate::threads::MetaStore::load(home) {
                    if crate::threads::is_deleted(store.threads.get(&crate::threads::ThreadKey::of(&session))) {
                        return true;
                    }
                }
            }
            if Instant::now() >= deadline { return false; }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let home = tempfile::tempdir().unwrap();
    let mut empty_script = FakeScript::new("empty-exit-native");
    empty_script.after_start.push(AgentEvent::Exited { code: Some(1) });
    let (_, empty_sup) = boot(empty_script);
    event_replay::persist_supervised(home.path().to_path_buf(), &empty_sup);
    let empty_id = empty_sup.start(&provider(), params()).unwrap();
    assert!(wait_hidden(home.path(), &empty_id));
    empty_sup.shutdown();

    let mut resumed_script = FakeScript::new("resumed-empty-exit-native");
    resumed_script.after_start.push(AgentEvent::Exited { code: Some(1) });
    let (_, resumed_sup) = boot(resumed_script);
    event_replay::persist_supervised(home.path().to_path_buf(), &resumed_sup);
    let mut resumed_params = params();
    resumed_params.resume_native_id = Some("existing-native-session".into());
    let resumed_id = resumed_sup.start(&provider(), resumed_params).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !resumed_sup.status(&resumed_id).is_some_and(|status| status.is_exited()) {
        assert!(Instant::now() < deadline, "resumed thread did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    let resumed_session = event_replay::replay(home.path(), &resumed_id.0).unwrap();
    let store = crate::threads::MetaStore::load(home.path()).unwrap();
    assert!(!crate::threads::is_deleted(
        store.threads.get(&crate::threads::ThreadKey::of(&resumed_session))
    ));
    resumed_sup.shutdown();

    let mut sent_script = FakeScript::new("sent-exit-native");
    sent_script.rules.push(FakeRule {
        text: "hello".into(),
        events: vec![AgentEvent::Exited { code: Some(0) }],
    });
    let (_, sent_sup) = boot(sent_script);
    event_replay::persist_supervised(home.path().to_path_buf(), &sent_sup);
    let sent_id = sent_sup.start(&provider(), params()).unwrap();
    sent_sup.send(&sent_id, "hello").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let sent_session = loop {
        if let Ok(session) = event_replay::replay(home.path(), &sent_id.0) {
            if session.turns.iter().flat_map(|turn| &turn.items)
                .any(|item| matches!(item, crate::session::TurnItem::UserMessage { .. })) {
                break session;
            }
        }
        assert!(Instant::now() < deadline, "sent thread history was not persisted");
        std::thread::sleep(Duration::from_millis(10));
    };
    let store = crate::threads::MetaStore::load(home.path()).unwrap();
    assert!(!crate::threads::is_deleted(store.threads.get(&crate::threads::ThreadKey::of(&sent_session))));
    sent_sup.shutdown();
}

#[test]
fn provider_switch_supervisor_records_only_the_user_title() {
    let (_, supervisor) = boot(FakeScript::new("native-switch-title"));
    let id = supervisor.start(&provider(), params()).unwrap();
    let prompt = crate::providers::provider_switch::wrap_handoff_prompt(&"a".repeat(16 * 1024), "続けてください");
    let prompt = crate::session::plan_doc::wrap_planning_prompt(&prompt);
    supervisor.send(&id, &prompt).unwrap();
    let thread = supervisor.list().into_iter().find(|thread| thread.thread_id == id).unwrap();
    assert_eq!(thread.prompt_title.as_deref(), Some("続けてください"));
}

#[test]
fn start_send_events_are_gap_free() {
    let mut script = FakeScript::new("native-1");
    script.rules.push(FakeRule {
        text: "hi".to_string(),
        events: vec![
            AgentEvent::TurnStarted {
                turn_id: "t1".to_string(),
            },
            AgentEvent::Status {
                status: RunStatus::Running,
            },
            AgentEvent::Item {
                turn_id: "t1".to_string(),
                item_id: "i1".to_string(),
                phase: ItemPhase::Started,
                kind: ItemKind::AgentMessage,
                text: "hello".to_string(),
                exit_code: None,
                outcome: None,
            },
            AgentEvent::Delta {
                turn_id: "t1".to_string(),
                item_id: "i1".to_string(),
                stream: DeltaStream::Message,
                text: "hello".to_string(),
            },
            AgentEvent::TurnCompleted {
                turn_id: "t1".to_string(),
                outcome: TurnOutcome::Completed,
            },
        ],
    });
    let (_fake, sup) = boot(script);
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    assert_eq!(id.as_str().len(), 18);
    assert!(id.as_str().starts_with("h-"));
    assert!(id.as_str()[2..].chars().all(|ch| ch.is_ascii_hexdigit()));
    sup.send(&id, "hi").unwrap();
    let events = wait_until(&rx, |event| {
        matches!(
            event.event,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            }
        )
    });
    let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    assert!(events.iter().all(|event| event.thread_id == id && event.at_ms > 0));
    assert!(matches!(
        &events[0].event,
        AgentEvent::Started {
            native_session_id,
            model,
        } if native_session_id == "native-1" && model == "fake-model"
    ));
    let info = sup.list();
    assert_eq!(info.len(), 1);
    assert_eq!(info[0].native_session_id.as_deref(), Some("native-1"));
    assert_eq!(info[0].provider, provider());
    assert_eq!(info[0].status, SessionStatus::Idle);
    let window = sup.events_since(&id, 1).unwrap();
    assert!(!window.truncated);
    assert_eq!(window.events[0].seq, 2);
}

#[test]
fn approval_flow_rejects_unknown_id_without_calling_adapter() {
    let mut script = FakeScript::new("native-a");
    script.rules.push(FakeRule {
        text: "run".to_string(),
        events: vec![
            AgentEvent::TurnStarted {
                turn_id: "t1".to_string(),
            },
            AgentEvent::Approval {
                request: approval("ap1"),
            },
            AgentEvent::ApprovalResolved {
                approval_id: "ap1".to_string(),
                decision: None,
            },
            AgentEvent::TurnCompleted {
                turn_id: "t1".to_string(),
                outcome: TurnOutcome::Completed,
            },
        ],
    });
    let (fake, sup) = boot(script);
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
    sup.send(&id, "run").unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
    assert_eq!(sup.list()[0].pending_approvals_count, 1);
    assert!(!sup
        .events_since(&id, 0)
        .unwrap()
        .events
        .iter()
        .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. })));
    let before = fake.calls();
    let err = sup
        .approve(&id, "nope", ApprovalDecision::Accept)
        .unwrap_err();
    assert_eq!(
        err,
        AgentError::NotFound {
            what: "nope".to_string()
        }
    );
    assert_eq!(fake.calls(), before);
    sup.approve(&id, "ap1", ApprovalDecision::Accept).unwrap();
    let _ = wait_until(&rx, |event| {
        matches!(event.event, AgentEvent::TurnCompleted { .. })
    });
    assert_eq!(sup.list()[0].pending_approvals_count, 0);
    assert!(fake.calls().iter().any(|op| matches!(
        op,
        FakeOp::Respond {
            approval_id,
            decision: ApprovalDecision::Accept,
        } if approval_id == "ap1"
    )));
}

#[test]
fn decline_then_turn_completes() {
    let mut script = FakeScript::new("native-d");
    script.rules.push(FakeRule {
        text: "run".to_string(),
        events: vec![
            AgentEvent::Approval {
                request: approval("ap1"),
            },
            AgentEvent::TurnCompleted {
                turn_id: "t1".to_string(),
                outcome: TurnOutcome::Completed,
            },
        ],
    });
    let (fake, sup) = boot(script);
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    sup.send(&id, "run").unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
    sup.approve(&id, "ap1", ApprovalDecision::Decline).unwrap();
    let done = wait_until(&rx, |event| matches!(event.event, AgentEvent::TurnCompleted { .. }));
    assert!(matches!(
        done.last().map(|event| &event.event),
        Some(AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Completed,
            ..
        })
    ));
    assert!(fake.calls().iter().any(|op| matches!(
        op,
        FakeOp::Respond {
            decision: ApprovalDecision::Decline,
            ..
        }
    )));
}

#[test]
fn interrupt_completes_with_interrupted() {
    let mut script = FakeScript::new("native-i");
    script.rules.push(FakeRule {
        text: "run".to_string(),
        events: vec![
            AgentEvent::TurnStarted {
                turn_id: "t1".to_string(),
            },
            AgentEvent::Approval {
                request: approval("ap1"),
            },
            AgentEvent::TurnCompleted {
                turn_id: "t1".to_string(),
                outcome: TurnOutcome::Completed,
            },
        ],
    });
    let (fake, sup) = boot(script);
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    sup.send(&id, "run").unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
    sup.interrupt(&id).unwrap();
    let done = wait_until(&rx, |event| matches!(event.event, AgentEvent::TurnCompleted { .. }));
    assert!(matches!(
        done.last().map(|event| &event.event),
        Some(AgentEvent::TurnCompleted {
            turn_id,
            outcome: TurnOutcome::Interrupted,
        }) if turn_id == "t1"
    ));
    assert_eq!(sup.list()[0].pending_approvals_count, 0);
    assert!(fake.calls().iter().any(|op| matches!(op, FakeOp::Interrupt)));
    assert!(!sup.events_since(&id, 0).unwrap().events.iter().any(|event| {
        matches!(
            event.event,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            }
        )
    }));
}

#[test]
fn steer_unsupported_does_not_call_adapter() {
    let mut script = FakeScript::new("native-s");
    script.capabilities.steer = false;
    script.capabilities.interrupt = false;
    let (fake, sup) = boot(script);
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
    let before = fake.calls();
    let steer = sup.steer(&id, "later").unwrap_err();
    let interrupt = sup.interrupt(&id).unwrap_err();
    assert_eq!(
        steer,
        AgentError::Unsupported {
            op: "steer".to_string()
        }
    );
    assert_eq!(
        interrupt,
        AgentError::Unsupported {
            op: "interrupt".to_string()
        }
    );
    assert_eq!(fake.calls(), before);
}

#[test]
fn resume_unsupported_does_not_start() {
    let mut script = FakeScript::new("native-r");
    script.capabilities.resume = false;
    let (fake, sup) = boot(script);
    let mut params = params();
    params.resume_native_id = Some("old".to_string());
    let err = sup.start(&provider(), params).unwrap_err();
    assert_eq!(
        err,
        AgentError::Unsupported {
            op: "resume".to_string()
        }
    );
    assert!(fake.calls().is_empty());
    assert!(sup.list().is_empty());
}

#[test]
fn resume_owned_attaches_without_submitting_an_initial_prompt() {
    let (fake, sup) = boot(FakeScript::new("native-r"));
    let mut params = params();
    params.resume_native_id = Some("native-r".into());
    params.initial_prompt = Some("previous user message".into());
    let thread = ThreadId("h-restored".into());

    sup.resume_owned(&provider(), params, thread.clone(), 42).unwrap();

    assert_eq!(fake.calls(), [FakeOp::Start(Location::Native)]);
    assert_eq!(sup.status(&thread), Some(SessionStatus::Idle));
}

#[test]
fn stop_is_idempotent_and_send_after_exit_is_not_running() {
    let (fake, sup) = boot(FakeScript::new("native-x"));
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
    sup.stop(&id).unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Exited { .. }));
    assert!(matches!(
        sup.list()[0].status,
        SessionStatus::Exited { code: Some(0) }
    ));
    let before = fake.calls();
    let err = sup.send(&id, "again").unwrap_err();
    assert_eq!(err, AgentError::NotRunning);
    assert_eq!(fake.calls(), before);
    sup.stop(&id).unwrap();
    let exited = sup
        .events_since(&id, 0)
        .unwrap()
        .events
        .iter()
        .filter(|event| matches!(event.event, AgentEvent::Exited { .. }))
        .count();
    assert_eq!(exited, 1);
    sup.forget(&id).unwrap();
    assert!(sup.list().is_empty());
    assert!(matches!(
        sup.events_since(&id, 0).unwrap_err(),
        AgentError::NotFound { .. }
    ));
}

#[test]
fn hibernate_stops_only_threads_idle_long_enough() {
    let (_fake, sup) = boot(FakeScript::new("native-z"));
    let rx = tap(&sup);
    let idle = sup.start(&provider(), params()).unwrap();
    let kept = sup.start(&provider(), params()).unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
    let now = now_ms();
    assert!(sup.hibernate_idle(now, 60_000, &[]).unwrap().is_empty());
    let later = now + 61_000;
    assert_eq!(sup.hibernate_idle(later, 60_000, &[kept.clone()]).unwrap(), [idle.clone()]);
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Exited { .. }));
    assert!(sup.status(&idle).unwrap().is_exited());
    assert!(!sup.status(&kept).unwrap().is_exited());
}

#[test]
fn dropping_handle_does_not_stop_running_agent() {
    let (_fake, sup) = boot(FakeScript::new("native-h"));
    let id = sup.start(&provider(), params()).unwrap();
    drop(sup.handle());
    assert!(!sup.list().iter().find(|thread| thread.thread_id == id).unwrap().status.is_exited());
}

#[test]
fn ring_reports_truncation_and_events_since_keeps_the_tail() {
    let mut script = FakeScript::new("native-ring");
    let warnings = (0..EVENT_RING + 1)
        .map(|index| AgentEvent::Warning {
            message: index.to_string(),
        })
        .collect();
    script.rules.push(FakeRule {
        text: "bulk".to_string(),
        events: warnings,
    });
    let (_fake, sup) = boot(script);
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    sup.send(&id, "bulk").unwrap();
    let _ = wait_until(&rx, |event| {
        matches!(&event.event, AgentEvent::Warning { message } if message == &EVENT_RING.to_string())
    });
    let from_zero = sup.events_since(&id, 0).unwrap();
    assert!(from_zero.truncated);
    assert_eq!(from_zero.events.len(), EVENT_RING);
    let oldest = from_zero.events[0].seq;
    assert!(oldest > 1);
    let caught_up = sup.events_since(&id, oldest - 1).unwrap();
    assert!(!caught_up.truncated);
    assert_eq!(caught_up.events.len(), EVENT_RING);
    let tail = sup.events_since(&id, oldest).unwrap();
    assert!(!tail.truncated);
    assert_eq!(tail.events.len(), EVENT_RING - 1);
    let gap = sup.events_since(&id, oldest - 2).unwrap();
    assert_eq!(gap, from_zero);
    let future = sup.events_for_replay(&id, from_zero.events.last().unwrap().seq + 1).unwrap();
    assert_eq!(future, from_zero);
    let future_stream = sup.events_since(&id, u64::MAX).unwrap();
    assert!(future_stream.events.is_empty());
    assert!(!future_stream.truncated);
    let seqs: Vec<u64> = from_zero.events.iter().map(|event| event.seq).collect();
    assert_eq!(
        seqs,
        (oldest..oldest + EVENT_RING as u64).collect::<Vec<_>>()
    );
}

#[test]
fn usage_stays_unknown_until_the_provider_emits_rate_limits() {
    let mut script = FakeScript::new("native-u");
    script.after_start.push(AgentEvent::RateLimits {
        snapshot: RateLimitSnapshot {
            windows: vec![RateWindow {
                label: "primary".to_string(),
                used_percent: 40.0,
                window_minutes: Some(60),
                resets_at_ms: None,
            }],
            plan: Some("test".to_string()),
        },
    });
    let fake = Arc::new(FakeAdapter::new(script));
    let silent = Arc::new(Silent {
        id: "other".to_string(),
    });
    let sup = Supervisor::new(vec![fake, silent]);
    let before = sup.usage();
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|(_, _, state)| matches!(state, UsageState::Unknown)));
    let rx = tap(&sup);
    assert_eq!(sup.latest_thread_limit(&ThreadId("missing".into())), None);
    let id = sup.start(&provider(), params()).unwrap();
    let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::RateLimits { .. }));
    let after = sup.usage();
    assert!(matches!(after[0].2, UsageState::Known { at_ms, ref snapshot } if at_ms > 0
        && snapshot.plan.as_deref() == Some("test")
        && snapshot.windows[0].used_percent == 40.0));
    assert_eq!(sup.latest_thread_limit(&id).as_ref(), Some(&after[0].2));
    assert!(matches!(after[1].2, UsageState::Unknown));
    assert_eq!(after[1].0, ProviderId("other".to_string()));
}

#[test]
fn claude_limit_events_keep_default_and_work_accounts_separate() {
    let mut script = FakeScript::new("claude-limits");
    script.provider_id = Some("claude".into());
    for (text, used_percent) in [("default", 20.), ("work", 71.)] {
        script.rules.push(FakeRule {
            text: text.into(),
            events: vec![
                AgentEvent::RateLimits {
                    snapshot: RateLimitSnapshot {
                        plan: None,
                        windows: vec![RateWindow {
                            label: "5h".into(), used_percent,
                            window_minutes: Some(300), resets_at_ms: None,
                        }],
                    },
                },
                AgentEvent::TurnCompleted { turn_id: text.into(), outcome: TurnOutcome::Completed },
            ],
        });
    }
    let (_, sup) = boot(script);
    let feed = sup.limit_events();
    let claude = ProviderId("claude".into());
    let default = sup.start(&claude, params()).unwrap();
    let work = sup.start(&claude, StartParams { account_profile: Some("work".into()), ..params() }).unwrap();
    for (thread, text, account, expected) in [
        (&default, "default", None, 20.),
        (&work, "work", Some("work"), 71.),
    ] {
        sup.send(thread, text).unwrap();
        assert!(matches!(feed.recv_timeout(WAIT).unwrap(),
            LimitEvent::Observed(LocatedLimit { account: profile, state: UsageState::Known { snapshot, .. }, .. })
                if profile.as_deref() == account && snapshot.windows[0].used_percent == expected
        ));
        assert!(matches!(feed.recv_timeout(WAIT).unwrap(),
            LimitEvent::TurnCompleted { account: profile, .. } if profile.as_deref() == account
        ));
    }
    let usage = sup.usage();
    for (thread, account, expected) in [(&default, None, 20.), (&work, Some("work"), 71.)] {
        let info = sup.list().into_iter().find(|info| &info.thread_id == thread).unwrap();
        assert_eq!(info.account_profile.as_deref(), account);
        let (_, _, state) = usage.iter().find(|(provider, profile, _)| {
            *provider == claude && profile.as_deref() == account
        }).unwrap();
        assert!(matches!(state, UsageState::Known { snapshot, .. } if snapshot.windows[0].used_percent == expected));
    }
}

#[test]
fn limit_events_keep_the_completed_turn_and_session_observation_location() {
    let snapshot = RateLimitSnapshot {
        plan: None,
        windows: vec![RateWindow {
            label: "Weekly".into(),
            used_percent: 25.,
            window_minutes: Some(10_080),
            resets_at_ms: None,
        }],
    };
    let mut script = FakeScript::new("limits");
    script.after_start.push(AgentEvent::RateLimits { snapshot: snapshot.clone() });
    script.rules.push(FakeRule {
        text: "finish".into(),
        events: vec![AgentEvent::TurnCompleted {
            turn_id: "turn".into(),
            outcome: TurnOutcome::Completed,
        }],
    });
    let (_fake, sup) = boot(script);
    let rx = sup.limit_events();
    let id = sup.start(&provider(), params()).unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT).unwrap(),
        LimitEvent::Observed(LocatedLimit {
            location: Location::Native, provider: source, account: None,
            state: UsageState::Known { snapshot: observed, at_ms },
        }) if source == provider() && observed == snapshot && at_ms > 0
    ));
    sup.send(&id, "finish").unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT).unwrap(),
        LimitEvent::TurnCompleted { location: Location::Native, provider: source, account: None }
            if source == provider()
    ));
    let subscription = rx.subscription;
    drop(rx);
    assert!(!sup.lock().subscribers.iter().any(|(id, _)| *id == subscription));
}

#[test]
fn agy_usage_tsv_has_used_percent_windows_and_optional_resets() {
    let output = concat!(
        "Gemini Models\tWeekly Limit Remaining\t89%\t2026-12-05T16:20:05Z\r\n",
        "Gemini Models\tFive Hour Limit Remaining\t88%\t2026-11-29T19:33:39+09:00\n",
        "Claude and GPT models\tWeekly Limit Remaining\t100%\t1970-01-01T00:00:00Z\n",
        "Claude and GPT models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z\n",
        "Gemini Models\tWeekly Limit Remaining\tNaN%\t2026-12-05T16:20:05Z\n",
        "Gemini Models\tWeekly Limit Remaining\t90%\tinvalid\n",
        "CLI diagnostic\n",
    );
    let windows: Vec<_> = output.lines().filter_map(parse_agy_limit).map(|window| {
        if window.label.starts_with("Claude・GPT") {
            assert_eq!(crate::usage::usage_history::limit_display(&window, 1_795_948_419_000).reset, None);
        }
        (window.label, window.used_percent, window.window_minutes, window.resets_at_ms)
    }).collect();
    assert_eq!(windows, [
        ("Gemini 週間".into(), 11., Some(10080), Some(1_796_487_605_000)),
        ("Gemini 5時間".into(), 12., Some(300), Some(1_795_948_419_000)),
        ("Claude・GPT 週間".into(), 0., Some(10080), None),
        ("Claude・GPT 5時間".into(), 0., Some(300), None),
    ]);
}

#[test]
fn subscriber_panic_is_isolated_and_unsubscribe_stops_delivery() {
    let mut script = FakeScript::new("native-p");
    script.rules.push(FakeRule {
        text: "go".to_string(),
        events: vec![AgentEvent::Warning {
            message: "next".to_string(),
        }],
    });
    let (_fake, sup) = boot(script);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_cb = Arc::clone(&seen);
    sup.subscribe(Arc::new(|_| panic!("subscriber failed")));
    let recorder = sup.subscribe(Arc::new(move |event| {
        seen_cb
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(event.seq);
    }));
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    let _ = wait_until(&rx, |event| event.seq == 1);
    assert_eq!(*seen.lock().unwrap(), vec![1]);
    sup.unsubscribe(recorder);
    sup.send(&id, "go").unwrap();
    let _ = wait_until(&rx, |event| {
        matches!(&event.event, AgentEvent::Warning { message } if message == "next")
    });
    assert_eq!(*seen.lock().unwrap(), vec![1]);
    assert!(sup.events_since(&id, 1).unwrap().events.iter().any(|event| {
        matches!(&event.event, AgentEvent::Warning { message } if message == "next")
    }));
}

struct Silent {
    id: String,
}

impl Adapter for Silent {
    fn id(&self) -> ProviderId {
        ProviderId(self.id.clone())
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::none()
    }
    fn probe(&self) -> Availability {
        Availability::Missing
    }
    fn start(
        &self,
        _params: StartParams,
        _events: mpsc::Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        Ok(Box::new(SilentLive))
    }
}

struct SilentLive;

impl Live for SilentLive {
    fn native_session_id(&self) -> Option<String> {
        None
    }
    fn send(&self, _: &str) -> Result<(), AgentError> {
        Ok(())
    }
    fn steer(&self, _: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            op: "steer".to_string(),
        })
    }
    fn interrupt(&self) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            op: "interrupt".to_string(),
        })
    }
    fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            op: "approve".to_string(),
        })
    }
    fn stop(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

#[test]
fn supervisor_persists_the_handoff_title_when_the_provider_cannot_rename() {
    let home = tempfile::tempdir().unwrap();
    let provider = ProviderId("claude".into());
    let sup = Supervisor::new(vec![Arc::new(Silent { id: provider.0.clone() })]);
    crate::event_replay::persist_supervised(home.path().to_path_buf(), &sup);
    let mut params = params();
    params.initial_prompt = Some("会話と作業の続きを引き継ぎます".into());
    let thread = sup.start(&provider, params).unwrap();
    assert!(matches!(SilentLive.set_name("元の会話"), Err(AgentError::Unsupported { .. })));
    sup.set_name(&thread, "元の会話").unwrap();
    deliver(&sup.local().inner, &thread, &provider, AgentEvent::Title { title: "移動先の最初の入力".into() });
    assert_eq!(sup.list()[0].prompt_title.as_deref(), Some("元の会話"));
    let meta = crate::event_replay::load_meta(home.path(), &thread.0).unwrap();
    assert_eq!(meta.title.as_deref(), Some("元の会話"));
    assert_eq!(crate::event_replay::replay(home.path(), &thread.0).unwrap().title.as_deref(), Some("元の会話"));
}

#[test]
fn launch_errors_keep_raw_details_and_location() {
    let provider = ProviderId("codex".into());
    let mut params = params();
    params.cwd = "/tmp/hs-flow".into();
    let cases = [
        (Location::Native, "ディレクトリ名が無効です。(os error 267)", "フォルダが見つかりません: /tmp/hs-flow（この PC）"),
        (Location::Wsl { distro: "Ubuntu".into() }, "wsl.exe timed out (30s)", "WSL が応答しません（WSL2 Ubuntu）"),
        (Location::Wsl { distro: "Ubuntu".into() }, "wsl.exe timed out", "WSL が応答しません（WSL2 Ubuntu）"),
        (Location::Wsl { distro: "Ubuntu".into() }, "Wsl/Service/StartInstance/HCS_E_SERVICE_NOT_AVAILABLE", "WSL が起動していません（WSL2 Ubuntu）"),
        (Location::Wsl { distro: "Ubuntu".into() }, "bash: line 1: exec: codex: not found", "プロバイダーが入っていません: codex（WSL2 Ubuntu）"),
    ];
    for (location, raw, expected) in cases {
        params.location = location;
        let error = AgentError::Io { message: raw.into() }.for_launch(&provider, &params);
        assert_eq!(error.to_string(), format!("{expected}\n{raw}"));
    }
}

#[test]
fn fork_snapshot_restores_history_title_native_id_and_location() {
    use crate::event_replay;
    let home = tempfile::tempdir().unwrap();
    let home = home.path().to_owned();
    let (fake, sup) = boot(FakeScript::new("fork-native"));
    let provider = fake.id();
    event_replay::persist_supervised(home.clone(), &sup);
    let source = ThreadId("h-source".into());
    let history: Vec<_> = [
        AgentEvent::Started { native_session_id: "source-native".into(), model: "source-model".into() },
        AgentEvent::Title { title: "出発点".into() },
        AgentEvent::TurnStarted { turn_id: "turn-1".into() },
        AgentEvent::Item {
            turn_id: "turn-1".into(), item_id: "answer".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: "前の返事".into(), exit_code: None, outcome: None,
        },
        AgentEvent::Subagent {
            id: "source-child".into(), title: None, status: crate::subagents::Status::Running,
            summary: String::new(), started: true,
        },
        AgentEvent::AvailableCommands { commands: Vec::new() },
        AgentEvent::Usage { usage: crate::session::TokenUsage { input: 42, ..Default::default() } },
        AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed },
        AgentEvent::Exited { code: Some(0) },
    ].into_iter().enumerate().map(|(index, event)| ThreadEvent {
        thread_id: source.clone(), seq: index as u64 + 1, at_ms: 100 + index as u64, event,
    }).collect();
    let params = StartParams { fork_from_native_id: Some("source-native".into()), ..params() };
    for event in &history {
        events::append(&home, event).unwrap();
    }
    let thread = sup.fork_owned(&home, &provider, params, source.clone(), "出発点（分岐）".into(), None).unwrap();
    let fork = sup.events_since(&thread, 0).unwrap().events;
    let inherited = crate::usage::usage_history::inherited_prefix(&fork, &history);
    let (_, parent_usage) = crate::usage::usage_history::from_events(&source.0, None, &history, 0);
    let (_, fork_usage) = crate::usage::usage_history::from_events(&thread.0, None, &fork, inherited);
    assert_eq!(parent_usage.tokens().input, 42);
    assert_eq!(fork_usage.tokens().input, 0);
    let reopened = event_replay::replay(&home, &thread.0).unwrap();
    assert_eq!(reopened.id.0, "fork-native");
    assert_eq!(reopened.title.as_deref(), Some("出発点（分岐）"));
    assert_eq!(reopened.location, Some(Location::Native));
    assert_eq!(reopened.parent.unwrap().0, source.0);
    assert_eq!(reopened.turns.len(), 1);
    assert_eq!(reopened.turns[0].started_at, Some(102));
    assert!(matches!(&reopened.turns[0].items[..],
        [crate::session::TurnItem::AssistantMessage { text }] if text == "前の返事"));
    assert_eq!(sup.list()[0].status, SessionStatus::Idle);
    sup.revert(&thread, "turn-1").unwrap();
    assert!(event_replay::replay(&home, &thread.0).unwrap().turns.is_empty());
    sup.shutdown();
}

#[test]
fn thread_info_distinguishes_delegated_children_from_forks_and_legacy_rows() {
    let home = tempfile::tempdir().unwrap();
    let (_, sup) = boot(FakeScript::new("native"));
    let parent = sup.start(&provider(), params()).unwrap();
    let child = sup.start_delegated(&provider(), params(), parent.clone()).unwrap();
    let fork = sup.fork_owned(home.path(), &provider(), params(), parent.clone(), "分岐".into(), None).unwrap();
    let threads = sup.list();
    let child_info = threads.iter().find(|info| info.thread_id == child).unwrap();
    assert!(child_info.delegated);
    assert_eq!(child_info.parent.as_ref(), Some(&parent));
    let fork_info = threads.iter().find(|info| info.thread_id == fork).unwrap();
    assert!(!fork_info.delegated);
    assert_eq!(fork_info.parent.as_ref(), Some(&parent));
    let mut response = serde_json::to_value(child_info).unwrap();
    assert_eq!(serde_json::from_value::<ThreadInfo>(response.clone()).unwrap(), *child_info);
    response.as_object_mut().unwrap().remove("parent");
    response.as_object_mut().unwrap().remove("delegated");
    let legacy: ThreadInfo = serde_json::from_value(response).unwrap();
    assert!(!legacy.delegated);
    assert_eq!(legacy.parent, None);
}

#[test]
fn restored_threads_keep_delegation_across_supervisors() {
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("saved-native");
    script.provider_id = Some("codex".into());
    let fake = Arc::new(FakeAdapter::new(script));
    let provider = fake.id();
    let create_supervisor = || {
        let sup = Supervisor::new(vec![fake.clone()]);
        crate::event_replay::persist_supervised(home.path().to_owned(), &sup);
        sup
    };
    let original = create_supervisor();
    let parent = original.start(&provider, params()).unwrap();
    let mut start = params();
    start.initial_prompt = Some("follow up".into());
    let child = original.start_delegated(&provider, start.clone(), parent.clone()).unwrap();
    let fork = original.fork_owned(home.path(), &provider, start, parent.clone(), "分岐".into(), None).unwrap();
    original.shutdown();
    let fork_log = crate::events::log_path(home.path(), &fork.0).unwrap();
    assert!(!fork_log.with_extension("delegated").exists());

    for from_saved in [true, false] {
        let resumed = create_supervisor();
        assert!(resumed.list().is_empty());
        for (thread, delegated) in [(child.clone(), true), (fork.clone(), false)] {
            if from_saved {
                let session = crate::event_replay::replay(home.path(), &thread.0).unwrap();
                resumed.resume_saved(home.path(), thread.clone(), &session, PermissionMode::Supervised, &Default::default()).unwrap();
            } else {
                let (params, seq) = crate::event_replay::owned_start_params(
                    home.path(), &thread, &crate::event_replay::replay(home.path(), &thread.0).unwrap(),
                    PermissionMode::Supervised, &Default::default(), true,
                ).unwrap();
                resumed.resume_owned(&provider, params, thread.clone(), seq).unwrap();
            }
            let info = resumed.list().into_iter().find(|info| info.thread_id == thread).unwrap();
            assert_eq!(info.delegated, delegated);
            if delegated {
                assert_eq!(info.parent.as_ref(), Some(&parent));
            }
        }
    }
}

#[test]
fn failed_delegated_restart_keeps_exited_thread_available_for_retry() {
    struct FailsOnce {
        fake: FakeAdapter,
        failed: std::sync::atomic::AtomicBool,
    }
    impl Adapter for FailsOnce {
        fn id(&self) -> ProviderId { self.fake.id() }
        fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
        fn probe(&self) -> Availability { self.fake.probe() }
        fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            if params.resume_native_id.is_some()
                && !self.failed.swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                return Err(AgentError::Io { message: "start failed".into() });
            }
            self.fake.start(params, events)
        }
    }

    let sup = Supervisor::new(vec![Arc::new(FailsOnce {
        fake: FakeAdapter::new(FakeScript::new("retry-native")),
        failed: false.into(),
    })]);
    let home = tempfile::tempdir().unwrap();
    crate::event_replay::persist_supervised(home.path().into(), &sup);
    let events = tap(&sup);
    let parent = sup.start(&provider(), params()).unwrap();
    let child = sup.start_delegated(&provider(), params(), parent.clone()).unwrap();
    sup.stop(&child).unwrap();
    wait_until(&events, |event| event.thread_id == child && matches!(event.event, AgentEvent::Exited { .. }));
    let marker = crate::events::log_path(home.path(), &child.0).unwrap().with_extension("delegated");
    std::fs::remove_file(&marker).unwrap();
    assert!(sup.resume_delegated(&child, &Default::default()).is_err());
    let exited = sup.list().into_iter().find(|info| info.thread_id == child).unwrap();
    assert!(exited.status.is_exited());
    assert!(exited.delegated);
    assert_eq!(exited.parent.as_ref(), Some(&parent));
    sup.resume_delegated(&child, &Default::default()).unwrap();
    assert!(marker.is_file());
    assert_eq!(sup.status(&child), Some(SessionStatus::Idle));
}

#[test]
fn delegated_prompt_waits_for_exit_from_the_event_pump() {
    let (_, sup) = boot(FakeScript::new("delayed-exit-native"));
    let events = tap(&sup);
    let parent = sup.start(&provider(), params()).unwrap();
    let child = sup.start_delegated(&provider(), params(), parent).unwrap();
    wait_until(&events, |event| event.thread_id == child && matches!(event.event, AgentEvent::Started { .. }));

    let watched = child.clone();
    let (blocked, blocking) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let subscription = sup.subscribe(Arc::new(move |event| {
        if event.thread_id == watched && matches!(&event.event, AgentEvent::Item { text, .. } if text == "hold pump") {
            blocked.send(()).unwrap();
            released.lock().unwrap().recv_timeout(WAIT).unwrap();
        }
    }));
    sup.send(&child, "hold pump").unwrap();
    blocking.recv_timeout(WAIT).unwrap();
    sup.stop(&child).unwrap();
    assert!(!sup.status(&child).unwrap().is_exited());

    let subscriber_count = sup.lock().subscribers.len();
    std::thread::scope(|scope| {
        let send = scope.spawn(|| sup.send_prompt_resuming_delegated(
            &child, &[super::super::PromptPart::Text("after stop".into())], &Default::default(),
        ));
        let deadline = Instant::now() + WAIT;
        while sup.lock().subscribers.len() == subscriber_count && !send.is_finished() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let waited_for_exit = sup.lock().subscribers.len() > subscriber_count;
        release.send(()).unwrap();
        assert!(waited_for_exit);
        send.join().unwrap().unwrap();
    });
    sup.unsubscribe(subscription);
    wait_until(&events, |event| {
        event.thread_id == child && matches!(&event.event, AgentEvent::Item { text, .. } if text == "after stop")
    });
}

#[test]
fn owned_history_uses_live_approval_ids_and_persists_start_location() {
    use crate::event_replay;
    use crate::agent::{ApprovalKind, ApprovalRequest};
    let home = std::env::temp_dir().join("owned-supervisor");
    let mut script = FakeScript::new("owned-native");
    script.after_start = vec![
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        AgentEvent::Approval { request: ApprovalRequest {
            id: "approval".into(), turn_id: "turn".into(), item_id: None,
            kind: ApprovalKind::Other { summary: "確認".into() }, detail: None, reason: None, diff: None,
        }},
    ];
    let (_, sup) = boot(script);
    event_replay::persist_supervised(home.clone(), &sup);
    let rx = tap(&sup);
    let mut start = params();
    start.cwd = "/tmp/hs-flow".into();
    start.location = Location::Wsl { distro: "Ubuntu".into() };
    let thread = sup.start_on(&provider(), start.clone(), HostOs::Windows).unwrap();
    wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
    let saved = event_replay::replay_with_supervisor(&home, &thread.0, Some(&sup)).unwrap();
    assert_eq!(saved.pending_approvals[0].call_id, "approval");
    assert_eq!(saved.location, Some(start.location));
    assert_eq!(saved.cwd, Some(start.cwd));
    let reopened = event_replay::replay(&home, &thread.0).unwrap();
    assert!(reopened.pending_approvals.is_empty());
    assert_eq!(reopened.turns.last().unwrap().status, crate::session::TurnStatus::Interrupted);
}

#[test]
fn start_keeps_location_and_rejects_wsl_off_windows() {
    let (fake, sup) = boot(FakeScript::new("native-1"));
    let id = sup.start(&provider(), params()).unwrap();
    assert_eq!(sup.list()[0].thread_id, id);
    assert_eq!(sup.list()[0].location, Location::Native);
    assert!(fake.calls().iter().any(|op| matches!(op, FakeOp::Start(Location::Native))));
    sup.shutdown();

    let (fake, sup) = boot(FakeScript::new("native-2"));
    let mut unix = params();
    unix.location = Location::Wsl {
        distro: "Ubuntu".to_string(),
    };
    let err = sup.start_on(&provider(), unix, HostOs::Unix).unwrap_err();
    assert!(matches!(err, AgentError::Launch { .. }));
    assert!(fake.calls().is_empty());

    let (fake, sup) = boot(FakeScript::new("native-3"));
    let mut injected = params();
    injected.location = Location::Wsl {
        distro: "-d".to_string(),
    };
    let err = sup.start_on(&provider(), injected, HostOs::Windows).unwrap_err();
    assert!(matches!(err, AgentError::Rejected { .. }));
    assert!(fake.calls().is_empty());

    let (fake, sup) = boot(FakeScript::new("native-4"));
    let mut windows = params();
    windows.location = Location::Wsl {
        distro: "Ubuntu".to_string(),
    };
    let id = sup.start_on(&provider(), windows, HostOs::Windows).unwrap();
    assert_eq!(
        sup.list()[0].location,
        Location::Wsl {
            distro: "Ubuntu".to_string()
        }
    );
    assert_eq!(sup.list()[0].thread_id, id);
    assert!(fake.calls().iter().any(|op| matches!(
        op,
        FakeOp::Start(Location::Wsl { distro }) if distro == "Ubuntu"
    )));
    sup.shutdown();
}

#[test]
fn reconnect_keeps_the_running_session_and_restart_clears_it() {
    let home = tempfile::tempdir().unwrap();
    let (fake, sup) = boot(FakeScript::new("native"));
    let id = sup.start(&provider(), params()).unwrap();
    let session = event_replay::session_from_events(&id.0, None, &[]);

    assert_eq!(sup.reconnect_owned_if_needed(
        home.path(), id.clone(), &session, PermissionMode::Supervised, &Default::default(),
    ).unwrap(), id);
    assert_eq!(fake.calls(), [FakeOp::Start(Location::Native)]);

    sup.restart_session(home.path(), id.clone(), &session, PermissionMode::Supervised).unwrap();
    assert_eq!(sup.list()[0].thread_id, id);
    assert_eq!(fake.calls(), [
        FakeOp::Start(Location::Native), FakeOp::Stop, FakeOp::Start(Location::Native),
    ]);
}

#[test]
fn reconnect_and_restart_use_the_saved_thread_when_no_session_is_registered() {
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-cold".into());
    event_replay::save_meta(home.path(), &ThreadMeta {
        thread_id: id.0.clone(),
        agent: provider().0,
        cwd: Some(home.path().display().to_string()),
        location: Some(Location::Native),
        title: None,
        native_session_id: None,
        model: None,
        side_session: false,
        account_profile: None,
        parent: None,
    }).unwrap();
    events::append(home.path(), &ThreadEvent {
        thread_id: id.clone(), seq: 1, at_ms: 1,
        event: AgentEvent::Started { native_session_id: "saved".into(), model: "model".into() },
    }).unwrap();
    let session = event_replay::replay(home.path(), &id.0).unwrap();

    for resume in [false, true] {
        let (fake, sup) = boot(FakeScript::new("native"));
        if resume {
            assert_eq!(sup.reconnect_owned_if_needed(
                home.path(), id.clone(), &session, PermissionMode::Supervised, &Default::default(),
            ).unwrap(), id);
        } else {
            sup.restart_session(home.path(), id.clone(), &session, PermissionMode::Supervised).unwrap();
        }
        assert_eq!(fake.calls(), [FakeOp::Start(Location::Native)]);
        let (_, launched, _) = sup.start_meta(&id).unwrap();
        assert_eq!(launched.cwd, home.path());
        assert_eq!(launched.resume_native_id.as_deref(), resume.then_some("saved"));
    }
}

#[test]
fn queued_turn_only_interrupts_on_explicit_request() {
    for (steer, mid_turn_prompt, expected) in [
        (false, false, QueuedTurnOutcome::Deferred),
        (false, true, QueuedTurnOutcome::SendWhileBusy),
        (true, false, QueuedTurnOutcome::Steered),
    ] {
        let mut script = FakeScript::new("native");
        script.capabilities.steer = steer;
        script.capabilities.mid_turn_prompt = mid_turn_prompt;
        script.after_start.push(AgentEvent::Status { status: RunStatus::Running });
        let (fake, sup) = boot(script);
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        wait_until(&rx, |event| matches!(event.event, AgentEvent::Status { status: RunStatus::Running }));
        let parts = [super::super::PromptPart::Text("queued".into())];

        assert_eq!(sup.act_on_queued_turn(&id, QueuedTurnAction::Wait, &parts).unwrap(), QueuedTurnOutcome::Deferred);
        assert_eq!(sup.act_on_queued_turn(&id, QueuedTurnAction::SendWhileBusy, &parts).unwrap(), expected);
        assert!(!fake.calls().contains(&FakeOp::Interrupt));
        assert_eq!(sup.act_on_queued_turn(&id, QueuedTurnAction::Interrupt, &parts).unwrap(), QueuedTurnOutcome::Interrupted);
        assert!(fake.calls().contains(&FakeOp::Interrupt));
    }
}

#[test]
fn clear_restarts_same_thread_and_keeps_id() {
    let (fake, sup) = boot(FakeScript::new("native-1"));
    let rx = tap(&sup);
    let id = sup.start(&provider(), params()).unwrap();
    let before = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
    assert_eq!(sup.list().len(), 1);
    sup.clear(&id).unwrap();
    let after = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
    let listed = sup.list();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].thread_id, id);
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|op| matches!(op, FakeOp::Start(_)))
            .count(),
        2
    );
    assert!(fake.calls().iter().any(|op| matches!(op, FakeOp::Stop)));
    let window = sup.events_since(&id, 0).unwrap();
    assert!(!window.truncated);
    let cleared_after = find(&sup.lock().sessions, &id).unwrap().cleared_after;
    let replacement = sup.events_for_replay(&id, cleared_after).unwrap();
    assert!(replacement.truncated);
    assert_eq!(replacement.events, window.events);
    let restarted = after.last().unwrap().seq;
    assert_eq!(window.events.first().unwrap().seq, restarted);
    assert!(restarted > before.last().unwrap().seq);
    sup.shutdown();
}

/// 送信が戻る前に作業が終わっても、画像は送った発言のすぐ後に記録する。
#[test]
fn images_stay_with_the_message_when_the_turn_ends_before_the_send_returns() {
    use super::super::{ItemKind, ItemPhase, PromptPart, TurnOutcome};
    struct Quick(Arc<Mutex<mpsc::Receiver<()>>>);
    struct QuickLive(mpsc::Sender<AgentEvent>, Arc<Mutex<mpsc::Receiver<()>>>);
    impl Adapter for Quick {
        fn id(&self) -> ProviderId { ProviderId("codex".into()) }
        fn probe(&self) -> Availability { Silent { id: "codex".into() }.probe() }
        fn capabilities(&self) -> Capabilities { Silent { id: "codex".into() }.capabilities() }
        fn start(&self, _: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            events.send(AgentEvent::TurnStarted { turn_id: "t".into() }).unwrap();
            Ok(Box::new(QuickLive(events, self.0.clone())))
        }
    }
    impl Live for QuickLive {
        fn native_session_id(&self) -> Option<String> { None }
        fn send(&self, _: &str) -> Result<(), AgentError> { Ok(()) }
        fn send_prompt_with_options(&self, _: &[PromptPart], _: &super::super::TurnOptions) -> Result<(), AgentError> {
            self.0.send(AgentEvent::Item {
                turn_id: "t".into(), item_id: "user".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: "この画像".into(), exit_code: None, outcome: None,
            }).unwrap();
            self.0.send(AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }).unwrap();
            self.1.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(())
        }
        fn steer(&self, _: &str) -> Result<(), AgentError> { Ok(()) }
        fn interrupt(&self) -> Result<(), AgentError> { Ok(()) }
        fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> { Ok(()) }
        fn stop(&self) -> Result<(), AgentError> {
            let _ = self.0.send(AgentEvent::Exited { code: Some(0) });
            Ok(())
        }
    }
    let (ended, wait) = mpsc::channel();
    let sup = Supervisor::new(vec![Arc::new(Quick(Arc::new(Mutex::new(wait))))]);
    sup.subscribe(Arc::new(move |event| {
        if matches!(event.event, AgentEvent::TurnCompleted { .. }) {
            let _ = ended.send(());
        }
    }));
    let thread = sup.start(&ProviderId("codex".into()), params()).unwrap();
    let image = PathBuf::from("/tmp/picture.png");
    sup.send_prompt(&thread, &[
        // After a switch of AI the first prompt carries the handoff. The provider's report leaves it out.
        PromptPart::Text(crate::providers::provider_switch::wrap_handoff_prompt("これまでの経緯", "この画像")),
        PromptPart::LocalImage { path: image.clone() },
    ]).unwrap();
    let events = sup.events_since(&thread, 0).unwrap().events;
    let session = crate::event_replay::session_from_events(&thread.0, None, &events);
    assert!(matches!(session.turns[0].items.as_slice(), [
        crate::session::TurnItem::UserMessage { .. }, crate::session::TurnItem::Attachment { path },
    ] if *path == image), "{events:?}");
    assert_eq!(events.iter().filter(|row| matches!(row.event, AgentEvent::Attachment { .. })).count(), 1);
}

#[test]
fn persisted_owner_rejects_duplicate_restore_until_owner_exits() {
    let home = tempfile::tempdir().unwrap();
    let first_fake = Arc::new(FakeAdapter::new(FakeScript::new("persisted-owner")));
    let first = Supervisor::new(vec![first_fake]);
    crate::event_replay::persist_supervised(home.path().to_path_buf(), &first);
    let thread = first.start(&provider(), params()).unwrap();
    first.clear(&thread).unwrap();

    let competing_fake = Arc::new(FakeAdapter::new(FakeScript::new("persisted-owner")));
    let competing = Supervisor::new(vec![competing_fake.clone()]);
    crate::event_replay::persist_supervised(home.path().to_path_buf(), &competing);
    let error = competing.resume_owned(&provider(), params(), thread.clone(), 1).unwrap_err();
    assert!(matches!(error, AgentError::Rejected { .. }));
    assert!(!competing_fake.calls().iter().any(|call| matches!(call, FakeOp::Start(_))));

    first.shutdown();
    let retry_fake = Arc::new(FakeAdapter::new(FakeScript::new("persisted-owner")));
    let retry = Supervisor::new(vec![retry_fake]);
    crate::event_replay::persist_supervised(home.path().to_path_buf(), &retry);
    retry.resume_owned(&provider(), params(), thread.clone(), 1).unwrap();
    assert!(retry.list().iter().any(|info| info.thread_id == thread));
    retry.shutdown();
}

#[test]
fn restored_start_uses_persisted_tail_after_slow_adapter_start() {
    struct SlowStart {
        fake: FakeAdapter,
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<Receiver<()>>,
    }
    impl Adapter for SlowStart {
        fn id(&self) -> ProviderId { self.fake.id() }
        fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
        fn probe(&self) -> Availability { self.fake.probe() }
        fn start(&self, params: StartParams, events: std::sync::mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            self.entered.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            self.fake.start(params, events)
        }
    }

    let home = tempfile::tempdir().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let adapter = Arc::new(SlowStart {
        fake: FakeAdapter::new(FakeScript::new("slow-restore")),
        entered: entered_tx,
        release: Mutex::new(release_rx),
    });
    let sup = Arc::new(Supervisor::new(vec![adapter]));
    crate::event_replay::persist_supervised(home.path().to_path_buf(), &sup);
    let thread = ThreadId("h-slow-restore".into());
    let starting = {
        let sup = sup.clone();
        let thread = thread.clone();
        std::thread::spawn(move || sup.resume_owned(&provider(), params(), thread, 2))
    };
    entered_rx.recv_timeout(WAIT).unwrap();
    events::append(home.path(), &ThreadEvent {
        thread_id: thread.clone(), seq: 7, at_ms: 7,
        event: AgentEvent::Title { title: "tail".into() },
    }).unwrap();
    release_tx.send(()).unwrap();
    starting.join().unwrap().unwrap();
    let started = sup.events_since(&thread, 0).unwrap().events.into_iter()
        .find(|event| matches!(event.event, AgentEvent::Started { .. })).unwrap();
    assert_eq!(started.seq, 8);
    sup.shutdown();
}

#[test]
fn persisted_owner_releases_after_final_exit_event() {
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("exit-owner");
    script.after_start.push(AgentEvent::Exited { code: Some(0) });
    let first = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    crate::event_replay::persist_supervised(home.path().to_path_buf(), &first);
    let events = tap(&first);
    let thread = first.start(&provider(), params()).unwrap();
    wait_until(&events, |event| event.thread_id == thread && matches!(event.event, AgentEvent::Exited { .. }));
    let deadline = Instant::now() + WAIT;
    while crate::agent::history_writer_active(home.path(), &thread.0, "fake", &Location::Native, "") {
        assert!(Instant::now() < deadline, "writer lease remained after Exited");
        std::thread::sleep(Duration::from_millis(5));
    }

    let second = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("exit-owner")))]);
    crate::event_replay::persist_supervised(home.path().to_path_buf(), &second);
    second.resume_owned(&provider(), params(), thread.clone(), 2).unwrap();
    assert!(second.list().iter().any(|info| info.thread_id == thread));
    first.shutdown();
    second.shutdown();
}

#[test]
fn stale_owner_actions_refresh_disk_sequence_and_native_id() {
    let home = tempfile::tempdir().unwrap();
    let original = Arc::new(FakeAdapter::new(FakeScript::new("b-native")));
    let stale = Supervisor::new(vec![original]);
    crate::event_replay::persist_supervised(home.path().to_owned(), &stale);
    let stale_events = tap(&stale);
    let thread = stale.start(&provider(), params()).unwrap();
    stale.stop(&thread).unwrap();
    wait_until(&stale_events, |event| event.thread_id == thread && matches!(event.event, AgentEvent::Exited { .. }));

    struct CaptureResume {
        fake: FakeAdapter,
        seen: Arc<Mutex<Vec<Option<String>>>>,
    }
    impl Adapter for CaptureResume {
        fn id(&self) -> ProviderId { self.fake.id() }
        fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
        fn probe(&self) -> Availability { self.fake.probe() }
        fn start(&self, params: StartParams, events: std::sync::mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            self.seen.lock().unwrap().push(params.resume_native_id.clone());
            self.fake.start(params, events)
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let replacement = Arc::new(CaptureResume { fake: FakeAdapter::new(FakeScript::new("a-native")), seen: seen.clone() });
    let active = Supervisor::new(vec![replacement]);
    crate::event_replay::persist_supervised(home.path().to_owned(), &active);
    let active_events = tap(&active);
    let mut stale_resume = params();
    stale_resume.resume_native_id = Some("stale-native".into());
    active.resume_owned(&provider(), stale_resume, thread.clone(), 1).unwrap();
    assert_eq!(seen.lock().unwrap().as_slice(), &[Some("b-native".into())]);
    assert!(matches!(stale.set_name(&thread, "競合中のタイトル"), Err(AgentError::Rejected { .. })));
    active.stop(&thread).unwrap();
    wait_until(&active_events, |event| event.thread_id == thread && matches!(event.event, AgentEvent::Exited { .. }));
    let deadline = Instant::now() + WAIT;
    while crate::agent::history_writer_active(home.path(), &thread.0, "fake", &Location::Native, "") {
        assert!(Instant::now() < deadline, "replacement writer lease remained after Exited");
        std::thread::sleep(Duration::from_millis(5));
    }

    stale.set_name(&thread, "同期後のタイトル").unwrap();
    let meta = crate::event_replay::load_meta(home.path(), &thread.0).unwrap();
    assert_eq!(meta.native_session_id.as_deref(), Some("a-native"));
    let events = crate::events::load(home.path(), &thread.0).unwrap();
    assert!(events.windows(2).all(|pair| pair[1].seq == pair[0].seq + 1));
    assert_eq!(events.last().unwrap().seq, 5);

    stale.clear(&thread).unwrap();
    let deadline = Instant::now() + WAIT;
    let events = loop {
        let events = crate::events::load(home.path(), &thread.0).unwrap();
        if events.last().is_some_and(|event| event.seq >= 6) { break events; }
        assert!(Instant::now() < deadline, "clear start event was not persisted");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(events.windows(2).all(|pair| pair[1].seq == pair[0].seq + 1));
    assert_eq!(events.last().unwrap().seq, 6);
    active.shutdown();
    stale.shutdown();
}

#[test]
fn persisted_restart_and_clear_reject_an_active_native_owner() {
    let home = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeAdapter::new(FakeScript::new("held-native")));
    let supervisor = Supervisor::new(vec![fake.clone()]);
    crate::event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let thread = supervisor.start(&provider(), params()).unwrap();
    let owner = super::super::session_lease::SessionLease::acquire_in(
        &home.path().join(".hisyocode/agent-processes"), "fake", &Location::Native, "held-native", false,
    ).unwrap();
    assert!(matches!(supervisor.restart_owned(&provider(), params(), thread.clone(), 1, Some("held-native")), Err(AgentError::Rejected { .. })));
    assert!(matches!(supervisor.clear(&thread), Err(AgentError::Rejected { .. })));
    assert_eq!(fake.calls().iter().filter(|call| matches!(call, FakeOp::Start(_))).count(), 1);
    drop(owner);
    supervisor.shutdown();
}
