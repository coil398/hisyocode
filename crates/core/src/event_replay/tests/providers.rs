use super::*;

#[test]
fn replay_keeps_a_finished_process_before_a_restarted_process_with_seq_rollback() {
    let base = tempfile::tempdir().unwrap();
    let id = "h-seq-rollback";
    let mut old_start = ev(
        4,
        AgentEvent::TurnStarted {
            turn_id: "old-turn".into(),
        },
    );
    old_start.thread_id = ThreadId(id.into());
    events::append(base.path(), &old_start).unwrap();
    let mut history = History::new(base.path(), id);
    history.refresh().unwrap();
    assert_eq!(history.summary_raw().0.turns.len(), 1);

    for mut record in [
        ev(
            5,
            AgentEvent::TurnCompleted {
                turn_id: "old-turn".into(),
                outcome: TurnOutcome::Completed,
            },
        ),
        ev(6, AgentEvent::Exited { code: Some(0) }),
        ev(7, AgentEvent::Title { title: "finished name".into() }),
        ev(
            2,
            AgentEvent::Started {
                native_session_id: "native-new".into(),
                model: "gpt-new".into(),
            },
        ),
        ev(
            3,
            AgentEvent::TurnStarted {
                turn_id: "new-turn".into(),
            },
        ),
        ev(
            4,
            AgentEvent::Usage {
                usage: crate::session::TokenUsage {
                    input: 8,
                    ..Default::default()
                },
            },
        ),
    ] {
        record.thread_id = ThreadId(id.into());
        events::append(base.path(), &record).unwrap();
    }
    history.refresh().unwrap();

    let records = events::load(base.path(), id).unwrap();
    let replayed = session_from_events(id, None, &records);
    assert_eq!(replayed.turns.len(), 2);
    assert_eq!(replayed.turns[0].status, TurnStatus::Completed);
    assert_eq!(replayed.turns[1].status, TurnStatus::Running);
    assert_eq!(replayed.model.model.as_deref(), Some("gpt-new"));
    assert_eq!(replayed.turns[1].usage.as_ref().unwrap().input, 8);

    let warmed = history.snapshot_raw().0;
    assert_eq!(warmed.turns.len(), 2);
    assert_eq!(warmed.turns[0].status, TurnStatus::Completed);
    assert_eq!(warmed.turns[1].status, TurnStatus::Running);
    assert_eq!(warmed.turns[1].usage.as_ref().unwrap().input, 8);
}

#[test]
fn initial_summary_keeps_rollback_turn_running_only_while_writer_lease_is_held() {
    let base = tempfile::tempdir().unwrap();
    let id = "h-large-seq-rollback";
    let mut records = vec![ev(1, AgentEvent::Started {
        native_session_id: "native-old".into(), model: "old-model".into(),
    }), ev(2, AgentEvent::TurnStarted { turn_id: "old-turn".into() })];
    for seq in 3..39 {
        records.push(ev(seq, AgentEvent::Item {
            turn_id: "old-turn".into(), item_id: format!("large-{seq}"),
            phase: ItemPhase::Completed, kind: ItemKind::Reasoning,
            text: "x".repeat(crate::agent::ITEM_TEXT_MAX_BYTES), exit_code: None, outcome: None,
        }));
    }
    records.extend([
        ev(39, AgentEvent::TurnCompleted {
            turn_id: "old-turn".into(), outcome: TurnOutcome::Completed,
        }),
        ev(40, AgentEvent::Exited { code: Some(0) }),
        ev(41, AgentEvent::Title { title: "old title".into() }),
        ev(2, AgentEvent::Started {
            native_session_id: "native-new".into(), model: "new-model".into(),
        }),
        ev(3, AgentEvent::TurnStarted { turn_id: "new-turn".into() }),
    ]);
    let hint = MetaHint {
        agent: "codex".into(), location: Some(Location::Wsl { distro: "Ubuntu".into() }),
        ..Default::default()
    };
    for mut record in records {
        record.thread_id = ThreadId(id.into());
        persist(base.path(), &record, Some(&hint)).unwrap();
    }
    let path = events::log_path(base.path(), id).unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > 512 * 1024);

    let mut initial = History::initial_summary(base.path(), id).unwrap().unwrap();
    assert_eq!(initial.summary.agent, AgentKind::Codex);
    assert_eq!(initial.summary.id.0, "native-new");
    assert_eq!(initial.summary.model.model.as_deref(), Some("new-model"));
    assert_eq!(initial.summary.turns.last().unwrap().started_at, Some(1003));
    assert_eq!(initial.summary.turns.last().unwrap().status, TurnStatus::Running);

    let lease_path = path.with_extension("lease");
    let lease = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(lease_path).unwrap();
    lease.try_lock().unwrap();
    crate::event_replay::finish_initial_summary(
        base.path(), id, None, &mut initial.summary, initial.process_started_seq,
    );
    assert_eq!(initial.summary.turns.last().unwrap().status, TurnStatus::Running);
    drop(lease);

    crate::event_replay::finish_initial_summary(
        base.path(), id, None, &mut initial.summary, initial.process_started_seq,
    );
    assert_eq!(initial.summary.turns.last().unwrap().status, TurnStatus::Interrupted);
}

