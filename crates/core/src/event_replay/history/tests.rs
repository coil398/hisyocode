use super::*;
use crate::agent::{ApprovalKind, ApprovalRequest, ThreadId};
use crate::subagents::Status;
use std::io::Write;

const ID: &str = "history";

fn fixture() -> (tempfile::TempDir, PathBuf, History) {
    let home = tempfile::tempdir().unwrap();
    let path = log_path(home.path(), ID).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    File::create(&path).unwrap();
    let history = History::new(home.path(), ID);
    (home, path, history)
}

fn append(path: &Path, records: &[ThreadEvent]) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    for event in records {
        serde_json::to_writer(&mut file, event).unwrap();
        writeln!(file).unwrap();
    }
}

#[test]
fn codex_retries_show_progress_without_leaving_failure_rows() {
    let (home, path, mut history) = fixture();
    save_meta(home.path(), &ThreadMeta {
        side_session: false, account_profile: None, thread_id: ID.into(), agent: "codex".into(),
        cwd: None, location: None, title: None, native_session_id: None, model: None, parent: None,
    }).unwrap();
    let event = |seq, event| ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event };
    let retry = |seq| event(seq, AgentEvent::Error {
        message: format!("Reconnecting... {seq}/5"), fatal: false,
    });
    append(&path, &[
        event(1, AgentEvent::TurnStarted { turn_id: "turn".into() }),
        retry(2), retry(3), retry(4), retry(5),
    ]);
    history.set_window(0..1).unwrap();
    assert!(history.reconnecting());
    let (before, ..) = history.snapshot_raw();
    assert!(before.turns[0].status.is_active());
    assert!(before.turns[0].items.is_empty());
    append(&path, &[event(6, AgentEvent::Item {
        turn_id: "turn".into(), item_id: "answer".into(), phase: ItemPhase::Completed,
        kind: ItemKind::AgentMessage, text: "continued".into(), exit_code: None, outcome: None,
    })]);
    history.refresh().unwrap();
    assert!(!history.reconnecting());
    assert!(matches!(replay(home.path(), ID).unwrap().turns[0].items.as_slice(),
        [TurnItem::AssistantMessage { text }] if text == "continued"));
    append(&path, &[
        event(7, AgentEvent::Error { message: "other warning".into(), fatal: false }),
        event(8, AgentEvent::Error { message: "Reconnecting... 5/5".into(), fatal: true }),
    ]);
    history.refresh().unwrap();
    let (ended, ..) = history.snapshot_raw();
    assert!(!history.reconnecting());
    assert!(matches!(ended.turns[0].status, TurnStatus::Failed(_)));
    assert!(matches!(ended.turns[0].items.as_slice(), [
        TurnItem::AssistantMessage { text },
        TurnItem::Error { message: warning, .. },
        TurnItem::Error { message: failure, .. },
    ] if text == "continued" && warning == "other warning" && failure == "Reconnecting... 5/5"));
}

#[test]
fn initial_summary_requests_full_replay_when_a_revert_is_in_the_sample() {
    let (_home, path, mut full) = fixture();
    let event = |seq, at_ms, event| ThreadEvent { thread_id: crate::agent::ThreadId(ID.into()), seq, at_ms, event };
    let mut records = vec![event(1, 10, AgentEvent::Started { native_session_id: "native".into(), model: "model".into() })];
    records.push(event(2, 11, AgentEvent::TurnStarted { turn_id: "first".into() }));
    records.push(event(3, 12, AgentEvent::Item {
        turn_id: "first".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
        kind: ItemKind::UserMessage, text: "original title".into(), exit_code: None, outcome: None,
    }));
    records.push(event(4, 13, AgentEvent::Item {
        turn_id: "first".into(), item_id: "large".into(), phase: ItemPhase::Completed,
        kind: ItemKind::Reasoning, text: "x".repeat(600_000), exit_code: None, outcome: None,
    }));
    records.push(event(5, 14, AgentEvent::Title { title: "provider title".into() }));
    records.push(event(6, 15, AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed }));
    records.push(event(7, 16, AgentEvent::TurnStarted { turn_id: "second".into() }));
    records.push(event(8, 17, AgentEvent::Item {
        turn_id: "second".into(), item_id: "large-tail".into(), phase: ItemPhase::Completed,
        kind: ItemKind::Reasoning, text: "y".repeat(600_000), exit_code: None, outcome: None,
    }));
    records.push(event(9, 18, AgentEvent::Exited { code: Some(15) }));
    records.push(event(10, 20, AgentEvent::TurnStarted { turn_id: "turn-a".into() }));
    records.push(event(11, 21, AgentEvent::TurnCompleted { turn_id: "turn-a".into(), outcome: TurnOutcome::Completed }));
    records.push(event(12, 22, AgentEvent::TurnStarted { turn_id: "turn-b".into() }));
    records.push(event(13, 23, AgentEvent::TurnCompleted { turn_id: "turn-b".into(), outcome: TurnOutcome::Completed }));
    records.push(event(14, 24, AgentEvent::Item {
        turn_id: "turn-b".into(), item_id: "large-rewind".into(), phase: ItemPhase::Completed,
        kind: ItemKind::Reasoning, text: "z".repeat(600_000), exit_code: None, outcome: None,
    }));
    records.push(event(15, 25, AgentEvent::TurnReverted { before_turn_id: "turn-b".into(), native_session_id: Some("rewound".into()) }));
    records.push(event(16, 26, AgentEvent::TurnStarted { turn_id: "current".into() }));
    append(&path, &records);
    save_meta(_home.path(), &ThreadMeta {
        side_session: false, account_profile: None, thread_id: ID.into(), agent: "codex".into(),
        cwd: None, location: None, title: Some("stale metadata title".into()), native_session_id: None,
        model: None, parent: None,
    }).unwrap();
    serde_json::to_writer(&mut fs::OpenOptions::new().append(true).open(&path).unwrap(),
        &event(17, 27, AgentEvent::TurnCompleted { turn_id: "unwritten".into(), outcome: TurnOutcome::Completed })).unwrap();
    let mut observed = Vec::new();
    full.refresh_observing(|event| observed.push(event.seq)).unwrap();
    let (expected, _) = full.summary_raw();
    assert!(History::initial_summary(_home.path(), ID).unwrap().is_none());
    assert_eq!(expected.turns.last().unwrap().status, TurnStatus::Running);
    assert_eq!(expected.title.as_deref(), Some("provider title"));
    assert_eq!(full.activity().unwrap().marker(), (23, 13));
    assert_eq!(observed, (1..=16).collect::<Vec<_>>());
}

