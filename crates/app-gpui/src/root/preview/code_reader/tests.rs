use std::path::PathBuf;
use std::sync::Arc;

use gpui::{AppContext, px, size};
use hisyocode_core::text::file_view::Kind;
use hisyocode_core::ui_prefs::SplitAxisPref;

use super::store::{
    CodeReaderStore, JumpStack, MAX_JUMP_STACK, PaneId, ReaderTab, SplitAxis,
    line_token_highlights,
};
use super::highlight::{TokenKind, fast_fallback_line};
use crate::root::panel::right_panel::PanelTab;
use crate::root::root_regions::NotifyCount;
use crate::root::{RootView, tests::session};
use crate::theme::Theme;
use hisyocode_core::session::TurnStatus;

fn sample_tab(name: &str, lines: usize) -> ReaderTab {
    let body = (1..=lines)
        .map(|i| format!("let line_{i} = {i}; // item {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    ReaderTab::from_text(
        PathBuf::from(name),
        Arc::from(body),
        Kind::Text,
        true,
        false,
        None,
    )
}

#[test]
fn jump_stack_caps_at_64_navigates_and_clears_forward_history() {
    let mut stack = JumpStack::new();
    for i in 1..=70 {
        stack.push(PathBuf::from(format!("f{i}.rs")), i, 1);
    }
    assert_eq!(stack.len(), MAX_JUMP_STACK);
    assert_eq!(stack.current(), Some(&(PathBuf::from("f70.rs"), 70, 1)));
    assert!(!stack.can_go_forward());
    assert!(stack.can_go_back());

    // Duplicate consecutive push is ignored.
    stack.push(PathBuf::from("f70.rs"), 70, 1);
    assert_eq!(stack.len(), MAX_JUMP_STACK);

    // Go back twice and forward once.
    assert_eq!(stack.go_back(), Some(&(PathBuf::from("f69.rs"), 69, 1)));
    assert_eq!(stack.go_back(), Some(&(PathBuf::from("f68.rs"), 68, 1)));
    assert!(stack.can_go_forward());
    assert_eq!(stack.go_forward(), Some(&(PathBuf::from("f69.rs"), 69, 1)));

    // Push a new jump: forward history (f70) must be cleared.
    stack.push(PathBuf::from("branch.rs"), 42, 7);
    assert!(!stack.can_go_forward());
    assert_eq!(stack.go_forward(), None);
    assert_eq!(stack.current(), Some(&(PathBuf::from("branch.rs"), 42, 7)));

    // Oldest entries (f1..=f6) were evicted.
    while stack.go_back().is_some() {}
    assert_eq!(stack.current(), Some(&(PathBuf::from("f7.rs"), 7, 1)));
}

#[test]
fn line_token_highlights_shifts_byte_offsets_for_tabs() {
    let theme = Theme::DARK;
    let line = "\tlet x = 1; // note";
    let tokens = fast_fallback_line(std::path::Path::new("a.rs"), line);
    assert!(!tokens.is_empty());
    let mapped = line_token_highlights(line, &tokens, &theme);
    let display = line.replace('\t', "    ");
    assert_eq!(mapped.len(), tokens.len());
    for (range, _) in &mapped {
        assert!(range.start < range.end);
        assert!(range.end <= display.len());
        assert!(display.is_char_boundary(range.start));
        assert!(display.is_char_boundary(range.end));
    }
    let kw = tokens.iter().find(|(_, k)| *k == TokenKind::Keyword).unwrap();
    let shifted = mapped
        .iter()
        .find(|(r, _)| &display[r.clone()] == "let")
        .unwrap();
    assert_eq!(shifted.0.start, kw.0.start as usize + 3);
}

#[gpui::test]
fn split_ratio_clamps_and_selection_formats_context_chip(cx: &mut gpui::TestAppContext) {
    let store = cx.new(|cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.open_tab_immediate(PaneId(0), sample_tab("/tmp/sample.rs", 10), Some(2), Some(3), true, cx);
        s
    });
    cx.run_until_parked();

    store.update(cx, |s, cx| {
        s.split_right(cx);
        assert!(s.layout.is_split());
        s.set_split_ratio(0.01, cx);
        assert_eq!(s.layout.split_ratio(), Some(0.2));
        s.set_split_ratio(0.99, cx);
        assert_eq!(s.layout.split_ratio(), Some(0.8));
        s.set_split_ratio(f32::NAN, cx);
        assert_eq!(s.layout.split_ratio(), Some(0.5));
        s.set_split_ratio(0.35, cx);
        assert_eq!(s.layout.split_ratio(), Some(0.35));

        s.toggle_split_axis(cx);
        assert_eq!(s.layout.split_axis(), Some(SplitAxis::Vertical));

        // Single-line selection
        s.select_line(PaneId(0), 1, false, cx);
        let single = s.selection_context_chip(PaneId(0), false).unwrap();
        assert!(single.contains("/tmp/sample.rs:2"), "{single}");
        assert!(single.contains("> let line_2 = 2;"), "{single}");

        // Multi-line reverse shift/drag selection
        s.begin_line_drag(PaneId(0), 4, false, cx);
        s.extend_line_drag(PaneId(0), 2, cx);
        s.finish_line_drag();
        let attach = s.selection_context_chip(PaneId(0), false).unwrap();
        assert!(attach.contains("プレビュー注釈: /tmp/sample.rs:3-5"), "{attach}");
        assert!(attach.contains("> let line_3 = 3;"), "{attach}");
        assert!(attach.contains("> let line_4 = 4;"), "{attach}");
        assert!(attach.contains("> let line_5 = 5;"), "{attach}");
        assert!(!attach.contains("line_2"), "{attach}");
        assert!(!attach.contains("説明・修正案"), "{attach}");

        let ask = s.selection_context_chip(PaneId(0), true).unwrap();
        assert!(ask.contains("プレビュー注釈: /tmp/sample.rs:3-5"), "{ask}");
        assert!(ask.contains("次の箇所について説明・修正案を教えてください。"), "{ask}");

        // Active location uses selected start line.
        assert_eq!(
            s.active_file_location(),
            Some((PathBuf::from("/tmp/sample.rs"), Some(3), Some(1)))
        );

        s.close_split(cx);
        assert!(!s.layout.is_split());
    });
}

#[gpui::test]
fn stale_highlight_generation_does_not_overwrite_current_tab(cx: &mut gpui::TestAppContext) {
    let store = cx.new(|cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.open_tab_immediate(PaneId(0), sample_tab("/tmp/hl.rs", 6), None, None, true, cx);
        s
    });
    store.update(cx, |s, cx| {
        let tab = s.primary_pane().active_tab().unwrap();
        let stale_gen = tab.highlight_generation;
        let path = tab.path.clone();
        let text = tab.text.clone();
        let ranges = tab.line_ranges.clone();
        // Bump generation before spawning stale work.
        s.primary_pane_mut().active_tab_mut().unwrap().highlight_generation = stale_gen + 99;
        s.spawn_highlight_for_tab(PaneId(0), path, text, ranges, stale_gen, cx);
    });
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(
            s.primary_pane().active_tab().unwrap().highlights.is_none(),
            "stale highlight result must be ignored"
        );
    });

    store.update(cx, |s, cx| {
        let tab = s.primary_pane().active_tab().unwrap();
        let current_gen = tab.highlight_generation;
        let path = tab.path.clone();
        let text = tab.text.clone();
        let ranges = tab.line_ranges.clone();
        s.spawn_highlight_for_tab(PaneId(0), path, text, ranges, current_gen, cx);
    });
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        let hl = s
            .primary_pane()
            .active_tab()
            .unwrap()
            .highlights
            .as_ref()
            .expect("current highlight result applied");
        assert_eq!(hl.len(), 6);
        assert!(hl.line(0).iter().any(|(_, k)| *k == TokenKind::Keyword));
    });
}

