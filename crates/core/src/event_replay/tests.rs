mod items;
mod providers;

use providers::ev;

#[test]
fn finish_provider_summary_restores_the_owned_id_after_native_lookup() {
    let home = tempfile::tempdir().unwrap();
    let thread_id = "h-provider-summary";
    let meta = ThreadMeta {
        side_session: false, account_profile: None, thread_id: thread_id.into(), agent: "codex".into(),
        cwd: None, location: None, title: None, native_session_id: Some("native-provider-summary".into()),
        model: None, parent: None,
    };
    save_meta(home.path(), &meta).unwrap();
    let mut summary = session_from_events(thread_id, Some(&meta), &[]);
    summary.id = SessionId(thread_id.into());
    finish_provider_summary(home.path(), thread_id, &mut summary);
    assert_eq!(summary.id.0, thread_id);
}

#[test]
fn resumed_claude_started_after_the_tail_keeps_its_open_turn_running() {
    let home = tempfile::tempdir().unwrap();
    let thread_id = "h-resumed-tail";
    let meta = ThreadMeta {
        side_session: false, account_profile: None, thread_id: thread_id.into(), agent: "claude".into(),
        cwd: None, location: None, title: Some("first prompt".into()), native_session_id: Some("native".into()),
        model: None, parent: None,
    };
    save_meta(home.path(), &meta).unwrap();
    for (seq, event) in [
        (1, AgentEvent::Started { native_session_id: "native".into(), model: String::new() }),
        (2, AgentEvent::TurnStarted { turn_id: "old".into() }),
        (3, AgentEvent::TurnCompleted { turn_id: "old".into(), outcome: TurnOutcome::Interrupted }),
        (4, AgentEvent::Started { native_session_id: "native".into(), model: String::new() }),
        (5, AgentEvent::TurnStarted { turn_id: "resumed".into() }),
    ] {
        append(home.path(), &ThreadEvent {
            thread_id: ThreadId(thread_id.into()), seq, at_ms: seq, event,
        }).unwrap();
    }
    assert_eq!(latest_started_after(home.path(), thread_id, 3), Some(4));
    let tail = [ev(5, AgentEvent::TurnStarted { turn_id: "resumed".into() })];
    let mut session = session_from_events(thread_id, Some(&meta), &tail);
    finish_status(|| Ok(Some((Default::default(), Some(3)))), &mut session, Some(4), None);
    assert_eq!(session.turns.last().unwrap().status, TurnStatus::Running);
}

fn empty_thread_events() -> Vec<AgentEvent> {
    vec![
        AgentEvent::Item {
            turn_id: "t".into(), item_id: "hook".into(), phase: ItemPhase::Completed,
            kind: ItemKind::Hook { event: "SessionStart".into(), label: "SessionStart".into(),
                status: crate::agent::HookStatus::Succeeded, source: None, duration_ms: None },
            text: String::new(), exit_code: None, outcome: None,
        },
        AgentEvent::Exited { code: Some(1) },
    ]
}

fn save_hide_test_thread(base: &Path, events: Vec<AgentEvent>) -> (String, crate::threads::ThreadKey) {
    let thread_id = "h-hide-empty";
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None, thread_id: thread_id.into(), agent: "codex".into(),
        cwd: None, location: None, title: None, native_session_id: Some("native-hide-empty".into()),
        model: None, parent: None,
    };
    save_meta(base, &meta).unwrap();
    for (index, event) in events.into_iter().enumerate() {
        append(base, &ThreadEvent {
            thread_id: ThreadId(thread_id.into()), seq: index as u64 + 1, at_ms: index as u64 + 1, event,
        }).unwrap();
    }
    let records = events::load(base, thread_id).unwrap();
    let session = session_from_events(thread_id, Some(&meta), &records);
    (thread_id.into(), crate::threads::ThreadKey::of(&session))
}

#[test]
fn next_turn_number_matches_replay_with_legacy_turns_and_rewinds() {
    let base = tempfile::tempdir().unwrap();
    let thread_id = "h-next-turn";
    save_meta(base.path(), &ThreadMeta {
        side_session: false, account_profile: None, thread_id: thread_id.into(), agent: "claude".into(),
        cwd: None, location: None, title: None, native_session_id: Some("native".into()),
        model: None, parent: None,
    }).unwrap();
    let records = [
        AgentEvent::Item {
            turn_id: "native".into(), item_id: "legacy-answer".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: "old reply".into(), exit_code: None, outcome: None,
        },
        AgentEvent::TurnCompleted { turn_id: "legacy-result".into(), outcome: TurnOutcome::Completed },
        AgentEvent::TurnStarted { turn_id: "new-turn".into() },
        AgentEvent::TurnStarted { turn_id: "new-turn".into() },
        AgentEvent::TurnReverted { before_turn_id: "new-turn".into(), native_session_id: Some("rewound".into()) },
    ];
    assert_eq!(next_turn_number(base.path(), thread_id), Ok(1));
    for (index, event) in records.into_iter().enumerate() {
        append(base.path(), &ThreadEvent {
            thread_id: ThreadId(thread_id.into()), seq: index as u64, at_ms: index as u64, event,
        }).unwrap();
        let session = replay_with_supervisor(base.path(), thread_id, None).unwrap();
        assert_eq!(next_turn_number(base.path(), thread_id), Ok(session.turns.len() as u32 + 1));
    }
    assert_eq!(next_turn_number(base.path(), thread_id), Ok(2));
}

#[test]
fn owned_resume_uses_latest_started_generation_but_keeps_max_seq() {
    let base = tempfile::tempdir().unwrap();
    let id = "h-owned-generation";
    save_meta(base.path(), &ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: id.into(),
        agent: "codex".into(),
        cwd: Some("/repo/app".into()),
        location: None,
        title: None,
        native_session_id: Some("native-meta".into()),
        model: Some("model-meta".into()),
        parent: None,
    }).unwrap();
    for (seq, event) in [
        (10, AgentEvent::Started { native_session_id: "native-old".into(), model: "model-old".into() }),
        (11, AgentEvent::Exited { code: Some(0) }),
        (12, AgentEvent::Title { title: "finished name".into() }),
        (2, AgentEvent::Started { native_session_id: "native-new".into(), model: "model-new".into() }),
        (3, AgentEvent::TurnStarted { turn_id: "new-turn".into() }),
        (4, AgentEvent::Exited { code: Some(0) }),
        (4, AgentEvent::Started { native_session_id: "native-latest".into(), model: "model-latest".into() }),
    ] {
        events::append(base.path(), &ThreadEvent {
            thread_id: ThreadId(id.into()), seq, at_ms: seq, event,
        }).unwrap();
    }

    let meta = load_meta(base.path(), id);
    let info = super::resume::scan_owned_resume_info(base.path(), id, meta.as_ref()).unwrap();
    assert_eq!(info.max_seq, 12);
    assert_eq!(info.native_id.as_deref(), Some("native-latest"));
    assert_eq!(info.model.as_deref(), Some("model-latest"));
}

#[test]
fn next_turn_number_propagates_journal_read_errors() {
    let base = tempfile::tempdir().unwrap();
    let thread_id = "h-next-turn-unreadable";
    assert_eq!(next_turn_number(base.path(), thread_id), Ok(1));

    let path = events::log_path(base.path(), thread_id).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, [0xff, b'\n']).unwrap();
    assert!(next_turn_number(base.path(), thread_id).is_err());
}

