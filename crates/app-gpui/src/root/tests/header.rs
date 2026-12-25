use super::*;

#[gpui::test]
fn cache_compaction_shows_progress_then_the_result(cx: &mut gpui::TestAppContext) {
    // 位置の記録は描き直しても残るので、状態ごとに窓を分ける。
    for since in [Some(1_000), None] {
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut row = session("compacting", "圧縮", TurnStatus::Completed);
            let slot = row.turns[0].items.len();
            row.turns[0].items.push(TurnItem::Notice { text: "送信前に圧縮".into() });
            row.turns[0].item_times.insert(slot, hisyocode_core::session::ItemTime { started_at: 1_000, updated_at: 1_000 });
            row.compacting_since = since;
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(1000.), px(640.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(cx.debug_bounds("turn-progress-compacting").is_some(), since.is_some());
        assert_eq!(cx.debug_bounds("cache-compaction-done").is_some(), since.is_none());
    }
}

#[gpui::test]
fn hover_keeps_label_dimensions(cx: &mut gpui::TestAppContext) {
    use crate::theme::hover_test::Labels;
    use gpui::{point, Modifiers, VisualTestContext};

    let diff_labels = [
        ("ファイル", true),
        ("差分", false),
        ("作業中", false),
        ("ステージ", true),
        ("未ステージ", true),
        ("ターン", true),
        ("ブランチ", true),
        ("コミット", true),
        ("履歴", true),
        ("レビュー", true),
    ];
    let settings_labels = [("一般", false), (crate::settings::Page::Keys.title(), true)];
    let palette_labels = [("レビューを開く", true)];
    let approval_labels = [("確認なし", true)];
    cx.update(|app| app.set_global(Labels(
        diff_labels.iter().chain(&settings_labels).chain(&palette_labels).chain(&approval_labels)
            .map(|(label, _)| (SharedString::from(*label), None)).collect(),
    )));
    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.sync_empty_composer();
        root.new_thread.waiting_default_permission = false;
        root.composer.permission = hisyocode_core::session::PermissionMode::FullAccess;
        root.show_panel_tab(PanelTab::Diff);
        root
    });
    cx.simulate_resize(size(px(1280.), px(720.)));

    let check_labels = |cx: &mut VisualTestContext, labels: &[(&str, bool)]| {
        let draw = |cx: &mut VisualTestContext, label: &str| cx.update(|window, app| {
            *app.global_mut::<Labels>().0.get_mut(label).unwrap() = None;
            crate::ui_diagnostics::draw_for_bounds(window, app);
            app.global::<Labels>().0[label].unwrap_or_else(|| panic!("{label} was not painted"))
        });
        for &(label, changes_color) in labels {
            cx.simulate_mouse_move(point(px(0.), px(0.)), None, Modifiers::default());
            let before = draw(cx, label);
            assert!(before.bounds.size.width > px(0.) && before.bounds.size.height > px(0.), "{label}");
            cx.simulate_mouse_move(before.bounds.center(), None, Modifiers::default());
            let hovered = draw(cx, label);
            if changes_color {
                assert_ne!(before.color, hovered.color, "{label}: hover did not reach the label");
            } else {
                assert_eq!(before.color, hovered.color, "{label}: label color");
            }
            assert_eq!(before.bounds.size, hovered.bounds.size, "{label}: layout dimensions");
            assert_eq!(before.text_size, hovered.text_size, "{label}: painted text dimensions");
            assert_eq!(before.weight, hovered.weight, "{label}: font weight");
        }
    };

    check_labels(cx, &diff_labels);
    view.update(cx, |root, cx| {
        root.new_thread.open = true;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_mouse_move(point(px(0.), px(0.)), None, Modifiers::default());
    let before = cx.update(|window, app| {
        *app.global_mut::<Labels>().0.get_mut("確認なし").unwrap() = None;
        crate::ui_diagnostics::draw_for_bounds(window, app);
        app.global::<Labels>().0["確認なし"].unwrap_or_else(|| panic!("確認なし was not painted"))
    });
    assert!(cx.debug_bounds("composer-approval").is_some(), "composer-approval was not rendered");
    assert!(before.bounds.size.width > px(0.) && before.bounds.size.height > px(0.));
    assert!(before.text_size.width <= before.bounds.size.width, "確認なし: text exceeds bounds before hover");
    cx.simulate_mouse_move(before.bounds.center(), None, Modifiers::default());
    let hovered = cx.update(|window, app| {
        *app.global_mut::<Labels>().0.get_mut("確認なし").unwrap() = None;
        crate::ui_diagnostics::draw_for_bounds(window, app);
        app.global::<Labels>().0["確認なし"].unwrap_or_else(|| panic!("確認なし was not painted while hovered"))
    });
    assert_ne!(before.color, hovered.color, "確認なし: hover did not reach the label");
    assert_eq!(before.bounds.size, hovered.bounds.size, "確認なし: layout dimensions");
    assert_eq!(before.text_size, hovered.text_size, "確認なし: painted text dimensions");
    assert_eq!(before.weight, hovered.weight, "確認なし: font weight");
    assert!(hovered.text_size.width <= hovered.bounds.size.width, "確認なし: text exceeds bounds while hovered");
    view.update(cx, |root, cx| {
        root.new_thread.open = false;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, cx| {
        root.settings.select_page(crate::settings::Page::General);
        root.settings.open = true;
        cx.notify();
    });
    check_labels(cx, &settings_labels);
    view.update(cx, |root, cx| {
        root.settings.open = false;
        root.dispatch("palette.open").unwrap();
        root.type_text("レビュー");
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    check_labels(cx, &palette_labels);
}

#[gpui::test]
fn sidebar_and_composer_show_provider_logos(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut parent = session("agy-logos", "親スレッド", TurnStatus::Completed);
        parent.agent = AgentKind::Other("agy".into());
        let mut child = session("claude-logos", "子スレッド", TurnStatus::Completed);
        child.agent = AgentKind::Claude;
        child.parent = Some(parent.id.clone());
        let parent_key = ThreadKey::of(&parent);
        let mut root = RootView::with_sessions(vec![parent, child]);
        root.list.select(0);
        root.open_children.insert(parent_key, true);
        root
    });
    cx.simulate_resize(size(px(1000.), px(640.)));
    cx.update(|window, app| window.draw(app).clear());

    for (container, selector) in [
        ("thread-other:agy/agy-logos", "thread-provider-logo-other:agy/agy-logos"),
        ("thread-claude/claude-logos", "thread-provider-logo-claude/claude-logos"),
        ("composer-model", "composer-provider-logo"),
    ] {
        let logo = cx.debug_bounds(selector).expect(selector);
        assert_eq!(logo.size, size(px(14.), px(14.)), "{selector}");
        assert!(cx.debug_bounds(container).expect(container).contains(&logo.center()));
    }
}

#[gpui::test]
fn lucide_icons_render_and_existing_threads_keep_git_controls_in_info(cx: &mut gpui::TestAppContext) {
    use gpui::{AssetSource, Image, ImageFormat};
    use hisyocode_core::git::project_git::Branches;

    let assets = crate::ui::IconAssets;
    let paths = assets.list("icons/").unwrap();
    assert!(paths.iter().any(|path| path.as_ref() == "icons/info.svg"));
    cx.update(|app| {
        let renderer = app.svg_renderer();
        for path in paths {
            let bytes = assets.load(&path).unwrap().expect("embedded SVG");
            let image = Image::from_bytes(ImageFormat::Svg, bytes.into_owned())
                .to_image_data(renderer.clone())
                .unwrap();
            assert!(image.as_bytes(0).unwrap().chunks_exact(4).any(|pixel| pixel[3] > 0), "{path}");
        }
    });

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("icon-controls", "会話", TurnStatus::Running);
        row.turns[0].items.extend([
            TurnItem::FileChange { path: "src/main.rs".into(), additions: Some(1), deletions: None },
            TurnItem::Command {
                context: Default::default(),
                command: "cargo check".into(), exit_code: None, output: None, end: Default::default(),
            },
        ]);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.project_git.branches = Some(Branches {
            current: Some("main".into()),
            local: vec!["main".into(), "feature".into()],
            changed: 2,
            has_head: true,
            root: std::env::temp_dir(),
        });
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1000.), px(640.)));
    draw(cx);

    let progress = cx.debug_bounds("turn-progress").unwrap();
    for selector in ["turn-files", "turn-commands"] {
        assert!(progress.contains(&cx.debug_bounds(selector).unwrap().center()), "{selector}");
    }
    assert!(cx.debug_bounds("thread-interrupt").is_none());
    assert!(cx.debug_bounds("composer-send").is_some());

    assert!(cx.debug_bounds("thread-info-chip").is_none());
    if cx.debug_bounds("thread-info-pill").is_some() {
        let pill = cx.debug_bounds("thread-info-pill").unwrap();
        cx.simulate_click(pill.center(), gpui::Modifiers::default());
        draw(cx);
        std::thread::sleep(Duration::from_millis(240));
        draw(cx);
    }
    let branch = cx.debug_bounds("composer-branch").unwrap().center();
    assert!(cx.debug_bounds("thread-info-float-card").unwrap().contains(&branch));
    assert!(cx.debug_bounds("chip-branch-main").is_some());

    cx.simulate_click(branch, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("branch-picker").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.project_git.picker);
        assert!(root.fill.prefs.thread_info.expanded);
    });

    let diff = cx.debug_bounds("thread-info-diff").unwrap().center();
    cx.simulate_click(diff, gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        assert!(!root.thread_info_open);
        assert!(!root.project_git.picker);
    });
}

