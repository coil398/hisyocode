use super::*;

#[gpui::test]
fn transcript_detail_header_palette_and_settings_share_saved_mode(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::ui_prefs;
    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let make_session = || {
        let mut row = session_with_user("display-mode", "表示段階");
        row.turns[0].items.extend([
            TurnItem::Reasoning { text: "途中の考え".into() },
            TurnItem::Command { context: Default::default(), command: "printf test".into(), output: Some("test".into()), exit_code: Some(0), end: hisyocode_core::session::CommandEnd::Finished },
            TurnItem::AssistantMessage { text: "返答".into() },
        ]);
        row
    };
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![make_session(), session_with_user("other-display-mode", "別の会話")]);
        root.fill.prefs = ui_prefs::load(home.path());
        root.start_state_writer(home.path().to_owned());
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(1100.), px(900.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let position = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(position, gpui::Modifiers::default());
        draw(cx);
    };
    draw(cx);
    assert!(cx.debug_bounds("reasoning-text").is_none());
    click(cx, "work-log");
    assert!(cx.debug_bounds("tool-row").is_some());
    view.update(cx, |root, cx| {
        root.list.select(1);
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        root.set_transcript_detail(TranscriptDetail::Thinking).unwrap();
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        root.list.select(0);
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.selected_work_logs().is_none());
        assert!(matches!(root.presented_transcript.as_ref().unwrap().1.as_slice(),
            [_, session_list::TranscriptRow::WorkItem(0, 1, _),
                session_list::TranscriptRow::WorkLog { open: false, .. }, _]));
    });
    assert!(cx.debug_bounds("reasoning-text").is_some());
    view.update(cx, |root, cx| {
        root.set_transcript_detail(TranscriptDetail::Replies).unwrap();
        cx.notify();
    });
    draw(cx);
    click(cx, "transcript-detail");
    assert!(cx.debug_bounds("reasoning-text").is_some());
    view.read_with(cx, |root, _| {
        use session_list::TranscriptRow::{WorkItem, WorkLog};
        assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Thinking);
        assert!(root.selected_work_logs().is_none());
        assert!(matches!(root.presented_transcript.as_ref().unwrap().1.as_slice(),
            [_, WorkItem(0, 1, _), WorkLog { open: false, .. }, _]));
    });

    cx.simulate_keystrokes("ctrl-k");
    cx.simulate_input("detail.modeTools");
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(80));
    cx.run_until_parked();
    draw(cx);
    assert!(view.read_with(cx, |root, _|
        root.palette.selected_item().is_some_and(|item| item.id == "detail.modeTools")));
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert!(cx.debug_bounds("reasoning-text").is_some());
    assert!(cx.debug_bounds("transcript-code").is_some());

    // The same header wraps from Tools to Replies.
    click(cx, "transcript-detail");
    view.read_with(cx, |root, _| {
        use session_list::TranscriptRow::{Item, WorkLog};
        assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Replies);
        assert!(matches!(root.presented_transcript.as_ref().unwrap().1.as_slice(),
            [Item(0, 0), WorkLog { open: false, .. }, Item(0, 3)]));
    });

    view.update(cx, |root, cx| {
        root.dispatch("settings.open").unwrap();
        cx.notify();
    });
    draw(cx);
    click(cx, "settings-transcript-detail-Thinking");
    view.update(cx, |root, _| {
        assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Thinking);
        drop(root.state_writer.take());
    });
    let (reopened, restarted) = cx.add_window_view(|_, _| {
        let mut fill = crate::fill::FillState::default();
        fill.prefs = ui_prefs::load(home.path());
        let mut root = RootView::with_startup(vec![make_session()], fill, Settings::new());
        root.list.select(0);
        root
    });
    restarted.simulate_resize(size(px(1100.), px(900.)));
    draw(restarted);
    assert_eq!(reopened.read_with(restarted, |root, _| root.fill.prefs.transcript_detail), TranscriptDetail::Thinking);
    assert!(restarted.debug_bounds("reasoning-text").is_some());
    assert!(restarted.debug_bounds("tool-row").is_none());
}

#[gpui::test]
fn detail_message_jump_reveals_short_transcript_and_clears_on_thread_change(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session_with_user("short-jump", "最初の発言");
        row.turns[0].items.extend((0..20).map(|i| TurnItem::AssistantMessage {
            text: format!("発言 {i}"),
        }));
        let empty = session("empty-jump", "空の会話", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![row, empty]);
        root.list.select(0);
        root.focus = Focus::Composer;
        root
    });
    cx.simulate_resize(size(px(960.), px(560.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    let assert_jump = |cx: &mut gpui::VisualTestContext, item| {
        draw(cx);
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(root.detail_list_key.is_none());
            assert_eq!(root.message_jump.as_ref().unwrap().target, session_list::TranscriptRow::Item(0, item));
        });
        assert!(cx.debug_bounds("detail").unwrap().contains(
            &cx.debug_bounds("transcript-message-focus").unwrap().center()));
    };
    cx.simulate_keystrokes("alt-up");
    assert_jump(cx, 20);
    for item in (0..20).rev() {
        cx.simulate_keystrokes("alt-up");
        assert_jump(cx, item);
    }
    cx.simulate_keystrokes("alt-up");
    assert_jump(cx, 0);
    cx.simulate_keystrokes("alt-down");
    assert_jump(cx, 1);
    view.update(cx, |root, cx| {
        root.list.select(1);
        cx.notify();
    });
    draw(cx);
    cx.simulate_keystrokes("alt-up alt-down");
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.message_jump.is_none()));
}

