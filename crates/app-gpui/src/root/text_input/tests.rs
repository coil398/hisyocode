use gpui::{InputHandler, TestAppContext};

use super::*;

#[test]
fn notion_secret_fields_mask_the_text_and_keep_byte_offsets() {
    let text = "ntn_example文字";
    for field in ["token", "client_secret"] {
        let displayed = field_display_text(InputField::NativePlugin("notion", field), text, false);
        assert_eq!(displayed, "*".repeat(text.len()));
    }
    assert_eq!(field_display_text(InputField::NativePlugin("notion", "client_id"), text, false), text);
    assert_eq!(field_display_text(InputField::GithubDraft("svc-secret"), text, false), "*".repeat(text.len()));
    assert_eq!(field_display_text(InputField::GithubDraft("svc-client"), text, false), text);
}

#[test]
fn app_ime_end_blocks_reentrant_result_and_end_messages() {
    let dispatch = std::cell::Cell::new(ImeDispatch::Idle);
    let mut draft = String::from("確定");
    {
        let _notify = ImeDispatchGuard::app_end(&dispatch).unwrap();
        if let Some(_result) = ImeDispatchGuard::native(&dispatch) {
            draft.push_str("確定");
        }
        assert!(!dispatch.get().forwards_text()); // WM_CHAR can also carry the result.
        assert!(ImeDispatchGuard::native(&dispatch).is_none()); // synthetic end
        assert!(ImeDispatchGuard::app_end(&dispatch).is_none());
    }
    assert_eq!(draft, "確定");
    assert!(ImeDispatchGuard::native(&dispatch).is_some());
}

#[test]
fn native_ime_edits_do_not_notify_imm_again() {
    let dispatch = std::cell::Cell::new(ImeDispatch::Idle);
    {
        let _native = ImeDispatchGuard::native(&dispatch).unwrap();
        assert!(ImeDispatchGuard::native(&dispatch).is_some());
        assert!(ImeDispatchGuard::app_end(&dispatch).is_none());
    }
    assert!(ImeDispatchGuard::app_end(&dispatch).is_some());
}

#[test]
fn composer_ime_detects_blur_and_draft_resets() {
    let mut state = ComposerImeState::default();
    assert_eq!(state.sync(true, false, "下書き", false), None);
    assert_eq!(state.sync(false, true, "下書き", false), Some("composer_blur"));
    assert_eq!(state.sync(false, true, "下書き", false), None);
    assert_eq!(state.sync(true, true, "", false), Some("draft_cleared"));
    assert_eq!(state.sync(true, true, "", true), None);
    assert_eq!(state.sync(true, true, "", false), Some("draft_cleared"));
    assert_eq!(state.sync(true, true, "編集中のキュー", false), Some("draft_changed"));
    assert_eq!(state.sync(false, false, "別の下書き", false), Some("composer_blur"));
    assert_eq!(state.sync(false, false, "", false), None);
}

#[test]
fn ime_diagnostics_include_punctuation_but_redact_text() {
    let symbols = "？！、。「」（）・ー～『』【】🙂";
    assert_eq!(ime_text_profile(symbols), ("symbol".into(), Some(symbols)));
    for (text, classes) in [
        ("A？9", "ascii_alnum,symbol"),
        ("かなカナｶﾅ\u{3099}ー", "kana,symbol"),
        ("漢字𠮷。", "kanji,symbol"),
        ("Ａ９é", "other_alnum"),
        ("？ \n", "control,space,symbol"),
        ("", ""),
    ] {
        assert_eq!(ime_text_profile(text), (classes.into(), None));
    }
}

#[test]
fn utf16_selection_conversion_clamps_stale_byte_offsets() {
    let text = "日本🙂";
    assert_eq!(utf16_range(text, 108..108), 4..4);
    assert_eq!(utf16_range(text, 1..8), 0..2);
    assert_eq!(utf16_range(text, 3..6), 1..2);
}

#[gpui::test]
fn stale_ime_selection_on_shorter_draft_is_clamped_before_edit(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("日本🙂");
        root.focus = Focus::Composer;
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    cx.update(|window, cx| {
        window.draw(cx).clear();
        view.update(cx, |root, _| {
            root.set_input_selection(InputField::Composer, Selection {
                anchor: 108,
                head: 4.into(),
            }, None);
        });
        let selection = input.selected_text_range(false, window, cx).unwrap();
        assert_eq!(selection.range, 1..4);
        assert!(selection.reversed);
        input.replace_text_in_range(None, "語", window, cx);
        assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 2..2);
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "日語"));

        // Cached states from before a draft transition must be safe at read time too.
        view.update(cx, |root, _| {
            root.text_input.selection.as_mut().unwrap().selection = Selection::at(108.into());
        });
        assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 2..2);
        input.replace_text_in_range(None, "🙂", window, cx);
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "日語🙂"));
    });
}