#[test]
fn initial_summary_keeps_head_native_model_and_provider_title() {
    let (home, path, mut full) = fixture();
    let event = |seq, event| ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event };
    let records = [
        event(1, AgentEvent::Started { native_session_id: "native-head".into(), model: "head-model".into() }),
        event(2, AgentEvent::TurnStarted { turn_id: "first".into() }),
        event(3, AgentEvent::Item {
            turn_id: "first".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: "first request".into(), exit_code: None, outcome: None,
        }),
        event(4, AgentEvent::Title { title: "provider title".into() }),
        event(5, AgentEvent::Item {
            turn_id: "first".into(), item_id: "large".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Reasoning, text: "x".repeat(600_000), exit_code: None, outcome: None,
        }),
        event(6, AgentEvent::TurnStarted { turn_id: "second".into() }),
        event(7, AgentEvent::TurnCompleted { turn_id: "second".into(), outcome: TurnOutcome::Completed }),
    ];
    append(&path, &records);
    save_meta(home.path(), &ThreadMeta {
        side_session: false, account_profile: None, thread_id: ID.into(), agent: "codex".into(),
        cwd: None, location: None, title: Some("provider title".into()), native_session_id: None,
        model: None, parent: None,
    }).unwrap();
    full.refresh().unwrap();
    let (expected, _) = full.summary_raw();
    let sampled = History::initial_summary(home.path(), ID).unwrap().unwrap().summary;
    assert_eq!(sampled.id, expected.id);
    assert_eq!(sampled.model, expected.model);
    assert_eq!(sampled.title, expected.title);
    assert_eq!(sampled.title_from_provider, expected.title_from_provider);
}

#[test]
fn initial_summary_marks_a_persisted_mid_log_title_as_provider_named() {
    let (home, path, mut full) = fixture();
    let event = |seq, event| ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event };
    let mut records = vec![
        event(1, AgentEvent::Started { native_session_id: "native-middle".into(), model: "model".into() }),
        event(2, AgentEvent::TurnStarted { turn_id: "first".into() }),
        event(3, AgentEvent::Item {
            turn_id: "first".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: "first prompt".into(), exit_code: None, outcome: None,
        }),
        event(4, AgentEvent::Item {
            turn_id: "first".into(), item_id: "before-title".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Reasoning, text: "a".repeat(600_000), exit_code: None, outcome: None,
        }),
        event(5, AgentEvent::Title { title: "provider renamed".into() }),
    ];
    records.push(event(6, AgentEvent::Item {
        turn_id: "first".into(), item_id: "after-title-one".into(), phase: ItemPhase::Completed,
        kind: ItemKind::Reasoning, text: "b".repeat(600_000), exit_code: None, outcome: None,
    }));
    records.push(event(7, AgentEvent::Item {
        turn_id: "first".into(), item_id: "after-title-two".into(), phase: ItemPhase::Completed,
        kind: ItemKind::Reasoning, text: "c".repeat(600_000), exit_code: None, outcome: None,
    }));
    records.push(event(8, AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed }));
    append(&path, &records);
    save_meta(home.path(), &ThreadMeta {
        side_session: false, account_profile: None, thread_id: ID.into(), agent: "codex".into(),
        cwd: None, location: None, title: Some("provider renamed".into()), native_session_id: None,
        model: None, parent: None,
    }).unwrap();
    full.refresh().unwrap();
    let (expected, _) = full.summary_raw();
    let sampled = History::initial_summary(home.path(), ID).unwrap().unwrap().summary;
    assert_eq!(sampled.title, expected.title);
    assert_eq!(sampled.title_from_provider, expected.title_from_provider);
}

#[test]
fn incremental_history_keeps_rate_limits_in_thread_usage() {
    let (_home, path, mut history) = fixture();
    append(&path, &[ThreadEvent {
        thread_id: crate::agent::ThreadId(ID.into()),
        seq: 1,
        at_ms: 10,
        event: AgentEvent::RateLimits { snapshot: crate::agent::RateLimitSnapshot {
            windows: vec![crate::agent::RateWindow {
                label: "primary".into(), used_percent: 40.0, window_minutes: Some(60), resets_at_ms: None,
            }],
            plan: Some("test".into()),
        } },
    }]);
    history.refresh().unwrap();
    assert!(matches!(history.thread_usage().limits, Some(crate::agent::UsageState::Known { at_ms: 10, .. })));
    append(&path, &[ThreadEvent {
        thread_id: crate::agent::ThreadId(ID.into()),
        seq: 2,
        at_ms: 20,
        event: AgentEvent::RateLimits { snapshot: crate::agent::RateLimitSnapshot {
            windows: vec![crate::agent::RateWindow {
                label: "primary".into(), used_percent: 60.0, window_minutes: Some(60), resets_at_ms: None,
            }],
            plan: Some("test".into()),
        } },
    }]);
    history.refresh().unwrap();
    assert!(matches!(history.thread_usage().limits, Some(crate::agent::UsageState::Known { at_ms: 20, .. })));
    std::fs::write(&path, b"").unwrap();
    append(&path, &[ThreadEvent {
        thread_id: crate::agent::ThreadId(ID.into()),
        seq: 1,
        at_ms: 5,
        event: AgentEvent::RateLimits { snapshot: crate::agent::RateLimitSnapshot {
            windows: vec![crate::agent::RateWindow {
                label: "primary".into(), used_percent: 10.0, window_minutes: Some(60), resets_at_ms: None,
            }],
            plan: Some("test".into()),
        } },
    }]);
    history.refresh().unwrap();
    assert!(matches!(history.thread_usage().limits, Some(crate::agent::UsageState::Known { at_ms: 5, .. })));
}