#[test]
fn completed_turn_saves_its_first_hint_and_deltas_skip_meta_reads() {
    let base = tempfile::tempdir().unwrap();
    let completed = ev(1, AgentEvent::TurnCompleted {
        turn_id: "turn".into(),
        outcome: TurnOutcome::Completed,
    });
    let hint = MetaHint {
        agent: "claude".into(),
        title: Some("launch marker".into()),
        native_session_id: Some("native".into()),
        ..Default::default()
    };
    persist(base.path(), &completed, Some(&hint)).unwrap();
    let meta = load_meta(base.path(), &completed.thread_id.0).unwrap();
    assert_eq!(meta.agent, hint.agent);
    assert_eq!(meta.title, hint.title);
    assert_eq!(meta.native_session_id, hint.native_session_id);

    let reads = META_READS.get();
    for seq in 2..=17 {
        let delta = ev(seq, AgentEvent::Delta {
            turn_id: "turn".into(),
            item_id: "text".into(),
            stream: DeltaStream::Message,
            text: "hello".into(),
        });
        persist(base.path(), &delta, Some(&hint)).unwrap();
    }
    assert_eq!(META_READS.get(), reads);
}

#[test]
fn turn_boundary_restores_removed_meta_without_delta_reads() {
    let base = tempfile::tempdir().unwrap();
    let hint = MetaHint { agent: "claude".into(), cwd: Some("/project".into()), ..Default::default() };
    let start = ev(1, AgentEvent::TurnStarted { turn_id: "turn".into() });
    touch_meta(base.path(), &start, Some(&hint)).unwrap();
    let path = meta_path(base.path(), &start.thread_id.0).unwrap();
    fs::remove_file(&path).unwrap();

    let reads = META_READS.get();
    let delta = ev(2, AgentEvent::Delta {
        turn_id: "turn".into(), item_id: "text".into(),
        stream: DeltaStream::Message, text: "hello".into(),
    });
    persist(base.path(), &delta, Some(&hint)).unwrap();
    assert_eq!(META_READS.get(), reads);
    assert!(!path.exists());

    let complete = ev(3, AgentEvent::TurnCompleted {
        turn_id: "turn".into(), outcome: TurnOutcome::Completed,
    });
    persist(base.path(), &complete, Some(&hint)).unwrap();
    let meta = load_meta(base.path(), &complete.thread_id.0).unwrap();
    assert_eq!(meta.agent, hint.agent);
    assert_eq!(meta.cwd, hint.cwd);
}

#[test]
fn changed_stream_hint_and_title_merge_with_disk_meta() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path();
    let hint = MetaHint { agent: "claude".into(), ..Default::default() };
    let started = ev(1, AgentEvent::Started { native_session_id: "native".into(), model: "model".into() });
    persist(path, &started, Some(&hint)).unwrap();
    let delta = ev(2, AgentEvent::Delta {
        turn_id: "turn".into(), item_id: "text".into(), stream: DeltaStream::Message, text: "hello".into(),
    });
    let stream_hint = MetaHint { cwd: Some("/stream".into()), ..hint };
    persist(path, &delta, Some(&stream_hint)).unwrap();
    let mut meta = load_meta(path, &delta.thread_id.0).unwrap();
    assert_eq!(meta.cwd, stream_hint.cwd);

    meta.cwd = Some("/saved".into());
    save_meta(path, &meta).unwrap();
    persist(path, &delta, Some(&stream_hint)).unwrap();
    meta.cwd.clone_from(&stream_hint.cwd);
    assert_eq!(load_meta(path, &delta.thread_id.0), Some(meta.clone()));

    meta.parent = Some("external-parent".into());
    let meta_path = meta_path(path, &delta.thread_id.0).unwrap();
    fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
    let titled = ev(3, AgentEvent::Title { title: "new title".into() });
    persist(path, &titled, Some(&stream_hint)).unwrap();
    meta.title = Some("new title".into());
    assert_eq!(load_meta(path, &delta.thread_id.0), Some(meta));
}

#[test]
fn a_failed_turn_can_create_meta_from_its_hint() {
    let base = tempfile::tempdir().unwrap();
    let event = ev(1, AgentEvent::TurnCompleted {
        turn_id: "failed".into(), outcome: TurnOutcome::Failed { message: "failed".into() },
    });
    let hint = MetaHint { agent: "claude".into(), title: Some("prompt".into()), ..Default::default() };
    persist(base.path(), &event, Some(&hint)).unwrap();
    let meta = load_meta(base.path(), &event.thread_id.0).unwrap();
    assert_eq!(meta.agent, "claude");
    assert_eq!(meta.title.as_deref(), Some("prompt"));
}

#[test]
fn hide_if_no_prompt_hides_hook_only_history() {
    let base = tempfile::tempdir().unwrap();
    let (thread, key) = save_hide_test_thread(base.path(), empty_thread_events());
    assert!(hide_if_no_prompt(base.path(), &thread));
    let store = crate::threads::MetaStore::load(base.path()).unwrap();
    assert!(crate::threads::is_deleted(store.threads.get(&key)));
}

#[test]
fn hide_if_no_prompt_keeps_user_message_history() {
    let base = tempfile::tempdir().unwrap();
    let mut events = empty_thread_events();
    events.insert(1, AgentEvent::Item {
        turn_id: "t".into(), item_id: "user".into(), phase: ItemPhase::Completed,
        kind: ItemKind::UserMessage, text: "hello".into(), exit_code: None, outcome: None,
    });
    let (thread, key) = save_hide_test_thread(base.path(), events);
    assert!(!hide_if_no_prompt(base.path(), &thread));
    let store = crate::threads::MetaStore::load(base.path()).unwrap();
    assert!(!crate::threads::is_deleted(store.threads.get(&key)));
}