#[gpui::test]
fn windows_ime_result_leaves_the_first_ordinary_enter_available(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let session = super::super::tests::session("ime-win-key", "IME", hisyocode_core::session::TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    for (index, (preedit, result, committed_by_key)) in [("？", "？", true), ("「", "『", false)].into_iter().enumerate() {
        cx.update(|window, cx| {
            window.draw(cx).clear();
            IME_DISPATCH.with(|state| {
                let _native = ImeDispatchGuard::native(state).unwrap();
                // GPUI: GCS_COMPSTR -> mark; GCS_RESULTSTR -> replace.
                input.replace_and_mark_text_in_range(None, preedit, Some(1..1), window, cx);
                input.replace_text_in_range(None, result, window, cx);
                // END synthesizes an empty composition callback in the Windows subclass.
                input.replace_text_in_range(None, "", window, cx);
            });
        });
        if committed_by_key {
            // VK_PROCESSKEY is translated by GPUI without dispatching a command.
            cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() });
        }
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, result);
            assert_eq!(root.queue_items().len(), index);
        });
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "");
            assert_eq!(root.queue_items().len(), index + 1);
            assert_eq!(root.queue_items()[index].text, result);
        });
    }
}

#[gpui::test]
fn windows_ime_mixed_result_and_preedit_preserve_the_next_symbol_and_utf16_caret(cx: &mut TestAppContext) {
    use crate::windows_ime_composition::{dispatch_composition, CompositionEdit};

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("🙂元尾");
        root.focus = Focus::Composer;
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| {
        view.update(cx, |root, _| root.set_input_selection(InputField::Composer, Selection {
            anchor: "🙂元".len(), head: "🙂".len().into(),
        }, None));
        window.draw(cx).clear();
        let bounds = view.read(cx).text_input.painted.as_ref().unwrap().layout.bounds();
        let mut input = ElementInputHandler::new(bounds, view.clone());
        // START queries the selection, then its bounds, before COMPSTR arrives.
        let selection = input.selected_text_range(false, window, cx).unwrap();
        assert_eq!(selection.range, 2..3);
        assert!(selection.reversed);
        assert!(input.bounds_for_range(selection.range, window, cx).is_some());
        IME_DISPATCH.with(|state| {
            let _native = ImeDispatchGuard::native(state).unwrap();
            input.replace_and_mark_text_in_range(None, "「", Some(1..1), window, cx);
            assert_eq!(input.marked_text_range(window, cx), Some(2..3));
            input.replace_and_mark_text_in_range(None, "『", Some(1..1), window, cx);
            // A combined GCS_RESULTSTR | GCS_COMPSTR commits 「→『, then marks ）.
            assert_eq!(
                dispatch_composition(Some("『".into()), Some(("）".into(), Some(0..0))), |edit| {
                    match edit {
                        CompositionEdit::Commit(text) => input.replace_text_in_range(None, &text, window, cx),
                        CompositionEdit::Mark(text, caret) => {
                            input.replace_and_mark_text_in_range(None, &text, caret, window, cx);
                        }
                    }
                }),
                Some(0),
            );
            assert_eq!(input.marked_text_range(window, cx), Some(3..4));
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
            assert_eq!(view.read(cx).composer.draft, "🙂『尾");
            input.replace_text_in_range(None, "）", window, cx);
            input.replace_text_in_range(None, "", window, cx); // END
            // Direct WM_CHAR also calls replace, and identical physical inputs are retained.
            input.replace_text_in_range(None, "！", window, cx);
            input.replace_text_in_range(None, "！", window, cx);
        });
        assert_eq!(input.marked_text_range(window, cx), None);
        assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 6..6);
        assert_eq!(view.read(cx).composer.draft, "🙂『）！！尾");
    });
}

#[gpui::test]
fn windows_ime_empty_end_preserves_selection_with_or_without_preedit(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("🙂元");
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.draw(cx).clear();
        view.update(cx, |root, _| root.set_input_selection(InputField::Composer, Selection {
            anchor: "🙂元".len(), head: "🙂".len().into(),
        }, None));
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        IME_DISPATCH.with(|state| {
            let _native = ImeDispatchGuard::native(state).unwrap();
            input.replace_text_in_range(None, "", window, cx);
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 2..3);
            input.replace_and_mark_text_in_range(None, "、", None, window, cx);
            input.replace_text_in_range(None, "", window, cx);
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 2..3);
            assert_eq!(view.read(cx).composer.draft, "🙂元");
            input.replace_text_in_range(None, "。", window, cx);
        });
        assert_eq!(view.read(cx).composer.draft, "🙂。");
    });
}

#[test]
fn caret_blinks_resets_and_only_shows_in_the_active_field() {
    let mut caret = CaretBlink::default();
    assert!(!caret.visible(InputField::Composer, true));
    assert!(caret.sync(Some(InputField::Composer), true));
    assert!(caret.visible(InputField::Composer, true));
    assert!(!caret.visible(InputField::Composer, false));
    assert!(!caret.visible(InputField::Find, true));
    caret.tick();
    assert!(!caret.visible(InputField::Composer, true));
    assert!(!caret.sync(Some(InputField::Composer), true));
    caret.tick();
    assert!(caret.visible(InputField::Composer, true));
    caret.tick();
    caret.reset();
    assert!(caret.visible(InputField::Composer, true));

    assert!(caret.sync(Some(InputField::Find), true));
    assert!(!caret.visible(InputField::Composer, true));
    assert!(caret.visible(InputField::Find, true));
    assert!(caret.sync(Some(InputField::Find), false));
    caret.tick();
    assert!(!caret.visible(InputField::Find, true));
    assert!(caret.sync(Some(InputField::Find), true));
    assert!(caret.visible(InputField::Find, true));
    assert!(caret.sync(None, true));
    assert!(!caret.visible(InputField::Find, true));
}