#[test]
fn real_agy_log_replays_progress_and_preserves_reasoning_after_completion() {
    let base = tempfile::tempdir().unwrap();
    let id = "h-22f4cab700000001";
    let path = log_path(base.path(), id).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, include_str!("../../../tests/fixtures/agy/progress.jsonl")).unwrap();
    let records = events::load(base.path(), id).unwrap();
    let last_running = records.partition_point(|record| record.seq <= 1511);
    let session = session_from_events(id, None, &records[..last_running]);
    assert_eq!(session.turns.len(), 1);
    let turn = &session.turns[0];
    assert_eq!(turn.status, TurnStatus::Running);
    assert!(matches!(turn.items.first(), Some(TurnItem::Reasoning { .. })));
    assert!(crate::session::tool_view::is_tool(&turn.items[1]));
    let reasoning = turn.items.iter().filter_map(|item| match item {
        TurnItem::Reasoning { text } => Some(text.as_str()),
        _ => None,
    }).collect::<Vec<_>>();
    assert!(reasoning.len() > 10);
    let expected = records[..last_running].iter().filter_map(|record| match &record.event {
        AgentEvent::Delta { stream: DeltaStream::Reasoning, text, .. } => Some(text.as_str()),
        _ => None,
    }).collect::<String>();
    assert_eq!(reasoning.concat(), expected);
    let messages = turn.items.iter().filter_map(|item| match item {
        TurnItem::AssistantMessage { text } => Some(text.as_str()),
        _ => None,
    }).collect::<Vec<_>>();
    assert!(messages.len() > 1);
    let expected_messages = records[..last_running].iter().filter_map(|record| match &record.event {
        AgentEvent::Delta { stream: DeltaStream::Message, text, .. } => Some(text.as_str()),
        _ => None,
    }).collect::<String>();
    assert_eq!(messages.concat(), expected_messages);
    assert_eq!(crate::session::tool_view::activity_counts(turn), (73, 106));
    assert_eq!(crate::session::tool_view::current_activity(turn, 0..turn.items.len()).unwrap().text, "oauth.rs を編集中");

    let completed = replay(base.path(), id).unwrap();
    assert_eq!(completed.turns.len(), 1);
    assert!(!completed.turns[0].status.is_active());
    assert!(completed.turns[0].completed_at.is_some());
    assert_eq!(completed.turns[0].items.first(), turn.items.first());
}

