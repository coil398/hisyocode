use super::*;

#[test]
fn reasoning_stays_between_tools_when_a_provider_reuses_the_item_id() {
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: "t".into(), item_id: "thought".into(), stream: DeltaStream::Reasoning, text: text.into(),
    };
    let item = |id: &str, kind, phase, text: &str| AgentEvent::Item {
        turn_id: "t".into(), item_id: id.into(), phase, kind, text: text.into(), exit_code: None, outcome: None,
    };
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, delta("まず")),
        ev(3, delta("調べる。")),
        ev(4, item("cmd", ItemKind::Command, ItemPhase::Started, "git status")),
        ev(5, item("cmd", ItemKind::Command, ItemPhase::Completed, "git status")),
        ev(6, delta("続けて")),
        ev(7, delta("読む。")),
        ev(8, item("thought", ItemKind::Reasoning, ItemPhase::Completed, "まず調べる。続けて読む。")),
        ev(9, item("read", ItemKind::FileRead, ItemPhase::Started, "package.json")),
    ];
    let session = session_from_events("h-1", None, &events);
    let turn = &session.turns[0];
    assert!(matches!(turn.items.as_slice(), [
        TurnItem::Reasoning { text: first }, TurnItem::Command { .. },
        TurnItem::Reasoning { text: second }, TurnItem::OtherTool { .. },
    ] if first == "まず調べる。" && second == "続けて読む。"));
    assert_eq!(crate::session::tool_view::current_activity(turn, 0..4).unwrap().text, "package.json を読んでいる");
}

fn shared_acp_delta(stream: DeltaStream, text: &str) -> AgentEvent {
    AgentEvent::Delta {
        turn_id: "t".into(), item_id: "step-59".into(), stream, text: text.into(),
    }
}

#[test]
fn saved_acp_log_restores_all_text_when_thought_and_reply_share_an_id() {
    let base = tempfile::tempdir().unwrap();
    let id = "h-1";
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, shared_acp_delta(DeltaStream::Reasoning, "調べました。")),
        ev(3, shared_acp_delta(DeltaStream::Message, "返答の前半。")),
        ev(4, shared_acp_delta(DeltaStream::Message, "返答の後半。")),
        ev(5, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
    ];
    for event in &events {
        append(base.path(), event).unwrap();
    }

    let expected = [
        TurnItem::Reasoning { text: "調べました。".into() },
        TurnItem::AssistantMessage { text: "返答の前半。返答の後半。".into() },
    ];
    let session = replay(base.path(), id).unwrap();
    assert_eq!(session.turns[0].items.as_slice(), expected);

    let mut history = History::new(base.path(), id);
    history.refresh().unwrap();
    assert!(history.snapshot(None).1.contains_key(&0));
    history.set_window(0..1).unwrap();
    assert_eq!(history.snapshot(None).0.turns[0].items.as_slice(), expected);
}