#[test]
fn click_drag_and_shift_click_keep_a_directed_selection() {
    let text = "alpha beta";
    let (drag, click) = SelectionDrag::start(text, Selection::at(0.into()), 6.into(), 1, false);
    assert_eq!(click.range(), 6..6);
    let backwards = drag.selection(text, 2.into());
    assert_eq!(backwards.range(), 2..6);
    assert_eq!(backwards.head.byte, 2);
    let (_, extend) = SelectionDrag::start(text, backwards, 10.into(), 1, true);
    assert_eq!(extend.range(), 6..10);
}

#[test]
fn double_click_selects_a_word_by_script_and_triple_click_selects_a_paragraph() {
    let text = "alpha 日本語でテスト。\nbeta";
    let start = Selection::at(0.into());
    let (drag, word) = SelectionDrag::start(text, start, 9.into(), 2, false);
    assert_eq!(&text[word.range()], "日本語");
    assert_eq!(&text[drag.selection(text, 21.into()).range()], "日本語でテスト");
    assert_eq!(&text[drag.selection(text, 2.into()).range()], "alpha 日本語");
    let (_, line) = SelectionDrag::start(text, start, 18.into(), 3, false);
    assert_eq!(&text[line.range()], "alpha 日本語でテスト。\n");
}

#[gpui::test]
fn mouse_selection_and_clipboard_use_the_active_field(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("alpha beta");
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let (start, end) = view.read_with(cx, |root, _| {
        let rows = &root.text_input.painted.as_ref().unwrap().rows;
        let mut start = rows.position(0.into()).unwrap();
        let mut end = rows.position(5.into()).unwrap();
        start.y += rows.height / 2.;
        end.y = start.y;
        (start, end)
    });
    cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_keystrokes("ctrl-c");
    cx.update(|_, cx| {
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("alpha"));
    });
    cx.simulate_keystrokes("ctrl-x");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, " beta"));
    cx.simulate_keystrokes("end ctrl-v");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, " betaalpha"));

    cx.simulate_keystrokes("ctrl-k");
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_keystrokes("ctrl-v home shift-end ctrl-x");
    view.read_with(cx, |root, _| {
        assert!(root.palette.open);
        assert!(root.palette.query.is_empty());
        assert_eq!(root.composer.draft, " betaalpha");
    });
    cx.update(|_, cx| {
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("alpha"));
    });
}

#[gpui::test]
fn keyboard_movement_and_selection_follow_visual_wraps(cx: &mut TestAppContext) {
    let draft = "alpha beta gamma delta ".repeat(10) + "\nlast line";
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft(draft.clone());
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let (first_end, second_start, third_start) = view.read_with(cx, |root, _| {
        let rows = &root.text_input.painted.as_ref().unwrap().rows.rows;
        assert!(rows[0].soft_end && rows[1].soft_end);
        (rows[0].range.end, rows[1].range.start, rows[2].range.start)
    });
    let read_selection = |cx: &_| view.read_with(cx, |root, _| root.current_input(InputField::Composer).1);

    cx.simulate_keystrokes("ctrl-home ctrl-right shift-right");
    assert_eq!(read_selection(cx).range(), 6..7);
    cx.simulate_keystrokes("left ctrl-left end");
    assert_eq!(read_selection(cx).head, Caret { byte: first_end, upstream: true });
    cx.simulate_keystrokes("home down shift-down");
    assert_eq!(read_selection(cx).range(), second_start..third_start);
    cx.simulate_keystrokes("shift-up");
    assert_eq!(read_selection(cx).head.byte, second_start);
    cx.simulate_keystrokes("ctrl-home shift-end delete");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, draft[first_end..]));
}

#[gpui::test]
fn transcript_copies_a_selection_across_markdown_blocks(cx: &mut TestAppContext) {
    use hisyocode_core::session::{TurnItem, TurnStatus};

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = super::super::tests::session("selection", "Selection", TurnStatus::Completed);
        session.turns[0].items.push(TurnItem::AssistantMessage {
            text: "# Heading\n\nBody\n\n```sh\necho value\n```".into(),
        });
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let code = cx.debug_bounds("transcript-code-text").unwrap();
    let start = point(code.left() + px(14.), code.top() + px(12.));
    cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(point(code.left(), code.top() - px(180.)), MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(start, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_keystrokes("ctrl-c");
    cx.update(|_, cx| {
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("Heading\nBody\n"));
    });
    view.read_with(cx, |root, _| assert!(root.composer.draft.is_empty()));
}

#[gpui::test]
fn ime_replaces_a_reversed_selection_and_leaves_caret_at_commit(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("a🙂z");
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_keystrokes("left shift-left");
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    cx.update(|window, cx| {
        let selection = input.selected_text_range(false, window, cx).unwrap();
        assert_eq!(selection.range, 1..3);
        assert!(selection.reversed);
        input.replace_and_mark_text_in_range(None, "に", Some(1..1), window, cx);
        assert_eq!(input.marked_text_range(window, cx), Some(1..2));
        input.replace_text_in_range(None, "日本", window, cx);
        assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
        assert!(input.marked_text_range(window, cx).is_none());
        let mut actual = None;
        assert_eq!(input.text_for_range(0..4, &mut actual, window, cx).as_deref(), Some("a日本z"));
    });
    cx.simulate_keystrokes("b");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "a日本bz"));
    cx.update(|window, cx| {
        input.replace_text_in_range(Some(1..4), "🙂", window, cx);
        assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
    });
    cx.simulate_keystrokes("ctrl-a");
    cx.update(|window, cx| {
        input.replace_text_in_range(None, "再", window, cx);
    });
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "再"));
}

