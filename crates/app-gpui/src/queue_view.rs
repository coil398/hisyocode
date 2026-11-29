use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, Div, SharedString, Stateful, div, px, rgb};
use hisyocode_core::{queue::QueueItem, threads::ThreadKey};

use super::{RootView, SelectableText, TextRegion, Theme};
use crate::theme;

impl RootView {
    fn toggle_queue(&mut self, key: &ThreadKey) {
        if !self.queue_collapsed.remove(key) {
            self.queue_collapsed.insert(key.clone());
        }
    }

    pub(super) fn render_queue(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.queue_key() else {
            return div().into_any_element();
        };
        let items = self.queue_items();
        let held = self.queue_is_held();
        if items.is_empty() && !held {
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
                        div()
                            .id("queue-toggle")
                            .debug_selector(|| "queue-toggle".into())
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .px_1()
                            .text_color(rgb(theme.fg[1]))
                            .hover(|row| row.text_color(rgb(theme.fg[0])))
                            .child(if collapsed { "▸" } else { "▾" })
                            .child(format!("キュー {count} 件"))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.toggle_queue(&toggle_key);
                                cx.notify();
                            })),
                    )
                    .when(editing.is_some(), |header| {
                        header.child(
                            queue_button("queue-apply", "反映", "編集を反映", true, theme)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    let _ = root.dispatch("queue.applyEdit");
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        queue_button(
                            "queue-hold",
                            if held { "再開" } else { "保留" },
                            if held {
                                "キューを再開"
                            } else {
                                "キューを保留"
                            },
                            true,
                            theme,
                        )
                        .when(held, |button| button.text_color(rgb(theme.accent)))
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                let _ =
                                    root.dispatch(if held { "queue.resume" } else { "queue.hold" });
                                cx.notify();
                            },
                        )),
                    ),
            )
            .when(!collapsed, |panel| {
                panel.children(items.into_iter().enumerate().map(|(index, item)| {
                    self.queue_row(&key, item, index, count, editing, theme, cx)
                }))
            })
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
        let sending = self.refresh.queue_sending_id() == Some(id.as_ref());
        let editing = editing == Some(&id);
        let preview = RootView::one_line(&item.text, 160);
        let row_group = SharedString::from(format!("queue-row-{id}"));
        let row_group_name = row_group.clone();
        let image_count = item.images.len();
        let selection = SelectableText::new(TextRegion::Queue(key.clone(), id.clone()), item.text.as_str().into(), None, cx);
        let row = div()
            .id(row_group.clone())
            .group(row_group.clone())
            .debug_selector(|| "queue-row".into())
            .flex()
            .items_center()
            .min_w_0()
            .h(px(29.))
            .gap_2()
            .px_3()
            .border_t_1()
            .border_color(rgb(theme.line))
            .when(editing, |row| row.bg(rgb(theme.bg[2])))
            .hover(|row| row.bg(rgb(theme.bg[2])))
            .when(item.front, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_color(rgb(theme.accent))
                        .child("›"),
                )
            })
            .child(
                selection.span(0..item.text.len()).atom(theme::single_line(preview))
                    .id("queue-preview")
                    .debug_selector(move || row_group_name.to_string().into())
                    .flex_1(),
            )
            .when(image_count > 0, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_color(rgb(theme.fg[2]))
                        .child(format!("画像 {image_count} 枚")),
                )
            });
        selection.with_context_menu(row, None)
            .when(sending, |row| row.child("送信中…"))
            .when(!sending, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1()
                        .invisible()
                        .group_hover(row_group, |style| style.visible())
                        .children(
                            [
                                ("queue-send", "➤", "今すぐ送る", "queue.sendNow", true),
                                ("queue-edit", "✎", "編集", "queue.edit", true),
                                ("queue-up", "↑", "上へ", "queue.moveUp", index > 0),
                                (
                                    "queue-down",
                                    "↓",
                                    "下へ",
                                    "queue.moveDown",
                                    index + 1 < count,
                                ),
                                ("queue-remove", "×", "削除", "queue.remove", true),
                            ]
                            .into_iter()
                            .map(
                                |(button, icon, description, command, enabled)| {
                                    let id = id.clone();
                                    let key = row_key.clone();
                                    let elem_id: SharedString = format!("{button}-{id}").into();
                                    queue_button(elem_id, icon, description, enabled, theme)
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
                        ),
                )
            })
    }
}

fn queue_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    description: &'static str,
    enabled: bool,
    theme: Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(22.))
        .min_w(px(22.))
        .px_1()
        .rounded(theme::R_SM)
        .text_color(rgb(if enabled { theme.fg[1] } else { theme.fg[2] }))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .tooltip(theme::tooltip(description))
                .hover(|style| style.bg(rgb(theme.card)).text_color(rgb(theme.fg[0])))
        })
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::TurnStatus;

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
}