#[test]
fn work_block_times_match_live_replay_and_history_restore() {
    let events = [
        (1_000, AgentEvent::TurnStarted { turn_id: "t".into() }),
        (2_000, AgentEvent::Item { turn_id: "t".into(), item_id: "thought".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Reasoning, text: "考える".into(), exit_code: None, outcome: None }),
        (6_000, AgentEvent::Delta { turn_id: "t".into(), item_id: "reply".into(), stream: DeltaStream::Message, text: "途中の返答".into() }),
        (7_000, AgentEvent::Item { turn_id: "t".into(), item_id: "command".into(), phase: ItemPhase::Started,
            kind: ItemKind::Command, text: "echo test".into(), exit_code: None, outcome: None }),
        (8_000, AgentEvent::Item { turn_id: "t".into(), item_id: "command".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Command, text: "echo test".into(), exit_code: Some(0), outcome: None }),
        (9_000, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
    ].into_iter().enumerate().map(|(i, (at_ms, event))| ThreadEvent {
        thread_id: ThreadId("h-1".into()), seq: i as u64 + 1, at_ms, event,
    }).collect::<Vec<_>>();
    let live = session_from_events("h-1", None, &events);
    let base = tempfile::tempdir().unwrap();
    for event in &events { append(base.path(), event).unwrap(); }
    let mut history = History::new(base.path(), "h-1");
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let restored = history.snapshot(None).0;
    assert_eq!(restored.turns[0].item_times, live.turns[0].item_times);
    assert_eq!(crate::session::tool_view::work_log_timing(&live.turns[0], 0..1), crate::session::tool_view::WorkLogTiming::Elapsed("0:04".into()));
    assert_eq!(crate::session::tool_view::work_log_timing(&restored.turns[0], 0..1), crate::session::tool_view::WorkLogTiming::Elapsed("0:04".into()));
    assert_eq!(crate::session::tool_view::work_log_timing(&restored.turns[0], 2..3), crate::session::tool_view::WorkLogTiming::Elapsed("0:02".into()));
}

#[test]
fn shared_acp_id_keeps_the_reply_between_thoughts_and_strips_the_snapshot_prefix() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, shared_acp_delta(DeltaStream::Reasoning, "最初に調べる。")),
        ev(3, shared_acp_delta(DeltaStream::Message, "途中の返答。")),
        ev(4, shared_acp_delta(DeltaStream::Reasoning, "続けて確認する。")),
        ev(5, AgentEvent::Item {
            turn_id: "t".into(), item_id: "step-59".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Reasoning, text: "最初に調べる。続けて確認する。完了。".into(),
            exit_code: None, outcome: None,
        }),
    ];
    let session = session_from_events("h-1", None, &events);
    assert_eq!(session.turns[0].items.as_slice(), [
        TurnItem::Reasoning { text: "最初に調べる。".into() },
        TurnItem::AssistantMessage { text: "途中の返答。".into() },
        TurnItem::Reasoning { text: "続けて確認する。完了。".into() },
    ]);
}

#[test]
fn message_delta_gets_its_own_slot_when_its_id_matches_a_command() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, AgentEvent::Item {
            turn_id: "t".into(), item_id: "step-59".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Command, text: "git status".into(), exit_code: Some(0), outcome: None,
        }),
        ev(3, shared_acp_delta(DeltaStream::Message, "コマンドの")),
        ev(4, shared_acp_delta(DeltaStream::Message, "結果です。")),
    ];
    let session = session_from_events("h-1", None, &events);
    assert!(matches!(session.turns[0].items.as_slice(), [
        TurnItem::Command { command, .. }, TurnItem::AssistantMessage { text },
    ] if command == "git status" && text == "コマンドの結果です。"));
}

#[test]
fn reasoning_and_message_deltas_with_same_item_id_replay_as_separate_items() {
    let delta = |stream, text: &str| AgentEvent::Delta {
        turn_id: "t".into(), item_id: "step-35".into(), stream, text: text.into(),
    };
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, delta(DeltaStream::Reasoning, "考えて")),
        ev(3, delta(DeltaStream::Reasoning, "います。")),
        ev(4, delta(DeltaStream::Message, "回答の")),
        ev(5, delta(DeltaStream::Message, "本文です。")),
    ];
    let replayed = session_from_events("h-1", None, &events);
    assert!(matches!(replayed.turns[0].items.as_slice(), [
        TurnItem::Reasoning { text: reasoning },
        TurnItem::AssistantMessage { text: message },
    ] if reasoning == "考えています。" && message == "回答の本文です。"));

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &events {
        append(&base, event).unwrap();
    }
    let mut history = History::new(&base, "h-1");
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (snapshot, _) = history.snapshot(None);
    assert_eq!(snapshot.turns[0].items, replayed.turns[0].items);
}

/// 1つのメッセージに返事が2つ続いても、後の返事が前の返事を消さない。
#[test]
fn consecutive_claude_notes_in_one_message_both_stay() {
    let id = "msg_1-thinking";
    let item = |text: &str| AgentEvent::Item {
        turn_id: "t".into(), item_id: id.into(), phase: ItemPhase::Completed, kind: ItemKind::Reasoning,
        text: text.into(), exit_code: None, outcome: None,
    };
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: "t".into(), item_id: id.into(), stream: DeltaStream::Reasoning, text: text.into(),
    };
    let events: Vec<_> = [
        AgentEvent::TurnStarted { turn_id: "t".into() },
        item(""), delta("設計案をまとめます。"), item("設計案をまとめます。"),
        item(""), delta("案は"), delta("維持します。"), item("案は維持します。"),
    ].into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect();
    let items = session_from_events("h-1", None, &events).turns[0].items.clone();
    assert!(matches!(items.as_slice(), [
        TurnItem::AssistantMessage { text: first }, TurnItem::AssistantMessage { text: second },
    ] if first == "設計案をまとめます。" && second == "案は維持します。"), "{items:?}");

    let temp = tempfile::tempdir().unwrap();
    for event in &events {
        append(temp.path(), event).unwrap();
    }
    let mut history = History::new(temp.path(), "h-1");
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    assert_eq!(history.snapshot(None).0.turns[0].items, items);
}

