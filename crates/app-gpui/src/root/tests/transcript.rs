use super::*;

#[gpui::test]
fn transcript_messages_hide_speaker_labels_and_show_actions_on_hover(cx: &mut gpui::TestAppContext) {
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("nolabel", "会話", TurnStatus::Interrupted);
        row.agent = AgentKind::Claude;
        row.turns[0].items.extend([
            TurnItem::UserMessage { text: "質問".into() },
            TurnItem::AssistantMessage { text: "回答".into() },
        ]);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1000.), px(640.)));
    draw(cx);
    assert!(cx.debug_bounds("transcript-user-label").is_none());
    assert!(cx.debug_bounds("transcript-assistant-label").is_none());
    assert!(cx.debug_bounds("transcript-message-interrupted").is_some());
    let assistant = cx.debug_bounds("assistant-message").unwrap();
    cx.simulate_mouse_move(assistant.center(), None, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("transcript-cite").is_some());
    let user = cx.debug_bounds("user-message-bubble").unwrap();
    cx.simulate_mouse_move(user.center(), None, gpui::Modifiers::default());
    draw(cx);
    let edit = cx.debug_bounds("transcript-edit-from").unwrap();
    assert!(edit.top() >= user.bottom(), "actions {edit:?} overlap the bubble {user:?}");
    let cite = cx.debug_bounds("transcript-cite").unwrap();
    assert!(cite.top() >= user.bottom(), "actions {cite:?} overlap the bubble {user:?}");
}

#[gpui::test]
fn message_action_opens_matching_new_thread_with_quote(cx: &mut gpui::TestAppContext) {
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("spawn-source", "元の会話", TurnStatus::Completed);
        row.agent = AgentKind::Claude;
        row.cwd = Some(std::path::PathBuf::from("/tmp/source-workspace"));
        row.model.model = Some("claude-test-model".into());
        row.model.effort = Some(hisyocode_core::session::ReasoningEffort::High);
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "引用する本文\n続き".into() });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.sidebar.store.threads.entry(key.clone()).or_default().permission_mode =
            Some(hisyocode_core::session::PermissionMode::AutoEdits);
        root.workspaces.workspaces.push(hisyocode_core::project::workspaces::Workspace {
            id: 1,
            name: "元のワークスペース".into(),
            folder: "/tmp".into(),
            location: Location::Native,
            remote: None,
            additional_folders: Vec::new(),
        });
        root.workspaces.threads.insert(key, 1);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1000.), px(640.)));
    draw(cx);
    let message = cx.debug_bounds("assistant-message").unwrap();
    cx.simulate_mouse_move(message.center(), None, gpui::Modifiers::default());
    draw(cx);
    let action = cx.debug_bounds("transcript-new-thread").unwrap();
    cx.simulate_click(action.center(), gpui::Modifiers::default());
    draw(cx);
    _view.read_with(cx, |root, _| {
        assert!(root.new_thread.open);
        assert_eq!(root.new_thread.cwd, "/tmp/source-workspace");
        assert_eq!(root.new_thread.location, Location::Native);
        assert_eq!(root.new_thread.workspace, Some(1));
        assert_eq!(root.new_thread.provider.as_ref().map(|id| id.as_str()), Some("claude"));
        assert_eq!(root.composer.model.as_deref(), Some("claude-test-model"));
        assert_eq!(root.composer.effort, Some(hisyocode_core::session::ReasoningEffort::High));
        assert_eq!(root.composer.permission, hisyocode_core::session::PermissionMode::AutoEdits);
        assert_eq!(root.composer.draft, "> 引用する本文\n> 続き\n\n");
    });
}