#[test]
fn hide_if_no_prompt_keeps_thread_with_saved_draft() {
    let base = tempfile::tempdir().unwrap();
    let (thread, key) = save_hide_test_thread(base.path(), empty_thread_events());
    let dir = base.path().join(".hisyocode");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("drafts.json"), format!(r#"{{"thread:{}":{{"text":" draft "}}}}"#, key.0)).unwrap();
    assert!(!hide_if_no_prompt(base.path(), &thread));
    let store = crate::threads::MetaStore::load(base.path()).unwrap();
    assert!(!crate::threads::is_deleted(store.threads.get(&key)));
}

#[test]
fn hide_if_no_prompt_keeps_thread_with_queued_item() {
    let base = tempfile::tempdir().unwrap();
    let (thread, key) = save_hide_test_thread(base.path(), empty_thread_events());
    let mut queue = crate::queue::QueueStore::default();
    queue.enqueue(key.clone(), "queued", 1).unwrap();
    queue.save(base.path()).unwrap();
    assert!(!hide_if_no_prompt(base.path(), &thread));
    let store = crate::threads::MetaStore::load(base.path()).unwrap();
    assert!(!crate::threads::is_deleted(store.threads.get(&key)));
}

#[test]
fn auto_compacted_notices_appear_in_the_last_turn() {
    let events = [
        AgentEvent::TurnStarted { turn_id: "first".into() },
        AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
        AgentEvent::TurnStarted { turn_id: "second".into() },
        AgentEvent::AutoCompacted { pre_tokens: Some(367_572), post_tokens: Some(25_957) },
        AgentEvent::AutoCompacted { pre_tokens: None, post_tokens: Some(8_000) },
    ].into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect::<Vec<_>>();
    let session = session_from_events("h-1", None, &events);
    assert!(session.turns[0].items.iter().all(|item| !matches!(item, TurnItem::Notice { .. })));
    let notices: Vec<_> = session.turns[1].items.iter().filter_map(|item| match item {
        TurnItem::Notice { text } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert_eq!(notices, ["自動で圧縮しました（367.6k → 26.0kトークン）", "自動で圧縮しました"]);
}

#[test]
fn questions_answered_notices_appear_in_the_last_turn() {
    use crate::agent::QuestionAnswer;
    let events = [
        AgentEvent::TurnStarted { turn_id: "first".into() },
        AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
        AgentEvent::TurnStarted { turn_id: "second".into() },
        AgentEvent::QuestionsAnswered { answers: vec![QuestionAnswer {
            question: "誰に任せますか？".into(), answer: "Codex Astra で代行".into(),
        }] },
        AgentEvent::QuestionsAnswered { answers: vec![
            QuestionAnswer { question: "形式は？".into(), answer: "表".into() },
            QuestionAnswer { question: "項目は？".into(), answer: "概要, 結論".into() },
        ] },
    ].into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect::<Vec<_>>();
    let session = session_from_events("h-1", None, &events);
    assert!(session.turns[0].items.iter().all(|item| !matches!(item, TurnItem::Notice { .. })));
    let notices: Vec<_> = session.turns[1].items.iter().filter_map(|item| match item {
        TurnItem::Notice { text } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert_eq!(notices, [
        "質問に回答しました\n誰に任せますか？\n→ Codex Astra で代行",
        "質問に回答しました\n形式は？\n→ 表\n項目は？\n→ 概要, 結論",
    ]);
}

#[test]
fn cache_compaction_stays_running_until_its_turn_ends() {
    let hook = |phase, status| AgentEvent::Item {
        turn_id: "compact".into(), item_id: "hook".into(), phase,
        kind: ItemKind::Hook { event: "SessionStart".into(), label: "SessionStart:compact".into(), status, source: None, duration_ms: None },
        text: String::new(), exit_code: None, outcome: None,
    };
    let events = [
        AgentEvent::TurnStarted { turn_id: "before".into() },
        AgentEvent::TurnCompleted { turn_id: "before".into(), outcome: TurnOutcome::Completed },
        AgentEvent::CacheCompactionStarted,
        AgentEvent::Status { status: crate::agent::RunStatus::Running },
        hook(ItemPhase::Started, crate::agent::HookStatus::Running),
        hook(ItemPhase::Completed, crate::agent::HookStatus::Succeeded),
        AgentEvent::TurnStarted { turn_id: "compact".into() },
        AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: TurnOutcome::Completed },
    ].into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect::<Vec<_>>();
    let started = events[2].at_ms;
    for end in 3..events.len() {
        let session = session_from_events("h-1", None, &events[..end]);
        assert_eq!(session.compacting_since, Some(started), "after {end} events");
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert!(crate::session::tool_view::compaction_running(session.compacting_since, &session.turns[0], 0));
    }
    let done = session_from_events("h-1", None, &events);
    assert_eq!(done.compacting_since, None);
    assert!(!crate::session::tool_view::compaction_running(done.compacting_since, &done.turns[0], 0));

    let mut stopped = session_from_events("h-1", None, &events[..4]);
    finish_status(|| Ok(None), &mut stopped, None, None);
    assert_eq!(stopped.compacting_since, None);
    // Nothing is left for the process to settle, so the supervisor is not asked.
    finish_status(|| panic!("a settled thread asked the supervisor"), &mut stopped, None, None);
}

#[test]
fn native_compaction_runs_until_it_ends_or_its_turn_is_interrupted() {
    let since = |events: Vec<AgentEvent>| {
        let events: Vec<_> = events.into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect();
        (session_from_events("h-1", None, &events).compacting_since, events[1].at_ms)
    };
    let start = || vec![AgentEvent::TurnStarted { turn_id: "turn".into() }, AgentEvent::Compacting { active: true }];
    let then = |event| start().into_iter().chain([event]).collect::<Vec<_>>();

    let (running, started) = since(start());
    assert_eq!(running, Some(started));
    assert_eq!(since(then(AgentEvent::Status { status: crate::agent::RunStatus::Running })).0, Some(started));
    assert_eq!(since(then(AgentEvent::Compacting { active: false })).0, None);
    assert_eq!(since(then(AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Interrupted })).0, None);

    let before_send = [AgentEvent::CacheCompactionStarted, AgentEvent::Compacting { active: true }, AgentEvent::Compacting { active: false }];
    let events: Vec<_> = before_send.into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect();
    assert_eq!(session_from_events("h-1", None, &events).compacting_since, Some(events[0].at_ms));
}

#[test]
fn acp_output_uses_the_started_turn_and_unfinished_turns_expire() {
    let native = "ses_open";
    let turn_id = "turn-1";
    let mut events = vec![
        ev(1, AgentEvent::Started { native_session_id: native.into(), model: "m".into() }),
        ev(2, AgentEvent::TurnStarted { turn_id: turn_id.into() }),
        ev(3, AgentEvent::Delta {
            turn_id: native.into(), item_id: "message".into(),
            stream: DeltaStream::Message, text: "結果".into(),
        }),
    ];
    let mut open = session_from_events("h-1", None, &events);
    let last = events[2].at_ms;
    let deadline = last + crate::scan::RUNNING_MS as u64;
    assert_eq!(refresh_running(&mut open, deadline - 1), Some(Duration::from_millis(1)));
    assert_eq!(open.turns[0].status, TurnStatus::Running);
    assert_eq!(refresh_running(&mut open, deadline), None);
    assert_eq!(open.turns[0].status, TurnStatus::Interrupted);

    events.push(ev(4, AgentEvent::TurnCompleted {
        turn_id: turn_id.into(), outcome: TurnOutcome::Completed,
    }));
    events.push(ev(5, AgentEvent::Exited { code: Some(0) }));
    let completed = session_from_events("h-1", None, &events);
    assert_eq!(completed.turns.len(), 1);
    assert_eq!(completed.turns[0].status, TurnStatus::Completed);
    assert!(matches!(&completed.turns[0].items[..], [TurnItem::AssistantMessage { text }] if text == "結果"));
}

#[test]
fn process_exit_retains_partial_assistant_text_as_interrupted() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() }),
        ev(2, AgentEvent::Delta {
            turn_id: "t1".into(), item_id: "answer".into(),
            stream: DeltaStream::Message, text: "`".into(),
        }),
        ev(3, AgentEvent::Error { message: "process exited".into(), fatal: true }),
        ev(4, AgentEvent::Exited { code: Some(1) }),
    ];
    let session = session_from_events("h-1", None, &events);
    assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
    assert!(matches!(&session.turns[0].items[0], TurnItem::AssistantMessage { text } if text == "`"));
    let without_exit = session_from_events("h-1", None, &events[..3]);
    assert!(matches!(without_exit.turns[0].status, TurnStatus::Failed(_)));
}

#[test]
fn resumed_process_does_not_reopen_an_abandoned_approval() {
    let started = || AgentEvent::Started { native_session_id: "native".into(), model: "m".into() };
    let turn = || AgentEvent::TurnStarted { turn_id: "turn-1".into() };
    let session = session_from_events("h-1", None, &[
        ev(1, started()),
        ev(2, turn()),
        ev(3, AgentEvent::Approval { request: crate::agent::ApprovalRequest {
            id: "pending".into(),
            turn_id: "turn-1".into(),
            item_id: None,
            kind: AgentApprovalKind::Other { summary: "tool".into() },
            detail: None, reason: None, diff: None,
        }}),
        ev(4, started()),
        ev(5, turn()),
        ev(6, AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed }),
    ]);
    assert!(session.pending_approvals.is_empty());
    assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
    assert_eq!(session.turns[1].status, TurnStatus::Completed);
}