#[test]
fn metadata_model_change_rebuilds_historical_usage_stamps() {
    let (home, path, mut history) = fixture();
    let mut meta = ThreadMeta {
        side_session: false, account_profile: None, thread_id: ID.into(), agent: "codex".into(),
        cwd: None, location: None, title: Some("history".into()), native_session_id: None,
        model: None, parent: None,
    };
    save_meta(home.path(), &meta).unwrap();
    append(&path, &[
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 1, at_ms: 10,
            event: AgentEvent::TurnStarted { turn_id: "turn".into() } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 2, at_ms: 20,
            event: AgentEvent::Usage { usage: crate::session::TokenUsage { input: 12, ..Default::default() } } },
    ]);
    history.refresh().unwrap();
    assert_eq!(history.thread_usage().records.len(), 1);

    meta.model = Some("model-added-later".into());
    save_meta(home.path(), &meta).unwrap();
    history.refresh().unwrap();
    let records = crate::events::load(home.path(), ID).unwrap();
    let meta = load_meta(home.path(), ID);
    let (_, cold) = crate::usage::usage_history::from_events(ID, meta.as_ref(), &records, 0);
    assert!(history.thread_usage() == cold);
}

#[test]
fn incomplete_final_line_is_marked_for_cold_usage_projection() {
    let (_home, path, mut history) = fixture();
    append(&path, &[ThreadEvent {
        thread_id: ThreadId(ID.into()), seq: 1, at_ms: 10,
        event: AgentEvent::TurnStarted { turn_id: "turn".into() },
    }]);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    serde_json::to_writer(&mut file, &ThreadEvent {
        thread_id: ThreadId(ID.into()), seq: 2, at_ms: 20,
        event: AgentEvent::Usage { usage: crate::session::TokenUsage { input: 12, ..Default::default() } },
    }).unwrap();
    history.refresh().unwrap();
    assert!(!history.is_complete());
    let (_, cold) = crate::usage::usage_history::UsageReader::default().read(&path, ID, None, false).unwrap();
    assert_eq!(cold.after_prefix(0).records.len(), 1);
    assert!(history.thread_usage().records.is_empty());
}

#[test]
fn recent_messages_uses_a_bounded_tail_and_applies_rewinds() {
    let (home, path, _) = fixture();
    let mut seq = 0;
    let mut add = |event| {
        seq += 1;
        ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq * 100, event }
    };
    let item = |turn: &str, id: &str, kind, text: &str| AgentEvent::Item {
        turn_id: turn.into(), item_id: id.into(), phase: ItemPhase::Completed, kind,
        text: text.into(), exit_code: None, outcome: None,
    };
    let records = [
        add(AgentEvent::GuardianWarning { message: "large-old-event".repeat(80_000) }),
        add(AgentEvent::TurnStarted { turn_id: "removed".into() }),
        add(item("removed", "old-user", ItemKind::UserMessage, "撤回された質問")),
        add(item("removed", "old-assistant", ItemKind::AgentMessage, "撤回された回答")),
        add(AgentEvent::TurnCompleted { turn_id: "removed".into(), outcome: crate::agent::TurnOutcome::Completed }),
        add(AgentEvent::TurnStarted { turn_id: "also-removed".into() }),
        add(item("also-removed", "middle-user", ItemKind::UserMessage, "巻き戻し対象")),
        add(AgentEvent::TurnReverted { before_turn_id: "removed".into(), native_session_id: None }),
        add(AgentEvent::TurnStarted { turn_id: "uncertain".into() }),
        add(item("uncertain", "uncertain-user", ItemKind::UserMessage, "対象を識別できない巻き戻しより前")),
        add(AgentEvent::TurnReverted { before_turn_id: "outside-tail".into(), native_session_id: None }),
        add(AgentEvent::TurnStarted { turn_id: "current".into() }),
        add(item("current", "system-reminder", ItemKind::UserMessage, "<system-reminder>非表示にする内部指示</system-reminder>")),
        add(item("current", "current-user", ItemKind::UserMessage, "現在の質問")),
        add(item("current", "current-assistant", ItemKind::AgentMessage, "現在の回答")),
    ];
    append(&path, &records);

    let messages = History::recent_messages(home.path(), ID).unwrap();
    assert_eq!(messages, [
        TurnItem::UserMessage { text: "現在の質問".into() },
        TurnItem::AssistantMessage { text: "現在の回答".into() },
    ]);
}

#[test]
fn recent_messages_shows_short_logs_while_detail_is_pending() {
    let (home, path, _) = fixture();
    append(&path, &[
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 1, at_ms: 10,
            event: AgentEvent::TurnStarted { turn_id: "short".into() } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 2, at_ms: 20,
            event: AgentEvent::Item {
                turn_id: "short".into(), item_id: "user".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: "短い履歴の発言".into(), exit_code: None, outcome: None,
            } },
    ]);
    assert_eq!(History::recent_messages(home.path(), ID).unwrap(), [
        TurnItem::UserMessage { text: "短い履歴の発言".into() },
    ]);
}