#[gpui::test]
fn middle_thumbnail_opens_the_displayed_file_even_after_overwrite(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::conversation_image::ConversationImage;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chart.png");
    image::RgbImage::new(80, 40).save(&path).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("images", "画像", TurnStatus::Completed);
        row.turns[0].items = vec![
            TurnItem::OtherTool { name: "Read".into() },
            TurnItem::OutputImages {
                images: vec![
                    ConversationImage::reference("/missing/left.png", ""),
                    ConversationImage::reference(path.to_str().unwrap(), ""),
                    ConversationImage::reference("/missing/right.png", ""),
                ],
                tool: true,
            },
        ];
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("work-log").is_some());
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let last = cx.debug_bounds("transcript-image-thumbnail").unwrap();
    image::RgbImage::new(40, 80).save(&path).unwrap();
    let thumbnail = last.origin + gpui::point(-last.size.width / 2. - crate::theme::SP_2, px(20.));
    cx.simulate_click(thumbnail, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("transcript-image-lightbox").is_some());
    assert!(view.read_with(cx, |root, _| root.lightbox.is_some()));

    assert_eq!(view.read_with(cx, |root, _| root.lightbox.as_ref().unwrap().image_index()), 1);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let full = cx.debug_bounds("transcript-full-image").unwrap();
    assert!(full.size.width > full.size.height, "expected the original landscape chart");
}

#[gpui::test]
fn conversation_image_lightbox_opens_steps_and_dismisses(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::conversation_image::ConversationImage;

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("images", "画像", TurnStatus::Completed);
        row.turns[0].items = vec![
            TurnItem::OtherTool { name: "Read".into() },
            TurnItem::OutputImages {
                images: vec![
                    ConversationImage::reference("/missing/chart.png", ""),
                    ConversationImage::reference("/missing/screenshot.png", ""),
                ],
                tool: true,
            },
        ];
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("work-log").is_some());
    let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap().center();
    cx.simulate_click(thumbnail, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("transcript-image-lightbox").is_some());
    assert!(view.read_with(cx, |root, _| root.lightbox.is_some()));

    cx.simulate_keystrokes("left");
    assert_eq!(view.read_with(cx, |root, _| root.lightbox.as_ref().unwrap().image_index()), 0);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let next = cx.debug_bounds("image-next").unwrap().center();
    cx.simulate_click(next, gpui::Modifiers::default());
    assert_eq!(view.read_with(cx, |root, _| root.lightbox.as_ref().unwrap().image_index()), 1);
    cx.simulate_keystrokes("left");
    cx.simulate_keystrokes("right");
    assert_eq!(view.read_with(cx, |root, _| root.lightbox.as_ref().unwrap().image_index()), 1);
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(cx, |root, _| root.lightbox.is_none()), "Escape closes the viewer");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap().center();
    cx.simulate_click(thumbnail, gpui::Modifiers::default());
    assert!(view.read_with(cx, |root, _| root.lightbox.is_some()));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let backdrop = cx.debug_bounds("image-backdrop").unwrap();
    cx.simulate_click(backdrop.origin + gpui::point(px(10.), px(10.)), gpui::Modifiers::default());
    assert!(view.read_with(cx, |root, _| root.lightbox.is_none()), "Backdrop click closes the viewer");
}

