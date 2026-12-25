use super::*;

#[gpui::test]
fn plain_work_log_toggle_keeps_the_tail_visible(cx: &mut gpui::TestAppContext) {
    check_work_log_toggle_follows_tail(cx, 12, false);
}

#[gpui::test]
fn virtual_work_log_toggle_keeps_the_tail_visible(cx: &mut gpui::TestAppContext) {
    check_work_log_toggle_follows_tail(cx, 36, true);
}

fn check_work_log_toggle_follows_tail(cx: &mut gpui::TestAppContext, messages: usize, virtualized: bool) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("work-tail", "作業", TurnStatus::Completed);
        row.turns[0].items.push(TurnItem::OtherTool { name: "先頭のツール".into() });
        row.turns[0].items.extend((0..messages).map(|index| TurnItem::AssistantMessage {
            text: format!("発言 {index}"),
        }));
        row.turns[0].items.extend((0..8).map(|index| TurnItem::OtherTool { name: format!("tool {index}") }));
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(900.), px(470.)));
    draw(cx);
    let assert_end = |cx: &mut gpui::VisualTestContext| {
        view.read_with(cx, |root, _| {
            assert_eq!(root.detail_list_key.is_some(), virtualized);
            if virtualized {
                assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
            } else {
                assert_eq!(root.detail_scroll.offset().y, -root.detail_scroll.max_offset().height);
            }
        });
    };
    let detail = cx.debug_bounds("detail").unwrap();
    let wheel = |cx: &mut gpui::VisualTestContext, delta| {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: detail.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        });
        draw(cx);
    };
    assert_end(cx);
    wheel(cx, 5.);
    assert!(cx.debug_bounds("transcript-latest").is_some());
    let work = cx.debug_bounds("work-log").unwrap();
    let latest = cx.debug_bounds("transcript-latest").unwrap();
    let click = gpui::point(work.left() + px(12.), work.center().y);
    assert!(work.contains(&click));
    assert!(!latest.contains(&click));
    cx.simulate_click(click, gpui::Modifiers::default());
    draw(cx);
    assert_end(cx);
    assert!(cx.debug_bounds("tool-row").is_some());
    let work = cx.debug_bounds("work-log").unwrap().center();
    cx.simulate_click(work, gpui::Modifiers::default());
    draw(cx);
    assert_end(cx);
    wheel(cx, 3000.);
    assert!(cx.debug_bounds("transcript-latest").is_some());
    view.update(cx, |root, cx| {
        let key = session_list::WorkLogKey::at_item(&root.transcript_session().unwrap().turns[0], 0);
        root.toggle_work_log(key, false);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("transcript-latest").is_some());
}