#[test]
fn recent_messages_collects_short_replies_across_turns_and_tool_results() {
    let (home, path, _) = fixture();
    let mut records = Vec::new();
    for index in 0..20 {
        let turn_id = format!("turn-{index}");
        let item = |id, kind, text| AgentEvent::Item {
            turn_id: turn_id.clone(), item_id: format!("{id}-{index}"), phase: ItemPhase::Completed,
            kind, text, exit_code: None, outcome: None,
        };
        for event in [
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            item("user", ItemKind::UserMessage, format!("質問 {index}")),
            item("cmd", ItemKind::Command, "x".repeat(72 * 1024)),
            item("reply", ItemKind::AgentMessage, format!("回答 {index}")),
            AgentEvent::TurnCompleted { turn_id: turn_id.clone(), outcome: crate::agent::TurnOutcome::Completed },
        ] {
            let seq = records.len() as u64 + 1;
            records.push(ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event });
        }
    }
    append(&path, &records);
    let expected: Vec<_> = (4..20).flat_map(|index| [
        TurnItem::UserMessage { text: format!("質問 {index}") },
        TurnItem::AssistantMessage { text: format!("回答 {index}") },
    ]).collect();
    assert_eq!(History::recent_messages(home.path(), ID).unwrap(), expected);

    let text = "一画面を超える長い回答\n".repeat(60);
    append(&path, &[ThreadEvent {
        thread_id: ThreadId(ID.into()), seq: 101, at_ms: 101,
        event: AgentEvent::Item {
            turn_id: "last".into(), item_id: "long".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: text.clone(), exit_code: None, outcome: None,
        },
    }]);
    assert_eq!(History::recent_messages(home.path(), ID).unwrap(), [TurnItem::AssistantMessage { text }]);
}

#[test]
fn recent_messages_scans_past_a_large_tool_result_for_older_text() {
    let (home, path, _) = fixture();
    append(&path, &[
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 1, at_ms: 10,
            event: AgentEvent::TurnStarted { turn_id: "turn".into() } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 2, at_ms: 20,
            event: AgentEvent::Item {
                turn_id: "turn".into(), item_id: "user".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: "本文より前の質問".into(), exit_code: None, outcome: None,
            } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 3, at_ms: 30,
            event: AgentEvent::Item {
                turn_id: "turn".into(), item_id: "tool".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Command, text: "x".repeat(320 * 1024), exit_code: Some(0), outcome: None,
            } },
    ]);
    let len = std::fs::metadata(&path).unwrap().len();
    assert!(len > 256 * 1024 && len < 512 * 1024);
    let messages = History::recent_messages(home.path(), ID).unwrap();
    assert_eq!(messages, [TurnItem::UserMessage { text: "本文より前の質問".into() }]);
}

#[test]
fn recent_messages_reassembles_deltas_behind_large_tool_output() {
    let (home, path, _) = fixture();
    append(&path, &[
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 1, at_ms: 10,
            event: AgentEvent::TurnStarted { turn_id: "turn".into() } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 2, at_ms: 20,
            event: AgentEvent::Delta {
                turn_id: "turn".into(), item_id: "answer".into(), stream: DeltaStream::Message,
                text: "回答の前半。".into(),
            } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 3, at_ms: 30,
            event: AgentEvent::Delta {
                turn_id: "turn".into(), item_id: "answer".into(), stream: DeltaStream::Message,
                text: "後半。".into(),
            } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 4, at_ms: 40,
            event: AgentEvent::Item {
                turn_id: "turn".into(), item_id: "tool".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Command, text: "x".repeat(320 * 1024), exit_code: Some(0), outcome: None,
            } },
    ]);
    let len = std::fs::metadata(&path).unwrap().len();
    assert!(len > 256 * 1024 && len < 512 * 1024);
    let messages = History::recent_messages(home.path(), ID).unwrap();
    assert_eq!(messages, [TurnItem::AssistantMessage { text: "回答の前半。後半。".into() }]);
}

#[test]
fn recent_messages_skips_large_available_commands_events() {
    let (home, path, _) = fixture();
    let mut records = vec![
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 1, at_ms: 10,
            event: AgentEvent::TurnStarted { turn_id: "turn".into() } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 2, at_ms: 20,
            event: AgentEvent::Item {
                turn_id: "turn".into(), item_id: "user".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: "一覧の前の質問".into(), exit_code: None, outcome: None,
            } },
        ThreadEvent { thread_id: ThreadId(ID.into()), seq: 3, at_ms: 30,
            event: AgentEvent::Item {
                turn_id: "turn".into(), item_id: "assistant".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "一覧の前の回答".into(), exit_code: None, outcome: None,
            } },
    ];
    for index in 0..14 {
        records.push(ThreadEvent {
            thread_id: ThreadId(ID.into()), seq: index + 4, at_ms: (index + 4) * 100,
            event: AgentEvent::AvailableCommands { commands: vec![crate::agent::SlashCommand {
                name: format!("command-{index}"), description: "x".repeat(95_000),
            }] },
        });
    }
    append(&path, &records);
    assert!(std::fs::metadata(&path).unwrap().len() > 1024 * 1024);
    let messages = History::recent_messages(home.path(), ID).unwrap();
    assert_eq!(messages, [
        TurnItem::UserMessage { text: "一覧の前の質問".into() },
        TurnItem::AssistantMessage { text: "一覧の前の回答".into() },
    ]);
}