#[test]
fn saved_location_builds_a_wsl_resume_without_spawning() {
    use crate::agent::location::{build_launch, CommandSpec, HostOs};
    use crate::session::PermissionMode;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    let id = ThreadId("h-1".into());
    let place = Location::Wsl { distro: "Ubuntu".into() };
    persist(&base, &ev(1, AgentEvent::Started {
        native_session_id: "native".into(), model: "gpt-6.2-sol".into(),
    }), Some(&MetaHint {
        side_session: true,
        agent: "codex".into(), cwd: Some("/tmp/hs-flow".into()),
        location: Some(place.clone()), ..Default::default()
    })).unwrap();
    let session = replay(&base, &id.0).unwrap();
    assert_eq!(session.location, Some(place.clone()));
    let options = crate::agent::TurnOptions {
        service_tier: Some(crate::agent::CodexSpeed::Ultrafast), ..Default::default()
    };
    let (params, seq) = owned_start_params(
        &base, &id, &session, PermissionMode::Supervised, &options, true,
    ).unwrap();
    assert_eq!(params.service_tier, options.service_tier);
    assert!(params.side_session);
    assert_eq!(seq, 1);
    assert_eq!(params.resume_native_id.as_deref(), Some("native"));
    assert_wsl_launch(&params);
    let (restart, restart_seq, previous) = owned_restart_params(
        &base, &id, &session, PermissionMode::Supervised,
    ).unwrap();
    assert_eq!(restart_seq, seq);
    assert!(restart.side_session);
    assert_eq!(previous.as_deref(), Some("native"));
    assert_eq!(restart.resume_native_id, None);
    assert_wsl_launch(&restart);

    fn assert_wsl_launch(params: &crate::agent::StartParams) {
        let spec = build_launch(&params.location, &CommandSpec {
            program: "codex".into(), args: vec!["app-server".into()],
            cwd: Some(params.cwd.to_str().unwrap().into()), env: Vec::new(),
        }, HostOs::Windows).unwrap();
        assert_eq!(spec.program, "wsl.exe");
        assert_eq!(&spec.args[..4], ["-d", "Ubuntu", "--cd", "/tmp/hs-flow"]);
        assert!(spec.cwd.is_none());
    }
}