#[gpui::test]
fn typing_sending_and_reconciling_preserve_open_work_logs_and_scroll(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, ItemPhase, ThreadEvent, TurnOutcome};
    use hisyocode_core::event_replay::session_from_events;
    use session_list::TranscriptRow;

    let text = "follow up";
    let mut live = LivePanel::fake(FakeScript::new("work-log-follow-up"));
    live.cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let thread = live.start().unwrap();
    let event = |seq, event| ThreadEvent {
        thread_id: thread.clone(), seq, at_ms: 1_000 + seq, event,
    };
    let start = |seq, id: &str| event(seq, AgentEvent::TurnStarted { turn_id: id.into() });
    let item = |seq, id: &str, kind, text: &str| event(seq, AgentEvent::Item {
        turn_id: id.into(), item_id: format!("item-{seq}"), phase: ItemPhase::Completed,
        kind, text: text.into(), exit_code: None, outcome: None,
    });
    let tool = |seq, id| item(seq, id, ItemKind::Other { name: "test tool".into() }, "test tool");
    let mut events = vec![start(1, "old")];
    events.extend((2..42).map(|seq| item(seq, "old", ItemKind::AgentMessage, "Earlier reply")));
    events.extend([
        tool(42, "old"),
        event(43, AgentEvent::TurnCompleted { turn_id: "old".into(), outcome: TurnOutcome::Completed }),
        start(44, "active"),
        tool(45, "active"),
        item(46, "active", ItemKind::AgentMessage, "Working"),
        tool(47, "active"),
    ]);
    let initial = session_from_events(&thread.0, None, &events);
    let key = ThreadKey::of(&initial);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![initial]);
        root.live = live;
        root.list.select(0);
        root.composer.send_mode = "now".into();
        root.focus = Focus::Composer;
        root
    });
    cx.simulate_resize(size(px(960.), px(670.)));
    draw_work_log_test(cx);
    let groups = |root: &RootView| root.detail_rows.iter().filter_map(|row| match row {
        TranscriptRow::WorkLog { key, open, .. } => Some((*key, *open)),
        _ => None,
    }).collect::<Vec<_>>();
    let top = gpui::ListOffset { item_ix: 12, offset_in_item: px(4.) };
    let assert_scroll = |root: &RootView| {
        let actual = root.detail_list.logical_scroll_top();
        assert_eq!((actual.item_ix, actual.offset_in_item), (top.item_ix, top.offset_in_item));
    };
    view.update(cx, |root, cx| {
        root.detail_list.scroll_to(top);
        let initial = groups(root);
        assert_eq!(initial.iter().map(|(_, open)| *open).collect::<Vec<_>>(), [false, false, false]);
        root.toggle_work_log(initial[0].0, false);
        cx.notify();
    });
    draw_work_log_test(cx);
    let expected = view.read_with(cx, |root, _| groups(root));
    assert_eq!(expected.iter().map(|(_, open)| *open).collect::<Vec<_>>(), [true, false, false]);

    view.update(cx, |root, cx| {
        root.type_text(text);
        root.notify_text_input(Some(InputField::Composer), cx);
        assert_eq!(root.composer.draft, text);
    });
    draw_work_log_test(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(groups(root), expected);
        assert_scroll(root);
        assert!(root.pending_prompts.is_empty());
    });
    view.update(cx, |root, cx| {
        root.dispatch("composer.send").unwrap();
        assert!(root.composer.draft.is_empty());
        cx.notify();
    });
    draw_work_log_test(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(groups(root), expected);
        assert_scroll(root);
        assert!(matches!(root.detail_rows.last(), Some(TranscriptRow::Pending(_))));
    });

    // Read the entire transcript again after the provider echoes the prompt.
    events.extend([
        event(48, AgentEvent::TurnCompleted { turn_id: "active".into(), outcome: TurnOutcome::Completed }),
        start(49, "next"),
        item(50, "next", ItemKind::UserMessage, text),
        tool(51, "next"),
    ]);
    view.update(cx, |root, cx| {
        *root.list.selected_session_mut().unwrap() = session_from_events(&thread.0, None, &events);
        cx.notify();
    });
    draw_work_log_test(cx);
    view.read_with(cx, |root, _| {
        let actual = groups(root);
        assert_eq!(&actual[..3], &expected);
        assert!(!actual[3].1);
        assert!(!expected.iter().any(|(key, _)| *key == actual[3].0));
        assert_scroll(root);
        assert!(!root.pending_prompts.contains_key(&key));
    });
}

#[gpui::test]
fn a_reloaded_work_log_keeps_its_choice_when_earlier_groups_merge(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = work_log_test_root(TurnStatus::Completed);
        let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
        turn.items = vec![
            TurnItem::OtherTool { name: "first".into() },
            TurnItem::AssistantMessage { text: "first boundary".into() },
            TurnItem::OtherTool { name: "second".into() },
            TurnItem::AssistantMessage { text: "second boundary".into() },
            TurnItem::OtherTool { name: "third".into() },
        ];
        turn.event_ids.turn = Some(11);
        turn.event_ids.work_items = [(0, (12, 0)), (2, (14, 0)), (4, (16, 0))].into();
        root
    });
    draw_work_log_test(cx);
    let key = view.read_with(cx, |root, _| {
        session_list::WorkLogKey::at_item(&root.transcript_session().unwrap().turns[0], 4)
    });
    view.update(cx, |root, cx| {
        root.toggle_work_log(key, false);
        cx.notify();
    });
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false, false, true]);

    view.update(cx, |root, cx| {
        let session = root.list.selected_session_mut().unwrap();
        let mut reloaded = session.clone();
        let turn = &mut reloaded.turns[0];
        turn.items.remove(1);
        turn.event_ids.work_items = [(0, (12, 0)), (1, (14, 0)), (3, (16, 0))].into();
        assert_eq!(session_list::WorkLogKey::at_item(turn, 3), key);
        *session = reloaded;
        cx.notify();
    });
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false, true]);
}

#[gpui::test]
fn manually_opened_work_log_survives_the_next_turn_and_replayed_prompt(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| work_log_test_root(TurnStatus::Completed));
    draw_work_log_test(cx);
    let header = cx.debug_bounds("work-log").unwrap().center();
    cx.simulate_click(header, gpui::Modifiers::default());
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true]);

    view.update(cx, |root, cx| {
        let session = root.list.selected_session_mut().unwrap();
        let mut replayed = session.clone();
        replayed.turns[0].items.insert(0, TurnItem::UserMessage { text: "再読込した指示".into() });
        replayed.turns.push(work_log_test_turn(1, TurnStatus::Running));
        *session = replayed;
        cx.notify();
    });
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true, false]);
    complete_work_log_test_turn(&view, cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true, false]);
}