#[test]
fn recent_messages_keeps_append_order_across_rolled_back_process_sequences() {
    let (home, path, _) = fixture();
    let event = |seq, event| ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event };
    let item = |turn: &str, id: &str, kind, text: &str| AgentEvent::Item {
        turn_id: turn.into(), item_id: id.into(), phase: ItemPhase::Completed, kind,
        text: text.into(), exit_code: None, outcome: None,
    };
    let records = vec![
        event(1, AgentEvent::Started { native_session_id: "old-native".into(), model: "model".into() }),
        event(2, AgentEvent::TurnStarted { turn_id: "old".into() }),
        event(3, item("old", "old-user", ItemKind::UserMessage, "前の質問")),
        event(4, item("old", "old-answer", ItemKind::AgentMessage, "前の回答")),
        event(5, AgentEvent::TurnCompleted { turn_id: "old".into(), outcome: crate::agent::TurnOutcome::Completed }),
        event(6, AgentEvent::Exited { code: Some(0) }),
        event(1, AgentEvent::Started { native_session_id: "new-native".into(), model: "model".into() }),
        event(2, AgentEvent::TurnStarted { turn_id: "new".into() }),
        event(3, item("new", "new-user", ItemKind::UserMessage, "新しい質問")),
        event(4, item("new", "new-answer", ItemKind::AgentMessage, "新しい回答")),
        event(5, AgentEvent::TurnCompleted { turn_id: "new".into(), outcome: crate::agent::TurnOutcome::Completed }),
        event(6, AgentEvent::TurnReverted { before_turn_id: "new".into(), native_session_id: None }),
        event(7, AgentEvent::AvailableCommands { commands: vec![crate::agent::SlashCommand {
            name: "large-command-list".into(), description: "x".repeat(300 * 1024),
        }] }),
    ];
    append(&path, &records);
    assert!(std::fs::metadata(&path).unwrap().len() > 256 * 1024);

    let messages = History::recent_messages(home.path(), ID).unwrap();
    assert_eq!(messages, [
        TurnItem::UserMessage { text: "前の質問".into() },
        TurnItem::AssistantMessage { text: "前の回答".into() },
    ]);
}

fn events() -> Vec<ThreadEvent> {
    let item = |id: &str, kind: ItemKind, text: &str| AgentEvent::Item {
        turn_id: "native".into(),
        item_id: id.into(),
        phase: ItemPhase::Completed,
        kind,
        text: text.into(),
        exit_code: None,
        outcome: None,
    };
    let delta = |id: &str, stream, text: &str| AgentEvent::Delta {
        turn_id: "native".into(),
        item_id: id.into(),
        stream,
        text: text.into(),
    };
    let mut events = vec![
        AgentEvent::Started {
            native_session_id: "native".into(),
            model: "model".into(),
        },
        AgentEvent::Attachment {
            path: "old.png".into(),
        },
    ];
    for index in 0..12 {
        let turn_id = format!("turn-{index}");
        events.extend([
            AgentEvent::TurnStarted {
                turn_id: turn_id.clone(),
            },
            item("prompt", ItemKind::UserMessage, &format!("prompt {index}")),
            delta("reason", DeltaStream::Reasoning, "first"),
            item(&format!("command-{index}"), ItemKind::Command, "echo test"),
            delta("reason", DeltaStream::Reasoning, "second"),
            item("reason", ItemKind::Reasoning, "firstsecond"),
            item("files", ItemKind::FileChange, "one.rs\ntwo.rs"),
            AgentEvent::Usage {
                usage: TokenUsage {
                    input: index + 1,
                    ..Default::default()
                },
            },
        ]);
        if index == 0 {
            events.push(AgentEvent::Subagent {
                id: "child".into(),
                title: None,
                status: Status::Running,
                summary: String::new(),
                started: true,
            });
            events.push(AgentEvent::Approval {
                request: ApprovalRequest {
                    id: "approve-command".into(),
                    item_id: Some("command-0".into()),
                    kind: ApprovalKind::Command {
                        command: "echo test".into(),
                        cwd: "/tmp".into(),
                    },
                    turn_id: turn_id.clone(),
                    detail: None, reason: None, diff: None,
                },
            });
        }
        events.push(AgentEvent::TurnCompleted {
            turn_id,
            outcome: TurnOutcome::Completed,
        });
    }
    events.extend([
        AgentEvent::Subagent {
            id: "child".into(),
            title: Some("child ended".into()),
            status: Status::Completed,
            summary: "late result".into(),
            started: false,
        },
        AgentEvent::ApprovalResolved {
            approval_id: "approve-command".into(),
            decision: Some(ApprovalDecision::Decline),
        },
        AgentEvent::Delta {
            turn_id: "turn-0".into(),
            item_id: "command-0".into(),
            stream: DeltaStream::CommandOutput,
            text: "late output".into(),
        },
        AgentEvent::TurnReverted {
            before_turn_id: "turn-7".into(),
            native_session_id: Some("reverted".into()),
        },
        AgentEvent::TurnStarted {
            turn_id: "new".into(),
        },
        AgentEvent::Error {
            message: "fatal".into(),
            fatal: true,
        },
        AgentEvent::Exited { code: Some(1) },
    ]);
    events
        .into_iter()
        .enumerate()
        .map(|(i, event)| ThreadEvent {
            thread_id: ThreadId(ID.into()),
            seq: i as u64 + 1,
            at_ms: i as u64 + 1,
            event,
        })
        .collect()
}

#[test]
fn large_journal_appends_without_reloading_or_losing_the_first_turn() {
    let (home, path, mut history) = fixture();
    let records = |seq: u64, event| ThreadEvent {
        thread_id: ThreadId(ID.into()), seq, at_ms: seq, event,
    };
    let first = records(1, AgentEvent::TurnStarted { turn_id: "first".into() });
    let mut padding = vec![first.clone()];
    let data = "x".repeat(crate::agent::ITEM_TEXT_MAX_BYTES);
    for seq in 2..=520 {
        padding.push(records(seq, AgentEvent::Delta {
            turn_id: "first".into(),
            item_id: "answer".into(),
            stream: DeltaStream::Message,
            text: data.clone(),
        }));
    }
    append(&path, &padding);
    assert!(fs::metadata(&path).unwrap().len() > 8 * 1024 * 1024);
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let identity = history.version.as_ref().unwrap().identity;
    let start = history.snapshot(None).0.turns[0].clone();

    for seq in 521..=524 {
        crate::events::append(home.path(), &records(seq, AgentEvent::Status {
            status: crate::agent::RunStatus::Running,
        })).unwrap();
        assert!(history.refresh().unwrap());
        assert_eq!(history.version.as_ref().unwrap().identity, identity);
        assert_eq!(history.snapshot(None).0.turns[0], start);
    }
    let stored = crate::events::load(home.path(), ID).unwrap();
    assert_eq!(stored.len(), 524);
    assert_eq!(stored[0], first);
}

