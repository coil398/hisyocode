use super::*;
use gpui::{Modifiers, TestAppContext, VisualTestContext};
use hisyocode_core::agent::{location::Location, ProviderId, ThreadId};

#[test]
fn inactive_resources_skip_footer_samples_and_resume_when_opened() {
    let mut root = RootView::with_sessions(Vec::new());
    let at = Instant::now();
    root.resources.last_sample = Some(at);
    root.resources.button_hovered = true;
    root.fill.prefs.show_resources = true;
    root.unread.focused = false;
    assert_eq!(root.resources_visible(), (false, false));
    assert!(!root.resources.sample_due(at + SAMPLE_FOOTER, false, false));
    assert!(root.resources.sample_due(at + SAMPLE_BACKGROUND, false, false));

    root.unread.focused = true;
    assert_eq!(root.resources_visible(), (true, true));
    assert!(root.resources.sample_due(at + SAMPLE_EVERY, true, true));
    root.resources.close_card();
    assert_eq!(root.resources_visible(), (true, false));
    assert!(root.resources.sample_due(at + SAMPLE_EVERY, true, false));
    root.resources.received = 2;
    assert!(!root.resources.sample_due(at + SAMPLE_EVERY, true, false));
    assert!(root.resources.sample_due(at + SAMPLE_FOOTER, true, false));
}

#[test]
fn resources_distinguish_unavailable_gpu_from_measured_zero() {
    assert_eq!(usage_text(Usage::default(), true), "");
    let zero = Usage {
        gpu: Some(0.),
        gpu_memory: Some(0),
        ..Usage::default()
    };
    assert_eq!(usage_text(zero, true), "GPU 0.0% · VRAM 0 MiB");
}
fn fake_sample(at: Instant) -> Sample {
    let agent = AgentProcess {
        pid: 415,
        provider: ProviderId("codex".into()),
        thread: ThreadId("fake-thread".into()),
        title: Some("動作確認".into()),
        native_session_id: None,
        location: Location::Wsl {
            distro: "Ubuntu".into(),
        },
        guest_pid: Some(416),
    };
    Sample {
        host: Domain {
            at,
            distro: None,
            used_memory: None,
            total_memory: Some(16 * 1024 * 1024 * 1024),
            processes: vec![
                Process {
                    pid: 412,
                    name: "hisyocode".into(),
                    owner: Owner::App,
                    usage: Usage {
                        cpu: Some(1.),
                        memory: Some(400 * 1024 * 1024),
                        gpu: Some(4.),
                        ..Usage::default()
                    },
                },
                Process {
                    pid: 413,
                    name: "hisyocode-server".into(),
                    owner: Owner::Server,
                    usage: Usage {
                        cpu: Some(1.),
                        memory: Some(10 * 1024 * 1024),
                        ..Usage::default()
                    },
                },
                Process {
                    pid: 414,
                    name: "vmmemWSL".into(),
                    owner: Owner::WslVm,
                    usage: Usage {
                        cpu: Some(31.),
                        memory: Some(4 * 1024 * 1024 * 1024),
                        ..Usage::default()
                    },
                },
                Process {
                    pid: 415,
                    name: "wsl.exe".into(),
                    owner: Owner::Agent(agent.clone()),
                    usage: Usage {
                        cpu: Some(1.),
                        memory: Some(10 * 1024 * 1024),
                        ..Usage::default()
                    },
                },
            ],
        },
        guests: vec![std::sync::Arc::new(Domain {
            at,
            distro: Some("Ubuntu".into()),
            used_memory: Some(3 * 1024 * 1024 * 1024),
            total_memory: Some(8 * 1024 * 1024 * 1024),
            processes: vec![Process {
                pid: 416,
                name: "codex".into(),
                owner: Owner::Agent(agent),
                usage: Usage {
                    cpu: Some(20.),
                    memory: Some(800 * 1024 * 1024),
                    ..Usage::default()
                },
            }],
        })],
    }
}