#[gpui::test]
fn popout_round_trips_tabs_scroll_and_split_and_keeps_main_notify_count_zero(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("alpha.rs");
    let file_b = dir.path().join("beta.rs");
    let content = (1..=80)
        .map(|i| format!("pub fn fn_{i}() -> usize {{ {i} }}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&file_a, &content).unwrap();
    std::fs::write(&file_b, &content).unwrap();

    let (main_view, main_cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::with_sessions(vec![session(
            "popout-test",
            "Popout Test",
            TurnStatus::Completed,
        )]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root.load_file_view_at(&file_a, Some(10)).unwrap();
        root.sync_file_preview(cx);
        root
    });
    main_cx.simulate_resize(size(px(1200.), px(800.)));
    main_cx.run_until_parked();
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);

    let (reader, popout_win) = main_view.update(main_cx, |root, cx| {
        assert!(!root.popout_open());
        let reader = root.open_popout_panel(cx).unwrap();
        let win = root.right_panel.popout.active.as_ref().unwrap().window;
        assert!(root.popout_open());
        assert_eq!(root.panel_tab(), Some(PanelTab::Files));
        assert!(!root.file_preview_visible());
        (reader, win)
    });
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);
    main_cx.run_until_parked();

    // Open a second file and split inside Pop-out, verifying main window widths fold panel to 0.
    main_view.read_with(main_cx, |root, _| {
        assert_eq!(root.right_panel.popout.active.is_some(), true);
    });
    let main_panel_w = main_cx.update(|window, cx| {
        main_view.read(cx).window_widths(window).panel
    });
    assert_eq!(main_panel_w, 0.);

    // Start observing NotifyCount on main window.
    let count = NotifyCount::watch(&main_view, main_cx);
    let popout_view = main_view.read_with(main_cx, |root, _| {
        root.right_panel.popout.active.as_ref().unwrap().view.clone()
    });
    let popout_dirty = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let popout_dirty_obs = popout_dirty.clone();
    main_cx.update(|_, cx| {
        cx.observe(&popout_view, move |_, _| {
            popout_dirty_obs.set(popout_dirty_obs.get() + 1);
        })
        .detach();
    });

    // Main-window notify must NOT dirty PopoutPanelView.
    main_view.update(main_cx, |_, cx| {
        cx.notify();
    });
    main_cx.run_until_parked();
    assert_eq!(popout_dirty.get(), 0, "main window notify must not dirty PopoutPanelView");
    let _ = count.take();

    // Exercises inside Pop-out: scroll, split, ratio resize, JumpStack, line selection, composer chip insert.
    let saved_scroll_handle = reader.update(main_cx, |store, cx| {
        store.open_tab_immediate(PaneId(0), sample_tab(&file_b.display().to_string(), 80), Some(30), Some(2), true, cx);
        store.split_right(cx);
        store.set_split_ratio(0.35, cx);
        store.toggle_split_axis(cx);
        // JumpStack back / forward on primary pane.
        store.go_back(PaneId(0), cx);
        store.go_forward(PaneId(0), cx);
        // Scroll primary pane tab.
        let handle = store.primary_pane().active_tab().unwrap().scroll.clone();
        handle.scroll_to_item_strict(45, gpui::ScrollStrategy::Top);
        // Select lines 5..=8 and send context chip to main composer.
        store.begin_line_drag(PaneId(0), 4, false, cx);
        store.extend_line_drag(PaneId(0), 7, cx);
        store.finish_line_drag();
        let chip = store.send_selection_to_composer(PaneId(0), true, cx).unwrap();
        assert!(chip.contains("beta.rs:5-8"), "{chip}");
        handle
    });
    main_cx.run_until_parked();
    assert_eq!(
        count.take(),
        (0, 0),
        "popout interactions and composer chip insert must keep main NotifyCount == (0, 0)"
    );

    main_view.read_with(main_cx, |root, _| {
        assert!(root.composer.draft.contains("beta.rs:5-8"), "{}", root.composer.draft);
        assert!(root.composer.draft.contains("説明・修正案"), "{}", root.composer.draft);
        assert!(!root.file_preview_visible(), "must not force switch out of conversation");
        assert_eq!(
            root.active_popout_editor_location().map(|(p, l, _)| (p, l)),
            Some((file_b.clone(), Some(5)))
        );
    });

    // Notify right panel while popped out -> routes to PopoutSidebarRegion, main NotifyCount == (0, 0).
    let sidebar_dirty = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let sidebar_dirty_obs = sidebar_dirty.clone();
    let sidebar_entity = main_view.read_with(main_cx, |root, _| {
        root.right_panel.popout.active.as_ref().unwrap().sidebar.clone()
    });
    main_cx.update(|_, cx| {
        cx.observe(&sidebar_entity, move |_, _| {
            sidebar_dirty_obs.set(sidebar_dirty_obs.get() + 1);
        })
        .detach();
    });
    main_view.update(main_cx, |root, cx| root.notify_right_panel(cx));
    assert_eq!(sidebar_dirty.get(), 1);
    assert_eq!(count.take(), (0, 0));

    // Dock back to main window and verify tabs, scroll handle, and prefs persisted.
    main_view.update(main_cx, |root, cx| {
        root.dock_popout_panel(cx);
    });
    main_cx.run_until_parked();
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);

    main_view.read_with(main_cx, |root, cx| {
        assert!(!root.popout_open());
        assert!(root.fill.prefs.popout.split_open);
        assert_eq!(root.fill.prefs.popout.split_axis, SplitAxisPref::Vertical);
        assert!((root.fill.prefs.popout.split_ratio - 0.35).abs() < 0.01);
        let tabs = &root.file_tabs[&root.file_tab_scope()];
        assert!(tabs.len() >= 2);
        let (active_path, active_scroll) = tabs.active_path_and_scroll().unwrap();
        assert_eq!(active_path, file_b);
        assert!(
            std::rc::Rc::ptr_eq(&active_scroll.0, &saved_scroll_handle.0),
            "scroll handle must be preserved across dock"
        );
        let _ = cx;
    });
    assert!(
        !main_cx.update(|_, cx| cx.windows().contains(&popout_win.into())),
        "pop-out window must close on dock"
    );

    // Re-open pop-out and confirm split layout survives.
    let reopened = main_view.update(main_cx, |root, cx| root.open_popout_panel(cx).unwrap());
    main_cx.run_until_parked();
    reopened.read_with(main_cx, |store, _| {
        assert_eq!(store.layout.split_axis(), Some(SplitAxis::Vertical));
        assert!((store.layout.split_ratio().unwrap() - 0.35).abs() < 0.01);
        assert!(store.primary_pane().tabs.len() >= 2);
    });

    // OS close button (simulate close) docks back cleanly.
    let popout_win_2 = main_view.read_with(main_cx, |root, _| {
        root.right_panel.popout.active.as_ref().unwrap().window
    });
    let mut popout_cx = gpui::VisualTestContext::from_window(popout_win_2.into(), cx);
    assert!(popout_cx.simulate_close());
    cx.run_until_parked();
    main_view.read_with(cx, |root, _| {
        assert!(!root.popout_open());
        assert!(root.fill.prefs.popout.bounds.is_some());
    });
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui::test]
fn main_window_close_destroys_popout_window(cx: &mut gpui::TestAppContext) {
    let (main_view, main_cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session(
            "close-test",
            "Close Test",
            TurnStatus::Completed,
        )]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);
    let popout_win = main_view.update(main_cx, |root, cx| {
        root.open_popout_panel(cx).unwrap();
        root.right_panel.popout.active.as_ref().unwrap().window
    });
    assert!(main_cx.update(|_, cx| cx.windows().contains(&popout_win.into())));

    main_cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert!(!cx.update(|cx| cx.windows().contains(&popout_win.into())));
}