#[gpui::test]
fn images_open_a_menu_on_right_click(cx: &mut gpui::TestAppContext) {
    use base64::Engine as _;
    use hisyocode_core::session::conversation_image::{ConversationImage, ImageSource};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chart.png");
    image::RgbImage::new(80, 40).save(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let embedded = ConversationImage {
        label: "図".into(),
        source: ImageSource::Base64(base64::engine::general_purpose::STANDARD.encode(&bytes).into()),
    };
    for (item, selector, has_file) in [
        (TurnItem::OutputImages { images: vec![ConversationImage::reference(path.to_str().unwrap(), "")], tool: false },
            "transcript-image-thumbnail", true),
        (TurnItem::OutputImages { images: vec![embedded], tool: false }, "transcript-image-thumbnail", false),
        (TurnItem::Attachment { path: path.clone() }, "transcript-attachment-thumb", true),
    ] {
        let mut row = session("images", "画像", TurnStatus::Completed);
        row.turns[0].items = vec![TurnItem::UserMessage { text: "画像".into() }, item];
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                cx.run_until_parked();
                cx.update(crate::ui_diagnostics::draw_for_bounds);
            }
        };
        let right_click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let at = cx.debug_bounds(selector).unwrap().origin + gpui::point(px(12.), px(12.));
            cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
            cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
            draw(cx);
        };
        let choose = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let at = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(at, gpui::Modifiers::default());
            draw(cx);
            assert!(cx.debug_bounds("text-context-menu").is_none(), "{selector} left the menu open");
        };
        draw(cx);
        right_click(cx, selector);
        assert!(cx.debug_bounds("image-menu-save").is_some(), "{selector}");
        assert_eq!(cx.debug_bounds("image-menu-reveal").is_some(), has_file, "{selector}");
        choose(cx, "image-menu-copy");
        cx.update(|_, cx| {
            let item = cx.read_from_clipboard().unwrap();
            let Some(gpui::ClipboardEntry::Image(image)) = item.entries().first() else { panic!("{selector}: {item:?}") };
            assert_eq!(image.bytes, bytes, "{selector}");
        });
        if has_file {
            right_click(cx, selector);
            choose(cx, "image-menu-copy-path");
            cx.update(|_, cx| assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(path.display().to_string())));
        }
        if selector == "transcript-image-thumbnail" {
            let at = cx.debug_bounds(selector).unwrap().origin + gpui::point(px(12.), px(12.));
            let wait_for_tooltip = |cx: &mut gpui::VisualTestContext| {
                cx.executor().advance_clock(std::time::Duration::from_secs(1));
                draw(cx);
                cx.debug_bounds("tooltip").is_some()
            };
            cx.simulate_mouse_move(at + gpui::point(px(1.), px(0.)), None, gpui::Modifiers::default());
            right_click(cx, selector);
            assert!(!wait_for_tooltip(cx), "a pending tooltip stays off the menu");
            cx.simulate_keystrokes("escape");
            draw(cx);
            cx.simulate_mouse_move(at, None, gpui::Modifiers::default());
            assert!(wait_for_tooltip(cx), "a resting pointer shows the image name");
            right_click(cx, selector);
            assert!(!wait_for_tooltip(cx), "a visible tooltip closes for the menu");
            cx.simulate_keystrokes("escape");
            draw(cx);
            cx.simulate_click(at, gpui::Modifiers::default());
            draw(cx);
            draw(cx);
            right_click(cx, "transcript-full-image");
            assert!(cx.debug_bounds("image-menu-copy").is_some());
            cx.simulate_keystrokes("escape");
            draw(cx);
            assert!(cx.debug_bounds("text-context-menu").is_none());
            assert!(view.read_with(cx, |root, _| root.lightbox.is_some()), "Escape closes the menu before the viewer");
        }
    }
}

