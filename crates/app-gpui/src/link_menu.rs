//! リンク共通の右クリックメニューと入力欄へのドラッグ＆ドロップ。

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    anchored, deferred, div, px, rgb, ClickEvent, ClipboardItem, Context, Corner, MouseButton,
    MouseDownEvent, Pixels, Point, SharedString, Stateful, Window,
};
use hisyocode_core::agent::location::Location;

use super::{RootView, Theme};
use crate::theme::single_line;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Web { url: String },
    File {
        path: String,
        line: Option<usize>,
        cwd: Option<PathBuf>,
        location: Location,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkItem {
    pub label: String,
    pub text: String,
    pub kind: LinkKind,
    pub reference: Option<String>,
}

impl LinkItem {
    pub(crate) fn web(label: impl Into<String>, url: impl Into<String>) -> Self {
        let url = url.into();
        Self {
            label: label.into(),
            text: url.clone(),
            kind: LinkKind::Web { url },
            reference: None,
        }
    }

    pub(crate) fn github(kind_label: &str, number: u64, title: &str, url: String) -> Self {
        let reference = format!("#{number}");
        let label = format!("{kind_label} {reference} {title}");
        let text = if url.is_empty() {
            reference.clone()
        } else {
            url.clone()
        };
        Self {
            label,
            text,
            kind: LinkKind::Web { url },
            reference: Some(reference),
        }
    }

    pub(crate) fn github_run(name: &str, url: String) -> Self {
        Self {
            label: name.to_owned(),
            text: url.clone(),
            kind: LinkKind::Web { url },
            reference: None,
        }
    }

    pub(crate) fn file(
        label: String,
        text: String,
        path: String,
        line: Option<usize>,
        cwd: Option<PathBuf>,
        location: Location,
    ) -> Self {
        Self {
            label,
            text,
            kind: LinkKind::File {
                path,
                line,
                cwd,
                location,
            },
            reference: None,
        }
    }

    pub(crate) fn drag(&self) -> DragLink {
        DragLink {
            label: RootView::one_line(&self.label, 64).into(),
            text: self.text.clone(),
        }
    }

    fn is_web(&self) -> bool {
        matches!(self.kind, LinkKind::Web { .. })
    }

    fn can_open(&self) -> bool {
        match &self.kind {
            LinkKind::Web { url } => hisyocode_core::thread_details::browser_url(url).is_some(),
            LinkKind::File { .. } => true,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DragLink {
    pub label: SharedString,
    pub text: String,
}

impl Render for DragLink {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        div()
            .px(crate::theme::SP_3)
            .py(crate::theme::SP_1_5)
            .max_w(px(320.))
            .rounded(crate::theme::R_MD)
            .bg(rgb(theme.card))
            .border_1()
            .border_color(rgb(theme.line_strong))
            .text_color(rgb(theme.fg[0]))
            .text_size(crate::theme::TEXT_SM)
            .child(single_line(self.label.to_string()))
    }
}

#[derive(Clone, Debug)]
pub(super) struct LinkContextMenu {
    pub(super) item: LinkItem,
    pub(super) position: Point<Pixels>,
}

/// 任意の要素にリンク用右クリックメニューと入力欄へのドラッグ操作を付与する。
pub(super) fn with_link_actions(
    element: Stateful<gpui::Div>,
    item: LinkItem,
    close_thread_info_on_drag: bool,
    cx: &mut Context<RootView>,
) -> Stateful<gpui::Div> {
    let menu_item = item.clone();
    let drag = item.drag();
    let entity = cx.entity();
    element
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |root, event: &MouseDownEvent, _, cx| {
                root.open_link_menu(menu_item.clone(), event.position);
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .on_drag(drag, move |drag, _, _, cx| {
            entity.update(cx, |root, cx| {
                root.link_menu = None;
                if close_thread_info_on_drag {
                    root.close_thread_info();
                }
                cx.notify();
            });
            cx.new(|_| drag.clone())
        })
}

impl RootView {
    pub(crate) fn open_link_menu(&mut self, item: LinkItem, position: Point<Pixels>) {
        self.clear_text_edit_menu();
        self.sidebar_context = None;
        self.link_menu = Some(LinkContextMenu { item, position });
    }

    pub(crate) fn insert_link_to_composer(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.displaying_web_plugin() {
            self.leave_plugin();
        }
        self.close_thread_info();
        self.link_menu = None;
        self.insert_chip(text);
        self.request_reveal_caret();
        self.ensure_focus(cx).focus(window);
    }

    fn open_link_item(&mut self, item: &LinkItem) -> Result<(), String> {
        match &item.kind {
            LinkKind::Web { url } => {
                let url = hisyocode_core::thread_details::browser_url(url)
                    .ok_or_else(|| "URL がない".to_string())?;
                hisyocode_core::sys::open_url(&url)
            }
            LinkKind::File {
                path,
                line,
                cwd,
                location,
            } => self.open_transcript_file(path, *line, cwd.as_deref(), location),
        }
    }

    pub(super) fn render_link_context_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let menu = self.link_menu.as_ref()?;
        let theme = Theme::current();
        let item = &menu.item;
        let is_web = item.is_web();

        let open_item = item.clone();
        let can_open = item.can_open();
        let open_row = menu_action_row(
            "link-menu-open",
            if is_web {
                "ブラウザで開く".into()
            } else {
                "ファイルを開く".into()
            },
            can_open,
            theme,
        )
        .when(can_open, |row| {
            row.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.link_menu = None;
                root.last_error = root.open_link_item(&open_item).err();
                cx.stop_propagation();
                cx.notify();
            }))
        });

        let copy_text = item.text.clone();
        let can_copy = !copy_text.is_empty();
        let copy_note = if is_web {
            "URL をコピーした"
        } else {
            "パスをコピーした"
        };
        let copy_row = menu_action_row(
            "link-menu-copy",
            if is_web {
                "URL をコピー".into()
            } else {
                "パスをコピー".into()
            },
            can_copy,
            theme,
        )
        .when(can_copy, |row| {
            row.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.link_menu = None;
                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                root.fill.note(copy_note);
                cx.stop_propagation();
                cx.notify();
            }))
        });

        let ref_row = item.reference.as_ref().map(|ref_text| {
            let copied = ref_text.clone();
            let note = format!("{copied} をコピーした");
            menu_action_row("link-menu-copy-ref", format!("{copied} をコピー"), true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.link_menu = None;
                    cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                    root.fill.note(&note);
                    cx.stop_propagation();
                    cx.notify();
                }))
        });

        let insert_text = item.text.clone();
        let can_insert = !insert_text.is_empty();
        let insert_row = menu_action_row(
            "link-menu-insert",
            "入力欄に追加".into(),
            can_insert,
            theme,
        )
        .when(can_insert, |row| {
            row.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.insert_link_to_composer(&insert_text, window, cx);
                cx.stop_propagation();
                cx.notify();
            }))
        });

        let mut surface = div()
            .id("link-context-menu")
            .debug_selector(|| "link-context-menu".into())
            .occlude()
            .min_w(px(172.))
            .p_1()
            .rounded(crate::theme::R_SM)
            .border_1()
            .border_color(rgb(theme.line_strong))
            .bg(rgb(theme.card))
            .text_size(crate::theme::TEXT_SM)
            .on_mouse_down_out(cx.listener(|root, _, _, cx| {
                root.link_menu = None;
                cx.notify();
            }))
            .child(open_row)
            .child(copy_row);
        if let Some(ref_row) = ref_row {
            surface = surface.child(ref_row);
        }
        surface = surface.child(insert_row);

        Some(
            deferred(
                anchored()
                    .anchor(Corner::TopLeft)
                    .position(menu.position)
                    .snap_to_window_with_margin(px(8.))
                    .child(surface),
            )
            .with_priority(10),
        )
    }
}

