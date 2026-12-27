use super::*;

#[test]
fn reasoning_progress_shows_thinking() {
    let mut session = session("thinking-status", "思考", TurnStatus::Running);
    session.turns[0].items = vec![TurnItem::Reasoning { text: "確認する".into() }];
    assert_eq!(TurnProgress::from_turn(&session.turns[0]).activity.as_ref(), "考え中…");
}

#[gpui::test]
fn suggestion_keys_insert_only_into_an_empty_existing_composer(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = root_with_slash_commands(
            session("suggestions", "提案", TurnStatus::Completed), Vec::new(),
        );
        root.open_new_thread().unwrap();
        root.focus = Focus::Composer;
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    view.update(cx, |root, cx| {
        root.new_thread.open = false;
        root.suggestions = vec!["状況を確認".into(), "進捗を教えて".into()];
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let composer_bounds = cx.debug_bounds("composer").unwrap();
    let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
    cx.simulate_click(composer_input, gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert!(root.suggestion_keys_active(), "active={} new_thread={} composing={} draft={:?} suggestions={} completions={}",
            root.slash_keys_active(), root.new_thread.open, root.is_composing(), root.composer.draft,
            root.suggestions.len(), root.completion_items().len());
    });

    cx.simulate_keystrokes("tab");
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "状況を確認");
        assert_eq!(root.focus, Focus::Composer);
        assert!(root.queue.threads.is_empty());
    });
    cx.simulate_input(" よろしく");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "状況を確認 よろしく"));

    cx.simulate_keystrokes("tab");
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "状況を確認 よろしく");
        assert_eq!(root.focus, Focus::List);
    });

    view.update(cx, |root, cx| {
        root.focus = Focus::Composer;
        root.composer.set_draft("");
        cx.notify();
    });
    let composer_bounds = cx.debug_bounds("composer").unwrap();
    let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
    cx.simulate_click(composer_input, gpui::Modifiers::default());
    cx.simulate_keystrokes("right");
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "状況を確認");
        assert_eq!(root.focus, Focus::Composer);
    });
    cx.simulate_input(" よろしく");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "状況を確認 よろしく"));

    view.update(cx, |root, cx| {
        root.focus = Focus::Composer;
        root.composer.set_draft("");
        root.new_thread.open = true;
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let composer_bounds = cx.debug_bounds("composer").unwrap();
    let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
    cx.simulate_click(composer_input, gpui::Modifiers::default());
    cx.simulate_keystrokes("tab");
    view.read_with(cx, |root, _| {
        assert_eq!(root.suggestions.len(), 2);
        assert!(root.composer.draft.is_empty());
    });
    view.update(cx, |root, cx| {
        root.focus = Focus::Composer;
        cx.notify();
    });
    let composer_bounds = cx.debug_bounds("composer").unwrap();
    let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
    cx.simulate_click(composer_input, gpui::Modifiers::default());
    cx.simulate_keystrokes("right");
    view.read_with(cx, |root, _| {
        assert_eq!(root.suggestions.len(), 2);
        assert!(root.composer.draft.is_empty());
    });

    view.update(cx, |root, cx| {
        root.new_thread.open = false;
        root.suggestions.clear();
        root.focus = Focus::Composer;
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let composer_bounds = cx.debug_bounds("composer").unwrap();
    let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
    cx.simulate_click(composer_input, gpui::Modifiers::default());
    cx.simulate_keystrokes("tab");
    view.read_with(cx, |root, _| assert!(root.composer.draft.is_empty()));
    view.update(cx, |root, cx| {
        root.focus = Focus::Composer;
        cx.notify();
    });
    let composer_bounds = cx.debug_bounds("composer").unwrap();
    let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
    cx.simulate_click(composer_input, gpui::Modifiers::default());
    cx.simulate_keystrokes("right");
    view.read_with(cx, |root, _| assert!(root.composer.draft.is_empty()));
}

#[gpui::test]
fn shift_tab_in_composer_cycles_permission(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::PermissionMode;
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("perm", "会話", TurnStatus::Completed);
        row.agent = AgentKind::Claude;
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.focus = Focus::Composer;
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(view.read_with(cx, |root, _| root.current_permission()), PermissionMode::Supervised);
    for expected in [PermissionMode::AutoEdits, PermissionMode::Auto, PermissionMode::FullAccess, PermissionMode::Supervised] {
        cx.simulate_keystrokes("shift-tab");
        let (mode, focus) = view.read_with(cx, |root, _| (root.current_permission(), root.focus));
        assert_eq!(mode, expected);
        assert_eq!(focus, Focus::Composer);
    }
}

#[gpui::test]
fn composer_menu_toggles_claude_auto_compact_for_the_next_send(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::ContextWindow;
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut claude = session("auto-compact", "会話", TurnStatus::Completed);
        claude.agent = AgentKind::Claude;
        claude.context = Some(ContextWindow {
            used: 23_450, max: Some(100_000), auto_compact_threshold: Some(80_000),
        });
        let mut root = RootView::with_sessions(vec![claude]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(970.), px(560.)));
    draw(cx);
    let key = view.read_with(cx, |root, _| root.selected_key().unwrap());
    assert_eq!(view.read_with(cx, |root, _| root.thread_turn_options(&key).auto_compact), Some(true));

    let toggle = |cx: &mut gpui::VisualTestContext| {
        let trigger = cx.debug_bounds("composer-actions").unwrap();
        cx.simulate_click(trigger.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("composer.toggleAutoCompact").expect("Claude の自動圧縮");
        cx.simulate_click(row.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
    };
    toggle(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.fill.prefs.claude_auto_compact);
        assert_eq!(root.thread_turn_options(&key).auto_compact, Some(false));
        assert!(root.composer_menu.is_none());
    });
    assert!(!hisyocode_core::ui_prefs::load(&hisyocode_core::sys::home_dir()).claude_auto_compact);
    let gauge = cx.debug_bounds("thread-header-context-usage").unwrap();
    cx.simulate_mouse_move(gauge.center(), None, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("自動圧縮 オフ").is_some());
    assert!(cx.debug_bounds("自動圧縮 80000 トークン").is_none());
    cx.simulate_mouse_move(gpui::point(px(5.), px(300.)), None, gpui::Modifiers::default());
    draw(cx);

    toggle(cx);
    view.read_with(cx, |root, _| {
        assert!(root.fill.prefs.claude_auto_compact);
        assert_eq!(root.thread_turn_options(&key).auto_compact, Some(true));
    });

    let (codex, cx) = cx.add_window_view(|_, _| {
        let mut codex = session("auto-compact-codex", "Codex", TurnStatus::Completed);
        codex.agent = AgentKind::Codex;
        let mut root = RootView::with_sessions(vec![codex]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(970.), px(560.)));
    codex.update(cx, |root, cx| {
        let key = root.selected_key().unwrap();
        assert_eq!(root.thread_turn_options(&key).auto_compact, None);
        root.toggle_composer_menu(ComposerMenu::Actions);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("composer-actions-menu").is_some());
    assert!(cx.debug_bounds("composer.toggleAutoCompact").is_none());
}

#[gpui::test]
fn fresh_composer_keeps_send_at_the_right_edge_with_a_wrapping_draft(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    cx.simulate_resize(gpui::size(px(1400.), px(900.)));
    for draft in ["short".to_owned(), format!("https://example.com/{}", "a".repeat(300)), "word ".repeat(200)] {
        view.update(cx, |root, cx| {
            root.open_new_thread().unwrap();
            root.composer.set_draft(&draft);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let composer = cx.debug_bounds("composer").unwrap();
        let send = cx.debug_bounds("composer-send").unwrap();
        assert!(composer.right() - send.right() < px(32.),
            "draft len {}: send {:?} composer {:?}", draft.len(), send, composer);
    }
}

#[gpui::test]
fn model_picker_opens_from_the_fixed_right_edge_of_its_chip(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    cx.simulate_resize(gpui::size(px(1400.), px(900.)));
    cx.update(|window, cx| window.draw(cx).clear());
    view.update(cx, |root, cx| {
        root.open_model_picker();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let chip = cx.debug_bounds("composer-approval").unwrap();
    let composer = cx.debug_bounds("composer").unwrap();
    let popup = cx.debug_bounds("model-picker-popup").unwrap();
    // モデル名や承認方法の幅が変わっても、パネルは承認方法の右端にそろう。
    assert!((popup.right() - chip.right()).abs() < px(1.), "{popup:?} {chip:?}");
    view.update(cx, |root, cx| {
        let _ = root.dispatch("composer.cyclePermission");
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let moved = cx.debug_bounds("model-picker-popup").unwrap();
    assert!((moved.right() - popup.right()).abs() < px(1.), "{moved:?} {popup:?}");
    assert!((composer.top() - popup.bottom() - crate::theme::SP_1_5).abs() <= px(1.), "{popup:?} {composer:?}");

    let place = cx.debug_bounds("model-picker-place").unwrap();
    cx.simulate_click(place.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let location = cx.debug_bounds("location-picker-popup").unwrap();
    assert!((composer.top() - location.bottom() - crate::theme::SP_1_5).abs() <= px(1.));
    assert!((location.right() - chip.right()).abs() <= px(1.));
    assert!(location.size.height < popup.size.height);

    view.update(cx, |root, cx| {
        root.focus_composer();
        root.open_model_picker();
        root.set_picker_query("存在しないモデル".into());
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let filtered = cx.debug_bounds("model-picker-popup").unwrap();
    assert!(filtered.size.height < popup.size.height);
}

#[test]
fn send_key_setting_swaps_enter_and_shift_enter_in_the_composer() {
    let mut root = RootView::with_sessions(vec![session("send-key", "会話", TurnStatus::Completed)]);
    root.list.select(0);
    let key = ThreadKey::of(&root.list.sessions[0]);
    let (_done, result) = std::sync::mpsc::channel();
    root.refresh.reconnecting.insert(key.clone(), refresh::ThreadJob(result));
    root.focus = Focus::Composer;
    root.composer.set_draft("一行目");
    root.handle_key("shift-enter").unwrap();
    assert_eq!(root.composer.draft, "一行目\n");
    root.fill.prefs.shift_enter_sends = true;
    root.handle_key("enter").unwrap();
    assert_eq!(root.composer.draft, "一行目\n\n");
    root.handle_key("shift-enter").unwrap();
    assert_eq!(root.composer.draft, "");
    assert_eq!(root.queue.list(&key).len(), 1);
}

#[gpui::test]
fn fresh_heading_is_above_the_bottom_anchored_composer(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.open_new_thread().unwrap();
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let chat = cx.debug_bounds("fresh-chat").unwrap();
    let heading = cx.debug_bounds("fresh-heading").unwrap();
    let composer = cx.debug_bounds("composer").unwrap();
    assert!(heading.bottom() < composer.top());
    assert_eq!(chat.bottom() - composer.bottom(), crate::theme::SP_6);
}

#[gpui::test]
fn fresh_thread_shows_the_floating_thread_info(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.open_new_thread().unwrap();
        root.new_thread.cwd = "/tmp/fresh-float".into();
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1800.), px(720.)));
    draw(cx);
    let card = cx.debug_bounds("thread-info-float-card").expect("float card on a new thread");
    assert!(cx.debug_bounds("thread-info-identity").is_some());
    assert!(cx.debug_bounds("chip-cwd-fresh-float").is_some());
    assert!(cx.debug_bounds("right-panel-toggle").is_none_or(|toggle| toggle.bottom() <= card.top()));
    assert!(card.bottom() <= cx.debug_bounds("composer").unwrap().top());
    cx.simulate_resize(size(px(900.), px(720.)));
    draw(cx);
    assert!(cx.debug_bounds("thread-info-pill").is_some());
    view.update(cx, |root, _| {
        root.fill.prefs.thread_info.visible = false;
        assert!(!root.show_thread_info_card(true));
    });
}

#[gpui::test]
fn composer_stays_fixed_as_transcript_queue_and_errors_change(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("layout", "Layout", TurnStatus::Running)]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    draw(cx);
    let composer = cx.debug_bounds("composer").unwrap();
    for count in [0, 1, 3] {
        view.update(cx, |root, cx| {
            root.queue = QueueStore::default();
            let key = root.queue_key().unwrap();
            for _ in 0..count {
                root.queue.enqueue(key.clone(), "queued follow-up", 1).unwrap();
            }
            root.list.selected_session_mut().unwrap().turns[0].items = vec![TurnItem::AssistantMessage {
                text: "Transcript\n".repeat(if count == 3 { 120 } else { 1 }),
            }];
            root.last_error = (count == 3).then(|| "通知の表示".into());
            cx.notify();
        });
        cx.simulate_keystrokes("enter enter enter");
        draw(cx);
        assert_eq!(cx.debug_bounds("composer").unwrap(), composer);
        if count > 0 {
            let queue = cx.debug_bounds("queue-panel").unwrap();
            assert!(cx.debug_bounds("detail").unwrap().bottom() <= queue.top());
            assert!(queue.top() < composer.top());
        }
    }
}

#[test]
fn ctrl_n_opens_new_thread_instead_of_denying() {
    let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::Completed)]);
    root.handle_key("ctrl-n").unwrap();
    assert!(root.new_thread.open);
    root.handle_key("escape").unwrap();
    assert!(!root.new_thread.open);
}

#[test]
fn palette_and_settings_preserve_the_fresh_draft() {
    let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::Completed)]);
    root.dispatch("thread.new").unwrap();
    assert!(root.new_thread.open);
    assert!(!root.palette.open);
    root.dispatch("palette.open").unwrap();
    assert!(root.palette.open);
    assert!(root.new_thread.open);
    assert!(!root.settings.open);
    root.dispatch("thread.new").unwrap();
    assert!(root.new_thread.open);
    assert!(!root.palette.open);
    root.dispatch("settings.open").unwrap();
    assert!(root.settings.open);
    assert!(root.new_thread.open);
    assert!(!root.palette.open);
    root.handle_key("escape").unwrap();
    assert!(!root.settings.open);
    root.handle_key("ctrl-,").unwrap();
    assert!(root.settings.open);
    root.dispatch("palette.open").unwrap();
    root.palette.edit_query("設定".into());
    complete_palette_fixture(&mut root);
    root.dispatch("confirm").unwrap();
    assert!(!root.settings.open);
    assert!(!root.palette.open);
}

#[test]
fn edit_from_here_fills_draft_and_reports_refused_rollback() {
    let mut s = session_with_user("s", "fix typo");
    s.agent = AgentKind::Claude;
    let mut root = RootView::with_sessions(vec![s]);
    assert_eq!(root.dispatch("composer.editFrom"), Err("未選択".into()));
    root.list.select(0);
    let err = root.dispatch("composer.editFrom").unwrap_err();
    assert!(err.contains("巻き戻し"));
    assert_eq!(root.composer.draft, "fix typo");
    assert_eq!(root.focus, Focus::Composer);
    assert_eq!(root.list.sessions[0].turns.len(), 1);
    root.composer.draft.clear();
    root.dispatch("composer.commitMessage").unwrap();
    assert_eq!(root.composer.draft, "fix typo");
}

#[test]
fn restart_fanout_and_export() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = crate::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("native-1"));
    root.live.cwd = "/tmp/example".into();
    assert_eq!(root.dispatch("thread.restart"), Err("未選択".into()));
    root.dispatch("thread.new").unwrap();
    root.new_thread.cwd = "/tmp/example".into();
    root.composer.set_draft("最初の質問");
    root.dispatch("composer.send").unwrap();
    let first = root.live.threads[0].thread_id.clone();
    root.live.select_thread(0);
    root.dispatch("thread.restart").unwrap();
    assert_eq!(root.live.threads.len(), 1);
    assert_eq!(root.live.threads[0].thread_id, first);

    root.composer.draft = "fix typo".into();
    root.fanout_models = "opus,sonnet".into();
    root.dispatch("thread.fanout").unwrap();
    assert_eq!(root.live.threads.len(), 3);

    let dest = std::env::temp_dir().join(format!(
        "hisyocode-export-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dest).unwrap();
    root.export_dest = Some(dest.clone());
    root.dispatch("diagnostics.export").unwrap();
    assert_eq!(root.last_export.as_deref(), Some(dest.as_path()));
    assert!(dest.exists());
    let _ = std::fs::remove_dir_all(&dest);
}

#[gpui::test]
fn find_stash_cite_queue_group_and_ref(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor();
    let mut docs = session_with_user("docs-1", "README のセットアップ手順を更新");
    docs.cwd = Some(std::path::PathBuf::from("/tmp/example/docs"));
    docs.updated_at = Some(20);
    docs.turns[0].items.push(TurnItem::AssistantMessage {
        text: "ミドルウェアを追加".into(),
    });
    let mut api = session("api-1", "レート制限", TurnStatus::Running);
    api.cwd = Some(std::path::PathBuf::from("/tmp/example/api-server"));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![docs, api]);
        root.list.select(0);
        root
    });
    view.update(cx, |root, cx| {
        root.dispatch("list.toggleGroup").unwrap();
        assert_eq!(root.list_mode, ListMode::Project);
        let groups = threads::project_groups(&root.list.sessions, &root.sidebar.store);
        assert_eq!(groups[0].0, "docs");

        root.handle_key("ctrl-f").unwrap();
        assert!(root.find.open);
        assert_eq!(root.focus, Focus::Find);
        root.type_text("ミドルウェア");
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert_eq!(root.find.hits.len(), 1);
        assert_eq!(root.find.status(), "1 / 1");
        root.handle_key("escape").unwrap();
        assert!(root.find.open);
        assert!(root.find.query.is_empty());
        root.handle_key("escape").unwrap();
        assert!(!root.find.open);

        root.composer.set_draft("下書き");
        root.handle_key("ctrl-s").unwrap();
        assert_eq!(root.composer.draft, "");
        assert!(root.composer.has_prompt_stash());
        root.handle_key("ctrl-s").unwrap();
        assert_eq!(root.composer.draft, "下書き");

        root.composer.draft.clear();
        root.dispatch("composer.cite").unwrap();
        assert!(root.composer.draft.contains("> ミドルウェアを追加"), "{}", root.composer.draft);

        root.dispatch("thread.copyRef").unwrap();
        assert_eq!(root.last_copied.as_deref(), Some("codex/docs-1"));

        root.list.select(1);
        root.composer.set_draft("続けて確認して");
        root.dispatch("composer.sendAndNew").unwrap();
        let key = ThreadKey::of(&root.list.sessions[1]);
        assert_eq!(root.queue.list(&key).len(), 1);
        assert!(root.new_thread.open);
        assert!(root.composer.draft.is_empty());

        root.close_new_thread();
        root.composer.set_draft("あとで見る");
        root.dispatch("composer.send").unwrap();
        let items = root.queue.list(&key);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "続けて確認して");
        assert_eq!(items[1].text, "あとで見る");

        root.queue_selected = Some(items[1].id.clone());
        assert_eq!(
            root.dispatch("queue.sendNow").unwrap_err(),
            "このスレッドはアプリから操作できません",
        );
        let items = root.queue.list(&key);
        assert_eq!(items[0].text, "あとで見る");
        assert_eq!(items[1].text, "続けて確認して");

        root.queue_selected = Some(items[0].id.clone());
        root.dispatch("queue.moveDown").unwrap();
        let items = root.queue.list(&key);
        assert_eq!(items[0].text, "続けて確認して");
        assert_eq!(items[1].text, "あとで見る");

        root.queue_selected = Some(items[1].id.clone());
        root.dispatch("queue.hold").unwrap();
        assert!(root.queue_is_held());
        root.dispatch("queue.edit").unwrap();
        assert_eq!(root.composer.draft, "あとで見る");
        assert_eq!(root.queue_editing.as_ref().map(|edit| &edit.id), Some(&items[1].id));
        assert_eq!(root.queue.list(&key).len(), 2);
        root.composer.set_draft("あとで見る（改）");
        root.handle_key("enter").unwrap();
        assert!(root.queue_editing.is_none());
        assert!(root.composer.draft.is_empty());
        let items = root.queue.list(&key);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].text, "あとで見る（改）");
    });
}