#[test]
fn codex_replay_shows_the_latest_native_model_after_a_switch() {
    use std::io::Write;

    let home = tempfile::tempdir().unwrap();
    let base = home.path();
    let id = "h-1";
    let native = "01990000-0000-7000-8000-000000000001";
    let started = ev(1, AgentEvent::Started {
        native_session_id: native.into(), model: "gpt-6.2-sol".into(),
    });
    persist(base, &started, Some(&MetaHint {
        agent: "codex".into(), location: Some(Location::Native), ..Default::default()
    })).unwrap();
    let mut history = History::new(base, id);
    history.refresh().unwrap();
    assert_eq!(history.summary(None).model.model.as_deref(), Some("gpt-6.2-sol"));

    let dir = base.join(".codex/sessions").join(crate::sys::local_date(started.at_ms).replace('-', "/"));
    fs::create_dir_all(&dir).unwrap();
    let mut rollout = fs::File::create(dir.join(format!("rollout-test-{native}.jsonl"))).unwrap();
    writeln!(rollout, r#"{{"type":"turn_context","payload":{{"model":"gpt-6.2-sol"}}}}"#).unwrap();
    writeln!(rollout, r#"{{"type":"turn_context","payload":{{"model":"gpt-6.3-astra"}}}}"#).unwrap();
    assert_eq!(history.summary(None).model.model.as_deref(), Some("gpt-6.3-astra"));

    writeln!(rollout, r#"{{"type":"token_usage_record","payload":{{"model":"gpt-6.2-sol"}}}}"#).unwrap();
    writeln!(rollout, r#"{{"type":"response_item","payload":{{"output":"{}","model":"unrelated"}}}}"#,
        "x".repeat(40_000)).unwrap();
    assert_eq!(history.summary(None).model.model.as_deref(), Some("gpt-6.2-sol"));
    assert_eq!(history.snapshot(None).0.model.model.as_deref(), Some("gpt-6.2-sol"));
    assert_eq!(replay(base, id).unwrap().model.model.as_deref(), Some("gpt-6.2-sol"));
}

#[test]
fn history_caches_meta_and_summary_skips_duplicate_load_meta() {
    let home = tempfile::tempdir().unwrap();
    let base = home.path();
    let id = "h-meta-cache";
    let native = "01990000-0000-7000-8000-000000000077";
    let started = ThreadEvent {
        thread_id: ThreadId(id.into()),
        seq: 1,
        at_ms: 1001,
        event: AgentEvent::Started {
            native_session_id: native.into(), model: "gpt-6.2-sol".into(),
        },
    };
    persist(base, &started, Some(&MetaHint {
        agent: "codex".into(), location: Some(Location::Native), ..Default::default()
    })).unwrap();

    let mut history = History::new(base, id);
    let before = META_READS.get();
    history.refresh().unwrap();
    assert_eq!(META_READS.get(), before + 1);

    let after_first = META_READS.get();
    history.summary(None);
    assert_eq!(META_READS.get(), after_first);

    append_item(base, id, 2, AgentEvent::TurnStarted { turn_id: "t1".into() });
    history.refresh().unwrap();
    assert_eq!(META_READS.get(), after_first);

    let mut meta = load_meta(base, id).unwrap();
    let after_manual_load = META_READS.get();
    meta.title = Some("updated".into());
    save_meta(base, &meta).unwrap();
    history.refresh().unwrap();
    assert_eq!(META_READS.get(), after_manual_load + 1);
    assert_eq!(history.meta().and_then(|m| m.title.as_deref()), Some("updated"));
}

#[test]
fn legacy_codex_location_uses_native_session_id() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    let id = "h-1";
    let events = [ev(1, AgentEvent::Started {
        native_session_id: "native-id".into(), model: "gpt-6.2-sol".into(),
    })];
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: id.into(), agent: "codex".into(), cwd: Some("/tmp/hs-flow".into()),
        location: None, title: None, native_session_id: None, model: None, parent: None,
    };
    let mut restored = session_from_events(id, Some(&meta), &events);
    assert!(needs_legacy_codex_location(&restored, id));
    let ubuntu = base.join("ubuntu");
    let debian = base.join("debian");
    for (root, name) in [(&ubuntu, "native-id"), (&debian, "other-id")] {
        let path = root.join("2026/11/28");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(format!("rollout-2026-11-28T18-07-53-{name}.jsonl")), "").unwrap();
    }
    restore_legacy_codex_location(&mut restored, [
        (Location::Wsl { distro: "Debian".into() }, debian),
        (Location::Wsl { distro: "Ubuntu".into() }, ubuntu),
    ]);
    assert_eq!(restored.location, Some(Location::Wsl { distro: "Ubuntu".into() }));
}

#[test]
#[ignore = "requires an isolated copy of the Windows event log and its Codex session path"]
fn replay_reported_windows_thread() {
    use crate::agent::location::{build_launch, CommandSpec, HostOs};
    let base = PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_FIXTURE_HOME").unwrap());
    let codex_sessions = PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_CODEX_SESSIONS").unwrap());
    let id = ThreadId("h-2169385800000001".into());
    let mut session = replay(&base, &id.0).unwrap();
    assert!(needs_legacy_codex_location(&session, &id.0));
    restore_legacy_codex_location(&mut session, [(Location::Wsl { distro: "Ubuntu".into() }, codex_sessions)]);
    assert_eq!(session.turns.last().unwrap().status, TurnStatus::Interrupted);
    assert!(session.pending_approvals.is_empty());
    let (params, seq) = owned_start_params(
        &base, &id, &session, crate::session::PermissionMode::Supervised, &Default::default(), true,
    ).unwrap();
    assert_eq!(seq, 22);
    assert!(params.resume_native_id.is_some());
    let spec = build_launch(&params.location, &CommandSpec {
        program: "codex".into(), args: vec!["app-server".into()],
        cwd: Some(params.cwd.to_str().unwrap().into()), env: Vec::new(),
    }, HostOs::Windows).unwrap();
    assert_eq!(spec.program, "wsl.exe");
    assert_eq!(&spec.args[..4], ["-d", "Ubuntu", "--cd", "/tmp/hs-flow"]);
    assert!(spec.cwd.is_none());
    println!("status=Interrupted (完了) pending=0 seq={seq} program={} argv={:?}", spec.program, &spec.args[..4]);
}