/// Claude が道具の合間にユーザーへ書いた文は、文字の入った思考の枠で届く。本物の思考は空。
#[test]
fn claude_notes_between_tools_replay_as_replies() {
    let id = "msg_1-thinking";
    let item = |id: &str, kind, text: &str| AgentEvent::Item {
        turn_id: "t".into(), item_id: id.into(), phase: ItemPhase::Completed, kind, text: text.into(),
        exit_code: None, outcome: None,
    };
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: "t".into(), item_id: id.into(), stream: DeltaStream::Reasoning, text: text.into(),
    };
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, item("hisyocode-send:1", ItemKind::UserMessage, "なんで？")),
        ev(3, item(id, ItemKind::Reasoning, "")),
        ev(4, delta("私が確認せず")),
        ev(5, delta("足しました。\n\n")),
        ev(6, item(id, ItemKind::Reasoning, "私が確認せず足しました。\n\n")),
        ev(7, item("toolu_1", ItemKind::Command, "git status")),
        ev(8, item("msg_2-thinking", ItemKind::Reasoning, "")),
        ev(9, item("msg_2", ItemKind::AgentMessage, "取り消しました。")),
    ];
    let expected = |upto: usize| session_from_events("h-1", None, &events[..upto]).turns[0].items.clone();
    // 届いている途中から返事として見える。
    assert!(matches!(expected(4).as_slice(), [TurnItem::UserMessage { .. }, TurnItem::AssistantMessage { text }]
        if text == "私が確認せず"));
    let items = expected(9);
    assert!(matches!(items.as_slice(), [
        TurnItem::UserMessage { .. }, TurnItem::AssistantMessage { text: note }, TurnItem::Command { .. },
        TurnItem::Reasoning { text: blank }, TurnItem::AssistantMessage { text: reply },
    ] if note == "私が確認せず足しました。\n\n" && blank.is_empty() && reply == "取り消しました。"));

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &events {
        append(&base, event).unwrap();
    }
    assert_eq!(History::recent_messages(&base, "h-1").unwrap(), [
        items[0].clone(), items[1].clone(), items[4].clone(),
    ]);
    let mut history = History::new(&base, "h-1");
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    assert_eq!(history.snapshot(None).0.turns[0].items, items);
}

#[test]
fn final_message_item_with_same_id_does_not_overwrite_reasoning() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-35".into(),
            stream: DeltaStream::Reasoning, text: "考えた内容".into(),
        }),
        ev(3, AgentEvent::Item {
            turn_id: "t".into(), item_id: "step-35".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: "回答本文".into(), exit_code: None, outcome: None,
        }),
    ];
    let session = session_from_events("h-1", None, &events);
    assert!(matches!(session.turns[0].items.as_slice(), [
        TurnItem::Reasoning { text: reasoning },
        TurnItem::AssistantMessage { text: message },
    ] if reasoning == "考えた内容" && message == "回答本文"));
}

#[test]
fn reasoning_before_tool_does_not_prefix_message_after_tool() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-35".into(),
            stream: DeltaStream::Reasoning, text: "思考テキスト".into(),
        }),
        ev(3, AgentEvent::Item {
            turn_id: "t".into(), item_id: "tool-1".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Command, text: "cargo check".into(), exit_code: None, outcome: None,
        }),
        ev(4, AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-35".into(),
            stream: DeltaStream::Message, text: "回答本文".into(),
        }),
        ev(5, AgentEvent::Item {
            turn_id: "t".into(), item_id: "step-35".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: "回答本文".into(), exit_code: None, outcome: None,
        }),
    ];
    let session = session_from_events("h-1", None, &events);
    assert!(matches!(session.turns[0].items.as_slice(), [
        TurnItem::Reasoning { text: reasoning },
        TurnItem::Command { .. },
        TurnItem::AssistantMessage { text: message },
    ] if reasoning == "思考テキスト" && message == "回答本文"));
}