#[test]
fn dead_owned_thread_releases_approval_even_without_exit() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "turn".into() }),
        ev(2, AgentEvent::Approval {
            request: crate::agent::ApprovalRequest {
                id: "call".into(),
                turn_id: "turn".into(),
                item_id: None,
                kind: AgentApprovalKind::Other { summary: "確認".into() },
                detail: None, reason: None, diff: None,
            },
        }),
    ];
    let id = &events[0].thread_id.0;
    append(&base, &events[0]).unwrap();
    assert_eq!(replay(&base, id).unwrap().turns[0].status, TurnStatus::Interrupted);
    append(&base, &events[1]).unwrap();
    let live = session_from_events(id, None, &events);
    assert_eq!(live.turns[0].status, TurnStatus::WaitingApproval);
    assert_eq!(live.pending_approvals.len(), 1);

    let mut unavailable = live.clone();
    unavailable.compacting_since = Some(events[0].at_ms);
    let before = unavailable.clone();
    finish_status(|| Err(crate::agent::AgentError::SupervisorUnavailable {
        message: "応答なし".into(),
    }), &mut unavailable, None, None);
    assert_eq!(unavailable, before);

    let dead = replay(&base, id).unwrap();
    assert!(dead.pending_approvals.is_empty());
    assert_eq!(dead.turns[0].status, TurnStatus::Interrupted);
    let mut scanned = live;
    scanned.turns.push(scanned.turns[0].clone());
    let merged = merge_sessions(vec![scanned], vec![dead]).pop().unwrap();
    assert!(merged.pending_approvals.is_empty());
    assert_eq!(merged.turns.last().unwrap().status, TurnStatus::Interrupted);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn copied_windows_claude_log_recovers_title_and_merges_legacy_deltas_then_reverts() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().to_path_buf();
    let raw = include_str!("../../tests/fixtures/claude/windows-owned-stream.jsonl");
    let first: ThreadEvent = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    let AgentEvent::Started { native_session_id, .. } = &first.event else { panic!() };
    let id = &first.thread_id.0;
    fs::create_dir_all(events_dir(&home)).unwrap();
    fs::write(log_path(&home, id).unwrap(), raw).unwrap();
    save_meta(&home, &ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: id.clone(), agent: "claude".into(), cwd: Some("/tmp/hs-flow".into()),
        location: Some(Location::Native), title: None, native_session_id: Some(native_session_id.clone()),
        model: None, parent: None,
    }).unwrap();
    let native = home.join(".claude/projects/-tmp-hs-flow");
    fs::create_dir_all(&native).unwrap();
    fs::write(native.join(format!("{native_session_id}.jsonl")),
        include_str!("../../tests/fixtures/claude/windows-owned-user.jsonl")).unwrap();

    let session = replay(&home, id).unwrap();
    let mut history = History::new(&home, id);
    history.refresh().unwrap();
    let hits = history.search_archived(crate::search::Query::parse("ほかには何もしないで")).unwrap();
    assert_eq!(hits.iter().map(|hit| (hit.turn, hit.item)).collect::<Vec<_>>(), [(0, 0)]);
    history.set_window(0..0).unwrap();
    assert_eq!(history.snapshot(None).0, session);
    assert_eq!(session.title.as_deref(), Some("このフォルダで echo claude-ok > claude.txt を実行して。ほかには何もしないで。"));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    let assistant: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
        TurnItem::AssistantMessage { text } => Some(text.as_str()), _ => None,
    }).collect();
    assert_eq!(assistant, ["`/tmp/hs-flow` で `echo claude-ok > claude.txt` を実行しました。コマンドはエラーなく終了しています。ほかの操作はしていません。"]);
    let ids = turn_ids(&home, id);
    assert_eq!(ids.len(), 1);
    let new_id = "fbd1b362-8467-4cd7-8afb-93bd6d56555f";
    persist(&home, &ThreadEvent {
        thread_id: first.thread_id.clone(), seq: 35, at_ms: first.at_ms,
        event: AgentEvent::TurnReverted { before_turn_id: ids[0].clone(), native_session_id: Some(new_id.into()) },
    }, None).unwrap();
    let rewound = replay(&home, id).unwrap();
    assert!(history.refresh().unwrap());
    assert_eq!(history.snapshot(None).0, rewound);
    assert!(rewound.turns.is_empty());
    assert_eq!(rewound.id.0, new_id);
    assert!(turn_ids(&home, id).is_empty());
    fs::remove_dir_all(home).unwrap();
}

use super::*;
use crate::agent::{ApprovalDecision, ItemKind, ItemOutcome, ItemPhase, ThreadId};
use std::path::{Path, PathBuf};

#[test]
fn replays_attachment_and_each_changed_path_and_updates_the_same_subagent() {
    use crate::subagents::Status::{Completed, Running};
    use crate::session::thread_details::{artifacts, ArtifactSource};
    let files = AgentEvent::Item {
        turn_id: "one".into(), item_id: "patch".into(), phase: ItemPhase::Completed,
        kind: ItemKind::FileChange, text: "a.txt\nb.txt".into(), exit_code: None, outcome: None,
    };
    let subagent = |status, started: bool, summary: &str| AgentEvent::Subagent {
        id: "child".into(), title: started.then(|| "Inspect".to_owned()),
        status, summary: summary.into(), started,
    };
    let events = [
        ev(1, AgentEvent::Attachment { path: "/tmp/input.png".into() }),
        ev(2, AgentEvent::TurnStarted { turn_id: "one".into() }),
        ev(3, files),
        ev(4, subagent(Running, true, "Working")),
        ev(5, AgentEvent::TurnCompleted { turn_id: "one".into(), outcome: TurnOutcome::Completed }),
        ev(6, AgentEvent::TurnStarted { turn_id: "two".into() }),
        ev(7, subagent(Completed, false, "Review done")),
    ];
    let session = session_from_events("parent", None, &events);
    assert_eq!(artifacts(&session), BTreeMap::from([
        ("a.txt".into(), ArtifactSource::Change),
        ("b.txt".into(), ArtifactSource::Change),
        ("/tmp/input.png".into(), ArtifactSource::Attachment),
    ]));
    let reports: Vec<_> = crate::subagents::reports(&session).collect();
    assert_eq!(reports.len(), 1);
    let report = reports[0];
    assert_eq!((report.status, report.started_at, report.updated_at), (Completed, Some(1004), 1007));
    assert_eq!(report.title.as_deref(), Some("Inspect"));
    assert_eq!(report.summary, "Review done");
}

#[test]
fn replays_context_and_sums_completed_turn_usage() {
    let events = vec![
        ev(1, AgentEvent::TurnStarted { turn_id: "one".into() }),
        ev(2, AgentEvent::Usage { usage: TokenUsage { input: 100, cached_input: 10, cache_write: 2, output: 5, reasoning: 1 } }),
        ev(3, AgentEvent::TurnCompleted { turn_id: "one".into(), outcome: crate::agent::TurnOutcome::Completed }),
        ev(4, AgentEvent::TurnStarted { turn_id: "two".into() }),
        ev(5, AgentEvent::Usage { usage: TokenUsage { input: 200, cached_input: 20, cache_write: 4, output: 10, reasoning: 2 } }),
        ev(6, AgentEvent::ContextWindow { context: crate::session::ContextWindow { used: 800, max: Some(1000), auto_compact_threshold: None } }),
    ];
    let session = session_from_events("h-1", None, &events);
    assert_eq!(session.usage.input, 300);
    assert_eq!(session.usage.cached_input, 30);
    assert_eq!(session.usage.output, 15);
    assert_eq!(session.context, Some(crate::session::ContextWindow { used: 800, max: Some(1000), auto_compact_threshold: None }));
}