#[test]
fn archived_shell_calls_receive_late_output() {
    let (_home, path, mut history) = fixture();
    let records = [
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        AgentEvent::Item {
            turn_id: "turn".into(), item_id: "shell".into(),
            phase: ItemPhase::Started, kind: ItemKind::CommandIn { cwd: "/project".into() },
            text: "codex exec 'one task'".into(), exit_code: None, outcome: None,
        },
        AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
        AgentEvent::Delta {
            turn_id: "turn".into(), item_id: "shell".into(), stream: DeltaStream::CommandOutput,
            text: "thread id: 019d9ae1-9afe-7d92-8d3d-9d372536083a".into(),
        },
    ].into_iter().enumerate().map(|(i, event)| ThreadEvent {
        thread_id: ThreadId(ID.into()), seq: i as u64 + 1, at_ms: i as u64 + 1, event,
    }).collect::<Vec<_>>();
    append(&path, &records[..3]);
    history.refresh().unwrap();
    let (session, stubs) = history.snapshot(None);
    let before = History::shell_calls(&session, &stubs);
    assert!(history.stubs.contains_key(&0));
    assert_eq!(before.len(), 1);
    append(&path, &records[3..]);
    history.refresh().unwrap();
    let (session, stubs) = history.snapshot(None);
    let after = History::shell_calls(&session, &stubs);
    assert_eq!(after.len(), 1);
    assert_ne!(after, before);
    assert_eq!(expanded(&history, &path).turns.iter().flat_map(crate::subagents::external::Call::in_turn)
        .collect::<Vec<_>>(), after.as_ref());
}

#[test]
fn selected_recent_window_skips_large_prior_turn_and_restores_searchable_body() {
    let (_home, path, mut history) = fixture();
    let mut records = Vec::new();
    for turn in 0..8 {
        let turn_id = format!("turn-{turn}");
        records.push(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        let count = if turn == 6 { SELECTED_RECENT_ITEM_BUDGET + 20 } else { 1 };
        for item in 0..count {
            records.push(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: format!("item-{item}"),
                phase: ItemPhase::Completed, kind: ItemKind::UserMessage,
                text: if turn == 6 && item == 3 { "rareneedle historical body".into() } else { format!("turn {turn} item {item}") },
                exit_code: None, outcome: None,
            });
        }
        records.push(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
    }
    let next_seq = records.len() as u64 + 1;
    append(&path, &records.into_iter().enumerate().map(|(i, event)| ThreadEvent {
        thread_id: ThreadId(ID.into()), seq: i as u64 + 1, at_ms: i as u64 + 1, event,
    }).collect::<Vec<_>>());
    history.refresh().unwrap();
    history.set_window(0..0).unwrap();
    let (session, stubs) = history.snapshot(None);
    assert_eq!(session.turns[7].items.len(), 1);
    assert_eq!(stubs[&6].items, SELECTED_RECENT_ITEM_BUDGET + 20);

    history.set_window(6..7).unwrap();
    assert!(history.snapshot(None).0.turns[6].items.iter().any(|item|
        matches!(item, TurnItem::UserMessage { text } if text == "rareneedle historical body")));
    append(&path, &[ThreadEvent {
        thread_id: ThreadId(ID.into()), seq: next_seq, at_ms: 1000,
        event: AgentEvent::TurnStarted { turn_id: "turn-8".into() },
    }]);
    history.refresh().unwrap();
    history.set_window(8..9).unwrap();
    let (_, stubs) = history.snapshot(None);
    assert!(stubs.contains_key(&6));
    assert!(!history.search_archived(crate::search::Query::parse("rareneedle")).unwrap().is_empty());
    assert!(expanded(&history, &path).turns[6].items.iter().any(|item|
        matches!(item, TurnItem::UserMessage { text } if text == "rareneedle historical body")));
}

fn expanded(history: &History, path: &Path) -> Session {
    let (mut session, stubs) = history.snapshot(None);
    let mut file = File::open(path).unwrap();
    for pos in stubs.into_keys() {
        session.turns[pos] = history
            .body
            .restore(pos, &mut file, &session.turns[pos])
            .unwrap();
    }
    session
}

#[test]
fn incremental_append_matches_full_replay_across_fixture_chunkings() {
    let actual: Vec<ThreadEvent> = include_str!("../../../tests/fixtures/agy/progress.jsonl")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    for (records, sizes) in [(events(), [1, 7, 29]), (actual, [53, 137, 431])] {
        for size in sizes {
            let (home, path, mut history) = fixture();
            for chunk in records.chunks(size) {
                append(&path, chunk);
                assert!(history.refresh().unwrap());
                let expected = replay(home.path(), ID).unwrap();
                assert_eq!(
                    expanded(&history, &path),
                    expected,
                    "chunk={size} seq={}",
                    chunk.last().unwrap().seq
                );
            }
        }
    }
}

#[test]
fn window_restores_subagent_after_untagged_output_on_evicted_turn() {
    let (home, path, mut history) = fixture();
    let error = |message: &str| AgentEvent::Error { message: message.into(), fatal: false };
    let subagent = |started| AgentEvent::Subagent {
        id: "child".into(),
        title: None,
        status: if started { Status::Running } else { Status::Completed },
        summary: String::new(),
        started,
    };
    let records: Vec<_> = [
        AgentEvent::TurnStarted { turn_id: "first".into() },
        error("one"),
        error("two"),
        error("three"),
        AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
        AgentEvent::Item {
            turn_id: String::new(),
            item_id: String::new(),
            phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage,
            text: "late output".into(),
            exit_code: None,
            outcome: None,
        },
        subagent(true),
        subagent(false),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, event)| {
        let seq = index as u64 + 1;
        ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event }
    })
    .collect();

    append(&path, &records[..5]);
    history.refresh().unwrap();
    assert_eq!(history.stubs[&0].items, 3);
    append(&path, &records[5..]);
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();

    let (restored, _) = history.snapshot(None);
    assert_eq!(restored, replay(home.path(), ID).unwrap());
    assert!(matches!(&restored.turns[0].items[4], TurnItem::ProviderSubagent(report)
        if report.status == Status::Completed));
}