#[test]
fn command_output_delta_keeps_file_change_slot_and_completes_history_update() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, AgentEvent::Item {
            turn_id: "t".into(), item_id: "f1".into(), phase: ItemPhase::Started,
            kind: ItemKind::FileChange, text: "a.rs".into(), exit_code: None, outcome: None,
        }),
        ev(3, AgentEvent::Delta {
            turn_id: "t".into(), item_id: "f1".into(),
            stream: DeltaStream::CommandOutput, text: "diff output".into(),
        }),
        ev(4, AgentEvent::Item {
            turn_id: "t".into(), item_id: "f1".into(), phase: ItemPhase::Completed,
            kind: ItemKind::FileChange, text: "a.rs".into(), exit_code: None, outcome: None,
        }),
    ];
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &events {
        append(&base, event).unwrap();
    }

    let replayed = replay(&base, "h-1").unwrap();
    let turn = &replayed.turns[0];
    assert!(matches!(turn.items.as_slice(), [TurnItem::FileChange { .. }]));
    assert!(turn.tool_updates.get(&0).is_some_and(|update| update.finished));

    let mut history = History::new(&base, "h-1");
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (snapshot, _) = history.snapshot(None);
    assert_eq!(snapshot.turns[0].items, turn.items);
    assert_eq!(snapshot.turns[0].tool_updates, turn.tool_updates);
}

#[test]
fn reasoning_prefix_does_not_leak_into_message_split_after_tool() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-35".into(),
            stream: DeltaStream::Reasoning, text: "思考テキスト".into(),
        }),
        ev(3, AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-35".into(),
            stream: DeltaStream::Message, text: "回答の前半".into(),
        }),
        ev(4, AgentEvent::Item {
            turn_id: "t".into(), item_id: "tool-1".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Command, text: "cargo check".into(), exit_code: None, outcome: None,
        }),
        ev(5, AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-35".into(),
            stream: DeltaStream::Message, text: "回答の後半".into(),
        }),
        ev(6, AgentEvent::Item {
            turn_id: "t".into(), item_id: "step-35".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: "回答の前半回答の後半".into(),
            exit_code: None, outcome: None,
        }),
    ];
    let session = session_from_events("h-1", None, &events);
    assert!(matches!(session.turns[0].items.as_slice(), [
        TurnItem::Reasoning { text: reasoning },
        TurnItem::AssistantMessage { text: first },
        TurnItem::Command { .. },
        TurnItem::AssistantMessage { text: second },
    ] if reasoning == "思考テキスト" && first == "回答の前半" && second == "回答の後半"));
}

#[test]
fn codex_background_command_keeps_one_reply_during_streaming_and_after_completion() {
    let meta = ThreadMeta {
        thread_id: "h-1".into(), agent: "codex".into(), cwd: None, location: Some(Location::Native),
        title: None, native_session_id: None, model: None, parent: None, side_session: false, account_profile: None,
    };
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: "t".into(), item_id: "msg_1".into(), stream: DeltaStream::Message, text: text.into(),
    };
    let item = |id: &str, kind, phase, text: &str| AgentEvent::Item {
        turn_id: "t".into(), item_id: id.into(), phase, kind, text: text.into(), exit_code: None, outcome: None,
    };
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, delta("4種類")),
        ev(3, item("exec-1", ItemKind::Command, ItemPhase::Started, "cargo check")),
        ev(4, delta("をビルド中です。")),
        ev(5, item("msg_1", ItemKind::AgentMessage, ItemPhase::Completed, "4種類をビルド中です。")),
        ev(6, item("exec-1", ItemKind::Command, ItemPhase::Completed, "cargo check")),
    ];
    for end in [4, 6] {
        let session = session_from_events("h-1", Some(&meta), &events[..end]);
        assert!(matches!(session.turns[0].items.as_slice(), [
            TurnItem::AssistantMessage { text }, TurnItem::Command { .. },
        ] if text == "4種類をビルド中です。"));
    }
}