#[gpui::test]
fn webview_place_in_window_tracks_target_window(cx: &mut gpui::TestAppContext) {
    let (view_a, cx_a) = cx.add_window_view(|_, _| gpui::Empty);
    let _ = view_a;
    let win_a = cx_a.update(|window, _| window.window_handle());
    let (view_b, cx_b) = cx.add_window_view(|_, _| gpui::Empty);
    let _ = view_b;
    let win_b = cx_b.update(|window, _| window.window_handle());

    let mut host = crate::webview::WebViewHost::default();
    let bounds = gpui::Bounds::new(gpui::Point::default(), size(px(200.), px(150.)));
    let viewport = size(px(800.), px(600.));
    host.place_in_window(
        crate::webview::preview_protocol::ID,
        "http://localhost:5173",
        bounds,
        viewport,
        0,
        win_a,
    );
    assert!(host.pending_focus_reason().is_none());
    host.place_in_window(
        crate::webview::preview_protocol::ID,
        "http://localhost:5173",
        bounds,
        viewport,
        0,
        win_b,
    );
    assert!(win_a != win_b);
}

struct MockLsp {
    defs: Vec<hisyocode_core::lsp::LspLocation>,
    refs: Vec<hisyocode_core::lsp::LspLocation>,
    hover: Option<hisyocode_core::lsp::LspHover>,
    symbols: Vec<hisyocode_core::lsp::LspSymbol>,
    hover_tokens: std::sync::Mutex<Vec<hisyocode_core::lsp::CancelToken>>,
    fail_defs: bool,
    fail_refs: bool,
}

impl super::lsp_ui::LspMockProvider for MockLsp {
    fn definition(
        &self,
        _path: &std::path::Path,
        _line: u32,
        _byte_col: u32,
        _symbol: Option<&str>,
        _cancel: hisyocode_core::lsp::CancelToken,
    ) -> Result<Vec<hisyocode_core::lsp::LspLocation>, String> {
        if self.fail_defs {
            Err("timeout".into())
        } else {
            Ok(self.defs.clone())
        }
    }

    fn references(
        &self,
        _path: &std::path::Path,
        _line: u32,
        _byte_col: u32,
        _symbol: Option<&str>,
        _cancel: hisyocode_core::lsp::CancelToken,
    ) -> Result<Vec<hisyocode_core::lsp::LspLocation>, String> {
        if self.fail_refs {
            Err("timeout".into())
        } else {
            Ok(self.refs.clone())
        }
    }

    fn hover(
        &self,
        _path: &std::path::Path,
        _line: u32,
        _byte_col: u32,
        cancel: hisyocode_core::lsp::CancelToken,
    ) -> Result<Option<hisyocode_core::lsp::LspHover>, String> {
        self.hover_tokens.lock().unwrap().push(cancel);
        Ok(self.hover.clone())
    }

    fn symbols(
        &self,
        _path: &std::path::Path,
        _cancel: hisyocode_core::lsp::CancelToken,
    ) -> Result<Vec<hisyocode_core::lsp::LspSymbol>, String> {
        Ok(self.symbols.clone())
    }
}

fn mock_ctx(
    root: PathBuf,
    mock: Arc<MockLsp>,
) -> super::lsp_ui::LspQueryContext {
    super::lsp_ui::LspQueryContext {
        backend: crate::root::panel::right_panel::lsp_panel::LspBackend::default(),
        root,
        location: hisyocode_core::agent::location::Location::Native,
        remote: None,
        mock: Some(mock),
    }
}

#[test]
fn lsp_ui_word_and_tab_byte_mapping() {
    let line = "\tlet hello_world = 42;";
    assert_eq!(super::lsp_ui::display_byte_to_original_byte(line, 0), 0);
    assert_eq!(super::lsp_ui::display_byte_to_original_byte(line, 4), 1);
    assert_eq!(
        super::lsp_ui::word_at_byte(line, 7),
        Some(("hello_world".into(), 5))
    );
    assert_eq!(super::lsp_ui::word_at_byte(line, 18), None);
}

#[gpui::test]
fn lsp_definition_single_multi_split_and_references(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("alpha.rs");
    let file_b = dir.path().join("beta.rs");
    std::fs::write(&file_a, "fn caller() {\n    target_fn();\n}\n").unwrap();
    std::fs::write(&file_b, "fn first() {}\nfn target_fn() {}\nfn third() {}\n").unwrap();

    let single_mock = Arc::new(MockLsp {
        defs: vec![hisyocode_core::lsp::LspLocation {
            path: file_b.clone(),
            line: 1,
            character: 3,
            end_line: 1,
            end_character: 12,
            preview: Some("fn target_fn() {}".into()),
        }],
        refs: vec![
            hisyocode_core::lsp::LspLocation {
                path: file_a.clone(),
                line: 1,
                character: 4,
                end_line: 1,
                end_character: 13,
                preview: Some("target_fn();".into()),
            },
            hisyocode_core::lsp::LspLocation {
                path: file_b.clone(),
                line: 1,
                character: 3,
                end_line: 1,
                end_character: 12,
                preview: Some("fn target_fn() {}".into()),
            },
        ],
        hover: None,
        symbols: Vec::new(),
        hover_tokens: std::sync::Mutex::new(Vec::new()),
        fail_defs: false,
        fail_refs: false,
    });

    let (store, cx) = cx.add_window_view(|_, cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), single_mock.clone())));
        let text: Arc<str> = Arc::from("fn caller() {\n    target_fn();\n}\n");
        s.open_tab_immediate(
            PaneId(0),
            ReaderTab::from_text(file_a.clone(), text, Kind::Text, true, false, None),
            Some(2),
            Some(5),
            true,
            cx,
        );
        s
    });
    cx.simulate_resize(size(px(1000.), px(700.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    // 1. Single definition jumps immediately and pushes onto JumpStack.
    store.update(cx, |s, cx| {
        s.set_cursor_position(PaneId(0), 1, 5);
        s.goto_definition(PaneId(0), false, cx);
    });
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        let tab = s.pane(PaneId(0)).unwrap().active_tab().unwrap();
        assert_eq!(tab.path.as_ref(), file_b.as_path());
        assert_eq!(tab.target, Some(1));
        assert!(s.pane(PaneId(0)).unwrap().jump_stack.can_go_back());
    });

    // 2. Split definition jump opens target in the other pane.
    store.update(cx, |s, cx| {
        s.open_file_in_pane(PaneId(0), file_a.clone(), Some(2), Some(5), true, cx);
        s.set_cursor_position(PaneId(0), 1, 5);
    });
    cx.run_until_parked();
    store.update(cx, |s, cx| {
        s.goto_definition(PaneId(0), true, cx);
    });
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(s.layout.is_split());
        let other = s.other_pane(PaneId(0)).unwrap();
        let tab = s.pane(other).unwrap().active_tab().unwrap();
        assert_eq!(tab.path.as_ref(), file_b.as_path());
        assert_eq!(tab.target, Some(1));
    });

    // 3. References popover lists candidates and click jumps.
    store.update(cx, |s, cx| {
        s.find_references(PaneId(0), cx);
    });
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("code-reader-lsp-popover-0").is_some());
    assert!(cx.debug_bounds("code-reader-lsp-item-0-0").is_some());
    assert!(cx.debug_bounds("code-reader-lsp-item-0-1").is_some());
    let item = cx.debug_bounds("code-reader-lsp-item-0-1").unwrap().center();
    cx.simulate_click(item, gpui::Modifiers::default());
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(s.lsp_state.popover.is_none());
        assert_eq!(s.pane(PaneId(0)).unwrap().active_tab().unwrap().path.as_ref(), file_b.as_path());
    });

    // 4. Multiple definition candidates show popover instead of auto-jumping.
    let multi_mock = Arc::new(MockLsp {
        defs: single_mock.refs.clone(),
        refs: Vec::new(),
        hover: None,
        symbols: Vec::new(),
        hover_tokens: std::sync::Mutex::new(Vec::new()),
        fail_defs: false,
        fail_refs: false,
    });
    store.update(cx, |s, cx| {
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), multi_mock)));
        s.goto_definition(PaneId(0), false, cx);
    });
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("code-reader-lsp-popover-0").is_some());
    store.read_with(cx, |s, _| match &s.lsp_state.popover {
        Some(super::lsp_ui::LspPopover::Locations { title, fallback, items, .. }) => {
            assert_eq!(title, "定義候補");
            assert!(!fallback);
            assert_eq!(items.len(), 2);
        }
        other => panic!("unexpected popover: {other:?}"),
    });
}