#[gpui::test]
fn thread_info_shows_context_breakdown_for_the_current_thread(cx: &mut gpui::TestAppContext) {
    const ID: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    let record = serde_json::json!({"type":"user","isVisibleInTranscriptOnly":true,"message":{"content":
        "<local-command-stdout>\n40k / 200k tokens\nSystem prompt: 10k tokens (5%)\nMessages: 30k tokens (15%)\nFree space: 160k tokens (80%)\n</local-command-stdout>"
    }});
    std::fs::write(project.join(format!("{ID}.jsonl")), record.to_string()).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut first = session(ID, "最初のスレッド", TurnStatus::Completed);
        first.agent = AgentKind::Claude;
        first.context = Some(hisyocode_core::session::ContextWindow {
            used: 40_000, max: Some(200_000), auto_compact_threshold: None,
        });
        let mut second = first.clone();
        second.id.0 = "no-context-transcript".into();
        let mut root = RootView::with_sessions(vec![first, second]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.fill.prefs.thread_info.visible = false;
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1100.), px(720.)));
    draw(cx);
    let gauge = cx.debug_bounds("thread-header-context-usage").unwrap().center();
    cx.simulate_mouse_move(gauge, None, gpui::Modifiers::default());
    cx.run_until_parked();
    draw(cx);
    let hint = cx.debug_bounds("context-gauge-hover").unwrap();
    let summary = cx.debug_bounds("コンテキスト内訳: 会話 30k · システム指示 10k").unwrap();
    assert!(hint.contains(&summary.center()));

    cx.simulate_click(gauge, gpui::Modifiers::default());
    draw(cx);
    let detail = cx.debug_bounds("thread-context-breakdown").unwrap();
    for row in ["システム指示 10k · 5.0%", "会話 30k · 15.0%"] {
        assert!(detail.contains(&cx.debug_bounds(row).unwrap().center()));
    }

    view.update(cx, |root, cx| {
        assert!(root.thread_context_breakdown().is_some());
        root.list.select(1);
        assert!(root.thread_context_breakdown().is_none(), "the previous thread is still cached");
        cx.notify();
    });
    draw(cx);
    let gauge = cx.debug_bounds("thread-header-context-usage").unwrap().center();
    cx.simulate_click(gauge, gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.thread_info_open);
        assert!(root.thread_context_breakdown().is_none());
    });

    // Debug bounds retain entries from earlier frames. Paint the selected thread in a fresh window.
    let window = cx.update(|_, app| app.open_window(gpui::WindowOptions::default(), |_, _| view.clone()).unwrap());
    let mut fresh = gpui::VisualTestContext::from_window(*window, cx);
    fresh.simulate_resize(size(px(1100.), px(720.)));
    draw(&mut fresh);
    assert!(fresh.debug_bounds("thread-info-popover").is_some());
    assert!(fresh.debug_bounds("thread-context-breakdown").is_none());
}