#[test]
fn assistant_message_stays_in_order_across_tools_and_steered_user_messages() {
    let native = "ses-agy";
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: native.into(),
        item_id: "message".into(),
        stream: DeltaStream::Message,
        text: text.into(),
    };
    let item = |turn_id: &str, id: &str, kind, phase, text: &str| AgentEvent::Item {
        turn_id: turn_id.into(),
        item_id: id.into(),
        phase,
        kind,
        text: text.into(),
        exit_code: None,
        outcome: None,
    };
    let events = [
        ev(1, AgentEvent::Started { native_session_id: native.into(), model: "gemini".into() }),
        ev(2, AgentEvent::TurnStarted { turn_id: "turn-1".into() }),
        ev(3, item("turn-1", "prompt-1", ItemKind::UserMessage, ItemPhase::Completed, "最初の指示")),
        ev(4, delta("途中報告")),
        ev(5, item(native, "call-1", ItemKind::Command, ItemPhase::Started, "cargo test")),
        ev(6, item(native, "call-1", ItemKind::Command, ItemPhase::Completed, "cargo test")),
        ev(7, delta("調査完了")),
        ev(8, item("turn-1", "prompt-2", ItemKind::UserMessage, ItemPhase::Completed, "割り込み質問")),
        ev(9, item(native, "call-2", ItemKind::FileRead, ItemPhase::Completed, "hooks.json")),
        ev(10, delta("結論")),
    ];
    let session = session_from_events("h-1", None, &events);
    assert_eq!(session.turns.len(), 1);
    assert!(matches!(session.turns[0].items.as_slice(), [
        TurnItem::UserMessage { text: u1 },
        TurnItem::AssistantMessage { text: a1 },
        TurnItem::Command { .. },
        TurnItem::AssistantMessage { text: a2 },
        TurnItem::UserMessage { text: u2 },
        TurnItem::OtherTool { .. },
        TurnItem::AssistantMessage { text: a3 },
    ] if u1 == "最初の指示" && a1 == "途中報告" && a2 == "調査完了" && u2 == "割り込み質問" && a3 == "結論"));

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &events {
        append(&base, event).unwrap();
    }
    let mut history = History::new(&base, "h-1");
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (replayed, _) = history.snapshot(None);
    assert_eq!(replayed.turns[0].items, session.turns[0].items);
}

#[test]
fn assistant_message_final_item_strips_split_prefix_and_keeps_uninterrupted_chunks() {
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: "t".into(),
        item_id: "msg".into(),
        stream: DeltaStream::Message,
        text: text.into(),
    };
    let item = |id: &str, kind, phase, text: &str| AgentEvent::Item {
        turn_id: "t".into(),
        item_id: id.into(),
        phase,
        kind,
        text: text.into(),
        exit_code: None,
        outcome: None,
    };
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, item("bg", ItemKind::Command, ItemPhase::Started, "cargo check")),
        ev(3, delta("前")),
        ev(4, item("bg", ItemKind::Command, ItemPhase::Completed, "cargo check")),
        ev(5, item("hook-1", ItemKind::Hook {
            event: "PreToolUse".into(),
            label: "check".into(),
            status: crate::agent::HookStatus::Succeeded,
            source: None,
            duration_ms: None,
        }, ItemPhase::Completed, "")),
        ev(6, item("plan", ItemKind::Plan, ItemPhase::Updated, "- [in_progress] 確認")),
        ev(7, AgentEvent::Subagent {
            id: "child-1".into(),
            title: Some("worker".into()),
            status: crate::subagents::Status::Running,
            summary: String::new(),
            started: true,
        }),
        ev(8, delta("半")),
        ev(9, item("cmd", ItemKind::Command, ItemPhase::Completed, "git status")),
        ev(10, delta("後半")),
        ev(11, item("msg", ItemKind::AgentMessage, ItemPhase::Completed, "前半後半")),
        ev(12, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
    ];
    let session = session_from_events("h-1", None, &events);
    assert!(matches!(session.turns[0].items.as_slice(), [
        TurnItem::Command { command: bg, .. },
        TurnItem::AssistantMessage { text: first },
        TurnItem::Hook(_),
        TurnItem::Plan { .. },
        TurnItem::ProviderSubagent(_),
        TurnItem::Command { command: cmd, .. },
        TurnItem::AssistantMessage { text: second },
    ] if bg == "cargo check" && first == "前半" && cmd == "git status" && second == "後半"));

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &events {
        append(&base, event).unwrap();
    }
    let mut history = History::new(&base, "h-1");
    history.refresh().unwrap();
    assert!(history.snapshot(None).1.contains_key(&0), "completed turn should be evicted before restore");
    history.set_window(0..1).unwrap();
    let (restored, stubs) = history.snapshot(None);
    assert!(stubs.is_empty());
    assert_eq!(restored.turns[0].items, session.turns[0].items);
}