#[test]
fn compaction_replaces_stale_usage_and_keeps_a_same_time_provider_snapshot() {
    let report = |seq, used| {
        ev(seq, AgentEvent::ContextWindow {
            context: crate::session::ContextWindow {
                used, max: Some(1000), auto_compact_threshold: None,
            },
        })
    };
    let usage = report(1, 800);
    let same_time = ev(1, AgentEvent::ContextCompacted { context: None });
    let cleared = ev(2, AgentEvent::ContextCompacted { context: None });
    let fresh = report(3, 200);
    let scanned = session_from_events("h-1", None, &[usage.clone(), same_time]);
    assert_eq!(scanned.context.as_ref().map(|context| context.used), Some(800));
    let owned = session_from_events("h-1", None, &[usage.clone(), cleared.clone()]);
    assert!(merge_sessions(vec![scanned], vec![owned])[0].context.is_none());
    let updated = session_from_events("h-1", None, &[usage, cleared, fresh]);
    assert_eq!(updated.context.unwrap().used, 200);
}

#[test]
fn rebuilds_messages_tools_approvals_and_survives_restart() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: "h-1".into(),
        agent: "codex".into(),
        cwd: Some("/tmp/proj".into()),
        location: None,
        title: Some("作業".into()),
        native_session_id: Some("h-1".into()),
        model: Some("demo".into()),
        parent: None,
    };
    save_meta(&base, &meta).unwrap();
    append(
        &base,
        &ev(
            1,
            AgentEvent::Started {
                native_session_id: "h-1".into(),
                model: "demo".into(),
            },
        ),
    )
    .unwrap();
    append(&base, &ev(2, AgentEvent::TurnStarted { turn_id: "t1".into() })).unwrap();
    append(
        &base,
        &ev(
            3,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "u1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: "直して".into(),
                exit_code: None,
                outcome: None,
            },
        ),
    )
    .unwrap();
    append(
        &base,
        &ev(
            4,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "c1".into(),
                phase: ItemPhase::Started,
                kind: ItemKind::Command,
                text: "ls".into(),
                exit_code: None,
                outcome: None,
            },
        ),
    )
    .unwrap();
    append(
        &base,
        &ev(
            5,
            AgentEvent::Delta {
                turn_id: "t1".into(),
                item_id: "c1".into(),
                stream: DeltaStream::CommandOutput,
                text: "a.rs\n".into(),
            },
        ),
    )
    .unwrap();
    append(
        &base,
        &ev(
            6,
            AgentEvent::Approval {
                request: crate::agent::ApprovalRequest {
                    id: "ap-1".into(),
                    turn_id: "t1".into(),
                    item_id: None,
                    kind: AgentApprovalKind::Command {
                        command: "ls".into(),
                        cwd: "/tmp/proj".into(),
                    },
                    detail: Some("ls".into()), reason: None, diff: None,
                },
            },
        ),
    )
    .unwrap();
    append(
        &base,
        &ev(
            7,
            AgentEvent::ApprovalResolved {
                approval_id: "ap-1".into(),
                decision: None,
            },
        ),
    )
    .unwrap();
    append(
        &base,
        &ev(
            8,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "a1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: "終わった".into(),
                exit_code: None,
                outcome: None,
            },
        ),
    )
    .unwrap();
    append(
        &base,
        &ev(
            9,
            AgentEvent::TurnCompleted {
                turn_id: "t1".into(),
                outcome: TurnOutcome::Completed,
            },
        ),
    )
    .unwrap();

    let session = replay(&base, "h-1").unwrap();
    assert_eq!(session.agent, AgentKind::Codex);
    assert_eq!(session.title.as_deref(), Some("作業"));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    assert_eq!(session.turns.len(), 1);
    assert!(session.pending_approvals.is_empty());
    let items = &session.turns[0].items;
    assert!(matches!(&items[0], TurnItem::UserMessage { text } if text == "直して"));
    match &items[1] {
        TurnItem::Command { command, output, exit_code, .. } => {
            assert_eq!(command, "ls");
            assert_eq!(output.as_deref(), Some("a.rs\n"));
            assert_eq!(*exit_code, None);
        }
        other => panic!("{other:?}"),
    }
    assert!(items.iter().any(|item| matches!(item, TurnItem::OtherTool { name } if name.contains("承認"))));
    assert!(matches!(items.last(), Some(TurnItem::AssistantMessage { text }) if text == "終わった"));
    assert_eq!(list_sessions(&base).len(), 1);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn list_sessions_resolves_delegate_parent_thread_to_native_session() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    let parent = ThreadMeta { side_session: false, account_profile: None, thread_id: "h-parent".into(), agent: "codex".into(), cwd: None, location: None, title: None, native_session_id: Some("parent-native".into()), model: None, parent: None };
    let child = ThreadMeta { side_session: false, account_profile: None, thread_id: "h-child".into(), agent: "codex".into(), cwd: None, location: None, title: None, native_session_id: Some("child-native".into()), model: None, parent: Some("h-parent".into()) };
    save_meta(&base, &parent).unwrap(); save_meta(&base, &child).unwrap();
    append_item(&base, "h-parent", 1, AgentEvent::Started { native_session_id: "parent-native".into(), model: "m".into() });
    append_item(&base, "h-child", 1, AgentEvent::Started { native_session_id: "child-native".into(), model: "m".into() });
    let sessions = list_sessions(&base);
    let child_session = sessions.iter().find(|session| session.id.0 == "child-native").unwrap();
    assert_eq!(child_session.parent.as_ref().map(|id| id.0.as_str()), Some("parent-native"));
}

fn command_of(session: &Session) -> &TurnItem {
    session
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .find(|item| matches!(item, TurnItem::Command { .. }))
        .expect("command")
}

fn append_item(base: &Path, thread: &str, seq: u64, event: AgentEvent) {
    append(
        base,
        &ThreadEvent {
            thread_id: ThreadId(thread.into()),
            seq,
            at_ms: 1000 + seq,
            event,
        },
    )
    .unwrap();
}

fn started(base: &Path, thread: &str) {
    append_item(
        base,
        thread,
        1,
        AgentEvent::Started {
            native_session_id: thread.into(),
            model: "m".into(),
        },
    );
    append_item(base, thread, 2, AgentEvent::TurnStarted { turn_id: "t1".into() });
}

fn command_item(
    phase: ItemPhase,
    exit_code: Option<i32>,
    outcome: Option<ItemOutcome>,
) -> AgentEvent {
    AgentEvent::Item {
        turn_id: "t1".into(),
        item_id: "c1".into(),
        phase,
        kind: ItemKind::Command,
        text: "ls".into(),
        exit_code,
        outcome,
    }
}