#[gpui::test]
fn hovering_the_context_gauge_shows_exact_usage_immediately(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};
    use hisyocode_core::session::{ContextWindow, ReportedUsage};
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("context-hover", "会話", TurnStatus::Completed);
        row.agent = AgentKind::Claude;
        row.context = Some(ContextWindow {
            used: 23_450, max: Some(100_000), auto_compact_threshold: Some(80_000),
        });
        row.usage.input = 12_000;
        row.usage.output = 320;
        row.turns[0].reported_usage.push(ReportedUsage {
            request: None, model: "Opus".into(), usage: row.usage.clone(),
            cost_usd: Some("0.44".parse().unwrap()), service_tier: None,
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.prefs.claude_auto_compact = true;
        root.live.usage = vec![(ProviderId("claude".into()), None, UsageState::Known {
            snapshot: RateLimitSnapshot {
                windows: vec![
                    RateWindow {
                        label: "5 時間".into(), used_percent: 32., window_minutes: Some(300),
                        resets_at_ms: None,
                    },
                    RateWindow {
                        label: "週間".into(), used_percent: 10., window_minutes: Some(10_080),
                        resets_at_ms: Some(root.sidebar.now_ms + 7 * 24 * 60 * 60_000),
                    },
                ],
                plan: None,
            },
            at_ms: 1,
        })];
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(970.), px(560.)));
    draw(cx);
    assert!(cx.debug_bounds("context-gauge-hover").is_none());
    let gauge = cx.debug_bounds("thread-header-context-usage").unwrap();
    cx.simulate_mouse_move(gauge.center(), None, gpui::Modifiers::default());
    draw(cx);
    let card = cx.debug_bounds("context-gauge-hover").unwrap();
    for label in ["コンテキスト 23k / 100k トークン (23.4%)", "自動圧縮 80k トークン",
        "入力 12k · 出力 320", "5 時間 32.0% 使用", "週間 10.0% 使用（リセット あと 7 日）",
        "スレッドの費用 $0.44"] {
        let bounds = cx.debug_bounds(label).unwrap_or_else(|| panic!("missing row: {label}"));
        assert!(card.contains(&bounds.center()), "{label}");
    }
    assert!(card.right() <= px(970.));
    cx.simulate_mouse_move(gpui::point(px(5.), px(300.)), None, gpui::Modifiers::default());
    draw(cx);
    assert!(!view.read_with(cx, |root, _| root.context_gauge_hovered));
}