#[test]
fn output_image_splits_message_deltas_without_losing_stream_prefixes() {
    let image = || crate::session::conversation_image::ConversationImage {
        label: "shot.png".into(),
        source: crate::session::conversation_image::ImageSource::Base64("iVBORw0KGgo=".into()),
    };
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: "t".into(),
        item_id: "msg".into(),
        stream: DeltaStream::Message,
        text: text.into(),
    };
    let output_image = || AgentEvent::OutputImages {
        turn_id: "t".into(),
        item_id: "msg".into(),
        images: vec![image()],
        tool: false,
    };
    let final_item = |text: &str| AgentEvent::Item {
        turn_id: "t".into(),
        item_id: "msg".into(),
        phase: ItemPhase::Completed,
        kind: ItemKind::AgentMessage,
        text: text.into(),
        exit_code: None,
        outcome: None,
    };

    let split_events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, delta("前半")),
        ev(3, output_image()),
        ev(4, delta("後半")),
        ev(5, final_item("前半後半")),
        ev(6, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
    ];
    let split = session_from_events("h-1", None, &split_events);
    assert!(matches!(split.turns[0].items.as_slice(), [
        TurnItem::AssistantMessage { text: first },
        TurnItem::OutputImages { tool: false, .. },
        TurnItem::AssistantMessage { text: second },
    ] if first == "前半" && second == "後半"));

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &split_events {
        append(&base, event).unwrap();
    }
    let mut history = History::new(&base, "h-1");
    history.refresh().unwrap();
    assert!(history.snapshot(None).1.contains_key(&0));
    history.set_window(0..1).unwrap();
    assert_eq!(
        history.snapshot(None).0.turns[0].items,
        replay(&base, "h-1").unwrap().turns[0].items
    );

    let trailing_image_events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
        ev(2, delta("前半")),
        ev(3, output_image()),
        ev(4, final_item("前半")),
    ];
    let trailing = session_from_events("h-2", None, &trailing_image_events);
    assert!(matches!(trailing.turns[0].items.as_slice(), [
        TurnItem::AssistantMessage { text: first },
        TurnItem::OutputImages { tool: false, .. },
    ] if first == "前半"));
}

/// Claude が作業中のターンに取り込んだ追送は、同じターンの中で返信より前に並び、
/// 画面の送信中の表示（send id）と結び付く。
#[test]
fn a_follow_up_taken_into_a_running_claude_turn_stays_before_its_answer() {
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: "h-1".into(), agent: "claude".into(), cwd: Some("/tmp/hs-follow".into()),
        location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
        model: None, parent: None,
    };
    let item = |id: &str, kind: ItemKind, text: &str| AgentEvent::Item {
        turn_id: "claude-1".into(), item_id: id.into(), phase: ItemPhase::Completed,
        kind, text: text.into(), exit_code: None, outcome: None,
    };
    let send = "4f7c2d0e-5b8a-4c1e-9d2f-3a6b7c8d9e0f";
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "claude-1".into() }),
        ev(2, item("claude-1-user", ItemKind::UserMessage, "first")),
        ev(3, item("msg_a1", ItemKind::AgentMessage, "working")),
        ev(4, item(&format!("{}{send}", crate::agent::SEND_ITEM_PREFIX), ItemKind::UserMessage, "follow-up")),
        ev(5, item("msg_a2", ItemKind::AgentMessage, "answer")),
        ev(6, AgentEvent::TurnCompleted { turn_id: "claude-1".into(), outcome: crate::agent::TurnOutcome::Completed }),
    ];
    let session = session_from_events("h-1", Some(&meta), &events);
    assert_eq!(session.turns.len(), 1, "{:?}", session.turns);
    let texts: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
        TurnItem::UserMessage { text } => Some(format!("user:{text}")),
        TurnItem::AssistantMessage { text } => Some(format!("agent:{text}")),
        _ => None,
    }).collect();
    assert_eq!(texts, ["user:first", "agent:working", "user:follow-up", "agent:answer"]);
    assert!(session.turns[0].user_message_sends.values().any(|id| id == send));
}

