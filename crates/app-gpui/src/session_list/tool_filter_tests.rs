#[test]
fn usage_limit_messages_are_fully_english_for_all_timed_paths() {
    use super::{usage_limit_message, UsageLimitMessageKind as Kind};
    use hisyocode_core::ui_prefs::UiLanguage::En;
    let now = 1_700_000_000_000;
    let reset = now + 2 * 60 * 60 * 1000 + 13 * 60 * 1000;
    for kind in [Kind::Retry, Kind::AutoResume, Kind::Cancelled] {
        let message = usage_limit_message(reset, now, En, kind);
        assert!(!message.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)), "{message}");
        assert!(message.contains("Usage limit reached."), "{message}");
        assert!(message.contains("2h 13m"), "{message}");
    }
}

#[test]
fn transcript_detail_modes_cache_rows_and_respect_overrides_and_search() {
    use super::*;
    use TranscriptDetail::{Replies, Thinking, Tools};
    use TranscriptRow::{Item, WorkItem, WorkLog};

    let mut session = crate::root::test_session("detail", "detail", TurnStatus::Completed);
    let turn = &mut session.turns[0];
    turn.items = vec![
        TurnItem::UserMessage { text: "question".into() },
        TurnItem::Reasoning { text: "first thought".into() },
        TurnItem::OtherTool { name: "first tool".into() },
        TurnItem::Reasoning { text: "second thought".into() },
        TurnItem::OtherTool { name: "second tool".into() },
        TurnItem::AssistantMessage { text: "answer".into() },
    ];
    let turn_id = turn.index;
    let key = WorkLogKey::at_item(turn, 1);
    let plan = TranscriptPlan::prepare(&session, None);
    let rows = |mode, hit, logs: Option<&WorkLogs>| windowed_rows(&session, mode, hit, logs, None, Some(&plan));

    assert!(matches!(rows(Replies, None, None).as_slice(),
        [Item(0, 0), WorkLog { open: false, .. }, Item(0, 5)]));
    assert!(matches!(rows(Thinking, None, None).as_slice(),
        [Item(0, 0), WorkItem(0, 1, _), WorkLog { open: false, .. }, WorkItem(0, 3, _), Item(0, 5)]));
    assert!(matches!(rows(Tools, None, None).as_slice(),
        [Item(0, 0), WorkLog { open: true, .. }, WorkItem(0, 1, _), WorkItem(0, 2, _),
            WorkItem(0, 3, _), WorkItem(0, 4, _), Item(0, 5)]));
    for mode in TranscriptDetail::ALL {
        let cached = plan.default_rows(&session, mode, None, None).unwrap();
        assert_eq!(*cached, rows(mode, None, None));
        assert!(Arc::ptr_eq(&cached, &plan.default_rows(&session, mode, None, None).unwrap()));
    }

    let mut logs = WorkLogs::default();
    logs.choices.entry(key).or_default().open = Some(true);
    for mode in [Replies, Thinking] {
        let open = rows(mode, None, Some(&logs));
        assert!(open.iter().any(|row| matches!(row, WorkItem(0, 2, _))));
        assert!(plan.default_rows(&session, mode, None, Some(&logs)).is_none());
    }
    logs.choices.get_mut(&key).unwrap().open = Some(false);
    assert!(matches!(rows(Tools, None, Some(&logs)).as_slice(),
        [Item(0, 0), WorkLog { open: false, .. }, Item(0, 5)]));
    assert_eq!(rows(Thinking, Some((turn_id, 1)), Some(&logs)), rows(Thinking, None, None));
    assert!(rows(Thinking, Some((turn_id, 2)), Some(&logs)).iter().any(|row|
        matches!(row, WorkItem(0, 2, _))));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
#[ignore]
fn measure_long_session_update() {
    use hisyocode_core::{agent::AgentEvent, event_replay, events};
    use std::fs;
    use std::time::Instant;

    fn allocated() -> usize {
        #[repr(C)]
        struct MallInfo {
            arena: usize, ordblks: usize, smblks: usize, hblks: usize,
            hblkhd: usize, usmblks: usize, fsmblks: usize, uordblks: usize,
            fordblks: usize, keepcost: usize,
        }
        extern "C" { fn mallinfo2() -> MallInfo; }
        let info = unsafe { mallinfo2() };
        info.uordblks + info.hblkhd
    }
    fn report(label: &str, mut samples: [Vec<f64>; 4]) {
        for values in &mut samples {
            values.remove(0);
            values.sort_by(f64::total_cmp);
        }
        eprintln!("{label} median_ms={:?} p95_ms={:?}",
            samples.each_ref().map(|s| (s[14] + s[15]) / 2.0),
            samples.each_ref().map(|s| s[28]));
    }
    let source = PathBuf::from(std::env::var_os("HISTORY_BENCH_HOME").unwrap());
    let id = "h-22f4cab700000001";
    let log = events::log_path(&source, id).unwrap();
    let input_len = fs::metadata(&log).unwrap().len();
    let home = tempfile::tempdir().unwrap();
    let destination = events::log_path(home.path(), id).unwrap();
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    fs::copy(log, &destination).unwrap();
    if let Ok(meta) = fs::read(event_replay::meta_path(&source, id).unwrap()) {
        fs::write(event_replay::meta_path(home.path(), id).unwrap(), meta).unwrap();
    }
    let mut samples = std::array::from_fn(|_| Vec::new());
    let mut counts = (0, 0, 0);
    let mut resident = 0;
    for _ in 0..31 {
        let memory = allocated();
        let start = Instant::now();
        let events = events::load(home.path(), id).unwrap();
        let read = start.elapsed();
        let meta = event_replay::load_meta(home.path(), id);
        let session = event_replay::session_from_events(id, meta.as_ref(), &events);
        let replay = start.elapsed();
        let count = transcript_rows(&session, TranscriptDetail::Replies, None, None).len();
        let rows = start.elapsed();
        counts = (events.len(), session.turns.len(), count);
        drop(events);
        resident = allocated().saturating_sub(memory);
        std::hint::black_box(&session);
        for (samples, duration) in samples.iter_mut().zip([read, replay-read, rows-replay, rows]) {
            samples.push(duration.as_secs_f64() * 1000.);
        }
    }
    eprintln!("input_bytes={input_len} counts={counts:?} full_resident={resident}");
    report("full", samples);

    let (next, mut delta) = {
        let records = events::load(home.path(), id).unwrap();
        let mut sample = records.iter().rev().find(|event| {
            matches!(&event.event, AgentEvent::Delta { text, .. } if !text.is_empty() && text.len() < 128)
        }).unwrap().clone();
        let last_turn = records.iter().rev().find_map(|event| match &event.event {
            AgentEvent::TurnStarted { turn_id } => Some(turn_id),
            _ => None,
        }).unwrap();
        if let AgentEvent::Delta { turn_id, .. } = &mut sample.event {
            turn_id.clone_from(last_turn);
        }
        (records.last().unwrap().seq + 1, sample)
    };
    let memory = allocated();
    let mut history = event_replay::History::new(home.path(), id);
    let start = Instant::now();
    history.refresh().unwrap();
    let cold = start.elapsed();
    let sidebar_resident = allocated().saturating_sub(memory);
    history.set_window(0..0).unwrap();
    let mut detail = history.snapshot(None);
    std::hint::black_box(&detail);
    let selected_resident = allocated().saturating_sub(memory);
    let mut samples = std::array::from_fn(|_| Vec::new());
    let mut delta_bytes = 0;
    for seq in next..next + 31 {
        delta.seq = seq;
        let end = fs::metadata(&destination).unwrap().len();
        events::append(home.path(), &delta).unwrap();
        delta_bytes = fs::metadata(&destination).unwrap().len() - end;
        let start = Instant::now();
        assert!(history.refresh().unwrap());
        let tail = start.elapsed();
        detail = history.snapshot(None);
        let snapshot = start.elapsed();
        let rows = windowed_rows(&detail.0, TranscriptDetail::Replies, None, None, Some(&detail.1), None);
        std::hint::black_box(rows);
        let elapsed = start.elapsed();
        for (samples, duration) in samples.iter_mut().zip([tail, snapshot-tail, elapsed-snapshot, elapsed]) {
            samples.push(duration.as_secs_f64() * 1000.);
        }
    }
    eprintln!("delta_bytes={delta_bytes} cold_ms={} sidebar_resident={sidebar_resident} selected_resident={selected_resident} stubs={}",
        cold.as_secs_f64() * 1000., detail.1.len());
    report("tail", samples);
}

use super::*;
use hisyocode_core::session::PlanStepStatus;

#[test]
fn short_messages_keep_their_width_and_long_ones_wrap() {
    assert!(is_short_message("ビルドして結果を見せて。"));
    assert!(!is_short_message("式 $a^2$ も確かめて"));
    assert!(!is_short_message("一行目\n二行目"));
    assert!(!is_short_message(&"長".repeat(41)));
    assert!(!is_short_message("   "));
}

#[test]
fn interrupted_label_targets_the_last_message() {
    let mut session = crate::root::test_session("partial", "中断の例", TurnStatus::Interrupted);
    let turn = &mut session.turns[0];
    turn.items = vec![
        TurnItem::AssistantMessage { text: "前の返答".into() },
        TurnItem::UserMessage { text: "次の質問".into() },
        TurnItem::AssistantMessage { text: "`".into() },
    ];
    assert_eq!(interrupted_message_index(turn), Some(2));
    turn.status = TurnStatus::Completed;
    assert_eq!(interrupted_message_index(turn), None);
    turn.status = TurnStatus::Interrupted;
    turn.items.pop();
    assert_eq!(interrupted_message_index(turn), Some(1));
}

#[test]
fn reply_fragments_across_blank_reasoning_render_as_one_message() {
    let mut session = crate::root::test_session("blank-reasoning", "reply", TurnStatus::Completed);
    let answer = |text: &str| TurnItem::AssistantMessage { text: text.into() };
    let reasoning = |text: &str| TurnItem::Reasoning { text: text.into() };
    let prefix = "コードを見";
    let suffix = "て、本当にその動きになっているか確かめてから答えます。";
    let turn = &mut session.turns[0];
    turn.items = vec![
        answer(prefix), reasoning(""), answer(suffix),
        reasoning("確認する。"), answer("次の発言"),
        reasoning(" "), TurnItem::OtherTool { name: "読込".into() }, answer("ツールの結果"),
        reasoning("\t"), answer("\n\nここは元から別の段落。"),
        TurnItem::Plan { steps: Vec::new() }, reasoning(""), answer("計画の後"),
    ];
    let index = turn.index;
    let joined = TranscriptRow::JoinedAssistant { turn: 0, first: 0, last: 2 };
    let after_tool = TranscriptRow::JoinedAssistant { turn: 0, first: 7, last: 9 };
    let plan = TranscriptPlan::prepare(&session, None);

    for mode in [TranscriptDetail::Replies, TranscriptDetail::Thinking, TranscriptDetail::Tools] {
        let rows = windowed_rows(&session, mode, None, None, None, Some(&plan));
        let direct = transcript_rows(&session, mode, None, None);
        assert_eq!(rows, direct);
        assert_eq!(rows.first(), Some(&joined));
        assert!(!rows.contains(&TranscriptRow::Item(0, 2)));
        assert!(rows.contains(&TranscriptRow::Item(0, 4)));
        assert!(rows.contains(&after_tool));
        assert!(rows.contains(&TranscriptRow::Item(0, 12)));
        assert!(rows.iter().any(|row| matches!(row, TranscriptRow::WorkLog { range, .. } if range.contains(&6))));
        assert_eq!(rows.iter().any(|row| matches!(row, TranscriptRow::WorkItem(0, 3, _))),
            mode != TranscriptDetail::Replies);
    }
    let turn = &session.turns[0];
    assert_eq!(joined_assistant_text(turn, 0, 2), format!("{prefix}{suffix}"));
    assert_eq!(joined_assistant_text(turn, 7, 9), "ツールの結果\n\nここは元から別の段落。");
    assert_eq!(turn.items[0], answer(prefix));
    assert_eq!(turn.items[2], answer(suffix));
    assert!(joined.matches(&session, (index, 2)));
    assert!(joined.same_slot(&TranscriptRow::Item(0, 0)));
}

#[test]
fn japanese_continuation_keeps_tool_logs_but_preserves_sentence_boundaries() {
    let answer = |text: &str| TurnItem::AssistantMessage { text: text.into() };
    let tool = || TurnItem::OtherTool { name: "読込".into() };
    let items = [
        answer("- 申し込み: い"), tool(), answer("まは1人だけです。\n- 途中参加: 部屋一覧"),
        tool(), answer("から入れます。"), tool(), answer("ここは別の文です。"),
    ];
    assert_eq!(timeline_segments(&items).collect::<Vec<_>>(), [
        TimelineSegment::JoinedAssistant { first: 0, last: 4 },
        TimelineSegment::Work(1..2), TimelineSegment::Work(3..4),
        TimelineSegment::Work(5..6), TimelineSegment::Item(6),
    ]);
    let mut session = crate::root::test_session("tool-break", "reply", TurnStatus::Completed);
    session.turns[0].items = items.to_vec();
    let row = TranscriptRow::JoinedAssistant { turn: 0, first: 0, last: 4 };
    assert!(row.matches(&session, (session.turns[0].index, 4)));
    assert!(!row.matches(&session, (session.turns[0].index, 3)));
    assert_eq!(joined_assistant_text(&session.turns[0], 0, 4),
        "- 申し込み: いまは1人だけです。\n- 途中参加: 部屋一覧から入れます。");
}

#[test]
fn timeline_groups_work_until_the_next_message_and_ignores_hidden_items() {
    let reasoning = || TurnItem::Reasoning { text: "確認する。".into() };
    let tool = || TurnItem::OtherTool { name: "読込".into() };
    let mut items = [
        TurnItem::UserMessage { text: "始めて".into() },
        TurnItem::Reasoning { text: String::new() },
        tool(), TurnItem::Plan { steps: Vec::new() }, reasoning(), tool(),
        TurnItem::AssistantMessage { text: "報告".into() },
        tool(), reasoning(),
        TurnItem::UserMessage { text: "続けて".into() },
        tool(),
    ];
    let expected = [
        TimelineSegment::Item(0), TimelineSegment::Work(1..6),
        TimelineSegment::Item(6), TimelineSegment::Work(7..9),
        TimelineSegment::Item(9), TimelineSegment::Work(10..11),
    ];
    assert_eq!(timeline_segments(&items).collect::<Vec<_>>(), expected);
    items[1] = reasoning();
    assert_eq!(timeline_segments(&items).collect::<Vec<_>>(), expected);
}

#[test]
fn blocked_stop_hook_is_visible_as_an_independent_timeline_item() {
    use hisyocode_core::agent::HookStatus;
    use hisyocode_core::session::HookRun;

    let hook = |status| TurnItem::Hook(HookRun {
        event: "Stop".into(), label: "Stop".into(), status, exit_code: Some(0),
        output: r#"{"decision":"block","reason":"続けてください"}"#.into(),
        at: None, source: None, duration_ms: None,
    });
    let blocked = hook(HookStatus::Blocked);
    let succeeded = hook(HookStatus::Succeeded);
    assert!(shows_in_detail(&blocked));
    assert!(!shows_in_detail(&succeeded));
    assert_eq!(
        item_text(&blocked).as_deref(),
        Some("Stop フックの指示で続けました\n続けてください"),
    );

    let items = [
        TurnItem::OtherTool { name: "前のツール".into() },
        blocked,
        TurnItem::OtherTool { name: "次のツール".into() },
    ];
    assert_eq!(
        timeline_segments(&items).collect::<Vec<_>>(),
        vec![TimelineSegment::Work(0..1), TimelineSegment::Item(1), TimelineSegment::Work(2..3)],
    );
}

#[test]
fn markdown_visible_text_renders_math_in_paragraphs_and_lists() {
    let markdown_visible_text = |source| crate::transcript::markdown::parse(source).plain;
    let para = markdown_visible_text("式は $a^2 + b^2 = c^2$");
    assert!(!para.contains("$a^2"), "{para}");
    assert!(para.contains('²'), "{para}");

    let list = markdown_visible_text("- 式は正しい: $a^2 + b^2 = c^2$");
    assert!(!list.contains("$a^2"), "{list}");
    assert!(list.contains('²'), "{list}");

    let code = markdown_visible_text("```rs\n$x$\n```");
    assert!(code.contains("$x$"), "{code}");

    let heading = markdown_visible_text("# 式 $a^2$");
    assert!(!heading.contains("$a^2"), "{heading}");
    assert!(heading.contains('²'), "{heading}");

    let fence = markdown_visible_text("```math\na^2\n```");
    assert!(fence.contains('²'), "{fence}");
    assert!(!fence.contains('$'), "{fence}");

    let escaped = markdown_visible_text(r"cost is \$5");
    assert!(escaped.contains("$5"), "{escaped}");
    assert!(!escaped.contains('\\'), "{escaped}");
}

#[test]
fn only_unfinished_commands_in_a_running_turn_are_running() {
    use hisyocode_core::session::CommandEnd;
    let command = |exit_code, end| TurnItem::Command {
        context: Default::default(),
        command: "git diff".into(),
        exit_code,
        output: Some("output".into()),
        end,
    };
    let unacknowledged = command(None, CommandEnd::Unspecified);
    assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Running), Some(CommandStatus::Running));
    assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Completed), Some(CommandStatus::Unknown));
    assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Interrupted), Some(CommandStatus::Unknown));
    assert_eq!(command_status_in_turn(&command(None, CommandEnd::Finished), &TurnStatus::Running), Some(CommandStatus::Unknown));
    assert_eq!(command_status_in_turn(&command(Some(0), CommandEnd::Finished), &TurnStatus::Running), Some(CommandStatus::Exited(0)));
    assert_eq!(command_status_in_turn(&command(Some(1), CommandEnd::Failed), &TurnStatus::Running), Some(CommandStatus::Failed(Some(1))));
}