#[gpui::test]
fn resources_footer_and_immediate_hover_render_owned_processes(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.fill.prefs.show_resources = true;
        root.fill.sidebar.width = 320;
        root.sidebar.collapsed = false;
        root.resources.receive(fake_sample(Instant::now()));
        root
    });
    cx.simulate_resize(size(px(720.), px(480.)));
    let draw = |cx: &mut VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let move_to = |cx: &mut VisualTestContext, position| {
        cx.simulate_mouse_move(position, None, Modifiers::default());
        draw(cx);
    };
    draw(cx);
    assert!(cx.debug_bounds("resources-text-CPU 3%").is_some());
    assert!(cx.debug_bounds("resources-hover").is_none());

    let footer = cx.debug_bounds("sidebar-footer").unwrap();
    let terminal = cx.debug_bounds("sidebar-terminal").unwrap();
    assert_eq!(footer.right() - terminal.right(), SP_2);
    assert_eq!(terminal.size.height, terminal.size.width);
    for selector in ["settings.open", "usage.open", "resources-footer"] {
        let button = cx.debug_bounds(selector).unwrap();
        assert_eq!(button.top(), terminal.top(), "{selector}");
        assert_eq!(button.bottom(), terminal.bottom(), "{selector}");
        assert!(button.right() < terminal.left(), "{selector}");
    }

    let trigger = cx.debug_bounds("resources-footer").unwrap().center();
    move_to(cx, trigger);
    let card = cx.debug_bounds("resources-hover").unwrap();
    assert!(card.left() >= px(0.) && card.right() <= px(720.));
    assert!(card.top() >= px(0.) && card.bottom() <= px(480.));
    for selector in [
        "resources-pid-412",
        "resources-pid-413",
        "resources-pid-415",
        "resources-pid-416",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(cx.debug_bounds("resources-thread-416-動作確認").is_some());
    assert!(cx.debug_bounds("resources-pid-414").is_none());
    move_to(cx, card.center());
    assert!(view.read_with(cx, |root, _| root.resources.card_hovered));
    move_to(cx, point(px(700.), px(30.)));
    assert!(!view.read_with(cx, |root, _| root.resources.hovered()));

    view.update(cx, |root, cx| {
        root.sidebar.collapsed = true;
        cx.notify();
    });
    draw(cx);
    let icon = cx.debug_bounds("resources-icon").unwrap();
    let button = cx.debug_bounds("resources-footer").unwrap();
    assert!(button.size.width < px(36.));
    assert!(button.contains(&icon.center()));
    let trigger = button.center();
    move_to(cx, trigger);
    assert!(cx.debug_bounds("resources-hover").is_some());

    view.update(cx, |root, cx| {
        root.fill.prefs.show_resources = false;
        root.resources.close_card();
        cx.notify();
    });
    draw(cx);
    move_to(cx, trigger);
    cx.simulate_click(trigger, Modifiers::default());
    view.read_with(cx, |root, _| {
        assert!(!root.resources.hovered());
        assert!(!root.settings.open);
    });
}

#[gpui::test]
fn agent_rows_ask_before_stopping_their_thread(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.fill.prefs.show_resources = false;
        root
    });
    view.update(cx, |root, cx| {
        root.resources.receive(fake_sample(Instant::now()));
        root.dispatch("settings.resources").unwrap();
        cx.notify();
    });
    cx.simulate_resize(size(px(960.), px(1400.)));
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("resources-stop-fake-thread").is_some());
    view.update(cx, |root, cx| {
        root.ask_resource_stop(ThreadId("fake-thread".into()), "動作確認");
        cx.notify();
    });
    view.read_with(cx, |root, _| {
        let pending = root.pending_confirm.as_ref().unwrap();
        assert_eq!(pending.command, "resource.stop");
        assert_eq!(root.resources.pending_stop.as_ref().map(|id| id.as_str()), Some("fake-thread"));
    });
}

#[gpui::test]
fn footer_keeps_its_width_before_the_first_cpu_value(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.fill.prefs.show_resources = true;
        root.fill.sidebar.width = 320;
        root.sidebar.collapsed = false;
        root
    });
    cx.simulate_resize(size(px(720.), px(480.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let before = cx.debug_bounds("resources-footer").unwrap();
    assert!(cx.debug_bounds("resources-icon").is_none());
    view.update(cx, |root, cx| {
        root.resources.receive(fake_sample(Instant::now()));
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let after = cx.debug_bounds("resources-footer").unwrap();
    assert_eq!(before.size.width, after.size.width);
    assert_eq!(before.origin, after.origin);
}

#[gpui::test]
fn resource_settings_page_draws_history_with_footer_hidden(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.fill.prefs.show_resources = false;
        root
    });
    view.update(cx, |root, cx| {
        let at = Instant::now();
        root.resources.receive(fake_sample(at - SAMPLE_EVERY));
        root.resources.receive(fake_sample(at));
        root.dispatch("settings.resources").unwrap();
        assert_eq!(root.settings.page(), crate::settings::Page::Resources);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("resources-page").is_some());
    assert!(cx.debug_bounds("resources-chart-CPU").is_some());
    assert!(cx.debug_bounds("resources-chart-メモリ").is_some());
    assert!(cx.debug_bounds("resources-chart-GPU").is_some());
    assert!(cx.debug_bounds("resources-footer").is_none());
}