#[test]
fn thread_id_is_found_from_the_provider_session_id() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    let started = |thread: &str, native: &str| ThreadEvent {
        thread_id: ThreadId(thread.into()),
        seq: 1,
        at_ms: 1000,
        event: AgentEvent::Started {
            native_session_id: native.into(),
            model: "m".into(),
        },
    };
    // メタ無し: 先頭の Started で引ける。
    append(&base, &started("h-a", "native-a")).unwrap();
    // メタ有り: メタで引ける。
    append(&base, &started("h-b", "native-b")).unwrap();
    save_meta(
        &base,
        &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-b".into(),
            agent: "codex".into(),
            cwd: None,
            location: None,
            title: Some("題".into()),
            native_session_id: Some("native-b".into()),
            model: None,
            parent: None,
        },
    )
    .unwrap();
    assert_eq!(thread_id_for(&base, "native-a").as_deref(), Some("h-a"));
    assert_eq!(thread_id_for(&base, "native-b").as_deref(), Some("h-b"));
    // hisyocode 側の id はそのまま。
    assert_eq!(thread_id_for(&base, "h-a").as_deref(), Some("h-a"));
    assert_eq!(thread_id_for(&base, "nothing"), None);
    assert_eq!(thread_id_for(&base, ""), None);
    let session = replay_any(&base, "native-b").expect("replayed");
    assert_eq!(session.id.0, "native-b");
    assert_eq!(session.title.as_deref(), Some("題"));
    assert!(replay_any(&base, "nothing").is_none());
}

#[test]
fn goal_replay_updates_and_clears_the_session_and_header() {
    use crate::session::{GoalStatus, ThreadGoal};
    let goal = ThreadGoal {
        objective: "ship the recap".into(), status: GoalStatus::Paused,
        tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
    };
    let updated = ev(1, AgentEvent::GoalUpdated { goal: goal.clone() });
    let cleared = ev(2, AgentEvent::GoalCleared);
    let mut state = ReplayState::new("h-1", None);
    state.apply(&updated, None, None);
    assert_eq!(state.header().goal.as_ref(), Some(&goal));
    assert_eq!(session_from_events("h-1", None, &[updated.clone()]).goal, Some(goal));
    state.apply(&cleared, None, None);
    assert!(state.header().goal.is_none());
    assert!(session_from_events("h-1", None, &[updated, cleared]).goal.is_none());
}

pub(super) fn ev(seq: u64, event: AgentEvent) -> ThreadEvent {
    ThreadEvent {
        thread_id: ThreadId("h-1".into()),
        seq,
        at_ms: 1000 + seq,
        event,
    }
}

