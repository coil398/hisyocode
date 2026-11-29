use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    div, img, list, px, rgb, uniform_list, AnyElement, ClickEvent, Context, HighlightStyle,
    ListAlignment, ListHorizontalSizingBehavior, ListOffset, ListState, MouseButton, ObjectFit,
    ScrollHandle, ScrollStrategy, SharedString, UniformListScrollHandle,
};
use hisyocode_core::file_view::{self, Kind};
use hisyocode_core::threads::ThreadKey;

use crate::theme;
use crate::ui::{self, ButtonVariant, Icon};

use super::{RootView, SelectableText, TextRegion, Theme};

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum FileTabScope {
    Thread(ThreadKey),
    Draft(String),
    Plugin(String),
    Unselected,
}

#[derive(Default)]
pub(super) struct FileTabs {
    files: Vec<Rc<FilePreview>>,
    active: Option<usize>,
    scroll: ScrollHandle,
}

impl FileTabs {
    pub(super) fn remeasure_prose(&self, scale_change: f32) {
        for preview in &self.files {
            crate::theme::remeasure_text_rows(&preview.lines.prose, scale_change);
        }
    }

    fn select(&mut self, active: Option<usize>) {
        self.active = active;
        if let Some(index) = active {
            self.scroll.scroll_to_item(index);
        }
    }

    fn close(&mut self, index: usize) {
        self.files.remove(index);
        self.select(match self.active {
            Some(active) if active == index => {
                self.files.len().checked_sub(1).map(|last| index.min(last))
            }
            Some(active) if active > index => Some(active - 1),
            active => active,
        });
    }
}

struct FilePreview {
    file: file_view::TextFile,
    text: Arc<str>,
    lines: PreviewLines,
}

struct PreviewLines {
    ranges: Vec<Range<usize>>,
    widest: usize,
    prose: ListState,
    fenced: Vec<bool>,
    code_scroll: UniformListScrollHandle,
    target: Option<usize>,
}

impl Default for PreviewLines {
    fn default() -> Self {
        Self {
            ranges: Vec::new(),
            widest: 0,
            prose: ListState::new(0, ListAlignment::Top, px(200.)),
            fenced: Vec::new(),
            code_scroll: UniformListScrollHandle::default(),
            target: None,
        }
    }
}

impl PreviewLines {
    fn set_text(&mut self, text: &str, markdown: bool) {
        self.ranges.clear();
        self.fenced.clear();
        let mut fence = None;
        self.widest = 0;
        let mut start = 0;
        let mut max_width = 0;
        for line in text.split('\n') {
            let marker = markdown.then(|| {
                let line = line.trim_start();
                let ch = line.chars().next().filter(|ch| matches!(ch, '`' | '~'))?;
                let count = line.chars().take_while(|c| *c == ch).count();
                (count >= 3).then(|| (ch, count, line[count..].trim().is_empty()))
            }).flatten();
            self.fenced.push(fence.is_some() || marker.is_some());
            match (fence, marker) {
                (None, Some((ch, count, _))) => fence = Some((ch, count)),
                (Some((open, min)), Some((ch, count, true))) if ch == open && count >= min => fence = None,
                _ => {}
            }
            let end = start + line.trim_end_matches('\r').len();
            let width: usize = line
                .chars()
                .map(|ch| {
                    if ch == '\t' {
                        4
                    } else if ch.is_ascii() {
                        1
                    } else {
                        2
                    }
                })
                .sum();
            if width > max_width {
                self.widest = self.ranges.len();
                max_width = width;
            }
            self.ranges.push(start..end);
            start += line.len() + 1;
        }
        self.prose.reset(self.ranges.len());
    }
}

impl RootView {
    fn file_tab_scope(&self) -> FileTabScope {
        if self.new_thread.open {
            FileTabScope::Draft(self.new_thread.cwd.clone())
        } else if let Some(key) = self.displayed_key() {
            FileTabScope::Thread(key)
        } else if let Some(id) = self.plugins.selected.as_ref() {
            FileTabScope::Plugin(id.clone())
        } else {
            FileTabScope::Unselected
        }
    }