#[gpui::test]
fn thread_info_card_shows_per_model_cost_and_total(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::{ReportedUsage, TokenUsage};
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("thread-cost", "使用量", TurnStatus::Completed);
        row.turns[0].reported_usage = vec![
            ReportedUsage {
                request: None, model: "Opus".into(), cost_usd: Some("0.44".parse().unwrap()), service_tier: None,
                usage: TokenUsage { input: 3_000, output: 220, cached_input: 70_000,
                    cache_write: 500, ..Default::default() },
            },
            ReportedUsage {
                request: None, model: "Sonnet".into(), cost_usd: Some("0.13".parse().unwrap()), service_tier: None,
                usage: TokenUsage { input: 280, output: 300, ..Default::default() },
            },
        ];
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(1360.), px(640.)));
    draw(cx);
    assert!(cx.debug_bounds("thread-cost").is_none());
    let info = cx.debug_bounds("thread-info").unwrap().center();
    cx.simulate_click(info, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("thread-cost").is_some());
    let items = cx.debug_bounds("thread-info-items").unwrap().center();
    cx.simulate_click(items, gpui::Modifiers::default());
    draw(cx);
    let cost_toggle = cx.debug_bounds("thread-info-toggle-cost").unwrap().center();
    cx.simulate_click(cost_toggle, gpui::Modifiers::default());
    draw(cx);
    cx.simulate_keystrokes("escape");
    draw(cx);
    let table = cx.debug_bounds("thread-cost").unwrap();
    for (model, cost) in [
        ("thread-cost-row-Opus", "thread-cost-value-$0.44"),
        ("thread-cost-row-Sonnet", "thread-cost-value-$0.13"),
        ("thread-cost-row-合計", "thread-cost-value-$0.57"),
    ] {
        let row = cx.debug_bounds(model).unwrap();
        assert!(table.contains(&row.center()));
        assert!(row.contains(&cx.debug_bounds(cost).unwrap().center()));
    }
}