#[test]
fn blocked_stop_hook_stays_between_claude_answers_in_the_same_turn() {
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: "h-1".into(), agent: "claude".into(), cwd: Some("/tmp/hs-stop-hook".into()),
        location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
        model: None, parent: None,
    };

    for hook_turn_id in ["", "claude-1"] {
        let item = |id: &str, kind: ItemKind, text: &str| AgentEvent::Item {
            turn_id: "claude-1".into(), item_id: id.into(), phase: ItemPhase::Completed,
            kind, text: text.into(), exit_code: None, outcome: None,
        };
        let hook = |turn_id: &str, phase, status, text: &str| AgentEvent::Item {
            turn_id: turn_id.into(), item_id: "claude-hook-1".into(), phase,
            kind: ItemKind::Hook {
                event: "Stop".into(), label: "Stop".into(), status,
                source: None, duration_ms: None,
            },
            text: text.into(), exit_code: Some(0), outcome: None,
        };
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "claude-1".into() }),
            ev(2, item("user-1", ItemKind::UserMessage, "依頼")),
            ev(3, item("answer-1", ItemKind::AgentMessage, "最初の返答")),
            ev(4, hook(hook_turn_id, ItemPhase::Started, crate::agent::HookStatus::Running, "")),
            ev(5, hook(hook_turn_id, ItemPhase::Completed, crate::agent::HookStatus::Blocked,
                r#"{"decision":"block","reason":"続けてください"}"#)),
            ev(6, item("answer-2", ItemKind::AgentMessage, "次の返答")),
            ev(7, AgentEvent::TurnCompleted {
                turn_id: "claude-1".into(), outcome: crate::agent::TurnOutcome::Completed,
            }),
        ];

        let session = session_from_events("h-1", Some(&meta), &events);
        assert_eq!(session.turns.len(), 1, "hook turn id: {hook_turn_id:?}");
        let turn = &session.turns[0];
        assert_eq!(turn.items.len(), 4, "hook turn id: {hook_turn_id:?}: {:?}", turn.items);
        assert!(matches!(&turn.items[1], TurnItem::AssistantMessage { text } if text == "最初の返答"));
        assert!(matches!(&turn.items[2], TurnItem::Hook(run)
            if run.status == crate::agent::HookStatus::Blocked
                && run.output == r#"{"decision":"block","reason":"続けてください"}"#));
        assert!(matches!(&turn.items[3], TurnItem::AssistantMessage { text } if text == "次の返答"));
    }
}

#[test]
fn blocked_stop_hook_separates_same_id_message_streams() {
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: "h-1".into(), agent: "agy".into(), cwd: Some("/tmp/hs-stop-hook".into()),
        location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
        model: None, parent: None,
    };
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "agy-1".into() }),
        ev(2, AgentEvent::Delta { turn_id: "agy-1".into(), item_id: "same-message".into(), stream: DeltaStream::Message, text: "最初".into() }),
        ev(3, AgentEvent::Item {
            turn_id: "agy-1".into(), item_id: "agy-stop-hook:step:2".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Hook { event: "Stop".into(), label: "Stop".into(), status: crate::agent::HookStatus::Blocked,
                source: None, duration_ms: None },
            text: "続けてください".into(), exit_code: None, outcome: None,
        }),
        ev(4, AgentEvent::Delta { turn_id: "agy-1".into(), item_id: "same-message".into(), stream: DeltaStream::Message, text: "次の回答".into() }),
        ev(5, AgentEvent::TurnCompleted { turn_id: "agy-1".into(), outcome: crate::agent::TurnOutcome::Completed }),
    ];
    let session = session_from_events("h-1", Some(&meta), &events);
    assert_eq!(session.turns.len(), 1);
    let items = &session.turns[0].items;
    assert_eq!(items.len(), 3, "{items:?}");
    assert!(matches!(&items[0], TurnItem::AssistantMessage { text } if text == "最初"));
    assert!(matches!(&items[1], TurnItem::Hook(run)
        if run.event == "Stop" && run.status == crate::agent::HookStatus::Blocked));
    assert!(matches!(&items[2], TurnItem::AssistantMessage { text } if text == "次の回答"));
}