    fn active_file_preview(&self) -> Option<&Rc<FilePreview>> {
        let tabs = self.file_tabs.get(&self.file_tab_scope())?;
        tabs.active.map(|index| &tabs.files[index])
    }

    /// 選択中のファイル。会話タブを表示している間は空。
    pub fn file_view(&self) -> Option<&file_view::TextFile> {
        self.active_file_preview().map(|preview| &preview.file)
    }

    pub(crate) fn load_file_view(&mut self, path: &Path) -> Result<(), String> {
        self.load_file_view_at(path, None)
    }

    pub(crate) fn open_transcript_file(
        &mut self,
        path: &str,
        line: Option<usize>,
        cwd: Option<&Path>,
        location: &super::Location,
    ) -> Result<(), String> {
        if self.remote_selected.is_some() {
            return Err("つないだ PC のファイルは開けない".into());
        }
        let path = crate::transcript_link::resolve_file(
            path, cwd, location, hisyocode_core::agent::location::HostOs::current(),
            Some(&hisyocode_core::sys::home_dir()), std::env::var("WSL_DISTRO_NAME").ok().as_deref(),
        )?;
        let path = path.canonicalize().map_err(|_| "ファイルがない".to_owned())?;
        self.load_file_view_at(&path, line)
    }

    fn load_file_view_at(&mut self, path: &Path, line: Option<usize>) -> Result<(), String> {
        let path = std::path::absolute(path).map_err(|err| err.to_string())?;
        let scope = self.file_tab_scope();
        let existing = self.file_tabs.get(&scope)
            .and_then(|tabs| tabs.files.iter().position(|preview| preview.file.path == path));
        let mut file = file_view::load(&path)?;
        if file.kind == Kind::Pdf {
            file.text = file_view::open_external(&path)?;
        }
        let mut lines = PreviewLines::default();
        lines.set_text(&file.text, markdown_path(&path));
        lines.target = line.map(|line| line.saturating_sub(1).min(lines.ranges.len() - 1));
        if let Some(index) = lines.target {
            if is_prose(&file) {
                lines.prose.scroll_to(ListOffset { item_ix: index, offset_in_item: px(0.) });
            } else {
                lines.code_scroll.scroll_to_item_strict(index, ScrollStrategy::Center);
            }
        }
        let tabs = self.file_tabs.entry(scope).or_default();
        let preview = Rc::new(FilePreview { text: file.text.as_str().into(), file, lines });
        let index = existing.unwrap_or(tabs.files.len());
        if existing.is_some() {
            tabs.files[index] = preview;
        } else {
            tabs.files.push(preview);
        }
        tabs.select(Some(index));
        self.clear_readonly_selection();
        self.context_menu = None;
        Ok(())
    }