#[test]
fn window_reports_invalid_update_slots_and_rebuilds_on_next_read() {
    let (home, path, mut history) = fixture();
    append(&path, &events());
    history.refresh().unwrap();
    let mut file = File::open(path).unwrap();
    let len = file.metadata().unwrap().len();
    let records = read_records(&mut file, 0, len).unwrap();
    let (_, source) = records.events.last().unwrap();
    let keep = 0..1;
    let expected = replay(home.path(), ID).unwrap();

    for change in [
        Change::Subagent(usize::MAX),
        Change::Hook { slot: usize::MAX, started_at: None },
        Change::Reject(usize::MAX),
    ] {
        history.deselect();
        assert!(history.stubs.contains_key(&0));
        history.body.record(0, *source, change);
        assert_eq!(history.set_window(keep.clone()).unwrap_err(), "event log changed during history read");
        history.set_window(keep.clone()).unwrap();
        assert_eq!(history.snapshot(None).0.turns[0], expected.turns[0]);
    }
}

#[test]
fn evicted_turn_restores_late_hooks_and_automatic_compaction() {
    let (home, path, mut history) = fixture();
    let hook = |phase, status, text: &str| AgentEvent::Item {
        turn_id: "startup".into(),
        item_id: "startup-hook".into(),
        phase,
        kind: ItemKind::Hook { event: "SessionStart".into(), label: "hook".into(), status, source: None, duration_ms: None },
        text: text.into(),
        exit_code: None,
        outcome: None,
    };
    let mut input = vec![
        AgentEvent::Attachment { path: "input.png".into() },
        hook(ItemPhase::Started, crate::agent::HookStatus::Running, ""),
        AgentEvent::Item {
            turn_id: "startup".into(),
            item_id: "startup-context".into(),
            phase: ItemPhase::Completed,
            kind: ItemKind::HookContext { event: "SessionStart".into() },
            text: "startup context".into(),
            exit_code: None,
            outcome: None,
        },
        AgentEvent::TurnStarted { turn_id: "first".into() },
        AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
        AgentEvent::CacheCompactionStarted,
        AgentEvent::AutoCompactionStarted { used_percent: 90.5, threshold_percent: 80 },
    ];
    for index in 0..RECENT_TURNS + 2 {
        let turn_id = format!("later-{index}");
        input.push(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        input.push(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
    }
    input.push(hook(ItemPhase::Updated, crate::agent::HookStatus::Running, "late hook output"));
    input.push(AgentEvent::Exited { code: None });
    let records: Vec<_> = input.into_iter().enumerate().map(|(index, event)| {
        let seq = index as u64 + 1;
        ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event }
    }).collect();

    for record in &records {
        append(&path, std::slice::from_ref(record));
        history.refresh().unwrap();
    }
    let (visible, stubs) = history.snapshot(None);
    assert!(stubs.contains_key(&0));
    assert!(visible.turns[0].items.is_empty());
    let restored = expanded(&history, &path);
    assert_eq!(restored, replay(home.path(), ID).unwrap());
    let [
        TurnItem::Attachment { .. }, TurnItem::Hook(run), TurnItem::HookContext(context),
        TurnItem::Notice { .. }, TurnItem::Notice { text: auto_compaction },
    ] =
        restored.turns[0].items.as_slice() else { panic!("missing restored startup items") };
    assert_eq!(run.output, "late hook output");
    assert_eq!(run.status, crate::agent::HookStatus::Unknown);
    assert_eq!(context.text, "startup context");
    assert_eq!(auto_compaction, "自動圧縮を開始（使用率 90.5%・設定 80%）");
    assert_eq!(stubs[&0].hook_count, 2);
    assert_eq!(&*history.archived_hooks(true).unwrap()[&0], &restored.turns[0].items[1..3]);
}

#[test]
fn hooks_of_evicted_turns_are_read_when_listed_and_reread_only_after_a_change() {
    let (_home, path, mut history) = fixture();
    let mut seq = 0;
    let mut write = |events: Vec<AgentEvent>| append(&path, &events.into_iter().map(|event| {
        seq += 1;
        ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event }
    }).collect::<Vec<_>>());
    let hook = |turn: usize, index: usize| AgentEvent::Item {
        turn_id: format!("turn-{turn}"), item_id: format!("hook-{index}"), phase: ItemPhase::Completed,
        kind: ItemKind::Hook {
            event: "PreToolUse".into(), label: "hook".into(), status: crate::agent::HookStatus::Succeeded,
            source: None, duration_ms: None,
        },
        text: format!("output {index}"), exit_code: Some(0), outcome: None,
    };
    for turn in 0..RECENT_TURNS + 3 {
        write(vec![AgentEvent::TurnStarted { turn_id: format!("turn-{turn}") }]);
        write((0..if turn == 0 { 1000 } else { 1 }).map(|index| hook(turn, index)).collect());
        write(vec![AgentEvent::TurnCompleted { turn_id: format!("turn-{turn}"), outcome: TurnOutcome::Completed }]);
    }
    history.refresh().unwrap();
    history.set_window(0..0).unwrap();
    assert_eq!(history.stubs[&0].hook_count, 1000);
    assert!(history.hooks.is_empty());

    let listed = history.archived_hooks(true).unwrap();
    assert_eq!(listed.len(), 3);
    let outputs: Vec<_> = listed[&0].iter().map(|item| match item {
        TurnItem::Hook(run) => run.output.clone(),
        _ => panic!("only hooks are listed"),
    }).collect();
    assert_eq!(outputs, (0..1000).map(|index| format!("output {index}")).collect::<Vec<_>>());

    // A late hook changes one old turn. The others keep the items already read.
    write(vec![hook(1, 1)]);
    history.refresh().unwrap();
    let again = history.archived_hooks(true).unwrap();
    assert!(Arc::ptr_eq(&listed[&0], &again[&0]));
    assert_eq!((listed[&1].len(), again[&1].len()), (1, 2));
    history.archived_hooks(false).unwrap();
    assert!(history.hooks.is_empty());
}

