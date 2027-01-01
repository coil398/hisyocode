//! テキスト・リンク・画像の右クリックメニュー。

use std::{path::PathBuf, sync::Arc};

use gpui::prelude::*;
use gpui::{
    anchored, deferred, div, px, rgb, ClickEvent, ClipboardItem, Context, Corner, MouseButton,
    MouseDownEvent, Pixels, Point, SharedString, Stateful, Window,
};
use hisyocode_core::agent::location::Location;

use super::text_input::EditMenuAction;
use super::{InputField, RootView, Theme};
use crate::{theme::single_line, transcript::image::{ImageAction, ImageTarget}};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Web {
        url: String,
    },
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
            LinkKind::Web { url } => hisyocode_core::session::thread_details::browser_url(url).is_some(),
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

pub(in crate::root) enum MenuTarget {
    Input(InputField),
    ReadOnly {
        link: Option<LinkItem>,
        code: Option<Arc<str>>,
    },
    Link(LinkItem),
    Image(ImageTarget),
}

pub(in crate::root) struct ContextMenu {
    pub(in crate::root) target: MenuTarget,
    position: Point<Pixels>,
}

/// 任意の要素にリンク用右クリックメニューと入力欄へのドラッグ操作を付与する。
pub(in crate::root) fn with_link_actions(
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
                root.open_context_menu(MenuTarget::Link(menu_item.clone()), event.position);
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .on_drag(drag, move |drag, _, _, cx| {
            entity.update(cx, |root, cx| {
                root.context_menu = None;
                if close_thread_info_on_drag {
                    root.close_thread_info();
                }
                cx.notify();
            });
            cx.new(|_| drag.clone())
        })
}

impl RootView {
    pub(in crate::root) fn open_context_menu(&mut self, target: MenuTarget, position: Point<Pixels>) {
        self.sidebar_context = None;
        self.context_menu = Some(ContextMenu { target, position });
    }

    pub(crate) fn open_image_menu(&mut self, image: ImageTarget, position: Point<Pixels>) {
        self.open_context_menu(MenuTarget::Image(image), position);
    }

    pub(crate) fn close_context_menu(&mut self) -> bool {
        self.context_menu.take().is_some()
    }

    pub(crate) fn insert_link_to_composer(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.plugins.selected.clone().filter(|_| self.displaying_web_plugin()) {
            self.insert_link_to_web_plugin(&id, text, None, cx);
            return;
        }
        self.close_thread_info();
        self.context_menu = None;
        self.insert_chip(text);
        self.request_reveal_caret();
        self.ensure_focus_for_window(window, cx).focus(window);
    }

    pub(crate) fn copy_transcript_code(&mut self, text: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        self.fill.note("コードをコピー");
    }

    pub(crate) fn copy_markdown_block(
        &mut self, region: super::TextRegion, id: usize, text: &str, cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        let now = cx.background_executor().now();
        self.markdown_cache.borrow_mut().copied_code = Some((region, id, now));
        cx.notify();
        let timer = cx.background_executor().timer(crate::theme::COPY_FEEDBACK);
        cx.spawn(async move |root, cx| {
            timer.await;
            let _ = root.update(cx, |root, cx| {
                let mut cache = root.markdown_cache.borrow_mut();
                if cache.copied_code.as_ref().is_some_and(|(_, _, started)| *started == now) {
                    cache.copied_code = None;
                    cx.notify();
                }
            });
        }).detach();
    }

    fn open_link_item(&mut self, item: &LinkItem, file_line: Option<usize>) -> Result<(), String> {
        match &item.kind {
            LinkKind::Web { url } => {
                let url = hisyocode_core::session::thread_details::browser_url(url)
                    .ok_or_else(|| "URL がありません".to_string())?;
                self.open_external_url(url);
                Ok(())
            }
            LinkKind::File {
                path,
                cwd,
                location,
                ..
            } => self.open_transcript_file(path, file_line, cwd.as_deref(), location),
        }
    }

    pub(in crate::root) fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        use EditMenuAction::{Copy, Cut, Paste, PasteText, SelectAll};