#[gpui::test]
fn text_size_scales_sidebar_and_composer_ime(cx: &mut TestAppContext) {
    use hisyocode_core::{session::TurnStatus, ui_prefs::TextSize};

    let (view, cx) = cx.add_window_view(|_, _| {
        let session = super::super::tests::session("text-size", "会話", TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.fill.prefs.text_size = TextSize::Standard;
        root.fill.sidebar.width = 180;
        root.composer.set_draft("1 行目\n2 行目");
        root.focus = Focus::Composer;
        root
    });
    cx.simulate_resize(size(px(720.), px(480.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    let measure = |cx: &mut gpui::VisualTestContext| {
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "変換中", None, window, cx);
            assert!(input.marked_text_range(window, cx).is_some());
            window.draw(cx).clear();
        });
        let row = cx.debug_bounds("thread-codex/text-size").unwrap();
        let label = cx.debug_bounds("thread-title-codex/text-size").unwrap();
        assert!(row.top() <= label.top() && label.bottom() <= row.bottom(), "{row:?} {label:?}");
        assert!(row.left() <= label.left() && label.right() <= row.right());
        let composer = cx.debug_bounds("composer").unwrap();
        let send = cx.debug_bounds("composer-send").unwrap();
        let line_height = view.read_with(cx, |root, _| {
            let painted = root.text_input.painted.as_ref().unwrap();
            assert_eq!(painted.field, InputField::Composer);
            assert!(painted.text.contains("変換中"));
            let text = painted.layout.bounds();
            let viewport = root.text_input.composer_scroll.bounds();
            assert!(viewport.top() <= text.top() && text.bottom() <= viewport.bottom() + px(0.5));
            assert!(composer.top() <= viewport.top() && viewport.bottom() <= send.top());
            assert!(send.right() <= composer.right() && send.bottom() <= composer.bottom());
            painted.layout.line_height()
        });
        cx.update(|window, cx| input.replace_text_in_range(None, "", window, cx));
        (label.size.height, line_height)
    };

    draw(cx);
    let (label_height, input_height) = measure(cx);
    view.update(cx, |root, cx| {
        root.dispatch("settings.open").unwrap();
        cx.notify();
    });
    draw(cx);
    let small_button = cx.debug_bounds("settings-text-size-small").unwrap();
    cx.simulate_click(small_button.center(), gpui::Modifiers::default());
    view.update(cx, |root, cx| {
        assert_eq!(root.fill.prefs.text_size, TextSize::Small);
        root.dispatch("settings.close").unwrap();
        cx.notify();
    });
    draw(cx);
    let small = measure(cx);

    view.update(cx, |root, cx| {
        for expected in [TextSize::Standard, TextSize::Large] {
            root.dispatch("palette.open").unwrap();
            root.type_text("文字の大きさを切り替え");
            let items = crate::palette::collect_with(
                &root.palette.query, &root.list.sessions, root.sidebar.now_ms, None, |_| None,
            );
            assert_eq!(items.first().unwrap().id, "settings.cycleTextSize");
            assert!(root.palette.apply(root.palette.generation, items));
            root.handle_key("enter").unwrap();
            assert_eq!(root.fill.prefs.text_size, expected);
        }
        cx.notify();
    });
    draw(cx);
    let large = measure(cx);

    for ((label, input), factor) in [(small, 0.9), (large, 1.1)] {
        assert!((label - label_height * factor).abs() <= px(1.), "label height {label:?}");
        assert!((input - input_height * factor).abs() <= px(0.5), "input line height {input:?}");
    }
    assert!(small.0 < label_height && label_height < large.0);
}

#[gpui::test]
fn ime_marks_updates_and_commits_without_sending(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let session = super::super::tests::session("ime", "IME", hisyocode_core::session::TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.composer.set_draft("🙂 ");
        root.focus = Focus::Composer;
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    let bounds = view.read_with(cx, |root, _| {
        root.text_input.painted.as_ref().unwrap().layout.bounds()
    });
    let mut input = ElementInputHandler::new(bounds, view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "に🙂ほん", Some(3..3), window, cx);
        assert_eq!(input.marked_text_range(window, cx), Some(3..8));
        assert_eq!(
            input.selected_text_range(false, window, cx).unwrap().range,
            6..6
        );
        let mut actual = None;
        assert_eq!(
            input
                .text_for_range(4..6, &mut actual, window, cx)
                .as_deref(),
            Some("🙂")
        );
        assert_eq!(actual, Some(4..6));
        input.replace_and_mark_text_in_range(None, "日本", None, window, cx);
        assert_eq!(input.marked_text_range(window, cx), Some(3..5));
        let before = input.bounds_for_range(3..3, window, cx).unwrap();
        let caret = input.bounds_for_range(5..5, window, cx).unwrap();
        assert!(caret.left() > before.left());
    });
    cx.update(|window, cx| window.draw(cx).clear());
    cx.update(|window, cx| {
        let before = input.bounds_for_range(3..3, window, cx).unwrap();
        let caret = input.bounds_for_range(5..5, window, cx).unwrap();
        assert!(caret.left() > before.left());
        assert_eq!(caret.top(), before.top());
    });

    cx.simulate_keystrokes("left up enter ctrl-enter");
    view.read_with(cx, |root, _| {
        assert!(root.is_composing());
        assert_eq!(root.composer.draft, "🙂 ");
        assert!(root.last_error.is_none());
    });
    cx.update(|window, cx| {
        input.replace_text_in_range(None, "日本語", window, cx);
        assert_eq!(input.marked_text_range(window, cx), None);
    });
    cx.simulate_keystrokes("enter");
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
    });
    assert_eq!(
        view.read_with(cx, |root, _| root.composer.draft.clone()),
        "🙂 日本語"
    );
    view.read_with(cx, |root, _| {
        assert!(!root.is_fresh_thread());
        assert!(root.last_error.is_none());
        assert!(root.queue.threads.is_empty());
    });
    cx.simulate_keystrokes("shift-enter");
    assert_eq!(view.read_with(cx, |root, _| root.composer.draft.clone()), "🙂 日本語\n");
    cx.simulate_keystrokes("enter");
    view.read_with(cx, |root, _| {
        assert_eq!(root.queue_items().len(), 1);
        assert_eq!(root.queue_items()[0].text, "🙂 日本語");
    });
}