#[gpui::test]
fn floating_thread_info_uses_the_gutter_and_persists_switches(cx: &mut gpui::TestAppContext) {
    let home = temp_home("thread-info");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("float-card", "会話", TurnStatus::Completed);
        row.cwd = Some(home.join("project"));
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "会話の本文".into() });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.prefs = hisyocode_core::ui_prefs::load(&home);
        root.start_state_writer(home.clone());
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    // 縮小と拡大の動きは実時間で進むので、終わったことにしてから次を押す。
    let settle = |cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, _| root.thread_info_animation_started = None);
        draw(cx);
    };
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let point = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}; card={:?}, pill={:?}",
            cx.debug_bounds("thread-info-float-card"), cx.debug_bounds("thread-info-pill"))).center();
        cx.simulate_click(point, gpui::Modifiers::default());
        draw(cx);
    };
    cx.simulate_resize(size(px(1800.), px(650.)));
    draw(cx);
    let card = cx.debug_bounds("thread-info-float-card").unwrap();
    let detail = cx.debug_bounds("detail").unwrap();
    assert!(cx.debug_bounds("thread-info-identity").is_some());
    assert!(cx.debug_bounds("chip-cwd-project").is_some());
    assert!(cx.debug_bounds("transcript-rows").unwrap().right() <= card.left());
    assert!(card.right() <= detail.right());
    assert!(card.bottom() <= cx.debug_bounds("composer").unwrap().top());
    click(cx, "thread-info-collapse");
    assert!(cx.debug_bounds("thread-info-pill").is_some());
    view.read_with(cx, |root, _| assert!(root.fill.prefs.thread_info.collapsed));
    settle(cx);
    click(cx, "thread-info-pill");
    view.read_with(cx, |root, _| assert!(!root.fill.prefs.thread_info.collapsed));
    settle(cx);
    assert!(cx.debug_bounds("thread-info-float-card").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert_eq!(cx.debug_bounds("detail").unwrap(), detail);

    click(cx, "thread-info");
    assert!(cx.debug_bounds("thread-info-toggle-identity").is_none());
    click(cx, "thread-info-items");
    click(cx, "thread-info-toggle-identity");
    assert!(cx.debug_bounds("thread-info-float-card").unwrap().size.height < card.size.height);
    assert_eq!(cx.debug_bounds("detail").unwrap(), detail);
    let toggle = cx.debug_bounds("thread-info-toggle-visible").unwrap();
    let popover = cx.debug_bounds("thread-info-popover").unwrap();
    assert!(popover.contains(&toggle.center()), "toggle={toggle:?}, popover={popover:?}");
    click(cx, "thread-info-toggle-visible");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while hisyocode_core::ui_prefs::load(&home).thread_info.visible {
        assert!(std::time::Instant::now() < deadline, "thread info visibility was not saved");
        std::thread::sleep(Duration::from_millis(10));
    }
    view.read_with(cx, |root, _| {
        assert!(!root.show_thread_info_card(false));
        assert!(!root.thread_info_items_open);
        assert!(root.thread_info_open);
    });
    assert_eq!(cx.debug_bounds("detail").unwrap(), detail);
    let popover = cx.debug_bounds("thread-info-popover").unwrap();
    for row in ["thread-info-identity", "chip-cwd-project", "thread-info-editor", "thread-cost"] {
        assert!(popover.contains(&cx.debug_bounds(row).unwrap().center()), "{row}");
    }
    click(cx, "thread-info-toggle-visible");
    view.read_with(cx, |root, _| {
        assert!(root.show_thread_info_card(false));
        assert!(!root.thread_info_items_open);
    });
    assert!(cx.debug_bounds("thread-info-float-card").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    click(cx, "thread-info-collapse");
    settle(cx);
    view.read_with(cx, |root, _| assert!(root.fill.prefs.thread_info.collapsed));
    view.update(cx, |root, _| drop(root.state_writer.take()));
    let saved = hisyocode_core::ui_prefs::load(&home).thread_info;
    assert!(saved.visible);
    assert!(saved.collapsed);
    assert_eq!(saved.hidden, BTreeSet::from([ThreadInfoItem::Identity, ThreadInfoItem::Cost]));
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn floating_thread_info_auto_collapses_on_narrow_conversation(cx: &mut gpui::TestAppContext) {
    let home = temp_home("thread-info-narrow");
    std::fs::create_dir_all(&home).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut first = session("float-narrow", "会話", TurnStatus::Completed);
        first.cwd = Some(home.join("project"));
        let mut second = session("float-narrow-2", "別の会話", TurnStatus::Completed);
        second.cwd = Some(home.join("project"));
        let mut root = RootView::with_sessions(vec![first, second]);
        root.list.select(0);
        root.fill.prefs = hisyocode_core::ui_prefs::load(&home);
        root.start_state_writer(home.clone());
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(720.), px(560.)));
    draw(cx);
    assert!(cx.debug_bounds("thread-info-chip").is_none());
    assert!(cx.debug_bounds("thread-info-pill").is_some());
    assert!(cx.debug_bounds("thread-info-pill").unwrap().size.width <= px(THREAD_INFO_PILL_WIDTH));
    view.read_with(cx, |root, _| {
        assert!(!root.fill.prefs.thread_info.collapsed);
        assert!(!root.fill.prefs.thread_info.expanded);
    });
    let pill = cx.debug_bounds("thread-info-pill").unwrap();
    cx.simulate_click(pill.center(), gpui::Modifiers::default());
    draw(cx);
    view.update(cx, |root, _| root.thread_info_animation_started = None);
    draw(cx);
    assert!(cx.debug_bounds("thread-info-float-card").is_some());
    view.read_with(cx, |root, _| {
        assert!(root.fill.prefs.thread_info.expanded);
    });
    // スレッドを切り替えても、展開したフロートが閉じずに表示され続ける。
    view.update(cx, |root, cx| {
        root.list.select(1);
        root.reset_tool_expansion_for_thread();
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("thread-info-float-card").is_some());
    view.update(cx, |root, _| drop(root.state_writer.take()));
    let saved = hisyocode_core::ui_prefs::load(&home).thread_info;
    assert!(saved.visible);
    assert!(saved.expanded);
    assert!(!saved.collapsed);
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn compact_thread_header_opens_and_dismisses_thread_info(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};
    use hisyocode_core::session::{ContextWindow, GitContext};

    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("header-info", &"長いスレッド名".repeat(30), TurnStatus::Completed);
        row.cwd = Some(std::env::temp_dir().join("header-project"));
        row.git = Some(GitContext { branch: Some("feature/header".into()), worktree: None });
        row.model.model = Some("test-model".into());
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.sidebar.width = 280;
        root.live.usage = vec![(ProviderId("codex".into()), None, UsageState::Known {
            snapshot: RateLimitSnapshot {
                windows: vec![RateWindow {
                    label: "5 時間".into(), used_percent: 79.0, window_minutes: Some(300), resets_at_ms: None,
                }],
                plan: None,
            },
            at_ms: 1,
        })];
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(720.), px(560.)));
    view.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().context = Some(ContextWindow {
            used: 20_000, max: Some(100_000), auto_compact_threshold: None,
        });
        cx.notify();
    });
    draw(cx);

    let header = cx.debug_bounds("detail-header").unwrap();
    let button = cx.debug_bounds("thread-info").unwrap();
    assert!(header.size.height <= px(44.), "{header:?}");
    assert!(button.top() >= header.top() && button.bottom() <= header.bottom());
    assert!(cx.debug_bounds("thread-info-popover").is_none());
    assert!(cx.debug_bounds("thread-info-chip").is_none());
    let pill = cx.debug_bounds("thread-info-pill").unwrap();
    assert!(pill.top() >= cx.debug_bounds("detail").unwrap().top());
    assert!(cx.debug_bounds("context-usage-bar").is_none());
    assert!(cx.debug_bounds("thread-rate-limit").is_none());

    view.update(cx, |root, cx| {
        let UsageState::Known { snapshot, .. } = &mut root.live.usage[0].2 else { unreachable!() };
        snapshot.windows[0].used_percent = 80.0;
        cx.notify();
    });
    draw(cx);
    let warning = cx.debug_bounds("thread-rate-limit").unwrap();
    assert!(warning.top() >= header.top() && warning.bottom() <= header.bottom());

    cx.simulate_click(button.center(), gpui::Modifiers::default());
    draw(cx);
    let popover = cx.debug_bounds("thread-info-popover").unwrap();
    assert!(popover.top() >= button.bottom());
    assert_eq!(popover.right(), button.right());
    assert_eq!(cx.debug_bounds("detail-header").unwrap(), header);
    assert!(popover.contains(&cx.debug_bounds("chip-branch-feature/header").unwrap().center()));
    assert!(cx.debug_bounds("thread-info-toggle-branch").is_none());

    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(!view.read_with(cx, |root, _| root.thread_info_open), "Esc should close thread info");

    cx.simulate_keystrokes("ctrl-k");
    cx.simulate_input("スレッド情報");
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.thread_info_open));
    cx.simulate_click(gpui::point(header.left() + px(12.), popover.bottom() + px(12.)),
        gpui::Modifiers::default());
    draw(cx);
    assert!(!view.read_with(cx, |root, _| root.thread_info_open));

    let pill = cx.debug_bounds("thread-info-pill").unwrap();
    cx.simulate_click(pill.center(), gpui::Modifiers::default());
    draw(cx);
    view.update(cx, |root, _| root.thread_info_animation_started = None);
    draw(cx);
    let detail = cx.debug_bounds("detail").unwrap();
    let card = cx.debug_bounds("thread-info-float-card").unwrap();
    let branch = cx.debug_bounds("chip-branch-feature/header").unwrap();
    assert!(card.contains(&branch.center()));
    assert!(card.contains(&cx.debug_bounds("thread-cost-row-test-model").unwrap().center()));
    assert!(cx.debug_bounds("context-usage-bar").is_some());
    assert!(cx.debug_bounds("chip-cwd-header-project").is_some());
    assert!(card.top() >= detail.top() && card.bottom() <= detail.bottom());
    assert!(cx.debug_bounds("floating-thread-info-scroll").is_none());
    cx.simulate_click(branch.center(), gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.thread_info_open);
        assert_eq!(root.composer.draft, "feature/header");
    });

    cx.simulate_resize(size(px(1200.), px(560.)));
    view.update(cx, |root, cx| {
        root.show_panel_tab(PanelTab::Diff);
        cx.notify();
    });
    draw(cx);
    let header_with_panel = cx.debug_bounds("detail-header").unwrap();
    let button_with_panel = cx.debug_bounds("thread-info").unwrap();
    assert_eq!(header_with_panel.size.height, header.size.height);
    assert!(button_with_panel.right() <= header_with_panel.right());
    cx.simulate_click(button_with_panel.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.thread_info_open));

    cx.simulate_keystrokes("escape");
    cx.simulate_resize(size(px(1200.), px(560.)));
    draw(cx);
    assert!(cx.debug_bounds("thread-header-context-usage").is_some());
}