#[gpui::test]
fn lsp_hover_debounces_and_cancels_previous_request(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hover.rs");
    std::fs::write(&file, "fn alpha() {}\nfn beta() {}\n").unwrap();
    let mock = Arc::new(MockLsp {
        defs: Vec::new(),
        refs: Vec::new(),
        hover: Some(hisyocode_core::lsp::LspHover {
            markdown: "```rust\nfn beta()\n```\nDoc text.".into(),
            range: None,
        }),
        symbols: Vec::new(),
        hover_tokens: std::sync::Mutex::new(Vec::new()),
        fail_defs: false,
        fail_refs: false,
    });

    let clock = cx.executor();
    let (store, cx) = cx.add_window_view(|_, cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), mock.clone())));
        mark_server_ready(&mut s, dir.path(), "rust-analyzer", cx);
        let text: Arc<str> = Arc::from("fn alpha() {}\nfn beta() {}\n");
        s.open_tab_immediate(
            PaneId(0),
            ReaderTab::from_text(file.clone(), text, Kind::Text, true, false, None),
            Some(1),
            Some(4),
            true,
            cx,
        );
        s
    });
    cx.simulate_resize(size(px(1000.), px(700.)));

    let first_cancel = store.update(cx, |s, cx| {
        s.schedule_hover_at(PaneId(0), file.clone(), 0, 3, "alpha".into(), cx);
        s.lsp_state.hover_cancel.clone().unwrap()
    });
    // Move to another symbol before 180ms elapses -> previous cancel token must be cancelled.
    clock.advance_clock(std::time::Duration::from_millis(80));
    store.update(cx, |s, cx| {
        s.schedule_hover_at(PaneId(0), file.clone(), 1, 3, "beta".into(), cx);
    });
    assert!(first_cancel.is_cancelled());

    clock.advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("code-reader-lsp-hover-0").is_some());
    store.read_with(cx, |s, _| match &s.lsp_state.popover {
        Some(super::lsp_ui::LspPopover::Hover { symbol, markdown, .. }) => {
            assert_eq!(symbol, "beta");
            assert!(markdown.contains("fn beta()"));
        }
        other => panic!("unexpected popover: {other:?}"),
    });
}

#[gpui::test]
fn lsp_symbols_falls_back_to_tree_sitter_and_uninstalled_falls_back_to_grep(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    let src = "pub struct Widget {}\n\npub fn build_widget() -> Widget {\n    Widget {}\n}\n";
    std::fs::write(&file, src).unwrap();

    let (store, cx) = cx.add_window_view(|_, cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(mock_ctx(
            dir.path().to_path_buf(),
            Arc::new(MockLsp {
                defs: Vec::new(),
                refs: Vec::new(),
                hover: None,
                symbols: Vec::new(),
                hover_tokens: std::sync::Mutex::new(Vec::new()),
                fail_defs: true,
                fail_refs: true,
            }),
        )));
        s.open_tab_immediate(
            PaneId(0),
            ReaderTab::from_text(file.clone(), Arc::from(src), Kind::Text, true, false, None),
            Some(1),
            Some(1),
            true,
            cx,
        );
        s
    });
    cx.simulate_resize(size(px(1000.), px(700.)));

    // Tree-sitter fallback symbols.
    store.update(cx, |s, cx| s.open_symbols(PaneId(0), cx));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("code-reader-lsp-symbols-0").is_some());
    store.read_with(cx, |s, _| match &s.lsp_state.popover {
        Some(super::lsp_ui::LspPopover::Symbols { fallback, items, .. }) => {
            assert!(*fallback);
            assert!(items.iter().any(|sym| sym.name == "Widget"));
            assert!(items.iter().any(|sym| sym.name == "build_widget"));
        }
        other => panic!("unexpected popover: {other:?}"),
    });

    // Uninstalled / timed-out definition falls back to grep search candidates.
    store.update(cx, |s, cx| {
        s.set_cursor_position(PaneId(0), 2, 7);
        s.goto_definition(PaneId(0), false, cx);
    });
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("code-reader-lsp-popover-0").is_some());
    store.read_with(cx, |s, _| match &s.lsp_state.popover {
        Some(super::lsp_ui::LspPopover::Locations { title, fallback, items, .. }) => {
            assert_eq!(title, "検索候補");
            assert!(*fallback);
            assert!(!items.is_empty());
        }
        other => panic!("unexpected popover: {other:?}"),
    });
}

#[gpui::test]
fn popout_lsp_operations_keep_main_notify_count_zero(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("popout_lsp.rs");
    let src = "pub fn demo_symbol() {}\nfn call() { demo_symbol(); }\n";
    std::fs::write(&file, src).unwrap();

    let (main_view, main_cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session(
            "lsp-iso",
            "LSP Iso",
            TurnStatus::Completed,
        )]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    main_cx.simulate_resize(size(px(1200.), px(800.)));
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);
    let reader = main_view.update(main_cx, |root, cx| root.open_popout_panel(cx).unwrap());
    main_cx.run_until_parked();

    let mock = Arc::new(MockLsp {
        defs: vec![hisyocode_core::lsp::LspLocation {
            path: file.clone(),
            line: 0,
            character: 7,
            end_line: 0,
            end_character: 18,
            preview: Some("pub fn demo_symbol() {}".into()),
        }],
        refs: vec![hisyocode_core::lsp::LspLocation {
            path: file.clone(),
            line: 1,
            character: 12,
            end_line: 1,
            end_character: 23,
            preview: Some("fn call() { demo_symbol(); }".into()),
        }],
        hover: Some(hisyocode_core::lsp::LspHover {
            markdown: "```rust\npub fn demo_symbol()\n```".into(),
            range: None,
        }),
        symbols: Vec::new(),
        hover_tokens: std::sync::Mutex::new(Vec::new()),
        fail_defs: false,
        fail_refs: false,
    });

    let count = NotifyCount::watch(&main_view, main_cx);
    reader.update(main_cx, |s, cx| {
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), mock)));
        s.open_tab_immediate(
            PaneId(0),
            ReaderTab::from_text(file.clone(), Arc::from(src), Kind::Text, true, false, None),
            Some(2),
            Some(13),
            true,
            cx,
        );
        s.set_cursor_position(PaneId(0), 1, 13);
        s.goto_definition(PaneId(0), false, cx);
    });
    main_cx.run_until_parked();
    reader.update(main_cx, |s, cx| s.find_references(PaneId(0), cx));
    main_cx.run_until_parked();
    reader.update(main_cx, |s, cx| s.request_hover(PaneId(0), cx));
    main_cx.run_until_parked();
    reader.update(main_cx, |s, cx| s.open_symbols(PaneId(0), cx));
    main_cx.run_until_parked();
    reader.update(main_cx, |s, cx| {
        if let Some(badge) = s.lsp_badge_for_path(&file) {
            s.toggle_status_menu(PaneId(0), badge, cx);
        }
    });
    main_cx.run_until_parked();

    assert_eq!(
        count.take(),
        (0, 0),
        "LSP interactions inside pop-out must not notify main RootView"
    );
}