#[gpui::test]
fn multiline_composer_keeps_the_caret_inside_the_viewport(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    cx.simulate_resize(gpui::size(px(960.), px(480.)));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let check_caret = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |root, _| {
            let caret = root.text_input.painted.as_ref().unwrap().caret_bounds.unwrap();
            let scroll = &root.text_input.composer_scroll;
            let viewport = scroll.bounds();
            // GPUI rounds element bounds to pixels while shaped line heights are fractional.
            assert!(caret.top() >= viewport.top() - px(0.5), "{caret:?} above {viewport:?}");
            assert!(caret.bottom() <= viewport.bottom() + px(0.5), "{caret:?} below {viewport:?}");
            scroll.offset().y
        })
    };
    for _ in 0..12 {
        cx.simulate_keystrokes("a shift-enter");
        check_caret(cx);
    }
    assert!(check_caret(cx) < px(0.));
    for _ in 0..12 {
        cx.simulate_keystrokes("up");
        check_caret(cx);
    }
    assert_eq!(check_caret(cx), px(0.));
    for _ in 0..12 {
        cx.simulate_keystrokes("down");
        check_caret(cx);
    }
    assert!(check_caret(cx) < px(0.));

    cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("貼り付け\n".repeat(5))));
    cx.simulate_keystrokes("ctrl-v");
    assert!(view.read_with(cx, |root, _| root.composer.draft.ends_with("貼り付け\n")));
    let pasted = check_caret(cx);
    cx.update(|window, cx| {
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        input.replace_and_mark_text_in_range(None, "に", None, window, cx);
        input.replace_text_in_range(None, "日本語\n確定", window, cx);
    });
    assert!(view.read_with(cx, |root, _| root.composer.draft.ends_with("日本語\n確定")));
    assert!(check_caret(cx) < pasted);
}

#[gpui::test]
fn long_paste_becomes_an_attachment_and_shift_paste_keeps_the_text(cx: &mut TestAppContext) {
    let home = std::env::temp_dir().join(format!("hisyocode-long-paste-{}", std::process::id()));
    let base = home.clone();
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(base);
        root.focus = Focus::Composer;
        root
    });
    cx.update(|window, _| window.activate_window());
    let long = "長い行\n".repeat(60);
    cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(long.clone())));
    cx.simulate_keystrokes("ctrl-v");
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "");
        let [item] = root.composer.attachments.as_slice() else { panic!("{:?}", root.composer.attachments) };
        assert_eq!(std::fs::read_to_string(&item.path).unwrap(), long);
    });
    cx.simulate_keystrokes("ctrl-shift-v");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, long));
    let _ = std::fs::remove_dir_all(&home);
}

#[gpui::test]
fn composer_navigation_paints_the_caret_after_ime_commit(cx: &mut TestAppContext) {
    #[derive(Clone, Copy)]
    enum Commit { Insert, Replace, Unmark }

    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    let cases = [Commit::Insert, Commit::Replace, Commit::Unmark].into_iter()
        .flat_map(|commit| [(commit, false), (commit, true)]);
    for (commit, trailing_enter) in cases {
        cx.update(|window, cx| {
            view.update(cx, |root, cx| {
                root.composer.set_draft("甲乙\n丙丁");
                cx.notify();
            });
            window.draw(cx).clear();
            let marked = if matches!(commit, Commit::Unmark) { "日本" } else { "に" };
            input.replace_and_mark_text_in_range(None, marked, None, window, cx);
            assert!(input.marked_text_range(window, cx).is_some());
            match commit {
                Commit::Insert => input.replace_text_in_range(None, "日本", window, cx),
                Commit::Replace => input.replace_text_in_range(Some(5..6), "日本", window, cx),
                Commit::Unmark => input.unmark_text(window, cx),
            }
            assert!(input.marked_text_range(window, cx).is_none());
            // The native end notification can follow the result or be the last event.
            input.replace_text_in_range(None, "", window, cx);
        });
        if trailing_enter {
            cx.simulate_keystrokes("enter");
        }

        let check_caret = |cx: &mut gpui::VisualTestContext, utf16: usize| {
            cx.update(|window, cx| window.draw(cx).clear());
            view.read_with(cx, |root, _| {
                assert_eq!(root.composer.draft, "甲乙\n丙丁日本");
                let painted = root.text_input.painted.as_ref().unwrap();
                let byte = byte_offset(&root.composer.draft, utf16);
                let expected = painted.rows.position(byte.into()).unwrap();
                let caret = painted.caret_bounds.unwrap();
                assert_eq!(caret.origin, expected);
                assert_eq!(root.current_input(InputField::Composer).1.range(), byte..byte);
                caret.origin
            })
        };
        let committed = check_caret(cx, 7);
        cx.simulate_keystrokes("left");
        assert!(check_caret(cx, 6).x < committed.x);
        cx.simulate_keystrokes("right");
        assert_eq!(check_caret(cx, 7), committed);
        cx.simulate_keystrokes("home");
        let second_line = check_caret(cx, 3);
        cx.simulate_keystrokes("up");
        assert!(check_caret(cx, 0).y < second_line.y);
        cx.simulate_keystrokes("down");
        assert_eq!(check_caret(cx, 3), second_line);
        cx.simulate_keystrokes("end");
        assert_eq!(check_caret(cx, 7), committed);

        let click = view.read_with(cx, |root, _| {
            let rows = &root.text_input.painted.as_ref().unwrap().rows;
            rows.position("甲".len().into()).unwrap() + point(px(0.), rows.height / 2.)
        });
        cx.simulate_click(click, gpui::Modifiers::default());
        let clicked = check_caret(cx, 1);
        assert_eq!(clicked.x, click.x);
        assert!(clicked.y < committed.y);
    }
}