#[gpui::test]
fn transcript_latest_blocks_overlapping_image_click_but_allows_scroll(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::conversation_image::ConversationImage;

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("latest-image", "画像付き会話", TurnStatus::Completed);
        row.turns[0].items = (0..20).map(|index| TurnItem::AssistantMessage {
            text: format!("会話の履歴 {index}。").repeat(8),
        }).collect();
        row.turns[0].items.push(TurnItem::OutputImages {
            images: vec![ConversationImage::reference("/missing/chart.png", "")],
            tool: true,
        });
        row.turns[0].items.extend((20..24).map(|index| TurnItem::AssistantMessage {
            text: format!("会話の履歴 {index}。"),
        }));
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    let detail = cx.debug_bounds("detail").unwrap();
    let wheel = |cx: &mut gpui::VisualTestContext, position, delta| {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        });
        draw(cx);
    };
    // The image sits close to the end, so scrolling upward brings it underneath
    // the bottom overlay while keeping the latest button visible.
    wheel(cx, detail.center(), 244.);
    assert!(cx.debug_bounds("transcript-latest").is_some());
    let latest = cx.debug_bounds("transcript-latest").unwrap();
    let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap();
    assert!(thumbnail.contains(&latest.center()), "latest button {:?} must overlap thumbnail {:?}", latest, thumbnail);

    let before_scroll = view.read_with(cx, |root, _| root.detail_scroll.offset().y);
    wheel(cx, latest.center(), 20.);
    assert_ne!(view.read_with(cx, |root, _| root.detail_scroll.offset().y), before_scroll,
        "wheel over the latest button still scrolls the conversation");
    let latest = cx.debug_bounds("transcript-latest").unwrap();
    let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap();
    assert!(thumbnail.contains(&latest.center()));
    cx.simulate_click(latest.center(), gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.detail_scroll.max_offset().height > px(0.));
        assert_eq!(root.detail_scroll.offset().y, -root.detail_scroll.max_offset().height);
        assert!(root.lightbox.is_none());
    });
    assert!(cx.debug_bounds("transcript-image-lightbox").is_none());

    // The nearest messages are already on screen, so step back until the view leaves the end.
    for _ in 0..20 {
        view.update(cx, |root, cx| {
            root.jump_to_message(true);
            cx.notify();
        });
        draw(cx);
        draw(cx);
    }
    assert!(view.read_with(cx, |root, _| root.message_jump.is_some()));
    let latest = cx.debug_bounds("transcript-latest").unwrap().center();
    cx.simulate_click(latest, gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.message_jump.is_none());
        assert_eq!(root.detail_scroll.offset().y, -root.detail_scroll.max_offset().height);
    });

    wheel(cx, detail.center(), 244.);
    let latest = cx.debug_bounds("transcript-latest").unwrap();
    let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap();
    let outside_button = gpui::point(thumbnail.left() + px(8.), latest.center().y);
    assert!(thumbnail.contains(&outside_button));
    assert!(!latest.contains(&outside_button));
    cx.simulate_click(outside_button, gpui::Modifiers::default());
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.lightbox.is_some()), "clicking exposed thumbnail opens image");
    assert!(cx.debug_bounds("transcript-image-lightbox").is_some());
}

#[gpui::test]
fn transcript_and_composer_share_the_centered_column(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = work_log_test_root(TurnStatus::Completed);
        root.fill.sidebar.width = 280;
        let items = &mut root.list.selected_session_mut().unwrap().turns[0].items;
        items.insert(0, TurnItem::UserMessage { text: "質問".into() });
        items.push(TurnItem::AssistantMessage { text: "回答".into() });
        root
    });
    for virtualized in [false, true] {
        if virtualized {
            view.update(cx, |root, cx| {
                let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
                turn.items.splice(0..0, (0..33).map(|index| TurnItem::AssistantMessage {
                    text: format!("前の発言 {index}"),
                }));
                cx.notify();
            });
        }
        for (chat_width, widest) in [
            (hisyocode_core::ui_prefs::ChatWidth::Standard, crate::theme::CHAT_W),
            (hisyocode_core::ui_prefs::ChatWidth::Wide, crate::theme::CHAT_W * 1.3),
            (hisyocode_core::ui_prefs::ChatWidth::Full, px(100000.)),
        ] {
        for width in [1000., 1430., 1900.] {
            cx.simulate_resize(size(px(width), px(700.)));
            for panel_open in [false, true] {
                for card_visible in [false, true] {
                    view.update(cx, |root, cx| {
                        root.fill.prefs.right_panel.open = panel_open;
                        root.fill.prefs.right_panel.tab = PanelTab::Diff;
                        root.fill.prefs.thread_info.visible = card_visible;
                        root.fill.prefs.chat_width = chat_width;
                        cx.notify();
                    });
                    cx.update(crate::ui_diagnostics::draw_for_bounds);
                    let state = (virtualized, width, panel_open, card_visible);
                    assert_eq!(view.read_with(cx, |root, _| root.detail_list_key.is_some()), virtualized);
                    let detail = cx.debug_bounds("detail").unwrap();
                    let main_right = if panel_open && px(width) > crate::theme::NARROW_W {
                        cx.debug_bounds("right-panel").unwrap().left()
                    } else {
                        px(width)
                    };
                    assert!((detail.right() - main_right).abs() <= px(1.), "{state:?}");
                    let expected_width = (detail.size.width - crate::theme::SP_4 * 2.).min(widest);
                    if card_visible {
                        let selector = if detail.size.width < expected_width + (px(THREAD_INFO_WIDTH) + crate::theme::SP_4 + crate::theme::SP_2) * 2. {
                            "thread-info-pill"
                        } else {
                            "thread-info-float-card"
                        };
                        let card = cx.debug_bounds(selector).unwrap();
                        assert!((card.right() - (detail.right() - crate::theme::SP_4)).abs() <= px(1.), "{state:?}");
                    }
                    let composer = cx.debug_bounds("composer").unwrap();
                    assert!((composer.size.width - expected_width).abs() <= px(1.), "{state:?}");
                    assert!((composer.center().x - detail.center().x).abs() <= px(1.), "{state:?}");
                    for selector in ["transcript-rows", "work-log", "user-message-bubble"] {
                        let row = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}: {state:?}"));
                        assert!((row.right() - composer.right()).abs() <= px(1.), "{selector}: {state:?}");
                        if selector == "user-message-bubble" {
                            assert!(row.left() > composer.left(), "{state:?}");
                        } else {
                            assert!((row.left() - composer.left()).abs() <= px(1.), "{selector}: {state:?}");
                        }
                    }
                }
            }
        }
        }
    }
}