#[gpui::test]
fn composer_stash_menu_restores_swaps_and_deletes_items(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let attachment_path = home.path().join("note.txt");
    std::fs::write(&attachment_path, "添付内容").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("stash-menu", "退避", TurnStatus::Completed)]);
        root.list.select(0);
        root.focus = Focus::Composer;
        root.composer.set_draft("一つ目の本文");
        root.composer.attach(&attachment_path).unwrap();
        root.dispatch("composer.stash").unwrap();
        root.composer.set_draft("二つ目の本文");
        root.composer.attach(&attachment_path).unwrap();
        root.dispatch("composer.stash").unwrap();
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(960.), px(640.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let stash_button = cx.debug_bounds("stash-btn").unwrap();
    cx.simulate_click(stash_button.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("composer-stashes-menu").is_some());
    let second_item = cx.debug_bounds("composer-stash-item-1").unwrap();
    cx.simulate_click(second_item.center(), gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "一つ目の本文");
        assert_eq!(root.composer.attachments[0].path, attachment_path);
        assert_eq!(root.composer.prompt_stashes().len(), 1);
    });

    view.update(cx, |root, cx| {
        root.composer.set_draft("いま編集中");
        root.dispatch("composer.stash").unwrap();
        root.composer.set_draft("別の編集中");
        root.dispatch("composer.stashes").unwrap();
        cx.notify();
    });
    draw(cx);
    let second_item = cx.debug_bounds("composer-stash-item-1").unwrap();
    cx.simulate_click(second_item.center(), gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "二つ目の本文");
        assert_eq!(root.composer.prompt_stashes()[0].draft, "別の編集中");
        assert_eq!(root.composer.prompt_stashes()[1].draft, "いま編集中");
    });

    view.update(cx, |root, cx| {
        root.composer.set_draft("");
        root.composer.attachments.clear();
        root.dispatch("composer.stashes").unwrap();
        cx.notify();
    });
    draw(cx);
    let delete = cx.debug_bounds("composer-stash-delete-0").unwrap();
    cx.simulate_click(delete.center(), gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.prompt_stashes().len(), 1);
        assert_eq!(root.composer.prompt_stashes()[0].draft, "いま編集中");
    });
}