#[gpui::test]
fn manually_closed_running_work_log_stays_closed_at_completion(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| work_log_test_root(TurnStatus::Running));
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
    let header = cx.debug_bounds("work-log").unwrap().center();
    cx.simulate_click(header, gpui::Modifiers::default());
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true]);
    let header = cx.debug_bounds("work-log").unwrap().center();
    cx.simulate_click(header, gpui::Modifiers::default());
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
    complete_work_log_test_turn(&view, cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
    assert_eq!(transcript_rows_height(cx), cx.debug_bounds("work-log").unwrap().size.height);
}

#[gpui::test]
fn collapsed_work_log_keeps_its_height_after_completion_and_the_next_turn(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = work_log_test_root(TurnStatus::Running);
        root.list.selected_session_mut().unwrap().turns[0].items.splice(0..0,
            (0..8).map(|index| TurnItem::AssistantMessage { text: format!("発言 {index}") }));
        root
    });
    cx.simulate_resize(size(px(900.), px(340.)));
    draw_work_log_test(cx);
    let assert_at_bottom = |cx: &mut gpui::VisualTestContext| {
        view.read_with(cx, |root, _| {
            let max = root.detail_scroll.max_offset().height;
            assert!(max > px(0.));
            assert_eq!(root.detail_scroll.offset().y, -max);
        });
    };
    let before = transcript_rows_height(cx);
    assert!(cx.debug_bounds("work-log-more").is_none());
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
    assert_at_bottom(cx);
    complete_work_log_test_turn(&view, cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
    assert_eq!(transcript_rows_height(cx), before);
    assert_at_bottom(cx);
    view.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().turns.push(work_log_test_turn(1, TurnStatus::Running));
        cx.notify();
    });
    draw_work_log_test(cx);
    assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false, false]);
}

fn work_log_test_turn(index: u32, status: TurnStatus) -> Turn {
    let mut turn = session("unused", "作業", status).turns.remove(0);
    turn.index = index;
    turn.started_at = Some(10 + u64::from(index));
    turn.items = (0..7).map(|i| TurnItem::OtherTool { name: format!("ツール {i}") }).collect();
    turn
}

pub(super) fn work_log_test_root(status: TurnStatus) -> RootView {
    let mut thread = session("work-log-states", "作業", status.clone());
    thread.turns[0] = work_log_test_turn(0, status);
    let mut root = RootView::with_sessions(vec![thread]);
    root.list.select(0);
    root
}