    pub(super) fn show_conversation(&mut self) {
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            tabs.select(None);
        }
        self.clear_readonly_selection();
        self.context_menu = None;
        self.focus_composer();
    }

    pub(super) fn close_active_file_tab(&mut self) {
        if let Some(index) = self.file_tabs.get(&self.file_tab_scope()).and_then(|tabs| tabs.active) {
            self.close_file_tab(index);
        }
    }

    fn close_file_tab(&mut self, index: usize) {
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            let closing_active = tabs.active == Some(index);
            tabs.close(index);
            if closing_active {
                self.clear_readonly_selection();
                self.context_menu = None;
                self.focus_composer();
            }
        }
    }

    pub(super) fn cycle_file_tabs(&mut self, backwards: bool) {
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            let current = tabs.active.map_or(0, |index| index + 1);
            let count = tabs.files.len() + 1;
            let next = (current + if backwards { count - 1 } else { 1 }) % count;
            tabs.select(next.checked_sub(1));
            self.clear_readonly_selection();
            self.context_menu = None;
            self.focus_composer();
        }
    }

    pub(super) fn render_file_tabs(&self, title: Option<&str>, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let tabs = self.file_tabs.get(&self.file_tab_scope());
        let active = tabs.and_then(|tabs| tabs.active);
        div()
            .id("main-pane-tabs")
            .flex().items_center().flex_shrink_0().w_full().min_w_0().gap_1().px_2().py_1()
            .border_b_1().border_color(rgb(theme.line))
            .child(
                ui::button_shell("conversation-tab", ButtonVariant::Ghost, active.is_none(), true, theme)
                    .debug_selector(|| "conversation-tab".into())
                    .h(theme::CONTROL_SM_H).px_2().text_size(theme::TEXT_XS).flex_shrink_0()
                    .max_w(gpui::relative(0.5))
                    .child(ui::icon(Icon::MessageSquare, px(14.), theme.fg[1]))
                    .child("会話")
                    .when_some(title, |tab, title| {
                        tab.tooltip(theme::tooltip(title.to_owned()))
                            .child(theme::single_line(title.to_owned()).text_color(rgb(theme.fg[2])))
                    })
                    .on_click(cx.listener(|root, _, window, cx| {
                        root.show_conversation();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
            )
            .when_some(tabs, |strip, tabs| {
                strip.child(
                    div().id("open-file-tabs").flex().flex_1().min_w_0().gap_1().overflow_x_scroll()
                        .track_scroll(&tabs.scroll)
                        .children(tabs.files.iter().enumerate().map(|(index, preview)| {
                            let path = &preview.file.path;
                            let group: SharedString = format!("file-tab-{index}").into();
                            ui::button_shell(("file-tab", index), ButtonVariant::Ghost, active == Some(index), true, theme)
                                .debug_selector({
                                    let group = group.clone();
                                    move || group.to_string()
                                })
                                .group(group.clone())
                                .h(theme::CONTROL_SM_H).min_w_0().max_w(px(180.)).px_2()
                                .text_size(theme::TEXT_XS).flex_shrink_0()
                                .tooltip(theme::tooltip(path.display().to_string()))
                                .on_click(cx.listener(move |root, _, window, cx| {
                                    let scope = root.file_tab_scope();
                                    if let Some(tabs) = root.file_tabs.get_mut(&scope) {
                                        tabs.select(Some(index));
                                    }
                                    root.clear_readonly_selection();
                                    root.context_menu = None;
                                    root.focus_composer();
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }))
                                .on_mouse_up(MouseButton::Middle, cx.listener(move |root, _, window, cx| {
                                    root.close_file_tab(index);
                                    cx.stop_propagation();
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }))
                                .child(ui::icon(Icon::File, px(14.), theme.fg[1]))
                                .child(theme::single_line(file_name(path)))
                                .child(ui::icon_close_button(("file-tab-close", index), theme)
                                    .size(px(20.))
                                    .invisible().group_hover(group, |style| style.visible())
                                    .debug_selector(move || format!("file-tab-close-{index}"))
                                    .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                        root.close_file_tab(index);
                                        cx.stop_propagation();
                                        root.ensure_focus(cx).focus(window);
                                        cx.notify();
                                    })))
                        })),
                )
            })
    }

    pub(super) fn render_file_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(preview) = self.active_file_preview() else {
            return div().into_any_element();
        };
        let FilePreview { file, text, lines } = preview.as_ref();
        let theme = Theme::current();
        let path = file.path.display().to_string();
        let name = file_name(&file.path);
        let file_id: Arc<Path> = file.path.as_path().into();
        let path_selection = SelectableText::new(TextRegion::FileName(file_id.clone()), path.as_str().into(), None, cx);
        let preview_name = path_selection.span(0..path.len()).atom(theme::single_line(
            lines.target.map_or_else(|| name.clone(), |index| format!("{name}:{}", index + 1)),
        )).id("file-preview-name").tooltip(theme::tooltip(path)).flex_1().min_w_0();
        let preview_name = path_selection.with_context_menu(preview_name, None);
        let selection = SelectableText::new(TextRegion::File(file_id), text.clone(), None, cx);
        let content = match file.kind {
            Kind::Image => img(file.path.clone())
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            Kind::Pdf => div().p_4().child(file.text.clone()).into_any_element(),
            Kind::Html | Kind::Text if is_prose(file) => {
                let digits = lines.ranges.len().to_string().len();
                let preview = preview.clone();
                let selection = selection.clone();
                list(lines.prose.clone(), move |index, _, _| {
                    let Some(range) = preview.lines.ranges.get(index) else {
                        return div().into_any_element();
                    };
                    let lines = &preview.lines;
                    let line = &preview.text[range.clone()];
                    let span = selection.span(range.clone());
                    div().flex().items_start().w_full().min_w_0().gap_3().pr_3()
                        .when(lines.target == Some(index), |row| row
                            .debug_selector(|| "file-preview-target".into()).bg(Theme::tint(theme.accent)))
                        .child(div().text_right().text_color(rgb(theme.fg[2]))
                            .w(crate::theme::text_units((digits as f32 + 1.5) * 8.)).flex_shrink_0()
                            .child((index + 1).to_string()))
                        .child(if lines.fenced[index] {
                            div().id(("file-preview-code", index)).flex_1().min_w_0().overflow_x_scroll()
                                .font_family(crate::theme::font_mono()).whitespace_nowrap()
                                .child(span.file_line(line, line.replace('\t', "    "), Vec::new())).into_any_element()
                        } else {
                            div().flex_1().min_w_0().child(crate::prose::Prose::new(line, Vec::new()).selectable(span)).into_any_element()
                        })
                        .into_any_element()
                })
                .text_size(crate::theme::TEXT_XS).flex_1().w_full().min_h_0().into_any_element()
            }
            Kind::Text | Kind::Html => {
                let digits = lines.ranges.len().to_string().len();
                let syntax = if file.kind == Kind::Text {
                    Syntax::for_path(&file.path)
                } else {
                    None
                };
                let preview = preview.clone();
                let selection = selection.clone();
                uniform_list(
                    std::sync::Arc::<Path>::from(file.path.as_path()),
                    lines.ranges.len(),
                    move |range, _, _| {
                        let lines = &preview.lines;
                        range
                            .filter_map(|index| {
                                let range = lines.ranges.get(index)?.clone();
                                let line = preview.text.get(range.clone())?;
                                let display = line.replace('\t', "    ");
                                let highlight = syntax.map_or_else(Vec::new, |syntax| {
                                    syntax.highlights(&display, theme)
                                });
                                Some(
                                    div()
                                        .flex()
                                        .flex_shrink_0()
                                        .gap_3()
                                        .pr_3()
                                        .h(crate::theme::text_units(19.))
                                        .when(lines.target == Some(index), |row| row
                                            .debug_selector(|| "file-preview-target".into()).bg(Theme::tint(theme.accent)))
                                        .child(
                                            div()
                                                .text_right()
                                                .text_color(rgb(theme.fg[2]))
                                                .w(crate::theme::text_units((digits as f32 + 1.5) * 8.))
                                                .flex_shrink_0()
                                                .child((index + 1).to_string()),
                                        )
                                        .child(selection.span(range).file_line(line, display, highlight)),
                                )
                            })
                            .collect()
                    },
                )
                .track_scroll(lines.code_scroll.clone())
                .with_width_from_item(Some(lines.widest))
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .font_family(crate::theme::font_mono())
                .text_size(crate::theme::TEXT_XS)
                .flex_1()
                .w_full()
                .min_h_0()
                .into_any_element()
            }
        };
        let content = if matches!(file.kind, Kind::Text | Kind::Html) {
            let body = selection.wrap(div().debug_selector(|| "file-preview-text".into())
                .flex().flex_1().w_full().min_h_0().child(content), cx);
            selection.with_context_menu(body, None).into_any_element()
        } else {
            content
        };
        div()
            .id("file-view")
            .debug_selector(|| "file-view".into())
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(theme.log))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(36.))
                    .flex_shrink_0()
                    .bg(rgb(theme.card))
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(preview_name)
                    .child(super::command_button(cx, "composer.citePreview", "プレビュー注釈を入れる", theme))
                    .child(super::command_button(cx, "file.openEditor", "エディタで開く", theme))
            )
            .child(content)
            .into_any_element()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn markdown_path(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| ["md", "markdown"].iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

fn is_prose(file: &file_view::TextFile) -> bool {
    file.kind == Kind::Html || markdown_path(&file.path)
        || file.path.extension().and_then(|ext| ext.to_str())
            .is_some_and(|ext| ["txt", "rst", "adoc"].iter().any(|known| ext.eq_ignore_ascii_case(known)))
        || file.path.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| ["README", "CHANGELOG", "LICENSE", "COPYING", "NEWS"].iter()
                .any(|known| name.eq_ignore_ascii_case(known)))
}