#[test]
fn lsp_badge_formats_five_states_and_unapproved_command() {
    use super::lsp_ui::LspBadgeInfo;
    use hisyocode_core::lsp::{ServerSourceKind, ServerState};

    let base = |state, installed, progress_percent, skip_reason, unapproved| LspBadgeInfo {
        server_id: "rust-analyzer".into(),
        display_name: "rust-analyzer".into(),
        state,
        progress_percent,
        installed,
        can_install: true,
        source: ServerSourceKind::Managed,
        last_error: None,
        stderr_tail: Vec::new(),
        skip_reason,
        project_command_unapproved: unapproved,
        project_command: unapproved.then(|| "/custom/ra".into()),
        approval_root: None,
    };

    let ready = base(ServerState::Ready, true, None, None, false);
    assert_eq!((ready.glyph(), ready.label().as_str()), ("●", "rust-analyzer"));

    let installing = base(ServerState::Installing, false, Some(42), None, false);
    assert_eq!(
        (installing.glyph(), installing.label().as_str()),
        ("◐", "rust-analyzer 導入中 42%")
    );

    let indexing = base(ServerState::Indexing, true, Some(65), None, false);
    assert_eq!(
        (indexing.glyph(), indexing.label().as_str()),
        ("◐", "rust-analyzer 読込中 65%")
    );

    let waiting = base(ServerState::Stopped, true, None, None, false);
    assert_eq!(
        (waiting.glyph(), waiting.label().as_str()),
        ("○", "rust-analyzer 待機")
    );

    let missing = base(ServerState::Stopped, false, None, Some("go が必要".into()), false);
    assert_eq!(
        (missing.glyph(), missing.label().as_str()),
        ("○", "rust-analyzer 未導入 · go が必要")
    );

    let failed = base(ServerState::Failed, true, None, None, false);
    assert_eq!(
        (failed.glyph(), failed.label().as_str()),
        ("▲", "rust-analyzer 失敗")
    );

    let approval = base(ServerState::Stopped, true, None, None, true);
    assert_eq!(
        (approval.glyph(), approval.label().as_str()),
        ("▲", "rust-analyzer 承認待ち")
    );
}

#[gpui::test]
fn remote_file_jump_and_jump_stack_reuse_remote_tab_without_reading_local_fs(
    cx: &mut gpui::TestAppContext,
) {
    let remote_root = PathBuf::from("/nonexistent-remote-repo-for-test");
    let remote_a = remote_root.join("src/alpha.rs");
    let remote_b = remote_root.join("src/beta.rs");
    let ctx = super::lsp_ui::LspQueryContext {
        backend: crate::root::panel::right_panel::lsp_panel::LspBackend::default(),
        root: remote_root,
        location: hisyocode_core::agent::location::Location::Native,
        remote: Some((
            crate::remote::RemoteAgent::new("http://127.0.0.1:1", "tok"),
            "thread-remote-1".into(),
        )),
        mock: None,
    };

    let (store, cx) = cx.add_window_view(|_, cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(ctx));
        let tab_a = ReaderTab::from_text(
            remote_a.clone(),
            Arc::from("fn a1() {}\nfn a2() {}\n"),
            Kind::Text,
            false,
            true,
            None,
        );
        let tab_b = ReaderTab::from_text(
            remote_b.clone(),
            Arc::from("fn b1() {}\nfn b2() {}\nfn b3() {}\n"),
            Kind::Text,
            false,
            true,
            None,
        );
        s.open_tab_immediate(PaneId(0), tab_a, Some(1), Some(1), true, cx);
        s.open_tab_immediate(PaneId(0), tab_b, Some(1), Some(1), true, cx);
        s
    });

    store.update(cx, |s, cx| {
        s.open_file_in_pane(PaneId(0), remote_a.clone(), Some(2), Some(4), true, cx);
    });
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        let pane = s.pane(PaneId(0)).unwrap();
        assert_eq!(pane.last_error, None);
        let tab = pane.active_tab().unwrap();
        assert!(tab.remote);
        assert_eq!(tab.path.as_ref(), remote_a.as_path());
        assert_eq!(tab.target, Some(1));
        assert_eq!(tab.target_col, Some(4));
    });

    store.update(cx, |s, cx| s.go_back(PaneId(0), cx));
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        let pane = s.pane(PaneId(0)).unwrap();
        assert_eq!(pane.last_error, None);
        let tab = pane.active_tab().unwrap();
        assert!(tab.remote);
        assert_eq!(tab.path.as_ref(), remote_b.as_path());
    });

    store.update(cx, |s, cx| s.go_forward(PaneId(0), cx));
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        let pane = s.pane(PaneId(0)).unwrap();
        assert_eq!(pane.last_error, None);
        let tab = pane.active_tab().unwrap();
        assert!(tab.remote);
        assert_eq!(tab.path.as_ref(), remote_a.as_path());
        assert_eq!(tab.target, Some(1));
    });
}

#[gpui::test]
fn popout_open_syncs_lsp_badges_from_running_pool_in_memory(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let project_root = dir.path().to_path_buf();
    let mut sess = session("popout-badge", "Popout Badge", TurnStatus::Completed);
    sess.cwd = Some(project_root.clone());

    let (main_view, main_cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![sess]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    main_cx.simulate_resize(size(px(1200.), px(800.)));
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);

    let reader = main_view.update(main_cx, |root, cx| {
        let reader = root.open_popout_panel(cx).unwrap();
        root.sync_lsp_panel(cx);
        reader
    });
    main_cx.run_until_parked();

    // Mark checked_at so badge-only mode reads only in-memory pool statuses without re-detecting.
    let pool = main_view.update(main_cx, |root, _| {
        root.right_panel.lsp.checked_at = Some(std::time::Instant::now());
        root.right_panel.lsp.source = Some(
            crate::root::panel::right_panel::lsp_panel::LspPanelSource::Local {
                root: project_root.clone(),
                location: hisyocode_core::agent::location::Location::Native,
            },
        );
        root.right_panel.lsp.backend.get_or_init_pool()
    });
    let _ = pool;

    let count = NotifyCount::watch(&main_view, main_cx);
    // Simulate an in-memory status transition by replacing statuses directly and confirming sync_lsp_panel
    // pushes badges to Pop-out when panel_tab != Lsp.
    main_view.update(main_cx, |root, cx| {
        assert!(!root.file_preview_visible());
        assert!(root.popout_open());
        root.right_panel.lsp.detected = vec![hisyocode_core::lsp::ServerDetection {
            server_id: "rust-analyzer".into(),
            display_name: "rust-analyzer".into(),
            languages: vec!["Rust".into()],
            installed: true,
            enabled: true,
            can_install: true,
            can_remove: false,
            resolved_path: None,
            source: hisyocode_core::lsp::ServerSourceKind::SystemPath,
            version: None,
            update_available: None,
            provenance: None,
            skip_reason: None,
        }];
        let badges = root.right_panel.lsp.badge_map();
        if let Some(handle) = root.right_panel.popout.active.as_ref() {
            let r = handle.reader.clone();
            r.update(cx, |store, cx| store.set_lsp_badges(badges, cx));
        }
        root.sync_lsp_panel(cx);
    });
    main_cx.run_until_parked();
    assert_eq!(count.take(), (0, 0), "badge-only popout sync must not notify main RootView");
    reader.read_with(main_cx, |store, _| {
        assert!(store.lsp_state.badges.contains_key("rust-analyzer"));
    });
}

#[gpui::test]
fn popout_ctrl_alt_p_docks_back_and_sidebar_focus_uses_popout_handle(
    cx: &mut gpui::TestAppContext,
) {
    let (main_view, main_cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session(
            "popout-keys",
            "Popout Keys",
            TurnStatus::Completed,
        )]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    main_cx.simulate_resize(size(px(1200.), px(800.)));
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);

    let (popout_win, main_focus, popout_focus) = main_view.update(main_cx, |root, cx| {
        root.open_popout_panel(cx).unwrap();
        let win = root.right_panel.popout.active.as_ref().unwrap().window;
        let main_f = root.ensure_focus(cx);
        let pop_f = root.ensure_popout_focus(cx);
        (win, main_f, pop_f)
    });
    assert_ne!(main_focus, popout_focus);
    main_cx.run_until_parked();

    // `ensure_focus_for_window` returns main handle on main window and pop-out handle on pop-out window.
    let main_resolved = main_cx.update(|window, cx| {
        main_view.update(cx, |root, cx| root.ensure_focus_for_window(window, cx))
    });
    assert_eq!(main_resolved, main_focus);

    let mut popout_cx = gpui::VisualTestContext::from_window(popout_win.into(), cx);
    let popout_resolved = popout_cx.update(|window, cx| {
        main_view.update(cx, |root, cx| root.ensure_focus_for_window(window, cx))
    });
    assert_eq!(popout_resolved, popout_focus);

    // PopoutPanelView render never touches RootView (NotifyCount == (0, 0)), and Ctrl+Alt+P docks back.
    let count = NotifyCount::watch(&main_view, &mut popout_cx);
    let popout_view = main_view.read_with(&popout_cx, |root, _| {
        root.right_panel.popout.active.as_ref().unwrap().view.clone()
    });
    popout_view.update(&mut popout_cx, |_, cx| cx.notify());
    popout_cx.run_until_parked();
    assert_eq!(count.take(), (0, 0));

    // Focus popout sidebar and verify keyboard input reaches root state.
    popout_cx.update(|window, cx| {
        main_view.update(cx, |root, cx| {
            root.focus = crate::root::Focus::FileFilter;
            root.ensure_focus_for_window(window, cx).focus(window);
        });
    });
    popout_cx.run_until_parked();
    let focused_on_popout = popout_cx.update(|window, _| popout_focus.is_focused(window));
    assert!(focused_on_popout, "popout FocusHandle must receive focus in Pop-out window");

    // Ctrl+Alt+P while Pop-out window is active docks back to main window.
    popout_cx.simulate_keystrokes("ctrl-alt-p");
    cx.run_until_parked();
    main_view.read_with(cx, |root, _| {
        assert!(!root.popout_open(), "ctrl-alt-p in Pop-out must dock back");
    });
}