#[gpui::test]
fn ime_end_restores_the_selection_and_click_uses_the_committed_layout(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("abcd");
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_keystrokes("shift-left shift-left");
    let bounds = view.read_with(cx, |root, _| root.text_input.painted.as_ref().unwrap().layout.bounds());
    let mut input = ElementInputHandler::new(bounds, view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "に", None, window, cx);
        input.replace_text_in_range(None, "", window, cx);
        input.replace_text_in_range(None, "", window, cx);
        assert!(input.marked_text_range(window, cx).is_none());
        let selection = input.selected_text_range(false, window, cx).unwrap();
        assert_eq!(selection.range, 2..4);
        assert!(selection.reversed);
    });
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "abcd"));

    let position = cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "abcdefgh", None, window, cx);
        window.draw(cx).clear();
        input.replace_text_in_range(None, "日本語", window, cx);
        let caret = input.bounds_for_range(3..3, window, cx).unwrap();
        let position = caret.origin + point(px(0.), caret.size.height / 2.);
        view.read_with(cx, |root, _| {
            let painted = root.text_input.painted.as_ref().unwrap();
            assert_eq!(painted.text.as_ref(), "ababcdefgh");
            assert_ne!(painted.rows.hit(position, true).byte, "ab日".len());
        });
        view.update(cx, |root, cx| assert!(root.on_text_edit_key("up", window, cx)));
        assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 0..0);
        position
    });
    cx.simulate_click(position, gpui::Modifiers::default());
    cx.update(|window, cx| {
        assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
        window.draw(cx).clear();
    });
    view.read_with(cx, |root, _| {
        let painted = root.text_input.painted.as_ref().unwrap();
        assert_eq!(painted.text.as_ref(), "ab日本語");
        assert_eq!(painted.caret_bounds.unwrap().origin, painted.rows.position("ab日".len().into()).unwrap());
    });
}

#[gpui::test]
fn composer_arrows_recall_history_only_at_the_outer_rows(cx: &mut TestAppContext) {
    let draft = "最初\n中間\n最後";
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("送信済み");
        root.composer.take_sent().unwrap();
        root.composer.set_draft(draft);
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let check = |cx: &gpui::VisualTestContext, text, byte| {
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, text);
            assert_eq!(root.current_input(InputField::Composer).1.head.byte, byte);
        });
    };
    cx.simulate_keystrokes("ctrl-home down");
    check(cx, draft, "最初\n".len());
    cx.simulate_keystrokes("down");
    check(cx, draft, "最初\n中間\n".len());
    cx.simulate_keystrokes("up up shift-up");
    check(cx, draft, 0);
    cx.simulate_keystrokes("up");
    check(cx, "送信済み", "送信済み".len());
    cx.simulate_keystrokes("down");
    check(cx, draft, draft.len());
}

#[gpui::test]
fn native_ascii_is_inserted_once_per_key(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_keystrokes("a b shift-c");
    view.read_with(cx, |root, _| {
        assert_eq!(root.focus, Focus::Composer);
        assert_eq!(root.composer.draft, "abC");
    });
}

#[gpui::test]
fn native_text_follows_the_focused_field(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    for field in [
        InputField::Palette,
        InputField::Find,
        InputField::Model,
        InputField::ForkBranch,
        InputField::Folder,
    ] {
        cx.update(|window, cx| {
            view.update(cx, |root, cx| {
                match field {
                    InputField::Palette => root.dispatch("palette.open").unwrap(),
                    InputField::Find => root.dispatch("find.open").unwrap(),
                    InputField::Model => root.open_model_picker(),
                    InputField::Folder => {
                        root.new_thread.open = true;
                        root.new_thread.cwd = "/existing".into();
                        root.open_folder_picker();
                    }
                    InputField::ForkBranch => {
                        root.fork_dialog = Some(super::super::ForkDialog {
                            use_worktree: true, branch: String::new(), git_available: true,
                            current_branch: Some("main".into()), base_branch: Some("main".into()),
                            branches: vec!["main".into()],
                        });
                        root.focus = Focus::ForkBranch;
                        root.ensure_focus(cx).focus(window);
                    }
                    _ => unreachable!(),
                }
                cx.notify();
            });
            crate::ui_diagnostics::draw_for_bounds(window, cx);
        });
        cx.simulate_keystrokes("x");
        view.read_with(cx, |root, _| {
            assert_eq!(root.committed_input(field), "x");
            assert!(root.composer.draft.is_empty());
        });
        if field == InputField::ForkBranch {
            view.update(cx, |root, _| root.fork_dialog = None);
        }
    }
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "横浜", None, window, cx);
        input.unmark_text(window, cx);
        assert_eq!(input.marked_text_range(window, cx), None);
    });
    assert_eq!(
        view.read_with(cx, |root, _| root.picker.query.clone()),
        "x横浜"
    );
}