        let menu = self.context_menu.as_ref()?;
        let theme = Theme::current();
        let mut rows = Vec::new();
        let mut add = |id, label, enabled, action| {
            rows.push(menu_action_row(id, label, enabled, action, theme, cx));
        };
        let link = match &menu.target {
            MenuTarget::Input(field) => {
                let field = *field;
                let selected = self.has_input_selection(field);
                for (id, label, action, enabled) in [
                    ("text-menu-cut", "切り取り", Cut, selected),
                    ("text-menu-copy", "コピー", Copy, selected),
                    ("text-menu-paste", "貼り付け", Paste, true),
                    ("text-menu-paste-text", "本文のまま貼り付け", PasteText, true),
                    ("text-menu-select-all", "すべて選択", SelectAll, true),
                ].into_iter().filter(|(id, ..)| *id != "text-menu-paste-text" || field == InputField::Composer) {
                    add(id, label.into(), enabled, MenuAction::Edit(field, action));
                }
                None
            }
            MenuTarget::ReadOnly { link, code } => {
                let markdown = self.message_markdown();
                let selected = self.has_readonly_selection();
                if selected || markdown.is_none() {
                    add(
                        "text-menu-copy",
                        "コピー".into(),
                        selected,
                        MenuAction::CopySelection,
                    );
                }
                if selected && markdown.is_some() {
                    add(
                        "text-menu-cite",
                        "入力欄に引用".into(),
                        true,
                        MenuAction::CiteSelection,
                    );
                }
                add(
                    "text-menu-select-all",
                    "すべて選択".into(),
                    true,
                    MenuAction::SelectAll,
                );
                if let Some(markdown) = markdown {
                    add(
                        "text-menu-copy-message",
                        "メッセージをコピー".into(),
                        true,
                        MenuAction::CopyText(markdown),
                    );
                }
                if let Some(code) = code {
                    add(
                        "text-menu-copy-code",
                        "コードをコピー".into(),
                        true,
                        MenuAction::CopyCode(code.clone()),
                    );
                }
                link.as_ref()
            }
            MenuTarget::Link(link) => Some(link),
            MenuTarget::Image(image) => {
                for (id, label, action, file) in [
                    ("image-menu-copy", "画像をコピー", ImageAction::Copy, false),
                    ("image-menu-save", "名前を付けて保存", ImageAction::Save, false),
                    ("image-menu-open", "ファイルを開く", ImageAction::Open, false),
                    ("image-menu-reveal", "ファイルの場所を開く", ImageAction::Reveal, true),
                    ("image-menu-copy-path", "パスをコピー", ImageAction::CopyPath, true),
                ] {
                    if !file || image.has_file() {
                        add(id, label.into(), true, MenuAction::Image(image.clone(), action));
                    }
                }
                None
            }
        };
        if let Some(link) = link {
            let (html, line) = match &link.kind {
                LinkKind::File { path, line, .. } => (
                    self.remote_selected.is_none()
                        && !self.displaying_web_plugin()
                        && hisyocode_core::text::file_view::kind_for(std::path::Path::new(path))
                            == hisyocode_core::text::file_view::Kind::Html,
                    *line,
                ),
                LinkKind::Web { .. } => (false, None),
            };
            let (open, copy, note) = if link.is_web() {
                ("ブラウザで開く", "URL をコピー", "URL をコピーしました")
            } else {
                (if html { "ブラウザで開く" } else { "ファイルを開く" }, "パスをコピー", "パスをコピーしました")
            };
            add(
                "link-menu-open",
                open.into(),
                link.can_open(),
                MenuAction::OpenLink(link.clone(), if html { None } else { line }),
            );
            if html {
                add(
                    "link-menu-source",
                    "ソースを開く".into(),
                    true,
                    MenuAction::OpenLink(link.clone(), Some(line.unwrap_or(1))),
                );
            }
            let has_text = !link.text.is_empty();
            add(
                "link-menu-copy",
                copy.into(),
                has_text,
                MenuAction::CopyLink(link.text.clone(), note.into()),
            );
            if let Some(reference) = &link.reference {
                add(
                    "link-menu-copy-ref",
                    format!("{reference} をコピー"),
                    true,
                    MenuAction::CopyLink(reference.clone(), format!("{reference} をコピーしました")),
                );
            }
            add(
                "link-menu-insert",
                self.active_plugin_title()
                    .map(|name| format!("{name} の入力欄に追加"))
                    .unwrap_or_else(|| "入力欄に追加".into()),
                has_text,
                MenuAction::InsertLink(link.text.clone()),
            );
        }

        let surface = crate::ui::popover_surface(theme)
            .id("text-context-menu")
            .debug_selector(|| "text-context-menu".into())
            .min_w(crate::theme::MENU_W_MIN).max_w(crate::theme::MENU_W_MAX)
            .p(crate::theme::SP_1)
            .text_size(crate::theme::TEXT_SM)
            .capture_any_mouse_down(|_, window, _| window.prevent_default())
            .on_mouse_down_out(cx.listener(|root, _, _, cx| {
                root.context_menu = None;
                cx.notify();
            }))
            .children(rows);
        Some(
            deferred(
                anchored()
                    .anchor(Corner::TopLeft)
                    .position(menu.position)
                    .snap_to_window_with_margin(crate::theme::SP_1)
                    .child(crate::ui::surface_motion("link-menu-motion", surface, crate::theme::MOTION_POP, -crate::theme::MOTION_SHIFT)),
            )
            .with_priority(crate::theme::Z_MENU),
        )
    }
}