#[gpui::test]
fn detail_message_jump_starts_at_the_viewport_after_wheel_and_click(cx: &mut gpui::TestAppContext) {
    for count in [20, 48] {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session_with_user("viewport-jump", "最初の発言");
            row.turns[0].items.extend((1..count).map(|i| TurnItem::AssistantMessage {
                text: if i < count / 2 {
                    format!("発言 {i}\n\n{}", "長い返答\n\n".repeat(4))
                } else {
                    format!("発言 {i}")
                },
            }));
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.focus = Focus::Composer;
            root
        });
        cx.simulate_resize(size(px(960.), px(560.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        let position = cx.debug_bounds("detail").unwrap().center();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(750.))),
            ..Default::default()
        });
        draw(cx);
        let top_row = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            if count > 32 {
                root.detail_list.logical_scroll_top().item_ix - 1
            } else {
                root.detail_row_tops.iter().rposition(|&y| y <= -root.detail_scroll.offset().y).unwrap()
            }
        });
        let assert_target = |cx: &mut gpui::VisualTestContext, target| {
            draw(cx);
            draw(cx);
            view.read_with(cx, |root, _| {
                assert_eq!(root.message_jump.as_ref().unwrap().target, session_list::TranscriptRow::Item(0, target));
            });
        };
        let top = top_row(cx);
        assert!((2..count - 2).contains(&top), "{count} rows, viewport starts at {top}");
        cx.simulate_keystrokes("alt-up");
        assert_target(cx, top - 1);
        cx.simulate_click(position, gpui::Modifiers::default());
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.message_jump.is_none()));
        let top = top_row(cx);
        cx.simulate_keystrokes("alt-down");
        assert_target(cx, top + 1);
    }
}

#[gpui::test]
fn detail_message_jump_resumes_tail_following_and_tracks_the_pending_echo(cx: &mut gpui::TestAppContext) {
    use session_list::TranscriptRow;
    for count in [20, 48] {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session_with_user("follow-jump", "最初の発言");
            row.turns[0].items.extend((1..count).map(|i| TurnItem::AssistantMessage {
                text: format!("発言 {i}"),
            }));
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.focus = Focus::Composer;
            root
        });
        cx.simulate_resize(size(px(960.), px(560.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let append = |cx: &mut gpui::VisualTestContext, item| {
            view.update(cx, |root, cx| {
                root.list.selected_session_mut().unwrap().turns[0].items.push(item);
                cx.notify();
            });
            draw(cx);
        };
        let assert_tail = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            if count > 32 {
                assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
            } else {
                assert_eq!(root.detail_scroll.offset().y, -root.detail_scroll.max_offset().height);
            }
        });
        let assert_target = |cx: &mut gpui::VisualTestContext, target| {
            draw(cx);
            draw(cx);
            view.read_with(cx, |root, _| {
                assert_eq!(root.message_jump.as_ref().map(|jump| jump.target.clone()), target);
            });
        };
        draw(cx);
        for _ in 0..14 {
            cx.simulate_keystrokes("alt-up");
            draw(cx);
        }
        assert_target(cx, Some(TranscriptRow::Item(0, count - 14)));
        assert!(cx.debug_bounds("transcript-latest").is_some());
        let pending = view.update(cx, |root, cx| {
            let key = root.displayed_key().unwrap();
            let pending = root.show_pending_prompt(&key, "続き", &[], false).unwrap();
            cx.notify();
            pending
        });
        assert_target(cx, None);
        assert_tail(cx);

        cx.simulate_keystrokes("alt-up");
        assert_target(cx, Some(TranscriptRow::Pending(pending)));
        append(cx, TurnItem::UserMessage { text: "続き".into() });
        assert_target(cx, Some(TranscriptRow::Item(0, count)));
        assert_tail(cx);
        append(cx, TurnItem::AssistantMessage { text: "次の返答".into() });
        assert_tail(cx);
        cx.simulate_keystrokes("alt-down");
        assert_target(cx, Some(TranscriptRow::Item(0, count + 1)));
        cx.simulate_keystrokes("alt-down");
        assert_target(cx, None);
        assert_tail(cx);
        append(cx, TurnItem::AssistantMessage { text: "最新の返答".into() });
        assert_target(cx, None);
        assert_tail(cx);

        cx.simulate_keystrokes("alt-up");
        assert_target(cx, Some(TranscriptRow::Item(0, count + 2)));
        append(cx, TurnItem::AssistantMessage { text: "新しい長い返答\n\n".repeat(30) });
        assert_tail(cx);
    }
}

pub(super) fn transcript_rows_height(cx: &mut gpui::VisualTestContext) -> gpui::Pixels {
    cx.debug_bounds("transcript-rows").unwrap().size.height
}