#[test]
fn plan_is_kept_for_search_but_not_shown_in_the_body() {
    let plan = TurnItem::Plan {
        steps: vec![PlanStep {
            text: "調べる".into(),
            status: PlanStepStatus::InProgress,
        }],
    };
    assert!(!shows_in_detail(&plan));
    let text = item_text(&plan).expect("find 用の本文は残す");
    assert!(text.contains("計画") && text.contains("[進行中] 調べる"), "{text}");
    assert!(shows_in_detail(&TurnItem::UserMessage { text: "直して".into() }));
}

#[test]
fn timeline_attaches_adjacent_attachments_to_user_messages_and_keeps_standalone() {
    let make_turn = |items| Turn {
        index: 0,
        status: TurnStatus::Completed,
        started_at: None,
        completed_at: None,
        items,
        usage: None,
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    };

    let before = make_turn(vec![
        TurnItem::Attachment { path: "/tmp/a.png".into() },
        TurnItem::UserMessage { text: "hi".into() },
    ]);
    assert_eq!(
        timeline_segments(&before.items).collect::<Vec<_>>(),
        vec![TimelineSegment::Item(1)]
    );
    assert_eq!(
        user_message_attachments(&before, 1),
        vec![PathBuf::from("/tmp/a.png")]
    );

    let after = make_turn(vec![
        TurnItem::UserMessage { text: "hi".into() },
        TurnItem::Attachment { path: "/tmp/a.png".into() },
    ]);
    assert_eq!(
        timeline_segments(&after.items).collect::<Vec<_>>(),
        vec![TimelineSegment::Item(0)]
    );
    assert_eq!(
        user_message_attachments(&after, 0),
        vec![PathBuf::from("/tmp/a.png")]
    );

    let between = make_turn(vec![
        TurnItem::UserMessage { text: "first".into() },
        TurnItem::Attachment { path: "/tmp/next.png".into() },
        TurnItem::UserMessage { text: "second".into() },
    ]);
    assert_eq!(
        timeline_segments(&between.items).collect::<Vec<_>>(),
        vec![TimelineSegment::Item(0), TimelineSegment::Item(2)]
    );
    assert!(user_message_attachments(&between, 0).is_empty());
    assert_eq!(
        user_message_attachments(&between, 2),
        vec![PathBuf::from("/tmp/next.png")]
    );

    let standalone = make_turn(vec![
        TurnItem::AssistantMessage { text: "ok".into() },
        TurnItem::Attachment { path: "/tmp/orphan.png".into() },
    ]);
    assert_eq!(
        timeline_segments(&standalone.items).collect::<Vec<_>>(),
        vec![TimelineSegment::Item(0), TimelineSegment::Attachments(1..2)]
    );

    let dedup = make_turn(vec![
        TurnItem::Attachment { path: "/tmp/dup.png".into() },
        TurnItem::UserMessage {
            text: "本文\n\n添付画像:\n/tmp/dup.png\n/tmp/extra.png".into(),
        },
    ]);
    assert_eq!(
        user_message_attachments(&dedup, 1),
        vec![PathBuf::from("/tmp/dup.png"), PathBuf::from("/tmp/extra.png")]
    );
}