#[gpui::test]
fn compact_thread_info_overlay_preserves_transcript_and_scrolls_in_short_detail(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};
    use hisyocode_core::session::GitContext;

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("compact-info-scroll", "狭幅の会話", TurnStatus::Completed);
        row.cwd = Some(std::env::temp_dir().join("compact-info-scroll-project"));
        row.git = Some(GitContext { branch: Some("feature/compact-info".into()), worktree: None });
        row.turns[0].items.push(TurnItem::AssistantMessage {
            text: (0..40).map(|i| format!("会話本文の行 {i}")).collect::<Vec<_>>().join("\n\n"),
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.prefs.thread_info.expanded = true;
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(720.), px(320.)));
    view.update(cx, |root, cx| {
        root.live.usage = vec![(ProviderId("codex".into()), None, UsageState::Known {
            snapshot: RateLimitSnapshot {
                windows: (0..8).map(|index| RateWindow {
                    label: format!("利用枠 {index}"), used_percent: 20. + index as f32,
                    window_minutes: Some(60), resets_at_ms: None,
                }).collect(),
                plan: None,
            },
            at_ms: 1,
        })];
        cx.notify();
    });
    draw(cx);

    let detail = cx.debug_bounds("detail").unwrap();
    let card = cx.debug_bounds("thread-info-float-card").unwrap();
    let composer = cx.debug_bounds("composer").unwrap();
    let transcript = cx.debug_bounds("transcript-rows").unwrap();
    assert!(transcript.top() < card.bottom() && transcript.bottom() > card.top(), "カードの背後にも本文が表示されています");
    assert!(card.top() >= detail.top() && card.bottom() <= detail.bottom());
    assert!(card.right() <= detail.right());
    assert!(card.bottom() <= composer.top());
    assert!(cx.debug_bounds("thread-info-chip").is_none());

    // カード上のホイールでカード内部だけがスクロールし、背後の会話一覧は動かない。
    let scroll_before = view.read_with(cx, |root, _| root.detail_scroll.offset().y);
    let first_row_before = cx.debug_bounds("thread-info-identity").unwrap().top();
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: gpui::point(card.right() - px(8.), card.top() + px(12.)),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-500.))),
        ..Default::default()
    });
    draw(cx);
    assert!(cx.debug_bounds("thread-info-identity").unwrap().top() < first_row_before,
        "短い詳細領域でもカード内部をスクロールできます");
    let scroll_after = view.read_with(cx, |root, _| root.detail_scroll.offset().y);
    assert_eq!(scroll_after, scroll_before, "カード上のホイールは背後の会話へ貫通しません");

    // カードを先頭へ戻してから縮小ボタンを押し、ブランチピッカーが閉じて背後の本文へ貫通しないことを確認。
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: gpui::point(card.right() - px(8.), card.top() + px(12.)),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(500.))),
        ..Default::default()
    });
    draw(cx);
    view.update(cx, |root, _| root.project_git.picker = true);
    let collapse = cx.debug_bounds("thread-info-collapse").unwrap().center();
    cx.simulate_click(collapse, gpui::Modifiers::default());
    draw(cx);
    view.update(cx, |root, _| root.thread_info_animation_started = None);
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.project_git.picker, "縮小するとブランチピッカーも閉じます");
        assert!(root.fill.prefs.thread_info.collapsed);
        assert!(root.selected_readonly_text().is_none(), "カード上のクリックで背後の本文を選択しません");
    });
    assert!(cx.debug_bounds("thread-info-pill").is_some());

    // 狭幅で検索バーを開いている間はフロートを一時的に隠し、閉じると元の展開状態で戻る。
    let pill = cx.debug_bounds("thread-info-pill").unwrap().center();
    cx.simulate_click(pill, gpui::Modifiers::default());
    draw(cx);
    view.update(cx, |root, _| root.thread_info_animation_started = None);
    draw(cx);
    assert!(cx.debug_bounds("thread-info-float-card").is_some());

    view.update(cx, |root, cx| {
        root.dispatch("find.open").unwrap();
        cx.notify();
    });
    draw(cx);
    // debug_bounds は前フレームの要素を保持するため、別ウィンドウで非表示を検証する。
    let find_window = cx.update(|_, app| app.open_window(gpui::WindowOptions::default(), |_, _| view.clone()).unwrap());
    let mut find_cx = gpui::VisualTestContext::from_window(*find_window, cx);
    find_cx.simulate_resize(size(px(720.), px(320.)));
    draw(&mut find_cx);
    assert!(find_cx.debug_bounds("thread-info-float-card").is_none());
    assert!(find_cx.debug_bounds("thread-info-pill").is_none());
    let find_close = find_cx.debug_bounds("find-close").unwrap().center();
    find_cx.simulate_click(find_close, gpui::Modifiers::default());
    draw(&mut find_cx);
    view.read_with(&find_cx, |root, _| {
        assert!(!root.find.open);
        assert!(root.fill.prefs.thread_info.expanded);
    });
    assert!(find_cx.debug_bounds("thread-info-float-card").is_some());

    // 「フロートを表示」オフでもブランチピッカーが閉じる。
    cx.simulate_resize(size(px(720.), px(720.)));
    view.update(cx, |root, cx| {
        root.project_git.picker = true;
        root.thread_info_open = true;
        cx.notify();
    });
    draw(cx);
    let popover = cx.debug_bounds("thread-info-popover").unwrap();
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: popover.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-1000.))),
        ..Default::default()
    });
    draw(cx);
    let toggle = cx.debug_bounds("thread-info-toggle-visible").unwrap().center();
    cx.simulate_click(toggle, gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.fill.prefs.thread_info.visible);
        assert!(!root.project_git.picker);
    });
}