#[gpui::test]
fn attached_image_opens_the_editor_and_done_swaps_in_the_drawn_copy(cx: &mut gpui::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("hisyocode-annotate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("shot.png");
    // 圧縮した会話の画像は、名前が .png のまま中身が JPEG になる。
    image::RgbImage::from_pixel(200, 100, image::Rgb([255, 255, 255]))
        .save_with_format(&source, image::ImageFormat::Jpeg).unwrap();
    let (base, attached) = (dir.clone(), source.clone());
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(base);
        root.new_thread.open = true;
        root.composer.attachments.push(Attachment::read(&attached, true).unwrap());
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let open = cx.debug_bounds("composer-attachment-open").unwrap().center();
    cx.simulate_click(open, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let area = cx.debug_bounds("annotate-image").expect("editor is open");
    let (from, to) = (area.origin + gpui::point(px(20.), px(20.)), area.origin + gpui::point(px(120.), px(60.)));
    cx.simulate_event(gpui::MouseMoveEvent { position: from, ..Default::default() });
    cx.simulate_event(gpui::MouseDownEvent { position: from, button: gpui::MouseButton::Left, click_count: 1, ..Default::default() });
    cx.simulate_event(gpui::MouseMoveEvent { position: to, pressed_button: Some(gpui::MouseButton::Left), ..Default::default() });
    cx.simulate_event(gpui::MouseUpEvent { position: to, button: gpui::MouseButton::Left, click_count: 1, ..Default::default() });
    cx.update(|window, cx| window.draw(cx).clear());
    let done = cx.debug_bounds("annotate-done").unwrap().center();
    cx.simulate_click(done, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| {
        assert!(root.annotation.is_none());
        let [item] = root.composer.attachments.as_slice() else { panic!("{:?}", root.composer.attachments) };
        assert_ne!(item.path, source);
        let drawn = image::open(&item.path).unwrap().to_rgba8();
        assert_eq!(drawn.dimensions(), (200, 100));
        assert!(drawn.pixels().any(|pixel| pixel.0 != [255, 255, 255, 255]));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn floating_composer_popups_open_above_triggers_without_focus_shift(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut thread = session(
            "s-popup",
            "ポップアップ位置",
            TurnStatus::Completed,
        );
        thread.agent = AgentKind::Claude;
        let mut root = RootView::with_sessions(vec![thread]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());

    let approval_trigger = cx.debug_bounds("composer-approval").unwrap();
    cx.simulate_click(approval_trigger.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());

    let popup_bounds = cx.debug_bounds("composer-permissions-popup").unwrap();
    let composer = cx.debug_bounds("composer").unwrap();
    assert!((composer.top() - popup_bounds.bottom() - crate::theme::SP_1_5).abs() <= px(1.),
        "popup={popup_bounds:?} composer={composer:?}");
    let last = cx.debug_bounds("permission-option-3").unwrap();
    let bottom_padding = crate::theme::SP_1 + px(1.);
    assert!((popup_bounds.bottom() - last.bottom() - bottom_padding).abs() <= px(1.),
        "popup={popup_bounds:?} last={last:?}");
    let opt0_before = cx.debug_bounds("permission-option-0").unwrap();
    let opt1_before = cx.debug_bounds("permission-option-1").unwrap();
    assert!(opt0_before.bottom() <= opt1_before.top());

    cx.simulate_keystrokes("down");
    cx.update(|window, cx| window.draw(cx).clear());
    let opt0_after = cx.debug_bounds("permission-option-0").unwrap();
    let opt1_after = cx.debug_bounds("permission-option-1").unwrap();
    assert_eq!(opt0_before, opt0_after);
    assert_eq!(opt1_before, opt1_after);

    cx.simulate_resize(gpui::size(px(1380.), px(1480.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let tall_composer = cx.debug_bounds("composer").unwrap();
    let tall_popup = cx.debug_bounds("composer-permissions-popup").unwrap();
    assert!((tall_composer.top() - tall_popup.bottom() - crate::theme::SP_1_5).abs() <= px(1.));
    assert_eq!(tall_popup.size.height, popup_bounds.size.height);

    view.update(cx, |root, cx| {
        root.toggle_composer_menu(ComposerMenu::Actions);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let composer = cx.debug_bounds("composer").unwrap();
    let actions_menu = cx.debug_bounds("composer-actions-menu").unwrap();
    assert!(
        actions_menu.bottom() <= composer.top(),
        "actions menu bottom {:?} overlaps composer top {:?}",
        actions_menu.bottom(),
        composer.top()
    );

    let (_, shorter) = cx.add_window_view(|_, _| {
        let mut thread = session("s-popup-short", "ポップアップ位置", TurnStatus::Completed);
        thread.agent = AgentKind::Cursor;
        let mut root = RootView::with_sessions(vec![thread]);
        root.list.select(0);
        root
    });
    shorter.simulate_resize(gpui::size(px(960.), px(720.)));
    shorter.update(crate::ui_diagnostics::draw_for_bounds);
    let trigger = shorter.debug_bounds("composer-approval").unwrap();
    shorter.simulate_click(trigger.center(), gpui::Modifiers::default());
    shorter.update(crate::ui_diagnostics::draw_for_bounds);
    let panel = shorter.debug_bounds("composer-permissions-popup").unwrap();
    let last = shorter.debug_bounds("permission-option-2").unwrap();
    let composer = shorter.debug_bounds("composer").unwrap();
    assert!((composer.top() - panel.bottom() - crate::theme::SP_1_5).abs() <= px(1.));
    assert!((panel.bottom() - last.bottom() - bottom_padding).abs() <= px(1.));
    assert!(panel.size.height < popup_bounds.size.height);
}