fn menu_action_row(
    id: &'static str,
    label: String,
    enabled: bool,
    theme: Theme,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .px_2()
        .py_1()
        .rounded(crate::theme::R_SM)
        .text_color(rgb(if enabled { theme.fg[0] } else { theme.fg[2] }))
        .when(enabled, |row| {
            row.cursor_pointer().hover(|style| style.bg(rgb(theme.bg[2])))
        })
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::right_panel::PanelTab;
    use crate::root::Focus;
    use hisyocode_core::session::{TurnItem, TurnStatus};

    #[gpui::test]
    fn transcript_and_browser_links_support_right_click_and_drag_to_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = crate::root::tests::session("links-1", "リンク確認", TurnStatus::Completed);
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: "参考 [公式](https://example.com/docs)".into(),
            });
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(760.)));
        draw(cx);

        let right_click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let pos = cx.debug_bounds(selector).expect(selector).center();
            cx.simulate_event(MouseDownEvent {
                position: pos,
                button: MouseButton::Right,
                click_count: 1,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseUpEvent {
                position: pos,
                button: MouseButton::Right,
                click_count: 1,
                ..Default::default()
            });
            draw(cx);
        };

        let drag_to_composer = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let start = cx.debug_bounds(selector).expect(selector).center();
            let mid = gpui::point(start.x + px(6.), start.y);
            let end = cx.debug_bounds("composer").unwrap().center();
            cx.simulate_event(MouseDownEvent {
                position: start,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseMoveEvent {
                position: mid,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            });
            draw(cx);
            cx.simulate_event(gpui::MouseMoveEvent {
                position: end,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            });
            draw(cx);
            cx.simulate_event(gpui::MouseUpEvent {
                position: end,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            });
            draw(cx);
        };

        right_click(cx, "transcript-link");
        assert!(cx.debug_bounds("link-context-menu").is_some());
        assert!(cx.debug_bounds("link-menu-open").is_some());
        assert!(cx.debug_bounds("link-menu-copy").is_some());
        assert!(cx.debug_bounds("link-menu-copy-ref").is_none());
        let insert_btn = cx.debug_bounds("link-menu-insert").unwrap().center();
        cx.simulate_click(insert_btn, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "https://example.com/docs");
            assert!(root.link_menu.is_none());
            assert_eq!(root.focus, Focus::Composer);
        });

        view.update(cx, |root, cx| {
            root.composer.set_draft("");
            cx.notify();
        });
        draw(cx);
        drag_to_composer(cx, "transcript-link");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "https://example.com/docs");
            assert!(!root.has_transcript_selection());
            assert_eq!(root.focus, Focus::Composer);
        });

        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Browser);
            cx.notify();
        });
        draw(cx);

        right_click(cx, "browser-thread-url-0");
        assert!(cx.debug_bounds("link-context-menu").is_some());
        let copy_btn = cx.debug_bounds("link-menu-copy").unwrap().center();
        cx.simulate_click(copy_btn, gpui::Modifiers::default());
        draw(cx);
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some("https://example.com/docs")
            );
        });

        drag_to_composer(cx, "browser-thread-url-0");
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.composer.draft,
                "https://example.com/docs https://example.com/docs"
            );
            assert_eq!(root.focus, Focus::Composer);
        });
    }
}