#[test]
fn work_log_header_has_only_count_and_time_when_running_or_done() {
    let mut turn = crate::root::test_session("tools", "ツール", TurnStatus::Running).turns.remove(0);
    turn.items = vec![
        TurnItem::Reasoning { text: "考えている".into() },
        TurnItem::OtherTool { name: r#"Monitor {"description":"テスト"}"#.into() },
        TurnItem::Command {
            command: "cargo test --workspace".into(),
            context: Default::default(), exit_code: None, output: None, end: Default::default(),
        },
    ];
    turn.started_at = Some(1000);
    let active = WorkLogPresentation::from_turn(&turn, 0..3, 0..3);
    assert_eq!(active.title, "ツール 2 件");
    assert_eq!(active.running_since, Some(1000));
    assert_eq!(tool_view::turn_activity(&turn).text, "cargo test --workspace を実行中");
    turn.status = TurnStatus::Completed;
    turn.completed_at = Some(27000);
    let done = WorkLogPresentation::from_turn(&turn, 0..3, 0..3);
    assert_eq!(done.title, "ツール 2 件");
    assert_eq!(done.elapsed, "0:26");
    assert_eq!(done.running_since, None);
}

#[test]
fn work_log_header_uses_the_range_time_for_each_work_block() {
    let mut turn = crate::root::test_session("tools", "ツール", TurnStatus::Running).turns.remove(0);
    turn.items = vec![
        TurnItem::Reasoning { text: "前半".into() },
        TurnItem::AssistantMessage { text: "途中の返答".into() },
        TurnItem::OtherTool { name: "Search".into() },
    ];
    turn.item_times = [
        (0, hisyocode_core::session::ItemTime { started_at: 1_000, updated_at: 2_000 }),
        (1, hisyocode_core::session::ItemTime { started_at: 3_000, updated_at: 3_000 }),
        (2, hisyocode_core::session::ItemTime { started_at: 7_000, updated_at: 8_000 }),
    ].into();
    let first = WorkLogPresentation::from_turn(&turn, 0..1, [0]);
    let last = WorkLogPresentation::from_turn(&turn, 2..3, [2]);
    assert_eq!(first.elapsed, "0:02");
    assert_eq!(first.running_since, None);
    assert_eq!(last.elapsed, "");
    assert_eq!(last.running_since, Some(7_000));
}

#[test]
fn reasoning_heading_uses_the_turn_status() {
    assert_eq!(reasoning_block_heading(true), "考え中");
    assert_eq!(reasoning_block_heading(false), "思考");
}

#[gpui::test]
fn empty_user_message_has_no_bubble_but_nonempty_message_does(cx: &mut gpui::TestAppContext) {
    for (text, expected) in [(String::new(), false), ("そっちでやれよ".into(), true)] {
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut session = crate::root::test_session("empty-user-message", "会話", TurnStatus::Completed);
            session.turns[0].items = vec![TurnItem::UserMessage { text }];
            let mut root = crate::root::RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(cx.debug_bounds("user-message-bubble").is_some(), expected);
        drop(view);
    }
}

#[gpui::test]
fn message_meta_is_visible_only_while_hovering_a_message(cx: &mut gpui::TestAppContext) {
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut session = crate::root::test_session("message-meta-hover", "会話", TurnStatus::Completed);
        let turn = &mut session.turns[0];
        turn.started_at = Some(1_000);
        turn.completed_at = Some(2_000);
        turn.items = vec![
            TurnItem::UserMessage { text: "質問".into() },
            TurnItem::AssistantMessage { text: "回答".into() },
        ];
        let mut root = crate::root::RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(720.)));
    draw(cx);
    assert!(cx.debug_bounds("transcript-message-meta").is_none());

    let user = cx.debug_bounds("user-message-bubble").unwrap();
    cx.simulate_mouse_move(user.center(), None, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("transcript-message-meta").is_some());

    let assistant = cx.debug_bounds("assistant-message").unwrap();
    cx.simulate_mouse_move(assistant.center(), None, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("transcript-message-meta").is_some());
}