/// Mark `server_id` as `Ready` for files under `root` using only in-memory state
/// (catalog snapshot + pushed badges), as the background LSP refresh would.
fn mark_server_ready(store: &mut CodeReaderStore, root: &std::path::Path, server_id: &str, cx: &mut gpui::Context<CodeReaderStore>) {
    let ctx = store.lsp_ctx.as_ref().expect("lsp ctx");
    ctx.backend.set_catalog_cache(Arc::new(super::lsp_ui::LspCatalogCache {
        root: Some(root.to_path_buf()),
        specs: hisyocode_core::lsp::catalog::presets().into(),
        ..Default::default()
    }));
    let spec = hisyocode_core::lsp::catalog::presets()
        .into_iter()
        .find(|spec| spec.id == server_id)
        .expect("preset");
    let mut badges = std::collections::BTreeMap::new();
    badges.insert(
        spec.id.clone(),
        super::lsp_ui::LspBadgeInfo {
            server_id: spec.id.clone(),
            display_name: spec.display_name.clone(),
            state: hisyocode_core::lsp::ServerState::Ready,
            progress_percent: None,
            installed: true,
            can_install: false,
            source: hisyocode_core::lsp::ServerSourceKind::SystemPath,
            last_error: None,
            stderr_tail: Vec::new(),
            skip_reason: None,
            project_command_unapproved: false,
            project_command: None,
            approval_root: None,
        },
    );
    store.set_lsp_badges(badges, cx);
}

fn empty_mock(hover: Option<hisyocode_core::lsp::LspHover>) -> Arc<MockLsp> {
    Arc::new(MockLsp {
        defs: Vec::new(),
        refs: Vec::new(),
        hover,
        symbols: Vec::new(),
        hover_tokens: std::sync::Mutex::new(Vec::new()),
        fail_defs: true,
        fail_refs: true,
    })
}

#[gpui::test]
fn popout_dock_back_with_txt_and_md_tabs_draws_without_panic(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("notes.txt");
    let md = dir.path().join("readme.md");
    let txt_body = (1..=40).map(|i| format!("note line {i}")).collect::<Vec<_>>().join("\n");
    let md_body = "# Title\n\nIntro text.\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n- item a\n- item b\n".to_owned();
    std::fs::write(&txt, &txt_body).unwrap();
    std::fs::write(&md, &md_body).unwrap();

    let (main_view, main_cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("dock-md", "Dock Md", TurnStatus::Completed)]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    main_cx.simulate_resize(size(px(1200.), px(800.)));
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);

    // Open `.txt` and `.md` only inside the pop-out: the main window has never seen them, so
    // docking must build their line index (incl. Markdown fences) from the reader tabs.
    let reader = main_view.update(main_cx, |root, cx| root.open_popout_panel(cx).unwrap());
    main_cx.run_until_parked();
    reader.update(main_cx, |store, cx| {
        for (path, body) in [(&txt, &txt_body), (&md, &md_body)] {
            let tab = ReaderTab::from_text(path.clone(), Arc::from(body.as_str()), Kind::Text, true, false, None);
            store.open_tab_immediate(PaneId(0), tab, None, None, true, cx);
        }
    });
    main_cx.run_until_parked();

    main_view.update(main_cx, |root, cx| root.dock_popout_panel(cx));
    // Draw before background document parsing lands, then again after.
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);
    main_cx.run_until_parked();
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);

    main_view.read_with(main_cx, |root, _| {
        assert!(!root.popout_open());
        let tabs = &root.file_tabs[&root.file_tab_scope()];
        assert_eq!(tabs.len(), 2);
        let (active, _) = tabs.active_path_and_scroll().unwrap();
        assert_eq!(active, md, "the last pop-out tab stays active after docking");
    });

    // Switch to the `.txt` tab (also a prose tab) and draw again.
    let txt_tab = main_cx.debug_bounds("file-tab-0").expect("txt tab").center();
    main_cx.simulate_click(txt_tab, gpui::Modifiers::default());
    main_cx.run_until_parked();
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);
    main_view.read_with(main_cx, |root, _| {
        let (active, _) = root.file_tabs[&root.file_tab_scope()].active_path_and_scroll().unwrap();
        assert_eq!(active, txt);
    });

    // The kept reader store dropped its tab copies; reopening mirrors the main tabs again.
    main_view.read_with(main_cx, |root, cx| {
        let store = root.right_panel.popout.reader_store.as_ref().unwrap().read(cx);
        assert!(store.panes.values().all(|pane| pane.tabs.is_empty()));
    });
    let reopened = main_view.update(main_cx, |root, cx| root.open_popout_panel(cx).unwrap());
    main_cx.run_until_parked();
    reopened.read_with(main_cx, |store, _| assert_eq!(store.primary_pane().tabs.len(), 2));
}

#[test]
fn minified_lines_are_elided_for_display_and_long_words_are_ignored() {
    use super::store::{MAX_DISPLAY_LINE_BYTES, compute_line_ranges, display_line, display_width};
    let minified = format!("var a=1;{}", "x=ab+cd;é".repeat(120_000));
    let (shown, display) = display_line(&minified);
    assert!(shown.len() <= MAX_DISPLAY_LINE_BYTES);
    assert!(minified.is_char_boundary(shown.len()));
    assert!(display.ends_with('…'));
    assert!(display.len() <= MAX_DISPLAY_LINE_BYTES + '…'.len_utf8());
    assert!(display_width(&minified) <= MAX_DISPLAY_LINE_BYTES * 2 + 1);

    // Widest-line measurement only considers the displayed prefix.
    let text = format!("short\n{minified}\nmid line");
    let (ranges, widest) = compute_line_ranges(&text);
    assert_eq!(ranges.len(), 3);
    assert_eq!(widest, 1);

    let (same, plain) = display_line("\tlet x = 1;");
    assert_eq!(same, "\tlet x = 1;");
    assert_eq!(plain, "    let x = 1;");

    let long_ident = "a".repeat(super::lsp_ui::MAX_WORD_BYTES + 1);
    assert_eq!(super::lsp_ui::word_range_at_byte(&long_ident, 10), None);
    assert_eq!(super::lsp_ui::word_at_byte(&long_ident, 10), None);
    let ok_ident = format!("({})", "b".repeat(super::lsp_ui::MAX_WORD_BYTES));
    assert_eq!(super::lsp_ui::word_range_at_byte(&ok_ident, 5), Some(1..1 + super::lsp_ui::MAX_WORD_BYTES));
}