#[test]
fn composition_highlights_separates_selected_clause() {
    let value = Composition {
        field: InputField::Composer,
        text: "あいうえお".into(),
        marked: 3..12,
        selection: 6..9,
    };
    let theme = Theme::DARK;
    let hl = composition_highlights(&value, theme, rgb(theme.fg[0]));
    assert_eq!(hl.len(), 3);
    assert_eq!(hl[0].0, 3..6);
    assert!(hl[0].1.background_color.is_none());
    assert_eq!(hl[0].1.underline.as_ref().unwrap().thickness, px(1.));
    assert_eq!(hl[1].0, 6..9);
    assert!(hl[1].1.background_color.is_some());
    assert_eq!(hl[1].1.underline.as_ref().unwrap().thickness, px(2.));
    assert_eq!(hl[2].0, 9..12);
    assert!(hl[2].1.background_color.is_none());
    assert_eq!(hl[2].1.underline.as_ref().unwrap().thickness, px(1.));
}

#[test]
fn composer_markdown_keeps_ime_underlines_and_selected_clause_color() {
    let value = Composition {
        field: InputField::Composer,
        text: "`日本語`".into(),
        marked: 1..10,
        selection: 4..7,
    };
    let theme = Theme::DARK;
    let markdown = composer_markdown::highlights(&value.text);
    let ime = composition_highlights(&value, theme, rgb(theme.fg[0]));
    let runs = composer_markdown::text_runs(
        value.text.len(), &TextStyle::default(), theme, &markdown, &ime,
    );
    assert_eq!(runs.iter().map(|run| run.len).collect::<Vec<_>>(), [1, 3, 3, 3, 1]);
    for (run, (_, ime)) in runs[1..4].iter().zip(ime) {
        assert_eq!(run.font.family, crate::theme::font_mono());
        assert_eq!(run.underline, ime.underline);
        assert_eq!(run.background_color, ime.background_color.or(Some(rgb(theme.log).into())));
    }
    assert_eq!(runs[0].color, rgb(theme.fg[2]).into());
}

#[gpui::test]
fn composer_markdown_toggle_preserves_selection_and_sent_source(cx: &mut TestAppContext) {
    let source = "**太字** と `code`";
    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.composer_wysiwyg = true;
        root.composer.set_draft(source);
        root
    });
    cx.simulate_resize(size(px(970.), px(560.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    draw(cx);
    cx.simulate_keystrokes("ctrl-home shift-right shift-right");
    draw(cx);
    let selected = view.read_with(cx, |root, _| {
        let painted = root.text_input.painted.as_ref().unwrap();
        assert!(painted.markdown_theme.is_some());
        assert_eq!(painted.text, source);
        root.current_input(InputField::Composer).1.range()
    });
    assert_eq!(selected, 0..2);

    let check_mode = |cx: &mut gpui::VisualTestContext, enabled| {
        view.read_with(cx, |root, _| {
            assert_eq!(root.fill.prefs.composer_wysiwyg, enabled);
            let painted = root.text_input.painted.as_ref().unwrap();
            assert_eq!(painted.markdown_theme.is_some(), enabled);
            assert_eq!(painted.text, source);
            assert_eq!(root.current_input(InputField::Composer).1.range(), selected);
            assert_eq!(root.composer.message().unwrap(), source);
            let toast = root.sidebar.visible_toast().unwrap();
            assert_eq!(toast.message, if enabled {
                "入力欄の書式表示をオンにしました"
            } else {
                "入力欄の書式表示をオフにしました"
            });
            assert!(!toast.undoable);
        });
        assert!(cx.debug_bounds("undo-toast").is_some());
    };
    for enabled in [false, true] {
        let trigger = cx.debug_bounds("composer-actions").unwrap();
        cx.simulate_click(trigger.center(), gpui::Modifiers::default());
        draw(cx);
        let row = cx.debug_bounds("composer.toggleWysiwyg").unwrap();
        cx.simulate_click(row.center(), gpui::Modifiers::default());
        draw(cx);
        check_mode(cx, enabled);
    }
    for enabled in [false, true] {
        view.update(cx, |root, cx| {
            root.dispatch("palette.open").unwrap();
            root.palette.edit_query("入力欄の書式表示を切り替え".into());
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.palette.selected_item().unwrap().id, "composer.toggleWysiwyg");
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        check_mode(cx, enabled);
    }
    view.update(cx, |root, _| assert_eq!(root.composer.take_sent().unwrap(), source));
}

#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn ime_question_mark_commit_swallows_a_keydown_delayed_past_keyup(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let session = super::super::tests::session("ime-question", "IME", hisyocode_core::session::TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    let enter_up = gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() };
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "？", None, window, cx);
    });
    // 予測候補が開き、最初の Enter で閉じる。IME が処理するので押下は届かない。
    cx.simulate_event(enter_up.clone());
    view.read_with(cx, |root, _| {
        assert!(root.is_composing());
        assert!(root.composer.draft.is_empty());
        assert!(root.queue_items().is_empty());
    });
    // 二度目の Enter で確定し、解放と遅れて届く押下を順に渡す。
    cx.update(|window, cx| {
        input.replace_text_in_range(None, "？", window, cx);
        input.replace_text_in_range(None, "", window, cx);
        assert!(input.marked_text_range(window, cx).is_none());
    });
    cx.simulate_event(enter_up);
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.simulate_keystrokes("enter");
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "？");
        assert!(root.queue_items().is_empty());
    });
    cx.simulate_keystrokes("enter");
    view.read_with(cx, |root, _| {
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.queue_items().len(), 1);
        assert_eq!(root.queue_items()[0].text, "？");
    });
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn mac_ime_commit_guards_only_the_keydown_of_the_commit(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let session = super::super::tests::session("ime-mac", "IME", hisyocode_core::session::TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    // IME が確定の押下をアプリへ渡す場合は、同じイベントで届く押下だけを止める。
    cx.update(|window, cx| {
        window.draw(cx).clear();
        input.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
        input.replace_text_in_range(None, "日本", window, cx);
    });
    cx.simulate_keystrokes("enter");
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "日本");
        assert!(root.queue_items().is_empty());
    });
    // 確定の押下を IME が処理した場合、あとから押した Enter はそのまま送る。
    cx.update(|window, cx| {
        window.draw(cx).clear();
        input.replace_and_mark_text_in_range(None, "ご", None, window, cx);
        input.replace_text_in_range(None, "語", window, cx);
    });
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.simulate_keystrokes("enter");
    view.read_with(cx, |root, _| {
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.queue_items().len(), 1);
        assert_eq!(root.queue_items()[0].text, "日本語");
    });
}

