use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, Div, SharedString, Stateful, div, px, rgb,
};
use hisyocode_core::{queue::QueueItem, threads::ThreadKey};

use super::{QueueSendAction, RootView, SelectableText, TextRegion, Theme};
use crate::{theme, ui};

impl RootView {
    fn toggle_queue(&mut self, key: &ThreadKey) {
        if !self.queue_collapsed.remove(key) {
            self.queue_collapsed.insert(key.clone());
        }
    }

    pub(in crate::root) fn render_queue(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.queue_key() else {
            return div().into_any_element();
        };
        let items: Vec<_> = self.queue_items().into_iter()
            .filter(|item| !self.refresh.queue_item_shown_in_transcript(&item.id))
            .collect();
        if !items.iter().any(|item| self.refresh.queue_item_sending(&item.id)) {
            self.clear_shimmer_label("queue-send");
        }
        let held = self.queue_is_held();
        if items.is_empty() {
            return div().into_any_element();
        }

        let theme = Theme::current();
        let collapsed = self.queue_collapsed.contains(&key);
        let toggle_key = key.clone();
        let editing = self
            .queue_editing
            .as_ref()
            .filter(|edit| edit.key == key)
            .map(|edit| edit.id.as_str());
        let count = items.len();

        div()
            .id("queue-panel")
            .debug_selector(|| "queue-panel".into())
            .mb_1()
            .w_full()
            .min_w_0()
            .rounded(theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.card))
            .text_size(theme::TEXT_XS)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .child(
                        ui::button_shell("queue-toggle", ui::ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "queue-toggle".into())
                            .flex_1()
                            .min_w_0()
                            .justify_start()
                            .gap(theme::SP_2)
                            .px(theme::SP_1)
                            .h(theme::CONTROL_SM_H)
                            .child(ui::animated_disclosure_icon(!collapsed, theme::SP_4, theme.fg[1]))
                            .child(self.label("キュー"))
                            .when(count > 0, |header| header.child(div().text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[2])).child(hisyocode_core::i18n::queue_item_count(self.fill.prefs.language, count))))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.toggle_queue(&toggle_key);
                                cx.notify();
                            })),
                    )
                    .when(editing.is_some(), |header| {
                        header.child(
                            ui::compact_button("queue-apply", self.label("反映"), ui::ButtonVariant::Secondary,
                                false, true, theme)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    let _ = root.dispatch("queue.applyEdit");
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        ui::compact_button(
                            "queue-hold",
                            if held { self.label("再開") } else { self.label("保留") },
                            ui::ButtonVariant::Secondary,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                let _ =
                                    root.dispatch(if held { "queue.resume" } else { "queue.hold" });
                                cx.notify();
                            },
                        )),
                    ),
            )
            .when(!collapsed && !items.is_empty(), |panel| panel.child(ui::surface_motion(
                SharedString::from(format!("queue-items-{}", key.0)),
                div().flex().flex_col().children(items.into_iter().enumerate().map(|(index, item)| {
                    self.queue_row(&key, item, index, count, editing, theme, cx)
                })),
                theme::MOTION_BASE, px(0.),
            )))
            .into_any_element()
    }

    fn queue_row(
        &self,
        key: &ThreadKey,
        item: &QueueItem,
        index: usize,
        count: usize,
        editing: Option<&str>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = Arc::<str>::from(item.id.as_str());
        let row_key = key.clone();
        let sending = self.refresh.queue_item_sending(&id);
        let editing = editing == Some(&id);
        let preview: Arc<str> = RootView::one_line(&item.text, 160).into();
        let region = TextRegion::Queue(key.clone(), id.clone());
        let preview_selection = SelectableText::new(region.clone(), preview.clone(), None, cx);
        let span = preview_selection.span(0..preview.len());
        let preview = theme::single_line_with_paint(
            preview.into(),
            move |bounds, line, visible_len, window, cx| {
                span.paint_single_line(bounds, line, visible_len, window, cx);
            },
        );
        let row_group = SharedString::from(format!("queue-row-{id}"));
        let row_group_name = row_group.clone();
        let image_count = item.images.len();
        let copy_id = id.clone();
        let copy = ui::icon_button(
            SharedString::from(format!("queue-copy-{id}")),
            ui::Icon::Copy,
            self.label("コピー"),
            ui::ButtonVariant::Ghost,
            false,
            true,
            theme,
        )
        .debug_selector(move || format!("queue.copy-{copy_id}"))
        .on_click(cx.listener({
            let id = id.clone();
            move |root, _: &ClickEvent, _, cx| {
                if let Some(item) = root
                    .queue_items()
                    .iter()
                    .find(|item| item.id == id.as_ref())
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(item.text.clone()));
                    root.fill.note(root.label("コピーしました"));
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }));
        let selection = SelectableText::new(region, item.text.as_str().into(), None, cx);
        let row = div()
            .id(row_group.clone())
            .group(row_group.clone())
            .debug_selector(|| "queue-row".into())
            .flex()
            .items_center()
            .min_w_0()
            .h(theme::CONTROL_H)
            .gap_2()
            .px_3()
            .border_t_1()
            .border_color(rgb(theme.line))
            .when(editing, |row| row.bg(rgb(theme.bg[2])))
            .hover(|row| row.bg(rgb(theme.bg[2])))
            .when(item.front, |row| {
                row.child(
                    ui::icon(ui::Icon::ChevronRight, theme::SP_4, theme.fg[1]).flex_shrink_0(),
                )
            })
            .child(
                selection.span(0..item.text.len()).atom(preview_selection
                    .refresh_on_paint(preview_selection.wrap(preview, cx)))
                    .id("queue-preview")
                    .debug_selector(move || row_group_name.to_string().into())
                    .flex_1(),
            )
            .when(image_count > 0, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_color(rgb(theme.fg[2]))
                        .child(hisyocode_core::i18n::queue_image_count(self.fill.prefs.language, image_count)),
                )
            });
        selection.with_context_menu(row, None)
            .when(sending, |row| row.child(self.shimmer_label("queue-send", self.label("送信中"), theme)))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .invisible()
                    .group_hover(row_group, |style| style.visible())
                    .child(copy)
                    .when(!sending, |actions| {
                        actions.child(self.queue_send_button(item, theme, cx))
                            .when(self.queue_can_interrupt_send(item), |actions| actions.child(self.queue_interrupt_send_button(item, theme, cx)))
                            .children(
                            [
                                ("queue-edit", crate::ui::Icon::Pencil, self.label("編集"), "queue.edit", true),
                                ("queue-up", crate::ui::Icon::ArrowUp, self.label("上へ"), "queue.moveUp", index > 0),
                                (
                                    "queue-down",
                                    crate::ui::Icon::ArrowDown,
                                    self.label("下へ"),
                                    "queue.moveDown",
                                    index + 1 < count,
                                ),
                                ("queue-remove", crate::ui::Icon::X, self.label("削除"), "queue.remove", true),
                            ]
                            .into_iter()
                            .map(
                                |(button, icon, description, command, enabled)| {
                                    let id = id.clone();
                                    let key = row_key.clone();
                                    let elem_id: SharedString = format!("{button}-{id}").into();
                                    crate::ui::icon_button(elem_id, icon, description, crate::ui::ButtonVariant::Ghost, false, enabled, theme)
                                        .debug_selector({
                                            let id = id.clone();
                                            move || format!("{command}-{id}").into()
                                        })
                                        .when(enabled, |button| {
                                            button.on_click(cx.listener(
                                                move |root, _: &ClickEvent, window, cx| {
                                                    if root.queue_key().as_ref() != Some(&key)
                                                        || !root
                                                            .queue_items()
                                                            .iter()
                                                            .any(|item| item.id == id.as_ref())
                                                    {
                                                        return;
                                                    }
                                                    root.queue_selected = Some(id.to_string());
                                                    if root.dispatch(command).is_ok()
                                                        && command == "queue.edit"
                                                    {
                                                        root.ensure_focus(cx).focus(window);
                                                    }
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                },
                                            ))
                                        })
                                },
                            ),
                        )
                    }),
            )
    }

    fn queue_send_button(
        &self,
        item: &QueueItem,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let action = self.queue_send_plan(item).map(|(action, _)| action);
        let label = action.map_or(QueueSendAction::Send.label(), QueueSendAction::label);
        let id: Arc<str> = item.id.as_str().into();
        let key = item.thread.clone();
        ui::compact_button(
            SharedString::from(format!("queue-send-{id}")),
            self.label(label),
            ui::ButtonVariant::Ghost,
            false,
            action.is_ok(),
            theme,
        )
        .debug_selector({
            let id = id.clone();
            move || format!("queue.sendNow-{id}")
        })
        .when_some(action.err(), |button, error| button.tooltip(theme::tooltip(hisyocode_core::i18n::format_error(self.fill.prefs.language, error))))
        .when_some(action.ok(), |button, action| {
            button.tooltip(theme::tooltip(self.label(action.description()))).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                if root.queue_key().as_ref() != Some(&key)
                    || !root.queue_items().iter().any(|item| item.id == id.as_ref())
                {
                    return;
                }
                root.queue_selected = Some(id.to_string());
                let _ = root.dispatch_with_queue_action("queue.sendNow", Some(action));
                cx.notify();
                cx.stop_propagation();
            }))
        })
    }

    fn queue_interrupt_send_button(&self, item: &QueueItem, theme: Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        let id: Arc<str> = item.id.as_str().into();
        let key = item.thread.clone();
        ui::compact_button(SharedString::from(format!("queue-interrupt-send-{id}")), self.label(QueueSendAction::Interrupt.label()),
            ui::ButtonVariant::Ghost, false, true, theme)
            .debug_selector({ let id = id.clone(); move || format!("queue.interruptAndSend-{id}") })
            .tooltip(theme::tooltip(self.label(QueueSendAction::Interrupt.description())))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                if root.queue_key().as_ref() != Some(&key) || !root.queue_items().iter().any(|item| item.id == id.as_ref()) { return; }
                root.queue_selected = Some(id.to_string());
                let _ = root.dispatch("queue.interruptAndSend");
                cx.notify();
                cx.stop_propagation();
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::TurnStatus;

    #[gpui::test]
    fn empty_held_queue_does_not_render_panel(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = crate::root::test_session("queue-empty-held", "キュー", TurnStatus::Running);
            let key = ThreadKey::of(&session);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            let item = root.queue.enqueue(key.clone(), "送信予定", 1).unwrap();
            root.queue.hold(&key);
            root.queue.remove(&item.id).unwrap();
            assert!(root.queue.threads[&key].held);
            assert!(root.queue.threads[&key].items.is_empty());
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("queue-panel").is_none());
        view.read_with(cx, |root, _| {
            let key = root.queue_key().unwrap();
            assert!(root.queue.threads[&key].held);
            assert!(root.queue.threads[&key].items.is_empty());
        });
    }

    #[gpui::test]
    fn queue_rows_collapse_and_reopen_without_changing_items(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = crate::root::test_session("queue-preview", "キュー", TurnStatus::Running);
            let key = ThreadKey::of(&session);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            for text in ["first", "second", "third"] {
                root.queue.enqueue(key.clone(), text, 1).unwrap();
            }
            root.queue.hold(&key);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        let draw =
            |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        draw(cx);
        let toggle = cx.debug_bounds("queue-toggle").unwrap().center();
        assert!(cx.debug_bounds("queue-row").is_some());
        cx.simulate_click(toggle, gpui::Modifiers::default());
        draw(cx);
        assert_eq!(view.read_with(cx, |root, _| root.queue_collapsed.len()), 1);
        assert_eq!(view.read_with(cx, |root, _| root.queue_items().len()), 3);
        assert!(view.read_with(cx, |root, _| root.queue_is_held()));
        let toggle = cx.debug_bounds("queue-toggle").unwrap().center();
        cx.simulate_click(toggle, gpui::Modifiers::default());
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.queue_collapsed.is_empty()));
    }

    #[gpui::test]
    fn queue_row_buttons_target_their_own_row(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = crate::root::test_session("queue-ids", "キュー", TurnStatus::Running);
            let key = ThreadKey::of(&session);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.queue.enqueue(key.clone(), "一番目", 1).unwrap();
            root.queue.enqueue(key.clone(), "二番目", 1).unwrap();
            root.queue.hold(&key);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let second_id = view.read_with(cx, |root, _| root.queue_items()[1].id.clone());
        let row_selector: &'static str = Box::leak(format!("queue-row-{second_id}").into_boxed_str());
        let row = cx.debug_bounds(row_selector).unwrap().center();
        cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let selector: &'static str = Box::leak(format!("queue.edit-{second_id}").into_boxed_str());
        let edit_btn = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(edit_btn, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "二番目"));
    }

    #[gpui::test]
    fn queue_copy_button_copies_the_full_text_and_shows_notice(cx: &mut gpui::TestAppContext) {
        let message = format!("一行目\n\n  {}", "長い文".repeat(80));
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = crate::root::test_session("queue-copy", "キュー", TurnStatus::Running);
            let key = ThreadKey::of(&session);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.queue.enqueue(key.clone(), "別の文", 1).unwrap();
            root.queue.enqueue(key.clone(), &message, 1).unwrap();
            root.queue.hold(&key);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("queue-row-q1").unwrap().center();
        cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let copy = cx.debug_bounds("queue.copy-q1").unwrap().center();
        cx.simulate_click(copy, gpui::Modifiers::default());

        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(message.as_str())
            );
        });
        view.read_with(cx, |root, _| {
            assert_eq!(root.fill.status.as_deref(), Some("コピーしました"));
        });
    }

    #[gpui::test]
    fn queue_rows_support_drag_selection_and_keyboard_copy(cx: &mut gpui::TestAppContext) {
        let home = super::super::tests::temp_home("queue-preview");
        std::fs::create_dir_all(&home).unwrap();
        let preview = home.join("preview.txt");
        std::fs::write(&preview, "ファイルの本文").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = crate::root::test_session("queue-select", "キュー", TurnStatus::Running);
            let key = ThreadKey::of(&session);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.queue.enqueue(key.clone(), "通常の行", 1).unwrap();
            let front = root.queue.enqueue(key.clone(), "先頭の行", 1).unwrap();
            root.queue.send_now(&front.id).unwrap();
            root.queue.hold(&key);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        for (selector, expected, with_preview) in [
            ("queue-row-q0", "通常の行", false),
            ("queue-row-q1", "先頭の行", true),
        ] {
            if with_preview {
                view.update(cx, |root, cx| {
                    root.load_file_view(&preview).unwrap();
                    cx.notify();
                });
                cx.update(|window, cx| window.draw(cx).clear());
                cx.run_until_parked();
                cx.update(|window, cx| window.draw(cx).clear());
                assert!(view.read_with(cx, |root, _| root.file_view().is_some()));
            }
            let bounds = cx.debug_bounds(selector).unwrap();
            let y = bounds.center().y;
            let start = gpui::point(bounds.left() + px(1.), y);
            let end = gpui::point(bounds.right() - px(1.), y);
            let modifiers = gpui::Modifiers::default();
            cx.simulate_mouse_move(start, None, modifiers);
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
            cx.simulate_mouse_move(end, gpui::MouseButton::Left, modifiers);
            cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
            cx.simulate_keystrokes("ctrl-c");
            cx.update(|_, cx| {
                assert_eq!(
                    cx.read_from_clipboard()
                        .and_then(|item| item.text())
                        .as_deref(),
                    Some(expected)
                );
            });
        }
        std::fs::remove_dir_all(home).unwrap();
    }
    #[gpui::test]
    fn running_steerable_queue_row_exposes_both_send_actions(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, StartParams};
        use std::sync::mpsc;
        use std::time::Duration;

        let mut script = FakeScript::new("native-queue-ui");
        script.capabilities.steer = true;
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        let mut live = crate::live::LivePanel::fake(script);
        let supervisor = live.supervisor_handle().unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(std::sync::Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = supervisor.start(&hisyocode_core::agent::ProviderId("fake".into()), StartParams {
            project: None,
            side_session: false, account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, effort: None, location: hisyocode_core::agent::location::Location::Native,
        }).unwrap();
        supervisor.send(&thread, "working").unwrap();
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        live.refresh();

        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(vec![crate::root::test_session(&thread.0, "queue", TurnStatus::Running)]);
            root.live = live;
            root.list.select(0);
            let key = root.selected_key().unwrap();
            root.queue.enqueue(key.clone(), "queued while working", 1).unwrap();
            root.queue.hold(&key);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, app| window.draw(app).clear());
        let id = view.read_with(cx, |root, _| root.queue_items()[0].id.clone());
        let row_selector: &'static str = Box::leak(format!("queue-row-{id}").into_boxed_str());
        let row = cx.debug_bounds(row_selector).unwrap().center();
        cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
        cx.update(|window, app| window.draw(app).clear());
        let send_selector: &'static str = Box::leak(format!("queue.sendNow-{id}").into_boxed_str());
        let interrupt_selector: &'static str = Box::leak(format!("queue.interruptAndSend-{id}").into_boxed_str());
        assert!(cx.debug_bounds(send_selector).is_some());
        assert!(cx.debug_bounds(interrupt_selector).is_some());
    }

    #[gpui::test]
    fn running_cursor_like_queue_row_exposes_only_interrupt_send(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, StartParams};
        use std::sync::mpsc;
        use std::time::Duration;

        let mut script = FakeScript::new("native-cursor-queue-ui");
        script.capabilities.steer = false;
        script.capabilities.mid_turn_prompt = false;
        script.capabilities.interrupt = true;
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        let mut live = crate::live::LivePanel::fake(script);
        let supervisor = live.supervisor_handle().unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(std::sync::Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = supervisor.start(&hisyocode_core::agent::ProviderId("fake".into()), StartParams {
            project: None,
            side_session: false, account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, effort: None, location: hisyocode_core::agent::location::Location::Native,
        }).unwrap();
        supervisor.send(&thread, "working").unwrap();
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        live.refresh();

        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(vec![crate::root::test_session(&thread.0, "queue", TurnStatus::Running)]);
            root.live = live;
            root.list.select(0);
            let key = root.selected_key().unwrap();
            root.queue.enqueue(key.clone(), "queued while working", 1).unwrap();
            root.queue.hold(&key);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, app| window.draw(app).clear());
        let id = view.read_with(cx, |root, _| root.queue_items()[0].id.clone());
        let row_selector: &'static str = Box::leak(format!("queue-row-{id}").into_boxed_str());
        let row = cx.debug_bounds(row_selector).unwrap().center();
        cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
        cx.update(|window, app| window.draw(app).clear());
        assert_eq!(view.read_with(cx, |root, _| {
            root.queue_send_plan(&root.queue_items()[0]).unwrap().0.label()
        }), "中断して送る");
        let send_selector: &'static str = Box::leak(format!("queue.sendNow-{id}").into_boxed_str());
        let interrupt_selector: &'static str = Box::leak(format!("queue.interruptAndSend-{id}").into_boxed_str());
        assert!(cx.debug_bounds(send_selector).is_some());
        assert!(cx.debug_bounds(interrupt_selector).is_none());
    }
}