#[test]
fn old_completed_command_is_unknown_not_exit_zero() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    // 古い履歴と同じ形（終了コードも outcome も無い）をそのまま読む。
    let raw = r#"{"threadId":"h-old","seq":1,"atMs":1001,"event":{"type":"started","native_session_id":"h-old","model":"m"}}
{"threadId":"h-old","seq":2,"atMs":1002,"event":{"type":"turn_started","turn_id":"t1"}}
{"threadId":"h-old","seq":3,"atMs":1003,"event":{"type":"item","turn_id":"t1","item_id":"c1","phase":"completed","kind":{"type":"command"},"text":"ls"}}
"#;
    let path = log_path(&base, "h-old").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, raw).unwrap();
    let session = replay(&base, "h-old").unwrap();
    match command_of(&session) {
        TurnItem::Command { command, exit_code, end, .. } => {
            assert_eq!(command, "ls");
            assert_eq!(*exit_code, None);
            assert_eq!(*end, CommandEnd::Finished);
            let view = crate::session::tool_view::command_view(command, *exit_code, &None, *end, false);
            assert!(!view.live);
            assert!(!view.summary.contains("exit 0"), "{}", view.summary);
        }
        other => panic!("{other:?}"),
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn new_command_events_keep_exit_code_rejection_and_failure() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    started(&base, "h-ok");
    append_item(&base, "h-ok", 3, command_item(ItemPhase::Completed, Some(0), None));
    match command_of(&replay(&base, "h-ok").unwrap()) {
        TurnItem::Command { exit_code, end, .. } => {
            assert_eq!(*exit_code, Some(0));
            assert_eq!(*end, CommandEnd::Finished);
            let view = crate::session::tool_view::command_view("ls", *exit_code, &None, *end, false);
            assert!(view.summary.contains("exit 0"));
        }
        other => panic!("{other:?}"),
    }

    started(&base, "h-fail");
    append_item(
        &base,
        "h-fail",
        3,
        command_item(ItemPhase::Completed, Some(1), Some(ItemOutcome::Failed)),
    );
    match command_of(&replay(&base, "h-fail").unwrap()) {
        TurnItem::Command { exit_code, end, .. } => {
            assert_eq!(*exit_code, Some(1));
            assert_eq!(*end, CommandEnd::Failed);
            let view = crate::session::tool_view::command_view("ls", *exit_code, &None, *end, false);
            assert!(view.summary.contains("失敗 (1)"), "{}", view.summary);
        }
        other => panic!("{other:?}"),
    }

    started(&base, "h-deny");
    append_item(&base, "h-deny", 3, command_item(ItemPhase::Started, None, None));
    append_item(
        &base,
        "h-deny",
        4,
        AgentEvent::Approval {
            request: crate::agent::ApprovalRequest {
                id: "ap-1".into(),
                turn_id: "t1".into(),
                item_id: Some("c1".into()),
                kind: AgentApprovalKind::Command {
                    command: "ls".into(),
                    cwd: "/tmp/x".into(),
                },
                detail: None, reason: None, diff: None,
            },
        },
    );
    append_item(
        &base,
        "h-deny",
        5,
        AgentEvent::ApprovalResolved {
            approval_id: "ap-1".into(),
            decision: Some(ApprovalDecision::Decline),
        },
    );
    append_item(&base, "h-deny", 6, command_item(ItemPhase::Completed, None, None));
    match command_of(&replay(&base, "h-deny").unwrap()) {
        TurnItem::Command { exit_code, end, .. } => {
            assert_eq!(*exit_code, None);
            assert_eq!(*end, CommandEnd::Rejected);
            let view = crate::session::tool_view::command_view("ls", *exit_code, &None, *end, false);
            assert!(view.summary.contains("拒否"));
            assert!(!view.summary.contains("exit 0"));
        }
        other => panic!("{other:?}"),
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn new_item_event_omits_absent_fields_and_old_json_still_reads() {
    let event = command_item(ItemPhase::Started, None, None);
    let json = serde_json::to_value(&event).unwrap();
    assert!(json.get("exit_code").is_none(), "{json}");
    assert!(json.get("outcome").is_none(), "{json}");
    let with = command_item(ItemPhase::Completed, Some(1), Some(ItemOutcome::Failed));
    let json = serde_json::to_value(&with).unwrap();
    assert_eq!(json.get("exit_code").and_then(|v| v.as_i64()), Some(1));
    assert_eq!(json.get("outcome").and_then(|v| v.as_str()), Some("failed"));
    let old: AgentEvent = serde_json::from_str(
        r#"{"type":"item","turn_id":"t","item_id":"c","phase":"completed","kind":{"type":"command"},"text":"ls"}"#,
    )
    .unwrap();
    let AgentEvent::Item { exit_code, outcome, text, .. } = old else {
        panic!("not item");
    };
    assert_eq!(text, "ls");
    assert_eq!(exit_code, None);
    assert_eq!(outcome, None);
}

#[test]
fn merge_prefers_owned_turns() {
    let scanned = vec![Session {
        id: SessionId("h-1".into()),
        agent: AgentKind::Codex,
        title: Some("作業".into()),
        title_from_provider: false,
        cwd: None,
        location: None,
        git: None,
        parent: None,
        model: ModelSelection {
            model: None,
            effort: None,
            service_tier: None,
            provider: None,
        },
        turns: Vec::new(),
        pending_approvals: Vec::new(),
        usage: TokenUsage {
            input: 0,
            cached_input: 0,
            cache_write: 0,
            output: 0,
            reasoning: 0,
        },
        context: None,
        goal: None,
        context_updated_at: None,
        compacting_since: None,
        started_at: None,
        updated_at: None,
    }];
    let mut owned = scanned[0].clone();
    owned.turns.push(Turn {
        index: 0,
        status: TurnStatus::Completed,
        started_at: None,
        completed_at: None,
        items: vec![TurnItem::UserMessage { text: "hi".into() }],
        usage: None,
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    });
    let merged = merge_sessions(scanned, vec![owned]);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].turns[0].items.len(), 1);
}