#[derive(Clone, Copy)]
pub(super) struct Syntax {
    comment: &'static str,
    single_quoted: bool,
    keywords: &'static [&'static str],
}

impl Syntax {
    pub(super) fn for_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        let (comment, single_quoted, keywords): (_, _, &[&str]) = match extension.as_str() {
            "rs" => (
                "//",
                false,
                &[
                    "as", "async", "await", "break", "const", "continue", "else", "enum", "false",
                    "fn", "for", "if", "impl", "in", "let", "match", "mod", "move", "mut", "pub",
                    "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
                    "unsafe", "use", "where", "while",
                ],
            ),
            "js" | "jsx" | "ts" | "tsx" | "go" | "c" | "cpp" | "h" => (
                "//",
                true,
                &[
                    "async", "await", "break", "case", "class", "const", "else", "export", "false",
                    "for", "func", "function", "if", "import", "let", "new", "null", "return",
                    "struct", "switch", "true", "type", "var", "while",
                ],
            ),
            "py" | "sh" | "bash" => (
                "#",
                true,
                &[
                    "as", "async", "await", "break", "class", "def", "do", "done", "else", "elif",
                    "except", "False", "fi", "for", "from", "if", "import", "in", "None", "pass",
                    "return", "then", "True", "try", "while", "with", "yield",
                ],
            ),
            "toml" | "yml" | "yaml" => ("#", true, &["false", "null", "true"]),
            "json" => ("", false, &["false", "null", "true"]),
            _ => return None,
        };
        Some(Self {
            comment,
            single_quoted,
            keywords,
        })
    }

    pub(super) fn highlights(self, line: &str, theme: Theme) -> Vec<(Range<usize>, HighlightStyle)> {
        let mut chars = line.char_indices().peekable();
        let mut spans = Vec::new();
        while let Some((start, ch)) = chars.next() {
            let color = if !self.comment.is_empty() && line[start..].starts_with(self.comment) {
                spans.push((
                    start..line.len(),
                    HighlightStyle {
                        color: Some(rgb(theme.fg[2]).into()),
                        ..Default::default()
                    },
                ));
                break;
            } else if ch == '"' || (ch == '\'' && self.single_quoted) {
                while let Some((_, next)) = chars.next() {
                    if next == '\\' {
                        chars.next();
                    } else if next == ch {
                        break;
                    }
                }
                theme.success
            } else if ch.is_alphanumeric() || ch == '_' {
                while chars
                    .peek()
                    .is_some_and(|(_, ch)| ch.is_alphanumeric() || *ch == '_')
                {
                    chars.next();
                }
                let end = chars.peek().map_or(line.len(), |(end, _)| *end);
                if self.keywords.contains(&&line[start..end]) {
                    theme.accent
                } else if ch.is_ascii_digit() {
                    theme.warn
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let end = chars.peek().map_or(line.len(), |(end, _)| *end);
            spans.push((
                start..end,
                HighlightStyle {
                    color: Some(rgb(color).into()),
                    ..Default::default()
                },
            ));
        }
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn file_tabs_switch_and_close_without_losing_the_conversation(cx: &mut gpui::TestAppContext) {
        use super::super::right_panel::PanelTab;
        use super::super::tests::{session, temp_home};
        use hisyocode_core::{session::TurnStatus, threads::ThreadKey};

        let dir = temp_home("file-tabs");
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("one.txt");
        let second = dir.join("two.rs");
        std::fs::write(&first, "first file").unwrap();
        std::fs::write(&second, "fn second() {}").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut first_thread = session("file-tabs-one", "最初の会話", TurnStatus::Completed);
            first_thread.cwd = Some(dir.clone());
            let second_thread = session("file-tabs-two", "別の会話", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![first_thread, second_thread]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Files);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let position = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(position, gpui::Modifiers::default());
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        let active = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |root, _| root.file_view().map(|file| file.path.clone()))
        };
        let open_tabs = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |root, _| {
                root.file_tabs.get(&root.file_tab_scope()).map_or(0, |tabs| tabs.files.len())
            })
        };

        let initial_detail = cx.debug_bounds("detail").unwrap();
        assert!(cx.debug_bounds("conversation-tab").is_some());
        assert_eq!(open_tabs(cx), 0);
        click(cx, "project-file-0");
        assert_eq!(active(cx).as_ref(), Some(&first));
        assert!(cx.debug_bounds("file-tab-0").is_some());
        assert!(cx.debug_bounds("file-view").is_some());
        assert!(cx.debug_bounds("composer.citePreview").is_some());
        assert!(cx.debug_bounds("file.openEditor").is_some());
        assert_eq!(open_tabs(cx), 1);

        cx.simulate_resize(gpui::size(px(1300.), px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "conversation-tab");
        assert!(active(cx).is_none());
        let restored_detail = cx.debug_bounds("detail").unwrap();
        assert!(restored_detail.size.width > initial_detail.size.width);
        assert!(cx.debug_bounds("composer").is_some());
        assert!(cx.debug_bounds("file-tab-0").is_some());
        click(cx, "file-tab-0");
        assert_eq!(active(cx).as_ref(), Some(&first));

        cx.simulate_keystrokes("escape");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(active(cx).is_none());
        assert_eq!(open_tabs(cx), 1);

        cx.simulate_keystrokes("ctrl-tab");
        assert_eq!(active(cx).as_ref(), Some(&first));
        cx.simulate_keystrokes("ctrl-w");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(active(cx).is_none());
        assert_eq!(open_tabs(cx), 0);

        click(cx, "project-file-0");
        click(cx, "project-file-1");
        click(cx, "project-file-1");
        assert_eq!(active(cx).as_ref(), Some(&second));
        assert!(cx.debug_bounds("file-tab-1").is_some());
        assert_eq!(open_tabs(cx), 2);
        cx.simulate_keystrokes("escape");
        assert!(active(cx).is_none());
        cx.simulate_keystrokes("ctrl-shift-tab");
        assert_eq!(active(cx).as_ref(), Some(&second));

        for index in [1, 0] {
            view.update(cx, |root, cx| {
                root.select_key(&ThreadKey::of(&root.list.sessions[index]));
                cx.notify();
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            if index == 1 {
                assert!(active(cx).is_none());
                assert_eq!(open_tabs(cx), 0);
            }
        }
        assert_eq!(active(cx).as_ref(), Some(&second));
        assert!(cx.debug_bounds("file-tab-1").is_some());

        let position = cx.debug_bounds("file-tab-0").unwrap().center();
        cx.simulate_mouse_down(position, MouseButton::Middle, gpui::Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Middle, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(active(cx).as_ref(), Some(&second));
        assert_eq!(open_tabs(cx), 1);

        let position = cx.debug_bounds("file-tab-0").unwrap().center();
        cx.simulate_event(gpui::MouseMoveEvent { position, ..Default::default() });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "file-tab-close-0");
        assert!(active(cx).is_none());
        assert_eq!(open_tabs(cx), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn japanese_markdown_lines_wrap_outside_code_fences() {
        let text = "日本語の文章
````text
日本語のコード
```
まだコード
````
続きの文章";
        let mut lines = PreviewLines::default();
        lines.set_text(text, true);
        assert_eq!(lines.fenced, [false, true, true, true, true, true, false]);
        assert_eq!(&text[lines.ranges[0].clone()], "日本語の文章");
        assert_eq!(&text[lines.ranges[6].clone()], "続きの文章");
    }
}