#[test]
fn line_token_highlights_cursor_scan_handles_multiple_tabs() {
    let theme = Theme::DARK;
    let line = "\t\tfoo\tbar";
    let tokens = [
        (2..5u32, TokenKind::Function),
        (6..9u32, TokenKind::Keyword),
    ];
    let mapped = line_token_highlights(line, &tokens, &theme);
    let display = line.replace('\t', "    ");
    assert_eq!(&display[mapped[0].0.clone()], "foo");
    assert_eq!(&display[mapped[1].0.clone()], "bar");
    // Out-of-order tokens restart the cursor instead of producing wrong offsets.
    let reversed = [tokens[1].clone(), tokens[0].clone()];
    let mapped = line_token_highlights(line, &reversed, &theme);
    assert_eq!(&display[mapped[0].0.clone()], "bar");
    assert_eq!(&display[mapped[1].0.clone()], "foo");
}

#[gpui::test]
fn minified_single_line_file_draws_and_does_not_hover(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bundle.rs");
    let body = format!("fn main(){{{}}}", "let a=b+c;".repeat(100_000));
    let mock = empty_mock(Some(hisyocode_core::lsp::LspHover { markdown: "doc".into(), range: None }));
    let (store, cx) = cx.add_window_view(|_, cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), mock.clone())));
        mark_server_ready(&mut s, dir.path(), "rust-analyzer", cx);
        s.open_tab_immediate(
            PaneId(0),
            ReaderTab::from_text(file.clone(), Arc::from(body.as_str()), Kind::Text, true, false, None),
            None,
            None,
            true,
            cx,
        );
        s
    });
    cx.simulate_resize(size(px(1000.), px(700.)));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let text = cx.debug_bounds("code-reader-text-0-1").expect("text cell");
    let over_text = gpui::point(text.left() + px(40.), text.center().y);
    cx.simulate_mouse_move(over_text, None, gpui::Modifiers::default());
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(s.lsp_state.hover_target.is_none(), "minified lines never schedule hover");
        assert!(mock.hover_tokens.lock().unwrap().is_empty());
        let tab = s.primary_pane().active_tab().unwrap();
        let hl = tab.highlights.as_ref().expect("highlight job finished");
        assert!(hl.line(0).is_empty());
    });
}

#[gpui::test]
fn auto_hover_needs_ready_server_and_skips_comments(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hover_gate.rs");
    let src = "fn alpha() {} // beta gamma\n";
    let mock = empty_mock(Some(hisyocode_core::lsp::LspHover { markdown: "**alpha**".into(), range: None }));
    let (store, cx) = cx.add_window_view(|_, cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), mock.clone())));
        s.open_tab_immediate(
            PaneId(0),
            ReaderTab::from_text(file.clone(), Arc::from(src), Kind::Text, true, false, None),
            None,
            None,
            true,
            cx,
        );
        s
    });
    cx.simulate_resize(size(px(1000.), px(700.)));
    cx.run_until_parked();

    // No catalog snapshot / badge yet: mouse hover must not start anything.
    store.update(cx, |s, cx| s.schedule_hover_at(PaneId(0), file.clone(), 0, 3, "alpha".into(), cx));
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(s.lsp_state.hover_target.is_none());
        assert!(s.lsp_state.popover.is_none());
        assert!(mock.hover_tokens.lock().unwrap().is_empty());
    });

    // Explicit K still asks even when the server is not ready.
    store.update(cx, |s, cx| {
        s.set_cursor_position(PaneId(0), 0, 3);
        s.request_hover(PaneId(0), cx);
    });
    cx.run_until_parked();
    assert_eq!(mock.hover_tokens.lock().unwrap().len(), 1);
    store.update(cx, |s, cx| {
        s.close_lsp_popover(cx);
        mark_server_ready(s, dir.path(), "rust-analyzer", cx);
    });

    // Ready server: mouse hover over an identifier fires (parsed Markdown cached in the popover).
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    store.update(cx, |s, cx| s.schedule_hover_at(PaneId(0), file.clone(), 0, 3, "alpha".into(), cx));
    cx.executor().advance_clock(super::lsp_ui::HOVER_DEBOUNCE * 2);
    cx.run_until_parked();
    store.read_with(cx, |s, _| match &s.lsp_state.popover {
        Some(super::lsp_ui::LspPopover::Hover { doc, .. }) => assert!(!doc.0.blocks.is_empty()),
        other => panic!("unexpected popover: {other:?}"),
    });
    assert_eq!(mock.hover_tokens.lock().unwrap().len(), 2);

    // Mouse over a word inside the comment: no new hover request.
    store.update(cx, |s, cx| s.close_lsp_popover(cx));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let text = cx.debug_bounds("code-reader-text-0-1").expect("text cell");
    let glyph_w = text.size.width / src.trim_end().chars().count() as f32;
    let comment_col = src.find("gamma").unwrap() as f32 + 1.5;
    let pos = gpui::point(text.left() + glyph_w * comment_col, text.center().y);
    cx.simulate_mouse_move(pos, None, gpui::Modifiers::default());
    cx.executor().advance_clock(super::lsp_ui::HOVER_DEBOUNCE * 2);
    cx.run_until_parked();
    assert_eq!(mock.hover_tokens.lock().unwrap().len(), 2, "comments never trigger hover");

    // The same mouse path over the `alpha` identifier does request hover.
    let pos = gpui::point(text.left() + glyph_w * 4.5, text.center().y);
    cx.simulate_mouse_move(pos, None, gpui::Modifiers::default());
    cx.executor().advance_clock(super::lsp_ui::HOVER_DEBOUNCE * 2);
    cx.run_until_parked();
    assert_eq!(mock.hover_tokens.lock().unwrap().len(), 3);
    store.read_with(cx, |s, _| assert!(s.lsp_state.hover_target_is(PaneId(0), 0, 3)));
}

#[gpui::test]
fn closing_tabs_only_closes_documents_no_pane_still_shows(cx: &mut gpui::TestAppContext) {
    let store = cx.new(|cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.open_tab_immediate(PaneId(0), sample_tab("/tmp/shared.rs", 5), None, None, true, cx);
        s.open_tab_immediate(PaneId(0), sample_tab("/tmp/only.rs", 5), None, None, true, cx);
        s
    });
    store.update(cx, |s, cx| {
        // Select `shared.rs` before splitting so `secondary` duplicates `shared.rs`, not `only.rs`.
        s.select_tab_in_pane(PaneId(0), 0, cx);
        let _secondary = s.split_right(cx);
        let shared = s.primary_pane().tabs[0].clone();
        let only = s.primary_pane().tabs[1].clone();
        // `shared.rs` is still shown by the secondary pane (after removal from primary).
        s.primary_pane_mut().tabs.clear();
        let closed = s.paths_to_close([shared.clone(), only.clone(), only.clone()]);
        assert_eq!(closed.len(), 1);
        assert_eq!(&*closed[0], std::path::Path::new("/tmp/only.rs"));
        // Remote and snapshot tabs never map to a local didClose.
        let mut remote = only.clone();
        remote.remote = true;
        let mut snapshot = only.clone();
        snapshot.snapshot_label = Some("変更前");
        assert!(s.paths_to_close([remote, snapshot]).is_empty());
        s.close_split(cx);
        assert_eq!(s.paths_to_close([shared]).len(), 1);
    });
}

#[gpui::test]
fn symbols_fallback_is_cached_on_the_tab(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("syms.rs");
    let src = "pub struct Widget {}\npub fn build() -> Widget { Widget {} }\n";
    let (store, cx) = cx.add_window_view(|_, cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), empty_mock(None))));
        s.open_tab_immediate(
            PaneId(0),
            ReaderTab::from_text(file.clone(), Arc::from(src), Kind::Text, true, false, None),
            None,
            None,
            true,
            cx,
        );
        s
    });
    cx.simulate_resize(size(px(1000.), px(700.)));
    store.update(cx, |s, cx| s.open_symbols(PaneId(0), cx));
    cx.run_until_parked();
    let first = store.read_with(cx, |s, _| {
        s.primary_pane().active_tab().unwrap().fallback_symbols.clone().expect("fallback cached")
    });
    store.update(cx, |s, cx| {
        s.close_lsp_popover(cx);
        s.open_symbols(PaneId(0), cx);
        // Served synchronously from the cache (no background query).
        match &s.lsp_state.popover {
            Some(super::lsp_ui::LspPopover::Symbols { fallback, items, .. }) => {
                assert!(*fallback);
                assert!(Arc::ptr_eq(items, &first));
            }
            other => panic!("unexpected popover: {other:?}"),
        }
        assert!(s.lsp_state.query_cancel.is_none());
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("code-reader-lsp-sym-0-0").is_some());
}