#[test]
fn truncate_before_drops_later_turns() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    append(&base, &ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() })).unwrap();
    append(
        &base,
        &ev(
            2,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "u1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: "one".into(),
                exit_code: None,
                outcome: None,
            },
        ),
    )
    .unwrap();
    append(&base, &ev(3, AgentEvent::TurnStarted { turn_id: "t2".into() })).unwrap();
    append(
        &base,
        &ev(
            4,
            AgentEvent::Item {
                turn_id: "t2".into(),
                item_id: "u2".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: "two".into(),
                exit_code: None,
                outcome: None,
            },
        ),
    )
    .unwrap();
    assert_eq!(turn_ids(&base, "h-1"), vec!["t1".to_string(), "t2".to_string()]);
    let dropped = truncate_before(&base, "h-1", "t2").unwrap();
    assert_eq!(dropped, 2);
    let session = replay(&base, "h-1").unwrap();
    assert_eq!(session.turns.len(), 1);
    assert!(matches!(
        &session.turns[0].items[0],
        TurnItem::UserMessage { text } if text == "one"
    ));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn approval_resolved_keeps_waiting_while_another_pending_and_plan_parses() {
    let req = |id: &str| crate::agent::ApprovalRequest {
        id: id.into(),
        turn_id: "t1".into(),
        item_id: None,
        kind: AgentApprovalKind::Command {
            command: "echo hi".into(),
            cwd: ".".into(),
        },
        detail: None, reason: None, diff: None,
    };
    let events = vec![
        ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() }),
        ev(2, AgentEvent::Approval { request: req("a1") }),
        ev(3, AgentEvent::Approval { request: req("a2") }),
        ev(
            4,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "plan-1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::Plan,
                text: "[completed] step one\n- [ ] step two".into(),
                exit_code: None,
                outcome: None,
            },
        ),
        ev(
            5,
            AgentEvent::ApprovalResolved {
                approval_id: "a1".into(),
                decision: Some(ApprovalDecision::Accept),
            },
        ),
        ev(
            6,
            AgentEvent::ApprovalResolved {
                approval_id: "a2".into(),
                decision: Some(ApprovalDecision::Accept),
            },
        ),
    ];

    let mid = session_from_events("h-1", None, &events[..5]);
    assert_eq!(mid.turns[0].status, TurnStatus::WaitingApproval);
    assert_eq!(mid.pending_approvals.len(), 1);

    let done = session_from_events("h-1", None, &events);
    assert_eq!(done.turns[0].status, TurnStatus::Running);
    assert!(done.pending_approvals.is_empty());

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &events {
        append(&base, event).unwrap();
    }
    let replayed = replay(&base, "h-1").unwrap();
    assert!(replayed.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::Plan { steps }
            if steps.len() == 2
                && steps[0].status == crate::session::PlanStepStatus::Completed
                && steps[1].status == crate::session::PlanStepStatus::Pending
    )));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn attachment_before_next_turn_starts_belongs_to_the_new_turn() {
    let events = [
        ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() }),
        ev(
            2,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "u1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: "最初の質問".into(),
                exit_code: None,
                outcome: None,
            },
        ),
        ev(
            3,
            AgentEvent::TurnCompleted {
                turn_id: "t1".into(),
                outcome: TurnOutcome::Completed,
            },
        ),
        ev(
            4,
            AgentEvent::Started {
                native_session_id: "native".into(),
                model: "m".into(),
            },
        ),
        ev(
            5,
            AgentEvent::Attachment {
                path: "/tmp/next.png".into(),
            },
        ),
        ev(6, AgentEvent::TurnStarted { turn_id: "t2".into() }),
        ev(
            7,
            AgentEvent::Item {
                turn_id: "t2".into(),
                item_id: "u2".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: "見て".into(),
                exit_code: None,
                outcome: None,
            },
        ),
        ev(
            8,
            AgentEvent::Attachment {
                path: "/tmp/steer.png".into(),
            },
        ),
        ev(9, AgentEvent::TurnStarted { turn_id: "t3".into() }),
        ev(10, AgentEvent::TurnCompleted { turn_id: "t3".into(), outcome: TurnOutcome::Completed }),
        ev(11, AgentEvent::TurnStarted { turn_id: "t4".into() }),
        ev(12, AgentEvent::TurnCompleted { turn_id: "t4".into(), outcome: TurnOutcome::Completed }),
        ev(13, AgentEvent::TurnStarted { turn_id: "t5".into() }),
        ev(14, AgentEvent::TurnCompleted { turn_id: "t5".into(), outcome: TurnOutcome::Completed }),
        ev(15, AgentEvent::TurnStarted { turn_id: "t6".into() }),
        ev(16, AgentEvent::TurnCompleted { turn_id: "t6".into(), outcome: TurnOutcome::Completed }),
    ];

    let session = session_from_events("h-att", None, &events);
    assert_eq!(session.turns.len(), 6);
    assert!(!session.turns[0]
        .items
        .iter()
        .any(|item| matches!(item, TurnItem::Attachment { .. })));
    assert!(matches!(
        session.turns[1].items.as_slice(),
        [
            TurnItem::Attachment { path: first },
            TurnItem::UserMessage { text },
            TurnItem::Attachment { path: second },
        ] if first == Path::new("/tmp/next.png")
            && text == "見て"
            && second == Path::new("/tmp/steer.png")
    ));

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    for event in &events { append(&base, event).unwrap(); }
    let mut history = History::new(&base, "h-1");
    history.refresh().unwrap();
    assert_eq!(history.snapshot(None).0.turns.len(), 6);
    assert!(history.snapshot(None).0.turns[1].items.is_empty());
    history.set_window(1..2).unwrap();
    let restored = history.snapshot(None).0;
    assert_eq!(restored.turns[1].items, session.turns[1].items);
    assert_eq!(restored.turns[1].item_times, session.turns[1].item_times);
}

#[test]
fn owned_start_params_matches_full_replay_across_deltas_started_reverts_and_corrupt_lines() {
    let base = tempfile::tempdir().unwrap();
    let thread_id = "h-owned-fast";
    save_meta(base.path(), &ThreadMeta {
        side_session: false,
        account_profile: Some("work".into()),
        thread_id: thread_id.into(),
        agent: "agy".into(),
        cwd: Some("/repo/app".into()),
        location: None,
        title: Some("高速再開".into()),
        native_session_id: Some("native-initial".into()),
        model: Some("model-meta".into()),
        parent: None,
    }).unwrap();
    let mut seq = 1u64;
    let mut push = |event| {
        append(base.path(), &ThreadEvent {
            thread_id: ThreadId(thread_id.into()),
            seq,
            at_ms: seq * 10,
            event,
        }).unwrap();
        seq += 1;
    };
    push(AgentEvent::Started { native_session_id: "native-1".into(), model: "model-1".into() });
    push(AgentEvent::TurnStarted { turn_id: "t1".into() });
    for i in 0..50 {
        push(AgentEvent::Delta {
            turn_id: "t1".into(),
            item_id: "msg".into(),
            stream: DeltaStream::Message,
            text: format!("chunk-{i} with \"started\" and \"seq\":999999 inside text"),
        });
    }
    push(AgentEvent::TurnReverted { before_turn_id: "t1".into(), native_session_id: Some("native-rev".into()) });
    push(AgentEvent::Started { native_session_id: "".into(), model: "model-2".into() });
    push(AgentEvent::Usage { usage: TokenUsage { input: 100, ..Default::default() } });

    let path = events::log_path(base.path(), thread_id).unwrap();
    let mut raw = std::fs::read_to_string(&path).unwrap();
    raw.push_str("{corrupt json line \"seq\": 99999999\n");
    // Write a line with different field ordering and whitespace for fallback parsing.
    raw.push_str(&format!(
        "  {{ \"event\": {{\"type\":\"title\",\"title\":\"hi\"}}, \"seq\" : {seq}, \"atMs\": 1, \"threadId\": \"{thread_id}\" }}\n"
    ));
    std::fs::write(&path, raw).unwrap();

    let history = events::load(base.path(), thread_id).unwrap();
    let meta = load_meta(base.path(), thread_id);
    let replayed = session_from_events(thread_id, meta.as_ref(), &history);
    let mut session_hint = replayed.clone();
    session_hint.id = SessionId(thread_id.into());
    let expected_seq = history.iter().map(|event| event.seq).max().unwrap_or(0);

    let (params, got_seq) = owned_start_params(
        base.path(),
        &ThreadId(thread_id.into()),
        &session_hint,
        crate::session::PermissionMode::Auto,
        &crate::agent::TurnOptions::default(),
        true,
    ).unwrap();
    assert_eq!(got_seq, expected_seq);
    assert_eq!(params.resume_native_id.as_deref(), Some("native-rev"));
    assert_eq!(params.model.as_deref(), Some("model-2"));
    assert_eq!(params.cwd, PathBuf::from("/repo/app"));
    assert_eq!(params.account_profile.as_deref(), Some("work"));
}