enum MenuAction {
    Edit(InputField, EditMenuAction),
    CopySelection,
    CiteSelection,
    SelectAll,
    CopyText(Arc<str>),
    CopyCode(Arc<str>),
    OpenLink(LinkItem, Option<usize>),
    CopyLink(String, String),
    InsertLink(String),
    Image(ImageTarget, ImageAction),
}

impl MenuAction {
    fn run(&self, root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>) {
        match self {
            Self::Edit(field, action) => root.text_edit_action(*field, *action, cx),
            Self::CopySelection => {
                if let Some(text) = root.selected_readonly_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            Self::CiteSelection => {
                if let Some(text) = root.selected_readonly_text() {
                    root.clear_readonly_selection();
                    root.composer.cite(&text);
                    root.focus_composer();
                    root.request_reveal_caret();
                    root.ensure_focus_for_window(window, cx).focus(window);
                }
            }
            Self::SelectAll => root.select_all_readonly(),
            Self::CopyText(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()))
            }
            Self::CopyCode(text) => root.copy_transcript_code(text, cx),
            Self::OpenLink(link, line) => root.last_error = root.open_link_item(link, *line).err(),
            Self::CopyLink(text, note) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                root.fill.note(note);
            }
            Self::InsertLink(text) => root.insert_link_to_composer(text, window, cx),
            Self::Image(image, action) => root.image_action(*action, image.clone(), window, cx),
        }
    }
}