fn draw_work_log_test(cx: &mut gpui::VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

fn complete_work_log_test_turn(view: &gpui::Entity<RootView>, cx: &mut gpui::VisualTestContext) {
    view.update(cx, |root, cx| {
        let turn = root.list.selected_session_mut().unwrap().turns.last_mut().unwrap();
        turn.status = TurnStatus::Completed;
        turn.completed_at = Some(20);
        cx.notify();
    });
    draw_work_log_test(cx);
}

fn work_log_open_states(root: &RootView) -> Vec<bool> {
    session_list::transcript_rows(root.transcript_session().unwrap(), TranscriptDetail::Replies, None, root.selected_work_logs())
        .iter().filter_map(|row| match row {
            session_list::TranscriptRow::WorkLog { open, .. } => Some(*open),
            _ => None,
        }).collect()
}

#[gpui::test]
fn thinking_disclosure_collapses_and_progress_disappears_when_the_turn_ends(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("progress", "進捗", TurnStatus::Running);
        row.turns[0].items.push(TurnItem::Reasoning { text: "次の手順を確認する。".into() });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("reasoning-block").is_none());
    assert!(cx.debug_bounds("turn-progress").is_some());
    let header = cx.debug_bounds("work-log").unwrap().center();
    cx.simulate_click(header, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let disclosure = cx.debug_bounds("reasoning-block").unwrap();
    assert!(cx.debug_bounds("reasoning-text").is_none());
    assert!(cx.debug_bounds("turn-progress").is_some());
    cx.simulate_click(disclosure.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("reasoning-text").is_some());

    view.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Completed;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(transcript_rows_height(cx) > cx.debug_bounds("work-log").unwrap().size.height);
    view.read_with(cx, |root, _| {
        assert!(root.progress_turn().is_none());
        assert_eq!(root.expanded_reasoning.iter().map(|key| key.2).collect::<Vec<_>>(), [true]);
    });
}

#[gpui::test]
fn conversation_work_log_and_tool_row_open_by_click_and_enter(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("disclosure", "ツール", TurnStatus::Completed);
        row.turns[0].items.extend([
            TurnItem::OtherTool { name: "Read".into() },
            TurnItem::Command {
                context: Default::default(),
                command: "echo hello\necho again".into(),
                exit_code: Some(0),
                output: Some("hello\nagain\n".into()),
                end: hisyocode_core::session::CommandEnd::Finished,
            },
        ]);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.focus = Focus::List;
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("work-log").is_some());
    assert!(cx.debug_bounds("tool-row").is_none());
    // The composer attachment and voice buttons are in the same tab order as the disclosures.
    cx.simulate_keystrokes(&format!("{}enter", "tab ".repeat(29)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(view.read_with(cx, |root, _| root.selected_work_logs().unwrap().choices.len()), 1);
    let row = cx.debug_bounds("tool-row").unwrap();
    assert!(cx.debug_bounds("transcript-code").is_none());

    cx.simulate_click(row.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("transcript-code").is_some());
    assert_eq!(view.read_with(cx, |root, _| root.expanded_tools.len()), 1);
    cx.simulate_keystrokes("enter");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(view.read_with(cx, |root, _| root.expanded_tools.is_empty()));
}

#[gpui::test]
fn active_work_log_keeps_its_toggle_during_streaming_and_reveals_older_entries(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("active-work", "作業", TurnStatus::Running);
        row.turns[0].items.extend([
            TurnItem::UserMessage { text: "確認して".into() },
            TurnItem::Reasoning { text: "古い検索対象".into() },
        ]);
        row.turns[0].items.extend((0..4).map(|index| TurnItem::OtherTool { name: format!("tool {index}") }));
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("tool-row").is_none());
    let header = cx.debug_bounds("work-log").unwrap().center();
    cx.simulate_click(header, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("work-log-more").is_some());
    assert!(cx.debug_bounds("reasoning-block").is_none());
    let preview_height = transcript_rows_height(cx);
    let header = cx.debug_bounds("work-log").unwrap();
    cx.simulate_click(header.center(), gpui::Modifiers::default());
    view.update(cx, |root, cx| {
        let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
        turn.items.push(TurnItem::OtherTool { name: "latest tool".into() });
        let key = session_list::WorkLogKey::at_item(turn, 1);
        assert_eq!(root.selected_work_logs().unwrap().choices[&key].open, Some(false));
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let collapsed_height = transcript_rows_height(cx);
    assert!(collapsed_height < preview_height);

    view.update(cx, |root, cx| {
        root.handle_key("ctrl-f").unwrap();
        root.type_text("古い検索対象");
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("reasoning-text").is_some());
    assert!(transcript_rows_height(cx) > preview_height);

    view.update(cx, |root, cx| {
        root.handle_key("escape").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(transcript_rows_height(cx), collapsed_height);
    let header = cx.debug_bounds("work-log").unwrap();
    cx.simulate_click(header.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let more = cx.debug_bounds("work-log-more").unwrap();
    let preview_height = transcript_rows_height(cx);
    cx.simulate_click(more.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(transcript_rows_height(cx) > preview_height);
    assert!(cx.debug_bounds("reasoning-block").is_some());

    view.update(cx, |root, cx| {
        let home = tempfile::tempdir().unwrap();
        root.start_state_writer(home.path().to_owned());
        root.dispatch("detail.modeTools").unwrap();
        drop(root.state_writer.take());
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("reasoning-text").is_some());
    assert!(cx.debug_bounds("transcript-code").is_some());
}

#[gpui::test]
fn hooks_are_hidden_in_the_transcript_and_expand_in_the_right_panel(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("hook-log", "フック", TurnStatus::Running);
        row.agent = AgentKind::Claude;
        row.turns[0].items.push(TurnItem::UserMessage { text: "質問".into() });
        row.turns[0].items.push(TurnItem::Hook(hisyocode_core::session::HookRun {
            event: "PreToolUse".into(), label: "PreToolUse:Bash".into(),
            status: hisyocode_core::agent::HookStatus::Blocked, exit_code: Some(2),
            output: "blocked by hook".into(), at: Some(1000), source: None, duration_ms: None,
        }));
        row.turns[0].items.push(TurnItem::HookContext(hisyocode_core::session::HookContext {
            event: "UserPromptSubmit".into(),
            text: "日本語で答えてください".into(),
        }));
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    assert!(cx.debug_bounds("tool-row").is_none());
    assert!(cx.debug_bounds("work-log").is_none());
    view.read_with(cx, |root, _| {
        let session = root.list.selected_session().unwrap();
        assert!(session_list::transcript_rows(session, TranscriptDetail::Tools, None, None).iter().all(|row| {
            matches!(row, session_list::TranscriptRow::Item(0, 0))
        }));
    });
    view.update(cx, |root, cx| {
        root.show_panel_tab(right_panel::PanelTab::Hooks);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("hook-run-output").is_none());
    let hook = cx.debug_bounds("hook-run-toggle").unwrap().center();
    cx.simulate_click(hook, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("hook-run-output").is_some());
    assert!(cx.debug_bounds("work-log").is_none());
    view.update(cx, |root, cx| {
        root.show_panel_tab(right_panel::PanelTab::Prompts);
        cx.notify();
    });
    draw(cx);
    let prompt = cx.debug_bounds("prompt-turn").unwrap().center();
    cx.simulate_click(prompt, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("prompt-hook-event").is_some());
    assert!(cx.debug_bounds("prompt-turn-text").is_some());
    assert!(cx.debug_bounds("work-log").is_none());
}

#[gpui::test]
fn virtual_work_log_remeasures_disclosures_and_follows_the_bottom(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("virtual-work", "作業", TurnStatus::Running);
        row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
            text: format!("発言 {index}"),
        }));
        row.turns[0].items.push(TurnItem::Reasoning { text: "古い検索対象".into() });
        row.turns[0].items.extend((0..4).map(|index| TurnItem::Command {
            context: Default::default(),
            command: format!("echo {index}"),
            exit_code: Some(0),
            output: Some("結果\n".repeat(4)),
            end: hisyocode_core::session::CommandEnd::Finished,
        }));
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let offset = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        (root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count())
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    assert_eq!(offset(cx), (42, 42));
    let header = cx.debug_bounds("work-log").unwrap().center();
    cx.simulate_click(header, gpui::Modifiers::default());
    draw(cx);
    assert_eq!(offset(cx), (47, 47));
    let header = cx.debug_bounds("work-log").unwrap();
    let tool = cx.debug_bounds("tool-row").unwrap();
    assert!(cx.debug_bounds("work-log-more").is_some());
    assert!(cx.debug_bounds("reasoning-block").is_none());

    cx.simulate_click(tool.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("transcript-code").is_some());
    assert!(cx.debug_bounds("work-log").unwrap().top() < header.top());
    assert_eq!(offset(cx), (47, 47));
    let tool = cx.debug_bounds("tool-row").unwrap();
    cx.simulate_click(tool.center(), gpui::Modifiers::default());
    draw(cx);
    assert_eq!(cx.debug_bounds("work-log"), Some(header));

    cx.simulate_click(header.center(), gpui::Modifiers::default());
    draw(cx);
    assert_eq!(offset(cx), (42, 42));
    view.update(cx, |root, cx| {
        root.handle_key("ctrl-f").unwrap();
        root.type_text("古い検索対象");
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    draw(cx);
    let reason = cx.debug_bounds("reasoning-text").unwrap();
    assert!(reason.top() >= cx.debug_bounds("detail").unwrap().top());
    assert_eq!(offset(cx).1, 47);

    view.update(cx, |root, cx| {
        root.handle_key("escape").unwrap();
        root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::AssistantMessage {
            text: "最新の発言".into(),
        });
        cx.notify();
    });
    draw(cx);
    assert_eq!(offset(cx), (43, 43));
}

#[gpui::test]
fn streaming_work_log_keeps_the_reader_on_an_older_entry(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("long-work", "作業", TurnStatus::Running);
        row.turns[0].items.extend((0..40).map(|index| TurnItem::OtherTool {
            name: format!("tool {index}"),
        }));
        let key = session_list::WorkLogKey::at_item(&row.turns[0], 0);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.toggle_work_log(key, false);
        root.show_all_work_log_entries(key);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, cx| {
        assert_eq!(root.detail_list.item_count(), 42);
        root.detail_list.scroll_to(gpui::ListOffset { item_ix: 9, offset_in_item: px(3.) });
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::OtherTool {
            name: "latest tool".into(),
        });
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        let top = root.detail_list.logical_scroll_top();
        assert_eq!((top.item_ix, top.offset_in_item), (9, px(3.)));
        assert_eq!(root.detail_list.item_count(), 43);
    });
    assert!(cx.debug_bounds("transcript-latest").is_some());
}