#[gpui::test]
fn thread_info_popover_scrolls_and_runs_git_actions_with_float_off(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::git::project_git::Branches;
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("info-actions", "会話", TurnStatus::Completed);
        let cwd = std::env::temp_dir();
        row.cwd = Some(cwd.clone());
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.prefs.thread_info.visible = false;
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let height = px(320.);
    cx.simulate_resize(size(px(720.), height));
    draw(cx);
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        root.project_git.branches = Some(Branches {
            current: Some("main".into()),
            local: (0..15).map(|index| format!("branch-{index}")).collect(),
            changed: 4,
            has_head: true,
            root: std::env::temp_dir(),
        });
        // 時間経過の読み直しで差し替えたブランチを上書きさせない。
        root.project_git.reading = true;
        cx.notify();
    });
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let point = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}")).center();
        cx.simulate_click(point, gpui::Modifiers::default());
        draw(cx);
    };
    draw(cx);
    click(cx, "thread-info");
    click(cx, "composer-branch");
    let popover = cx.debug_bounds("thread-info-popover").unwrap();
    let picker = cx.debug_bounds("branch-picker").unwrap();
    assert!(popover.bottom() <= height);
    assert!(popover.contains(&picker.origin));
    let toggle = cx.debug_bounds("thread-info-toggle-visible").unwrap();
    assert!(toggle.top() > popover.bottom());
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: gpui::point(popover.right() - px(9.), popover.top() + px(10.)),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-600.))),
        ..Default::default()
    });
    draw(cx);
    assert!(popover.contains(&cx.debug_bounds("thread-info-toggle-visible").unwrap().center()));

    cx.simulate_keystrokes("escape");
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.project_git.picker);
        assert!(root.thread_info_open);
    });
    click(cx, "thread-info-diff");
    view.read_with(cx, |root, _| {
        assert!(!root.thread_info_open);
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
    });
}