#[test]
fn partial_append_truncate_and_rotate_rebuild_the_cursor() {
    let (home, path, mut history) = fixture();
    let records = events();
    append(&path, &records[..12]);
    assert!(history.refresh().unwrap());
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    serde_json::to_writer(&mut file, &records[12]).unwrap();
    assert!(!history.refresh().unwrap());
    writeln!(file).unwrap();
    drop(file);
    assert!(history.refresh().unwrap());
    assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());

    fs::write(&path, "").unwrap();
    append(&path, &records[15..18]);
    assert!(history.refresh().unwrap());
    assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());

    let rotated = path.with_extension("rotating");
    File::create(&rotated).unwrap();
    append(&rotated, &records[20..]);
    fs::rename(rotated, &path).unwrap();
    assert!(history.refresh().unwrap());
    assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());
}

#[test]
fn pages_include_events_the_journal_index_has_not_read() {
    use crate::agent::{FakeAdapter, FakeRule, FakeScript, ProviderId, StartParams, Supervisor, TurnOutcome};

    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.rules = (0..7).map(|index| {
        let turn_id = format!("turn-{index}");
        FakeRule { text: format!("prompt {index}"), events: vec![
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
        ] }
    }).collect();
    let supervisor = Supervisor::new(vec![std::sync::Arc::new(FakeAdapter::new(script))]);
    persist_supervised(home.path().to_owned(), &supervisor);
    let id = supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None, side_session: false, account_profile: None, cwd: home.path().to_owned(),
        additional_folders: Vec::new(), model: None, permission_mode: crate::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, service_tier: None, fork_from_native_id: None,
        effort: None, location: Location::Native,
    }).unwrap();
    let settled = |count: usize| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while replay(home.path(), &id.0).map_or(0, |session| {
            session.turns.iter().filter(|turn| turn.completed_at.is_some()).count()
        }) < count {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    for index in 0..6 {
        supervisor.send(&id, &format!("prompt {index}")).unwrap();
        settled(index + 1);
    }
    let mut history = History::new(home.path(), &id.0);
    history.refresh().unwrap();
    let page = |history: &History| {
        let unread = unread_events(Some(&supervisor), &id.0, history.seq());
        history.snapshot_page_with(&unread, None, 2).unwrap()
    };
    let before = page(&history);
    supervisor.send(&id, "prompt 6").unwrap();
    settled(7);

    let (stale, total, _) = page(&history);
    assert_eq!(total, before.1 + 1);
    let mut fresh = History::new(home.path(), &id.0);
    fresh.refresh().unwrap();
    assert_eq!(stale.turns, page(&fresh).0.turns);
    supervisor.shutdown();
}

#[test]
fn scroll_restores_only_requested_turns_and_eviction_preserves_usage_and_find() {
    let (home, path, mut history) = fixture();
    let records = events();
    let end = records
        .iter()
        .position(|event| matches!(event.event, AgentEvent::TurnReverted { .. }))
        .unwrap();
    append(&path, &records[..end - 3]);
    assert!(history.refresh().unwrap());
    let saved = replay(home.path(), ID).unwrap();
    assert!(history.resident.is_empty());
    assert_eq!(history.summary(None).usage.input, 78);

    history.set_window(0..3).unwrap();
    let (visible, stubs) = history.snapshot(None);
    assert_eq!(visible.turns[..3], saved.turns[..3]);
    assert_eq!(stubs.keys().copied().collect::<Vec<_>>(), [3, 4, 5, 6, 7]);
    let usage_before = visible
        .turns
        .iter()
        .map(|turn| (&turn.usage, &turn.reported_usage))
        .collect::<Vec<_>>();

    history.set_window_retaining(4..7, 0..3).unwrap();
    assert!(history.resident.contains(&0));
    assert!(!history.snapshot(None).1.contains_key(&0));
    history.set_window_retaining(4..7, 4..7).unwrap();
    let (visible_after, stubs) = history.snapshot(None);
    assert!(stubs.contains_key(&0));
    assert_eq!(visible_after.turns[4..7], saved.turns[4..7]);
    assert_eq!(visible_after.usage, visible.usage);
    assert_eq!(
        visible_after
            .turns
            .iter()
            .map(|turn| (&turn.usage, &turn.reported_usage))
            .collect::<Vec<_>>(),
        usage_before
    );
    let query = Query::parse("late output");
    assert!(history.search_archived(query.clone()).unwrap().is_empty());

    append(&path, &records[end - 3..end]);
    assert!(history.refresh().unwrap());
    assert_eq!(history.search_archived(query).unwrap()[0].turn, 0);
    assert_eq!(
        history.snapshot(None).1[&0].reports[0].status,
        Status::Completed
    );
    assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());
    history.deselect();
    assert!(history.resident.is_empty());
    assert_eq!(history.summary(None).usage, saved.usage);
}

#[test]
fn eviction_keeps_user_message_texts_after_clearing_turn_items() {
    let (home, path, mut history) = fixture();
    append(&path, &events());
    assert!(history.refresh().unwrap());
    let saved = replay(home.path(), ID).unwrap();
    let (visible, stubs) = history.snapshot(None);
    assert!(stubs.contains_key(&0));
    assert!(visible.turns[0].items.is_empty());
    assert!(
        visible.turns[0]
            .user_message_texts
            .values()
            .any(|text| text == "prompt 0")
    );
    history.set_window(0..1).unwrap();
    assert_eq!(history.snapshot(None).0.turns[0], saved.turns[0]);
}