#[gpui::test]
fn reader_badges_and_location_previews_never_touch_the_filesystem(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join(".hisyocode");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("lsp.toml"), "[servers.rust-analyzer]\ncommand = \"./ra-wrapper\"\n").unwrap();
    let file = dir.path().join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    let store = cx.new(|_| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        s.set_lsp_context(Some(mock_ctx(dir.path().to_path_buf(), empty_mock(None))));
        s
    });
    store.update(cx, |s, _| {
        // No background snapshot yet: no badge (and no synchronous catalog read).
        assert!(s.lsp_badge_for_path(&file).is_none());
        let ctx = s.lsp_ctx.as_ref().unwrap();
        let cache = super::lsp_ui::LspCatalogCache::compute(dir.path(), Some(dir.path()), &Default::default());
        assert_eq!(cache.unapproved_commands.get("rust-analyzer").map(String::as_str), Some("./ra-wrapper"));
        ctx.backend.set_catalog_cache(Arc::new(cache));
    });
    // Deleting the project file must not change the rendered badge: it reads the snapshot only.
    std::fs::remove_dir_all(&cfg).unwrap();
    store.update(cx, |s, _| {
        let badge = s.lsp_badge_for_path(&file).expect("badge from snapshot");
        assert!(badge.project_command_unapproved);
        assert_eq!(badge.project_command.as_deref(), Some("./ra-wrapper"));
    });

    let loc = hisyocode_core::lsp::LspLocation {
        path: file.clone(),
        line: 0,
        character: 3,
        end_line: 0,
        end_character: 7,
        preview: None,
    };
    assert_eq!(super::lsp_ui::location_preview(&loc), None, "no file read for previews");
    let with_preview = hisyocode_core::lsp::LspLocation { preview: Some("  fn main() {}  ".into()), ..loc };
    assert_eq!(super::lsp_ui::location_preview(&with_preview), Some("fn main() {}"));
}

#[gpui::test]
fn superseded_highlight_job_is_skipped_and_retried_when_shown(cx: &mut gpui::TestAppContext) {
    let store = cx.new(|cx| {
        let mut s = CodeReaderStore::new(SplitAxis::Horizontal, 0.5);
        // Two opens without yielding: the first job is superseded before it runs.
        s.open_tab_immediate(PaneId(0), sample_tab("/tmp/first.rs", 4), None, None, true, cx);
        s.open_tab_immediate(PaneId(0), sample_tab("/tmp/second.rs", 4), None, None, true, cx);
        s
    });
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        let pane = s.primary_pane();
        assert!(pane.tabs[0].highlights.is_none(), "superseded job must not parse");
        assert_eq!(pane.tabs[0].highlight_generation, 0);
        assert!(pane.tabs[1].highlights.is_some());
    });
    store.update(cx, |s, cx| s.select_tab_in_pane(PaneId(0), 0, cx));
    cx.run_until_parked();
    store.read_with(cx, |s, _| assert!(s.primary_pane().tabs[0].highlights.is_some()));
}

#[gpui::test]
fn popout_hidden_sidebar_is_not_notified_by_main_window(cx: &mut gpui::TestAppContext) {
    let (main_view, main_cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("sidebar-iso", "Sidebar", TurnStatus::Completed)]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    main_cx.update(crate::ui_diagnostics::draw_for_bounds);
    main_view.update(main_cx, |root, cx| {
        root.open_popout_panel(cx).unwrap();
    });
    main_cx.run_until_parked();
    let (popout_win, sidebar) = main_view.read_with(main_cx, |root, _| {
        let handle = root.right_panel.popout.active.as_ref().unwrap();
        (handle.window, handle.sidebar.clone())
    });
    let dirty = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let dirty_obs = dirty.clone();
    main_cx.update(|_, cx| {
        cx.observe(&sidebar, move |_, _| dirty_obs.set(dirty_obs.get() + 1)).detach();
    });

    let mut popout_cx = gpui::VisualTestContext::from_window(popout_win.into(), main_cx);
    popout_cx.simulate_resize(size(px(1100.), px(760.)));
    popout_cx.update(crate::ui_diagnostics::draw_for_bounds);
    let toggle = popout_cx.debug_bounds("popout-toggle-sidebar").unwrap().center();
    popout_cx.simulate_click(toggle, gpui::Modifiers::default());
    popout_cx.run_until_parked();
    dirty.set(0);

    main_view.update(main_cx, |root, cx| {
        assert!(root.popout_sidebar_id().is_none());
        root.notify_right_panel(cx);
        cx.notify();
    });
    main_cx.run_until_parked();
    assert_eq!(dirty.get(), 0, "hidden pop-out sidebar must not redraw for main-window updates");

    let mut popout_cx = gpui::VisualTestContext::from_window(popout_win.into(), main_cx);
    popout_cx.update(crate::ui_diagnostics::draw_for_bounds);
    let toggle = popout_cx.debug_bounds("popout-toggle-sidebar").unwrap().center();
    popout_cx.simulate_click(toggle, gpui::Modifiers::default());
    popout_cx.run_until_parked();
    assert_eq!(dirty.get(), 1, "reopening the left column refreshes it once");
    main_view.read_with(main_cx, |root, _| assert!(root.popout_sidebar_id().is_some()));
}

#[gpui::test]
fn file_preview_truncated_line_click_and_double_click_do_not_panic(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    // 4,098 bytes single line (no trailing newline): truncated at 4,096 bytes with 3-byte '…'.
    let path = dir.path().join("long.rs");
    let content = format!("let s = \"{}\";", "a".repeat(4087));
    assert_eq!(content.len(), 4098);
    std::fs::write(&path, &content).unwrap();

    let (view, window_cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("trunc", "Trunc", TurnStatus::Completed)]);
        root.list.select(0);
        root
    });
    window_cx.simulate_resize(size(px(1100.), px(760.)));
    view.update(window_cx, |root, cx| {
        root.load_file_view(&path).unwrap();
        root.sync_file_preview(cx);
    });
    window_cx.run_until_parked();
    window_cx.update(crate::ui_diagnostics::draw_for_bounds);

    // Click & double-click past the truncated line's trailing ellipsis / right edge.
    let click_pt = gpui::point(px(1080.), px(150.));
    window_cx.simulate_mouse_down(click_pt, gpui::MouseButton::Left, gpui::Modifiers::default());
    window_cx.simulate_mouse_up(click_pt, gpui::MouseButton::Left, gpui::Modifiers::default());
    window_cx.simulate_mouse_down(click_pt, gpui::MouseButton::Left, gpui::Modifiers::default());
    window_cx.simulate_mouse_up(click_pt, gpui::MouseButton::Left, gpui::Modifiers::default());
    window_cx.update(crate::ui_diagnostics::draw_for_bounds);

    // Also verify a multibyte line > 4,096 bytes stays on valid UTF-8 boundaries.
    let mb_path = dir.path().join("long_ja.txt");
    let mb_content = "あ".repeat(1500); // 4,500 bytes
    std::fs::write(&mb_path, &mb_content).unwrap();
    view.update(window_cx, |root, cx| {
        root.load_file_view(&mb_path).unwrap();
        root.sync_file_preview(cx);
    });
    window_cx.run_until_parked();
    window_cx.update(crate::ui_diagnostics::draw_for_bounds);
    window_cx.simulate_mouse_down(click_pt, gpui::MouseButton::Left, gpui::Modifiers::default());
    window_cx.simulate_mouse_up(click_pt, gpui::MouseButton::Left, gpui::Modifiers::default());
    window_cx.update(crate::ui_diagnostics::draw_for_bounds);
}