#[gpui::test]
fn short_user_message_bubble_wraps_in_scroll_view(cx: &mut gpui::TestAppContext) {
    check_short_user_message_bubble(cx, false);
}

#[gpui::test]
fn short_user_message_bubble_wraps_in_virtual_list(cx: &mut gpui::TestAppContext) {
    check_short_user_message_bubble(cx, true);
}

fn check_short_user_message_bubble(cx: &mut gpui::TestAppContext, virtualized: bool) {
    let message = "これとか画像貼ってるんだからサムネイル出して欲しい";
    assert!(session_list::is_short_message(message));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("short-user-message", "会話", TurnStatus::Completed);
        if virtualized {
            row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
                text: format!("発言 {index}"),
            }));
        }
        row.turns[0].items.push(TurnItem::UserMessage { text: message.into() });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.sidebar.width = 430;
        root
    });
    let draw_bubble = |cx: &mut gpui::VisualTestContext, width, lines| {
        cx.simulate_resize(size(px(width), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(view.read_with(cx, |root, _| root.detail_list_key.is_some()), virtualized);
        let bubble = cx.debug_bounds("user-message-bubble").unwrap();
        let prose = cx.debug_bounds("transcript-prose-line").unwrap();
        let line_height = crate::theme::TEXT_BASE.to_pixels(crate::theme::text_rem_size(TextSize::Standard)) * 1.6;
        let text_bottom = prose.bottom().max(prose.top() + line_height * lines);
        assert!(prose.top() >= bubble.top()
            && text_bottom <= bubble.bottom() - crate::theme::SP_2 + px(0.5),
            "prose {prose:?} extends past the bubble's bottom padding {bubble:?}");
        assert!((prose.size.height - line_height * lines).abs() <= px(0.5),
            "expected {lines} lines at {line_height:?}, got {prose:?}");
        bubble
    };
    let narrow = draw_bubble(cx, 720., 2.);
    let wide = draw_bubble(cx, 1200., 1.);
    assert!(wide.size.width < cx.debug_bounds("transcript-rows").unwrap().size.width * 0.8);
    assert!(narrow.size.width < wide.size.width);
    assert_eq!(draw_bubble(cx, 720., 2.).size, narrow.size);
}

#[gpui::test]
fn user_message_shows_attached_image_thumbnail_and_opens_preview_on_click(
    cx: &mut gpui::TestAppContext,
) {
    const TEST_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
        0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99,
        0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let png_path = std::env::temp_dir()
        .join(format!("hisyocode-thumb-test-{}.png", std::process::id()));
    std::fs::write(&png_path, TEST_PNG).unwrap();
    let missing_path = std::env::temp_dir()
        .join(format!("hisyocode-thumb-missing-{}.png", std::process::id()));
    let _ = std::fs::remove_file(&missing_path);

    let mut row = session("thumb-test", "画像", TurnStatus::Completed);
    row.turns[0].items = vec![
        TurnItem::Attachment { path: missing_path },
        TurnItem::UserMessage { text: "欠損画像".into() },
        TurnItem::Attachment { path: png_path.clone() },
        TurnItem::UserMessage { text: "スクリーンショットです".into() },
    ];
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(1200.), px(720.)));
    draw(cx);
    cx.run_until_parked();
    draw(cx);

    let thumb = cx.debug_bounds("transcript-attachment-thumb").unwrap();
    assert_eq!(thumb.size, size(px(180.), px(112.)));
    assert!(cx.debug_bounds("transcript-attachment-chip").is_some());

    cx.simulate_click(thumb.center(), gpui::Modifiers::default());
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        let file = root.file_view().expect("image preview opened");
        assert_eq!(file.kind, hisyocode_core::text::file_view::Kind::Image);
        assert_eq!(file.path, png_path);
    });
    let _ = std::fs::remove_file(&png_path);
}