#[gpui::test]
fn candidate_click_commit_guards_at_most_one_keydown(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let session = super::super::tests::session("ime-candidate", "IME", hisyocode_core::session::TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    for (index, preceding_key) in [None, Some("left")].into_iter().enumerate() {
        cx.update(|window, cx| {
            window.draw(cx).clear();
            // 候補のクリックは IME ウィンドウ内で処理され、アプリには確定だけが届く。
            input.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
            input.replace_text_in_range(None, "日本", window, cx);
        });
        if let Some(key) = preceding_key {
            cx.simulate_keystrokes(key);
        } else {
            cx.simulate_keystrokes("enter");
            view.read_with(cx, |root, _| {
                assert_eq!(root.composer.draft, "日本");
                assert!(root.queue_items().is_empty());
            });
        }
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.queue_items().len(), index + 1);
            assert_eq!(root.queue_items()[index].text, "日本");
        });
    }
}

#[gpui::test]
fn ime_commit_guard_clears_when_focus_leaves_the_composer(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    cx.update(|window, cx| {
        view.update(cx, |root, _| root.focus = Focus::List);
        window.draw(cx).clear();
        input.replace_and_mark_text_in_range(None, "仮", None, window, cx);
        input.replace_text_in_range(None, "仮", window, cx);
        window.draw(cx).clear();
        view.read_with(cx, |root, _| {
            assert_eq!(root.focus, Focus::Composer);
            assert!(root.recent_composition_end(InputField::Composer));
        });
        view.update(cx, |root, _| root.focus = Focus::List);
        window.draw(cx).clear();
        view.update(cx, |root, _| root.focus = Focus::Composer);
        window.draw(cx).clear();
        assert!(!view.update(cx, |root, cx| root.ime_commit_key("enter", cx)));
    });
}

#[gpui::test]
fn ime_cancel_guards_trailing_escape_and_range_empty_deletes_range(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("abcd");
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "仮", None, window, cx);
        input.replace_text_in_range(None, "", window, cx);
        assert!(input.marked_text_range(window, cx).is_none());
    });
    cx.update(|_, cx| {
        assert!(!view.update(cx, |root, cx| root.ime_commit_key("shift", cx)));
        assert!(view.update(cx, |root, cx| root.ime_commit_key("escape", cx)));
    });
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(Some(1..3), "", None, window, cx);
        assert!(input.marked_text_range(window, cx).is_none());
    });
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "ad"));
}

#[gpui::test]
fn text_undo_and_redo_fall_back_to_thread_undo_when_empty(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("");
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    cx.update(|window, cx| {
        assert!(!view.update(cx, |root, cx| root.on_text_edit_key("ctrl-z", window, cx)));
    });
    cx.simulate_keystrokes("a b c backspace");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "ab"));
    cx.simulate_keystrokes("ctrl-z");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "abc"));
    cx.simulate_keystrokes("ctrl-z");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "ab"));
    cx.simulate_keystrokes("ctrl-shift-z");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "abc"));
    cx.update(|window, cx| {
        view.update(cx, |root, _| {
            let _ = root.composer.take_sent();
        });
        assert!(!view.update(cx, |root, cx| root.on_text_edit_key("ctrl-z", window, cx)));
        assert!(view.update(cx, |root, cx| root.on_text_edit_key("ctrl-shift-z", window, cx)));
    });
}