#[test]
fn blocked_stop_hook_stays_between_answers_in_a_claude_notification_turn() {
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: "h-1".into(), agent: "claude".into(), cwd: Some("/tmp/hs-stop-hook".into()),
        location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
        model: None, parent: None,
    };
    let item = |turn_id: &str, id: &str, phase, kind, text: &str| AgentEvent::Item {
        turn_id: turn_id.into(), item_id: id.into(), phase, kind, text: text.into(),
        exit_code: None, outcome: None,
    };
    let hook = |turn_id: &str, id: &str, event: &str, phase, status, text: &str| AgentEvent::Item {
        turn_id: turn_id.into(), item_id: id.into(), phase,
        kind: ItemKind::Hook {
            event: event.into(), label: event.into(), status, source: None, duration_ms: None,
        },
        text: text.into(), exit_code: Some(0), outcome: None,
    };
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "claude-prev".into() }),
        ev(2, item("claude-prev", "user-prev", ItemPhase::Completed, ItemKind::UserMessage, "前の依頼")),
        ev(3, item("claude-prev", "answer-prev", ItemPhase::Completed, ItemKind::AgentMessage, "前の返答")),
        ev(4, AgentEvent::TurnCompleted {
            turn_id: "claude-prev".into(), outcome: crate::agent::TurnOutcome::Completed,
        }),
        ev(5, AgentEvent::Subagent {
            id: "child-1".into(), title: Some("作業".into()),
            status: crate::subagents::Status::Completed, summary: "完了".into(), started: false,
        }),
        ev(6, hook("", "prompt-hook-1", "UserPromptSubmit", ItemPhase::Started,
            crate::agent::HookStatus::Running, "")),
        ev(7, hook("", "prompt-hook-1", "UserPromptSubmit", ItemPhase::Completed,
            crate::agent::HookStatus::Succeeded, "")),
        ev(8, item("s-1", "command-1", ItemPhase::Completed, ItemKind::Command, "cargo test")),
        ev(9, item("s-1", "answer-a", ItemPhase::Completed, ItemKind::AgentMessage, "通知への返答 A")),
        ev(10, hook("", "stop-hook-1", "Stop", ItemPhase::Started,
            crate::agent::HookStatus::Running, "")),
        ev(11, hook("", "stop-hook-1", "Stop", ItemPhase::Completed,
            crate::agent::HookStatus::Blocked, r#"{"decision":"block","reason":"続けてください"}"#)),
        ev(12, item("s-1", "answer-b", ItemPhase::Completed, ItemKind::AgentMessage, "通知への返答 B")),
        ev(13, AgentEvent::TurnCompleted {
            turn_id: "550e8400-e29b-41d4-a716-446655440000".into(),
            outcome: crate::agent::TurnOutcome::Completed,
        }),
    ];

    let session = session_from_events("h-1", Some(&meta), &events);
    assert_eq!(session.turns.len(), 2, "{:?}", session.turns);
    let items = &session.turns[1].items;
    let answer_a = items.iter().position(|item| matches!(item,
        TurnItem::AssistantMessage { text } if text == "通知への返答 A"));
    let blocked_stop = items.iter().position(|item| matches!(item,
        TurnItem::Hook(run) if run.event == "Stop" && run.status == crate::agent::HookStatus::Blocked));
    let answer_b = items.iter().position(|item| matches!(item,
        TurnItem::AssistantMessage { text } if text == "通知への返答 B"));
    assert!(matches!((answer_a, blocked_stop, answer_b),
        (Some(a), Some(hook), Some(b)) if a < hook && hook < b), "{:?}", items);
}

#[test]
fn file_change_output_delta_preserves_the_file_change_item() {
    let file_change = |phase| AgentEvent::Item {
        turn_id: "t1".into(),
        item_id: "fc-1".into(),
        phase,
        kind: ItemKind::FileChange,
        text: "a.txt".into(),
        exit_code: None,
        outcome: None,
    };
    let events = [
        ev(1, file_change(ItemPhase::Started)),
        ev(2, AgentEvent::Delta {
            turn_id: "t1".into(),
            item_id: "fc-1".into(),
            stream: DeltaStream::CommandOutput,
            text: "applied".into(),
        }),
        ev(3, file_change(ItemPhase::Completed)),
    ];

    let session = session_from_events("h-1", None, &events);
    let turn = &session.turns[0];
    assert!(matches!(turn.items.as_slice(), [TurnItem::FileChange { path, .. }] if path == "a.txt"),
        "{:?}", turn.items);
    assert!(turn.tool_updates[&0].finished);
}