#[gpui::test]
fn an_attached_image_that_cannot_be_drawn_shows_its_name(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("too-wide.png");
    image::GrayImage::new(8193, 1).save(&path).unwrap();
    let mut row = session("unreadable-thumb", "画像", TurnStatus::Completed);
    row.turns[0].items = vec![TurnItem::Attachment { path }, TurnItem::UserMessage { text: "大きい画像です".into() }];
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(1200.), px(720.)));
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("transcript-attachment-name").is_some());
}

#[gpui::test]
fn markdown_code_scrolls_horizontally_inside_the_conversation(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("wide-code", "コード", TurnStatus::Completed);
        row.turns[0].items.push(TurnItem::AssistantMessage {
            text: format!("```sh\n{}\n```", "long-command-arguments ".repeat(25)),
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let viewport = cx.debug_bounds("transcript-code").unwrap();
    let content = cx.debug_bounds("transcript-code-text").unwrap();
    let before = view.read_with(cx, |root, _| root.detail_scroll.offset());
    assert!(content.size.width > viewport.size.width);
    let bar = cx.debug_bounds("markdown-horizontal-scrollbar").unwrap();
    crate::ui::scroll_tests::assert_bar_is_visible(cx, bar);

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: viewport.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(-90.), px(0.))),
        ..Default::default()
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("transcript-code-text").unwrap().left() < content.left());
    assert_eq!(view.read_with(cx, |root, _| root.detail_scroll.offset()), before);

    for (setting, factor) in [(TextSize::Small, 0.9), (TextSize::Large, 1.1)] {
        view.update(cx, |root, cx| {
            root.set_text_size(setting).unwrap();
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let scaled = cx.debug_bounds("transcript-code-text").unwrap();
        assert!((scaled.size.height - content.size.height * factor).abs() <= px(1.));
    }
}

#[gpui::test]
fn long_tool_command_and_output_scroll_sideways_in_the_conversation(cx: &mut gpui::TestAppContext) {
    use crate::ui::scroll_tests::{assert_scrolls_sideways, draw, wheel};
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("wide-tool", "ツール", TurnStatus::Completed);
        row.turns[0].items.push(TurnItem::Command {
            context: Default::default(),
            command: format!("cargo test {}", "--long-argument ".repeat(30)),
            exit_code: Some(0),
            output: Some(format!("{}\n{}", "とても長い出力 ".repeat(40), "短い行\n".repeat(60))),
            end: hisyocode_core::session::CommandEnd::Finished,
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.focus = Focus::List;
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    for selector in ["work-log", "tool-row"] {
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(gpui::point(bounds.left() + px(20.), bounds.top() + px(8.)), gpui::Modifiers::default());
        draw(cx);
    }
    let offset = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| root.detail_scroll.offset().y);
    let output = cx.debug_bounds("transcript-code").unwrap();
    let detail = cx.debug_bounds("detail").unwrap();
    wheel(cx, gpui::point(output.center().x, detail.center().y), 0., 5000.);
    let top = offset(cx);
    for id in ["tool-command-0-0", "tool-output-0-0"] {
        assert_scrolls_sideways(cx, id, 0);
    }
    assert_eq!(offset(cx), top, "sideways moves leave the conversation in place");
    wheel(cx, gpui::point(detail.center().x, detail.bottom() - px(40.)), 0., -120.);
    assert!(offset(cx) < top, "a vertical wheel over the output scrolls the conversation");
}

#[gpui::test]
fn long_approval_diff_scrolls_sideways_with_its_bar_in_view(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let (mut live, id) = start_waiting_child();
        live.pending[0].1.diff = Some(format!("@@ -1 +1 @@\n-old {}\n{}", "x".repeat(400), "+new\n".repeat(60)));
        let mut root = RootView::with_sessions(vec![session(&id.0, "承認", TurnStatus::WaitingApproval)]);
        root.live = live;
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(900.)));
    crate::ui::scroll_tests::assert_scrolls_sideways(cx, "approval-diff-lines", 0);
    let panel = cx.debug_bounds("approval-diff").unwrap();
    let bar = cx.debug_bounds("approval-diff-lines-scrollbar-0").unwrap();
    assert!(bar.bottom() <= panel.bottom() && bar.top() > panel.center().y, "{bar:?} {panel:?}");
}