#[gpui::test]
fn close_buttons_dismiss_find_bar_right_panel_and_error_banner(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session(
            "s1",
            "閉じる確認",
            TurnStatus::Completed,
        )]);
        root.list.select(0);
        root.find.open = true;
        root.focus = Focus::Find;
        root.show_panel_tab(PanelTab::Files);
        root.last_error = Some("エラー本文\n詳細".into());
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let find_close = cx.debug_bounds("find-close").unwrap().center();
    cx.simulate_click(find_close, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let panel_close = cx.debug_bounds("right-panel-close").unwrap().center();
    cx.simulate_click(panel_close, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let error_close = cx.debug_bounds("conversation-error-close").unwrap().center();
    cx.simulate_click(error_close, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    view.read_with(cx, |root, _| {
        assert!(!root.find.open);
        assert_eq!(root.panel_tab(), None);
        assert!(root.last_error.is_none());
    });
}

#[test]
fn toolbar_button_suppresses_empty_and_duplicate_tooltips() {
    assert_eq!(toolbar_button_tooltip("更新", ""), None);
    assert_eq!(toolbar_button_tooltip("更新", "更新"), None);
    assert_eq!(toolbar_button_tooltip("更新", "再確認"), Some("再確認"));
    let theme = Theme::current();
    let _ = toolbar_button("tb-empty", "更新", "", theme);
    let _ = toolbar_button("tb-same", "更新", "更新", theme);
    let _ = toolbar_button("tb-diff", "更新", "再確認", theme);
}