fn menu_action_row(
    id: &'static str,
    label: String,
    enabled: bool,
    action: MenuAction,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Stateful<gpui::Div> {
    use crate::ui::Icon;
    let glyph = match &action {
        MenuAction::CopySelection | MenuAction::CopyText(_) | MenuAction::CopyCode(_)
        | MenuAction::CopyLink(..) | MenuAction::Edit(_, EditMenuAction::Copy) => Some(Icon::Copy),
        MenuAction::CiteSelection | MenuAction::InsertLink(_) => Some(Icon::MessageSquare),
        MenuAction::OpenLink(link, _) => Some(if link.is_web() { Icon::ExternalLink } else { Icon::File }),
        MenuAction::Image(_, action) => Some(match action {
            ImageAction::Copy | ImageAction::CopyPath => Icon::Copy,
            ImageAction::Save => Icon::Download,
            ImageAction::Open => Icon::File,
            ImageAction::Reveal => Icon::Folder,
        }),
        _ => None,
    };
    crate::ui::menu_row(id, glyph, label, false, enabled, theme)
        .debug_selector(move || id.into())
        .when(enabled, |row| {
            row.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.context_menu = None;
                    action.run(root, window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::right_panel::PanelTab;
    use crate::root::Focus;
    use hisyocode_core::session::{TurnItem, TurnStatus};

    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    fn right_click(cx: &mut gpui::VisualTestContext, at: Point<Pixels>) {
        cx.simulate_mouse_move(at, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::default());
        cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::default());
        draw(cx);
    }

    fn choose(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(at, gpui::Modifiers::default());
        draw(cx);
    }

    fn assert_clipboard(cx: &mut gpui::VisualTestContext, expected: &str) {
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(expected)
            );
        });
    }

    #[gpui::test]
    fn html_link_opens_in_the_browser_and_offers_source(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report #1.HTM");
        let html = "<h1>Report</h1><script>document.title = 'Loaded'</script>";
        std::fs::write(&report, html).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = crate::root::tests::session("html-link", "Report", TurnStatus::Completed);
            session.cwd = Some(dir.path().to_owned());
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: "[report](report%20%231.HTM)".into(),
            });
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(760.)));
        draw(cx);
        choose(cx, "transcript-link");
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.panel_tab(), Some(PanelTab::Browser));
            assert!(root.preview_visible());
            assert!(root.right_panel.address.ends_with("/report%20%231.HTM"));
            assert!(root.file_view().is_none());
        });

        let link = cx.debug_bounds("transcript-link").unwrap().center();
        right_click(cx, link);
        assert!(cx.debug_bounds("link-menu-open").is_some());
        choose(cx, "link-menu-source");
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.file_view().unwrap().source_text(), html);
        });
        assert!(cx.debug_bounds("file-preview-text").is_some());
    }

    #[gpui::test]
    fn transcript_context_menu_copies_and_quotes_the_selection(cx: &mut gpui::TestAppContext) {
        const MESSAGE: &str = "**alpha** beta";
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session =
                crate::root::tests::session("selection-menu", "Selection", TurnStatus::Completed);
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: MESSAGE.into(),
            });
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        draw(cx);
        let line = cx.debug_bounds("transcript-prose-line").unwrap();
        let at = gpui::point(line.left() + px(10.), line.center().y);
        cx.simulate_mouse_move(at, None, gpui::Modifiers::default());
        cx.simulate_event(MouseDownEvent {
            position: at,
            button: MouseButton::Left,
            click_count: 2,
            ..Default::default()
        });
        cx.simulate_mouse_up(at, MouseButton::Left, gpui::Modifiers::default());
        draw(cx);

        right_click(cx, at);
        let menu_origin = cx.debug_bounds("text-context-menu").unwrap().origin;
        assert!((menu_origin.x - at.x).abs() <= px(1.));
        assert!((menu_origin.y - at.y).abs() <= px(1.));
        assert!(cx.debug_bounds("text-menu-copy").is_some());
        choose(cx, "text-menu-copy");
        assert_clipboard(cx, "alpha");
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(String::new())));
        cx.simulate_keystrokes("ctrl-c");
        assert_clipboard(cx, "alpha");

        for key in ["shift-f10", "menu"] {
            cx.simulate_keystrokes(key);
            draw(cx);
            assert!(
                view.read_with(cx, |root, _| root.context_menu.is_some()),
                "{key}"
            );
            let menu = cx.debug_bounds("text-context-menu").expect(key);
            assert!(menu.top() >= line.bottom() && menu.left() >= at.x);
            assert!(cx.debug_bounds("text-menu-cite").is_some());
            cx.simulate_keystrokes("escape");
            draw(cx);
            assert!(
                view.read_with(cx, |root, _| root.context_menu.is_none()),
                "{key}"
            );
        }

        right_click(cx, at);
        choose(cx, "text-menu-cite");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "> alpha\n\n");
            assert_eq!(root.focus, Focus::Composer);
        });

        let line = cx.debug_bounds("transcript-prose-line").unwrap();
        let at = gpui::point(line.left() + px(10.), line.center().y);
        right_click(cx, at);
        assert!(view.read_with(cx, |root, _| !root.has_readonly_selection()));
        choose(cx, "text-menu-copy-message");
        assert_clipboard(cx, MESSAGE);
        right_click(cx, at);
        choose(cx, "text-menu-select-all");
        cx.simulate_keystrokes("ctrl-c");
        assert_clipboard(cx, "alpha beta\n");
    }

    #[gpui::test]
    fn composer_context_menu_pastes_at_the_caret(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        draw(cx);
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("貼り付ける文".into())));
        let at = cx.debug_bounds("composer").unwrap().center();
        right_click(cx, at);
        let menu = cx.debug_bounds("text-context-menu").unwrap();
        assert!(menu.top() >= px(0.) && menu.bottom() <= px(720.));
        assert!(menu.left() >= px(0.) && menu.right() <= px(960.));
        choose(cx, "text-menu-paste");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "貼り付ける文")
        });
    }

    #[gpui::test]
    fn palette_text_input_uses_the_shared_menu(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        draw(cx);
        cx.simulate_keystrokes("ctrl-k");
        draw(cx);
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("設定".into())));
        cx.simulate_keystrokes("menu");
        draw(cx);
        choose(cx, "text-menu-paste");
        view.read_with(cx, |root, _| assert_eq!(root.palette.query, "設定"));

        cx.simulate_keystrokes("shift-f10");
        draw(cx);
        choose(cx, "text-menu-select-all");
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(String::new())));
        cx.simulate_keystrokes("menu");
        draw(cx);
        choose(cx, "text-menu-cut");
        assert_clipboard(cx, "設定");
        view.read_with(cx, |root, _| {
            assert!(root.palette.query.is_empty());
            assert!(root.composer.draft.is_empty());
        });
    }

    #[gpui::test]
    fn readonly_context_menu_copies_queue_thread_info_and_file_text(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::threads::ThreadKey;

        let path =
            std::env::temp_dir().join(format!("hisyocode-context-menu-{}.rs", std::process::id()));
        let source = "fn main() {\n\tprintln!(\"日本語\");\n}\n";
        std::fs::write(&path, source).unwrap();
        let cwd = std::env::temp_dir().join("context-menu-project");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session =
                crate::root::tests::session("readonly-menu", "Readonly", TurnStatus::Running);
            session.cwd = Some(cwd.clone());
            let key = ThreadKey::of(&session);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.queue
                .enqueue(key.clone(), "first line\nsecond line", 1)
                .unwrap();
            root.queue.hold(&key);
            root
        });
        cx.simulate_resize(gpui::size(px(1000.), px(720.)));
        draw(cx);

        let row = cx.debug_bounds("queue-row").unwrap().center();
        right_click(cx, row);
        choose(cx, "text-menu-copy");
        assert_clipboard(cx, "first line\nsecond line");

        if let Some(pill) = cx.debug_bounds("thread-info-pill") {
            cx.simulate_click(pill.center(), gpui::Modifiers::default());
            draw(cx);
            cx.executor().advance_clock(std::time::Duration::from_millis(240));
            std::thread::sleep(std::time::Duration::from_millis(240));
            draw(cx);
        }
        let card = cx.debug_bounds("thread-info-float-card").unwrap();
        let row = cx.debug_bounds("chip-cwd-context-menu-project").unwrap();
        let viewport = cx.update(|window, _| window.viewport_size());
        assert!(card.contains(&row.center()) && card.right() <= viewport.width,
            "card={card:?}, row={row:?}, viewport={viewport:?}");
        let chip = row.center();
        right_click(cx, chip);
        view.read_with(cx, |root, _| {
            assert!(root.context_menu.is_some(), "right-click at {chip:?}");
            assert_eq!(root.selected_readonly_text().as_deref(), cwd.to_str());
        });
        choose(cx, "text-menu-copy");
        assert_clipboard(cx, cwd.to_str().unwrap());
        view.read_with(cx, |root, _| {
            assert!(root.fill.prefs.thread_info.expanded);
            assert!(root.composer.draft.is_empty());
        });

        view.update(cx, |root, cx| {
            root.load_file_view(&path).unwrap();
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        std::fs::remove_file(path).unwrap();
        draw(cx);
        let body = cx.debug_bounds("file-preview-text").unwrap().center();
        right_click(cx, body);
        choose(cx, "text-menu-select-all");
        cx.simulate_keystrokes("ctrl-c");
        assert_clipboard(cx, source);
        right_click(cx, body);
        choose(cx, "text-menu-copy");
        assert_clipboard(cx, source);
    }

    #[gpui::test]
    fn transcript_and_browser_links_support_right_click_and_drag_to_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session =
                crate::root::tests::session("links-1", "リンク確認", TurnStatus::Completed);
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: "参考 [公式](https://example.com/docs)".into(),
            });
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: "```sh\necho value\n```".into(),
            });
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(760.)));
        draw(cx);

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

        let link = cx.debug_bounds("transcript-link").unwrap().center();
        right_click(cx, link);
        cx.simulate_keystrokes("escape shift-f10");
        draw(cx);
        assert!(cx.debug_bounds("link-menu-open").is_some());
        assert!(cx.debug_bounds("link-menu-copy").is_some());
        choose(cx, "text-menu-select-all");
        right_click(cx, link);
        assert!(cx.debug_bounds("text-context-menu").is_some());
        assert!(cx.debug_bounds("text-menu-copy").is_some());
        assert!(cx.debug_bounds("text-menu-cite").is_some());
        assert!(cx.debug_bounds("link-menu-open").is_some());
        assert!(cx.debug_bounds("link-menu-copy").is_some());
        assert!(cx.debug_bounds("link-menu-copy-ref").is_none());
        assert!(cx.debug_bounds("text-menu-select-all").is_some());
        assert!(cx.debug_bounds("text-menu-copy-message").is_some());
        let insert_btn = cx.debug_bounds("link-menu-insert").unwrap().center();
        cx.simulate_click(insert_btn, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "https://example.com/docs");
            assert!(root.context_menu.is_none());
            assert_eq!(root.focus, Focus::Composer);
        });

        let code = cx.debug_bounds("transcript-code-text").unwrap().center();
        right_click(cx, code);
        cx.simulate_keystrokes("escape menu");
        draw(cx);
        choose(cx, "text-menu-copy-code");
        assert_clipboard(cx, "echo value\n");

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

        let link = cx.debug_bounds("browser-thread-url-0").unwrap().center();
        right_click(cx, link);
        assert!(cx.debug_bounds("text-context-menu").is_some());
        let copy_btn = cx.debug_bounds("link-menu-copy").unwrap().center();
        cx.simulate_click(copy_btn, gpui::Modifiers::default());
        draw(cx);
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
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