#[gpui::test]
fn progress_timeline_shows_the_latest_tool_above_the_composer(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let events: Vec<_> = include_str!("../../../../core/tests/fixtures/agy/progress.jsonl")
            .lines().take(1511).map(|line| serde_json::from_str(line).unwrap()).collect();
        let row = hisyocode_core::event_replay::session_from_events("timeline", None, &events);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let newest = cx.debug_bounds("work-log").unwrap();
    let progress = cx.debug_bounds("turn-progress").unwrap();
    let detail = cx.debug_bounds("detail").unwrap();
    assert!(newest.top() >= detail.top() && newest.bottom() <= progress.top(),
        "{newest:?}, {detail:?}, {progress:?}");
}

#[gpui::test]
fn markdown_file_link_opens_its_target_line(cx: &mut gpui::TestAppContext) {
    let dir = std::env::temp_dir();
    let path = dir.join("markdown-link-target.rs");
    std::fs::write(&path, (1..=180).map(|i| format!("// line {i}\n")).collect::<String>()).unwrap();
    let expected_path = hisyocode_core::git::checkpoint::strip_verbatim(path.canonicalize().unwrap());
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = session("file-link", "リンク", TurnStatus::Completed);
        session.cwd = Some(dir);
        session.turns[0].items.push(TurnItem::AssistantMessage {
            text: "[参照](./markdown-link-target.rs#L120)".into(),
        });
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let link = cx.debug_bounds("transcript-link").unwrap().center();
    cx.simulate_mouse_move(link, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(link, gpui::MouseButton::Right, gpui::Modifiers::default());
    cx.simulate_mouse_up(link, gpui::MouseButton::Right, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("text-menu-copy-message").is_some());
    assert!(cx.debug_bounds("link-menu-insert").is_some());
    let open = cx.debug_bounds("link-menu-open").unwrap().center();
    cx.simulate_click(open, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(view.read_with(cx, |root, _| root.file_view().map(|file| file.path.clone())),
        Some(expected_path.clone()));
    view.update(cx, |root, cx| {
        root.close_active_file_tab();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let link = cx.debug_bounds("transcript-link").unwrap().center();
    cx.simulate_click(link, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(view.read_with(cx, |root, _| root.file_view().map(|file| file.path.clone())),
        Some(expected_path));
    assert!(cx.debug_bounds("file-preview-target").is_some());
    std::fs::remove_file(path).unwrap();
}

#[gpui::test]
fn markdown_table_scrolls_without_moving_the_transcript(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = session("wide-table", "表", TurnStatus::Completed);
        session.turns[0].items.push(TurnItem::AssistantMessage {
            text: format!("|{}\n|{}\n|{}", " heading |".repeat(10), " --- |".repeat(10), " value |".repeat(10)),
        });
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let viewport = cx.debug_bounds("transcript-table").unwrap();
    let grid = cx.debug_bounds("transcript-table-grid").unwrap();
    let before = view.read_with(cx, |root, _| root.detail_scroll.offset());
    assert!(grid.size.width > viewport.size.width);
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: viewport.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(-100.), px(0.))),
        ..Default::default()
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("transcript-table-grid").unwrap().left() < grid.left());
    assert_eq!(view.read_with(cx, |root, _| root.detail_scroll.offset()), before);

    let bar = cx.debug_bounds("markdown-horizontal-scrollbar").unwrap();
    let detail = cx.debug_bounds("detail").unwrap();
    assert!(detail.contains(&bar.center()), "bar={bar:?}, detail={detail:?}");
    crate::ui::scroll_tests::assert_bar_is_visible(cx, bar);
    let modifiers = gpui::Modifiers::default();
    let left = gpui::point(bar.left() + px(1.), bar.center().y);
    let right = gpui::point(bar.right() + px(10.), bar.center().y);
    cx.simulate_mouse_down(left, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(right, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_up(right, gpui::MouseButton::Left, modifiers);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let scrolled = cx.debug_bounds("transcript-table-grid").unwrap();
    assert!((scrolled.right() - viewport.right()).abs() <= px(1.),
        "grid={grid:?}, scrolled={scrolled:?}, viewport={viewport:?}, bar={bar:?}");
    assert_eq!(view.read_with(cx, |root, _| root.detail_scroll.offset()), before);
}

#[gpui::test]
fn tall_markdown_table_scrolls_vertically_with_the_conversation(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = session("tall-table", "表", TurnStatus::Completed);
        session.turns[0].items.push(TurnItem::AssistantMessage {
            text: format!("| 見出し |\n| --- |{}", "\n| データ |".repeat(40)),
        });
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let detail = cx.debug_bounds("detail").unwrap();
    let table = cx.debug_bounds("transcript-table").unwrap();
    let grid = cx.debug_bounds("transcript-table-grid").unwrap();
    assert!(table.top() < detail.top() && table.bottom() <= detail.bottom());
    assert_eq!(table.size.height, grid.size.height);

    let bottom = view.read_with(cx, |root, _| root.detail_scroll.offset().y);
    assert!(bottom < px(0.));
    for (delta, expected_y) in [(-bottom, px(0.)), (bottom, bottom)] {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(table.center().x, detail.center().y),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), delta)),
            ..Default::default()
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(view.read_with(cx, |root, _| root.detail_scroll.offset().y), expected_y);
        assert_eq!(cx.debug_bounds("transcript-table-grid").unwrap().left(), grid.left());
    }
}

#[gpui::test]
fn detail_scroll_tracks_the_layout_after_new_messages(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("follow", "会話", TurnStatus::Running);
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "確認する文章。\n".repeat(120) });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let offsets = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        (root.detail_scroll.offset().y, root.detail_scroll.max_offset().height)
    });
    let append = |cx: &mut gpui::VisualTestContext| view.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().turns[0].items.push(
            TurnItem::AssistantMessage { text: "新しい文章。\n".repeat(20) },
        );
        cx.notify();
    });
    draw(cx);
    let (offset, max) = offsets(cx);
    assert!(max > px(0.));
    assert_eq!(offset, -max);

    append(cx);
    draw(cx);
    let (new_offset, new_max) = offsets(cx);
    assert!(new_max > max);
    assert_eq!(new_offset, -new_max);

    view.update(cx, |root, cx| {
        let mut offset = root.detail_scroll.offset();
        offset.y += px(130.);
        root.detail_scroll.set_offset(offset);
        cx.notify();
    });
    draw(cx);
    let (scrolled, _) = offsets(cx);
    assert!(scrolled > new_offset);
    append(cx);
    draw(cx);
    assert_eq!(offsets(cx).0, scrolled);
}