#[test]
fn owned_resume_reads_valid_tail_and_backtracks_for_missing_metadata_or_unordered_sequences() {
    let base = tempfile::tempdir().unwrap();
    let thread_id = "h-owned-resume-tail";
    let path = events::log_path(base.path(), thread_id).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut raw = vec![0xff; 32 * 1024];
    raw.push(b'\n');
    for (seq, event) in [
        (1, AgentEvent::Started { native_session_id: "native-latest".into(), model: "model-latest".into() }),
        (2, AgentEvent::TurnReverted { before_turn_id: "t".into(), native_session_id: Some("native-reverted".into()) }),
    ] {
        raw.extend(serde_json::to_vec(&ThreadEvent {
            thread_id: ThreadId(thread_id.into()), seq, at_ms: seq, event,
        }).unwrap());
        raw.push(b'\n');
    }
    std::fs::write(&path, raw).unwrap();
    let stale_meta = ThreadMeta {
        side_session: false, account_profile: None, thread_id: thread_id.into(), agent: "agy".into(),
        cwd: None, location: None, title: None, native_session_id: Some("native-stale".into()),
        model: Some("model-stale".into()), parent: None,
    };
    let info = super::resume::scan_owned_resume_info(base.path(), thread_id, Some(&stale_meta)).unwrap();
    assert_eq!(info.max_seq, 2);
    assert_eq!(info.native_id.as_deref(), Some("native-reverted"));
    assert_eq!(info.model.as_deref(), Some("model-latest"));

    let long_id = "h-owned-resume-backtrack";
    let mut long = vec![ThreadEvent {
        thread_id: ThreadId(long_id.into()), seq: 1, at_ms: 1,
        event: AgentEvent::Started { native_session_id: "native-old".into(), model: "model-old".into() },
    }];
    long.extend((2..400).map(|seq| ThreadEvent {
        thread_id: ThreadId(long_id.into()), seq, at_ms: seq,
        event: AgentEvent::Title { title: "a sufficiently long title to push the start outside the tail window".into() },
    }));
    let long_path = events::log_path(base.path(), long_id).unwrap();
    let bytes = long.iter().flat_map(|event| {
        let mut line = serde_json::to_vec(event).unwrap();
        line.push(b'\n');
        line
    }).collect::<Vec<_>>();
    std::fs::write(long_path, bytes).unwrap();
    let info = super::resume::scan_owned_resume_info(base.path(), long_id, None).unwrap();
    assert_eq!(info.max_seq, 399);
    assert_eq!(info.native_id.as_deref(), Some("native-old"));
    assert_eq!(info.model.as_deref(), Some("model-old"));

    let current_meta = ThreadMeta {
        side_session: false, account_profile: None, thread_id: long_id.into(), agent: "agy".into(),
        cwd: None, location: None, title: None, native_session_id: Some("native-current".into()),
        model: Some("model-current".into()), parent: None,
    };
    let info = super::resume::scan_owned_resume_info(base.path(), long_id, Some(&current_meta)).unwrap();
    assert_eq!(info.max_seq, 399);
    assert_eq!(info.native_id, None);
    assert_eq!(info.model, None);

    let large_id = "h-owned-resume-large-tail";
    for seq in 1..31 {
        append(base.path(), &ThreadEvent {
            thread_id: ThreadId(large_id.into()), seq, at_ms: seq,
            event: AgentEvent::Title { title: "older row".into() },
        }).unwrap();
    }
    for (seq, title) in [
        (100, "first row with highest sequence"),
        (98, "long row between the inversions"),
        (99, "latest physical row"),
    ] {
        append(base.path(), &ThreadEvent {
            thread_id: ThreadId(large_id.into()), seq, at_ms: seq,
            event: AgentEvent::Title { title: format!("{title} {}", "x".repeat(17 * 1024)) },
        }).unwrap();
    }
    let large_path = events::log_path(base.path(), large_id).unwrap();
    let mut raw = std::fs::read(&large_path).unwrap();
    raw.extend(vec![0xff; 20 * 1024]);
    raw.push(b'\n');
    std::fs::write(large_path, raw).unwrap();
    let large_meta = ThreadMeta {
        side_session: false, account_profile: None, thread_id: large_id.into(), agent: "agy".into(),
        cwd: None, location: None, title: None, native_session_id: Some("native-current".into()),
        model: Some("model-current".into()), parent: None,
    };
    let info = super::resume::scan_owned_resume_info(base.path(), large_id, Some(&large_meta)).unwrap();
    assert_eq!(info.max_seq, 100);

    let unordered_id = "h-owned-resume-unordered";
    for (seq, event) in [
        (1, AgentEvent::Started { native_session_id: "native-first".into(), model: "model-first".into() }),
        (9, AgentEvent::Title { title: "higher sequence".into() }),
        (4, AgentEvent::Started { native_session_id: "native-by-seq".into(), model: "model-by-seq".into() }),
        (4, AgentEvent::Started { native_session_id: "native-later-tie".into(), model: "model-later-tie".into() }),
    ] {
        append(base.path(), &ThreadEvent {
            thread_id: ThreadId(unordered_id.into()), seq, at_ms: seq,
            event,
        }).unwrap();
    }
    let info = super::resume::scan_owned_resume_info(base.path(), unordered_id, None).unwrap();
    assert_eq!(info.max_seq, 9);
    assert_eq!(info.native_id.as_deref(), Some("native-later-tie"));
    assert_eq!(info.model.as_deref(), Some("model-later-tie"));
}

#[test]
fn next_turn_number_matches_replay_with_deltas_cache_compaction_and_legacy_delta_first() {
    let base = tempfile::tempdir().unwrap();
    let thread_id = "h-next-turn-fast";
    save_meta(base.path(), &ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: thread_id.into(),
        agent: "claude".into(),
        cwd: None,
        location: None,
        title: None,
        native_session_id: Some("native-id".into()),
        model: None,
        parent: None,
    }).unwrap();
    let events = [
        AgentEvent::Delta {
            turn_id: "native-id".into(),
            item_id: "11111111-1111-1111-1111-111111111111".into(),
            stream: DeltaStream::Message,
            text: "legacy delta starts turn".into(),
        },
        AgentEvent::Delta {
            turn_id: "native-id".into(),
            item_id: "11111111-1111-1111-1111-111111111111".into(),
            stream: DeltaStream::Message,
            text: " second chunk".into(),
        },
        AgentEvent::TurnCompleted { turn_id: "legacy-done".into(), outcome: TurnOutcome::Completed },
        AgentEvent::CacheCompactionStarted,
        AgentEvent::Item {
            turn_id: "compact".into(),
            item_id: "u-compact".into(),
            phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: "/compact".into(),
            exit_code: None,
            outcome: None,
        },
        AgentEvent::Status { status: crate::agent::RunStatus::Idle },
        AgentEvent::TurnStarted { turn_id: "t2".into() },
        AgentEvent::Delta {
            turn_id: "t2".into(),
            item_id: "msg_1".into(),
            stream: DeltaStream::Message,
            text: "a".into(),
        },
        AgentEvent::Delta {
            turn_id: "t2".into(),
            item_id: "msg_1".into(),
            stream: DeltaStream::Message,
            text: "b".into(),
        },
        AgentEvent::Usage { usage: TokenUsage { input: 50, ..Default::default() } },
        AgentEvent::Approval {
            request: crate::agent::ApprovalRequest {
                id: "ap1".into(),
                turn_id: "t2".into(),
                item_id: None,
                kind: crate::agent::ApprovalKind::Other { summary: "ok".into() },
                detail: None,
                reason: None,
                diff: None,
            },
        },
        AgentEvent::ApprovalResolved { approval_id: "ap1".into(), decision: Some(ApprovalDecision::Accept) },
        AgentEvent::TurnStarted { turn_id: "t3".into() },
        AgentEvent::TurnReverted { before_turn_id: "t3".into(), native_session_id: None },
    ];
    for (index, event) in events.into_iter().enumerate() {
        append(base.path(), &ThreadEvent {
            thread_id: ThreadId(thread_id.into()),
            seq: index as u64 + 1,
            at_ms: index as u64 + 1,
            event,
        }).unwrap();
        let expected = replay_with_supervisor(base.path(), thread_id, None).unwrap().turns.len() as u32 + 1;
        assert_eq!(next_turn_number(base.path(), thread_id), Ok(expected));
    }
}