#[test]
fn codex_owned_images_follow_view_ids_across_windows_and_late_results() {
    use crate::session::conversation_image::{ConversationImage, ImageSource};
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let id = "h-1";
    let native = "01990000-0000-7000-8000-000000000001";
    persist(base, &ev(1, AgentEvent::Started {
        native_session_id: native.into(), model: "model".into(),
    }), Some(&MetaHint { agent: "codex".into(), ..Default::default() })).unwrap();
    let dir = base.join(".codex/sessions");
    fs::create_dir_all(&dir).unwrap();
    let mut log = fs::File::create(dir.join(format!("rollout-test-{native}.jsonl"))).unwrap();
    let mut seq = 1;
    let mut add = |event| {
        seq += 1;
        append_item(base, id, seq, event);
    };
    for i in 0..6 {
        let turn_id = format!("t{i}");
        add(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        if i == 0 || i == 5 {
            add(AgentEvent::OutputImages {
                turn_id: turn_id.clone(), item_id: format!("view-{i}"), tool: true,
                images: vec![ConversationImage::reference("/missing/chart.png", "")],
            });
        }
        add(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
    }
    let mut record = |i, data: &str| {
        writeln!(log, r#"{{"type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","call_id":"call-{i}"}}}}"#).unwrap();
        writeln!(log, r#"{{"type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"ImageView","id":"view-{i}","path":"file:///missing/chart.png"}}}}}}"#).unwrap();
        writeln!(log, r#"{{"type":"response_item","payload":{{"type":"custom_tool_call_output","call_id":"call-{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{data}"}}]}}}}"#).unwrap();
    };
    record(0, "YWJj");
    let mut history = History::new(base, id);
    history.refresh().unwrap();
    let sources = |session: Session| session.turns.into_iter().flat_map(|turn| turn.items)
        .filter_map(|item| match item {
            TurnItem::OutputImages { images, .. } => Some(images[0].source.clone()),
            _ => None,
        }).collect::<Vec<_>>();
    let first = ImageSource::Base64("YWJj".into());
    let last = ImageSource::Base64("ZGVm".into());
    history.set_window(0..1).unwrap();
    assert_eq!(sources(history.snapshot(None).0), [first.clone(), ImageSource::Reference("/missing/chart.png".into())]);
    record(5, "ZGVm");
    history.set_window(5..6).unwrap();
    assert_eq!(sources(history.snapshot(None).0), [last.clone()]);
    assert_eq!(sources(history.snapshot_page(None, 6).unwrap().0), [first.clone(), last.clone()]);
    history.set_window(0..1).unwrap();
    assert_eq!(sources(history.snapshot(None).0), [first.clone(), last.clone()]);
    assert_eq!(sources(replay(base, id).unwrap()), [first.clone(), last.clone()]);

    // The phone reads while the desktop is showing a different thread.
    history.deselect();
    assert_eq!(sources(history.snapshot_page(None, 1).unwrap().0), [last.clone()]);
    history.deselect();
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (page, _, _, scan) = history.snapshot_desktop(None);
    assert!(scan.is_none(), "the phone page already indexed the native transcript");
    assert_eq!(sources(page), [first, last]);
}

#[test]
fn desktop_codex_owned_images_scan_defers_and_applies_without_rewinding_appends() {
    use crate::session::conversation_image::{ConversationImage, ImageSource};
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let id = "h-1";
    let native = "01990000-0000-7000-8000-000000000002";
    persist(base, &ev(1, AgentEvent::Started { native_session_id: native.into(), model: "model".into() }),
        Some(&MetaHint { agent: "codex".into(), ..Default::default() })).unwrap();
    let dir = base.join(".codex/sessions");
    fs::create_dir_all(&dir).unwrap();
    let native_path = dir.join(format!("rollout-test-{native}.jsonl"));
    let mut log = fs::File::create(&native_path).unwrap();
    let write_view = |log: &mut fs::File, id: &str, data: &str| {
        writeln!(log, r#"{{"type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","call_id":"call-{id}"}}}}"#).unwrap();
        writeln!(log, r#"{{"type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"ImageView","id":"{id}","path":"file:///missing/chart.png"}}}}}}"#).unwrap();
        writeln!(log, r#"{{"type":"response_item","payload":{{"type":"custom_tool_call_output","call_id":"call-{id}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{data}"}}]}}}}"#).unwrap();
    };
    let mut seq = 1;
    for event in [
        AgentEvent::TurnStarted { turn_id: "one".into() },
        AgentEvent::OutputImages {
            turn_id: "one".into(), item_id: "view-one".into(), tool: true,
            images: vec![ConversationImage::reference("/missing/chart.png", "")],
        },
        AgentEvent::TurnCompleted { turn_id: "one".into(), outcome: TurnOutcome::Completed },
    ] {
        seq += 1;
        append_item(base, id, seq, event);
    }
    write_view(&mut log, "view-one", "YWJj");
    let mut history = History::new(base, id);
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (first, _, _, scan) = history.snapshot_desktop(None);
    let image_source = |session: &Session, turn: usize| session.turns[turn].items.iter()
        .find_map(|item| if let TurnItem::OutputImages { images, .. } = item { images.first().map(|image| image.source.clone()) } else { None });
    assert!(scan.is_some());
    assert_eq!(first.turns.len(), 1);
    assert_eq!(image_source(&first, 0), None, "unrestored paths are hidden during the native scan");
    for turn in 1..=crate::event_replay::RECENT_TURNS {
        let turn_id = format!("plain-{turn}");
        for event in [
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: format!("本文 {turn}"), exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id: turn_id.clone(), outcome: TurnOutcome::Completed },
        ] {
            seq += 1;
            append_item(base, id, seq, event);
        }
    }
    history.refresh().unwrap();
    history.set_window(crate::event_replay::RECENT_TURNS..crate::event_replay::RECENT_TURNS + 1).unwrap();
    let (without_images, stubs, _, duplicate_scan) = history.snapshot_desktop(None);
    assert_eq!(without_images.turns.len(), crate::event_replay::RECENT_TURNS + 1);
    assert!(stubs.contains_key(&0), "the image turn is outside the visible and recent windows");
    assert!(duplicate_scan.is_none(), "an active scan survives a window with no images");
    history.set_window(0..1).unwrap();
    let (returned, _, _, duplicate_scan) = history.snapshot_desktop(None);
    assert_eq!(image_source(&returned, 0), None);
    assert!(duplicate_scan.is_none(), "returning to the image window reuses the pending scan");
    assert!(scan.unwrap().run());
    let (latest, _, _, _) = history.snapshot_desktop(None);
    assert_eq!(latest.turns.len(), crate::event_replay::RECENT_TURNS + 1);
    assert_eq!(image_source(&latest, 0), Some(ImageSource::Base64("YWJj".into())));

    let mut stale = latest.clone();
    if let Some(TurnItem::OutputImages { images, .. }) = stale.turns[0].items.iter_mut().find(|item| matches!(item, TurnItem::OutputImages { .. })) {
        images[0].source = ImageSource::Base64("c3RhbGU=".into());
    }
    history.deselect();
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (reopened, _, _, rescan) = history.snapshot_desktop(Some(&stale));
    assert_eq!(image_source(&reopened, 0), Some(ImageSource::Base64("c3RhbGU=".into())));
    assert!(rescan.is_some());
    let stale_scan = rescan.unwrap();
    history.deselect();
    assert!(!stale_scan.run());
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (retried, _, _, retry_scan) = history.snapshot_desktop(Some(&stale));
    assert_eq!(image_source(&retried, 0), Some(ImageSource::Base64("c3RhbGU=".into())));
    assert!(retry_scan.unwrap().run());
    let (fresh, _, _, _) = history.snapshot_desktop(Some(&stale));
    assert_eq!(image_source(&fresh, 0), Some(ImageSource::Base64("YWJj".into())));

    let native_contents = fs::read(&native_path).unwrap();
    drop(log);
    history.deselect();
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let (_, _, _, failed_scan) = history.snapshot_desktop(None);
    fs::remove_file(&native_path).unwrap();
    assert!(failed_scan.unwrap().run(), "scan failure is delivered to its receiver");
    fs::write(&native_path, &native_contents).unwrap();
    let (fallback, _, _, no_retry) = history.snapshot_desktop(Some(&latest));
    assert!(no_retry.is_none());
    assert_eq!(image_source(&fallback, 0), Some(ImageSource::Base64("YWJj".into())), "a failed re-scan preserves the previously resolved view ID");
    let (_, _, _, retry) = history.snapshot_desktop(Some(&latest));
    assert!(retry.unwrap().run());
    let (restored_again, _, _, _) = history.snapshot_desktop(Some(&latest));
    assert_eq!(image_source(&restored_again, 0), Some(ImageSource::Base64("YWJj".into())));

    let mut cold = History::new(base, id);
    cold.refresh().unwrap();
    cold.set_window(0..1).unwrap();
    let (_, _, _, cold_scan) = cold.snapshot_desktop(None);
    fs::remove_file(&native_path).unwrap();
    assert!(cold_scan.unwrap().run());
    fs::write(&native_path, native_contents).unwrap();
    let (unresolved, _, _, no_retry) = cold.snapshot_desktop(None);
    assert!(no_retry.is_none());
    assert_eq!(image_source(&unresolved, 0), Some(ImageSource::Reference("/missing/chart.png".into())));
    let (_, _, _, next_scan) = cold.snapshot_desktop(None);
    assert!(next_scan.unwrap().run());
    let (resolved, _, _, _) = cold.snapshot_desktop(None);
    assert_eq!(image_source(&resolved, 0), Some(ImageSource::Base64("YWJj".into())));
}

#[test]
fn old_claude_open_command_is_visible_after_windowed_history_restore() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_path_buf();
    let images_dir = tempfile::tempdir().unwrap();
    let id = "h-open-images";
    let meta = ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: id.into(),
        agent: "claude".into(),
        cwd: Some("/tmp".into()),
        location: Some(Location::Native),
        title: None,
        native_session_id: Some("claude-open-images".into()),
        model: None,
        parent: None,
    };
    save_meta(&base, &meta).unwrap();
    let mut seq = 0;
    let mut add = |event| {
        seq += 1;
        append_item(&base, id, seq, event);
    };
    add(AgentEvent::Started { native_session_id: "claude-open-images".into(), model: "claude".into() });
    for turn in 0..5 {
        let turn_id = format!("claude-{turn}");
        add(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        add(AgentEvent::Item {
            turn_id: turn_id.clone(), item_id: format!("user-{turn}"), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: "画像を作る".into(), exit_code: None, outcome: None,
        });
        if turn == 0 {
            let command = format!(
                "D={} && cd $D && python3 -c 'subprocess.run(...)' && open gen-C-3.png motion-C-3.gif && ls -l gen-C-3.png motion-C-3.gif",
                images_dir.path().display(),
            );
            add(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "toolu-open".into(), phase: ItemPhase::Started,
                kind: ItemKind::Command, text: command, exit_code: None, outcome: None,
            });
            add(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "toolu-open".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Other { name: "tool_result".into() },
                text: "gen-C-3.png\nmotion-C-3.gif".into(), exit_code: None, outcome: None,
            });
            add(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "toolu-failed".into(), phase: ItemPhase::Started,
                kind: ItemKind::Command, text: "open failed.png".into(), exit_code: None, outcome: None,
            });
            add(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "toolu-failed".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Other { name: "tool_result".into() }, text: "failed".into(),
                exit_code: None, outcome: Some(ItemOutcome::Failed),
            });
        }
        add(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
    }

    let mut history = History::new(&base, id);
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    let session = history.snapshot(None).0;
    let outputs: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
        TurnItem::OutputImages { images, tool: true } => Some(images),
        _ => None,
    }).flatten().map(|image| image.filename()).collect();
    assert_eq!(outputs, ["gen-C-3.png", "motion-C-3.gif"]);
    let _ = fs::remove_dir_all(base);
}
