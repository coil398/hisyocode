use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    div, img, list, px, rgb, uniform_list, AnyElement, ClickEvent, Context, HighlightStyle,
    ListAlignment, ListHorizontalSizingBehavior, ListOffset, ListState, ObjectFit,
    ScrollStrategy, UniformListScrollHandle,
};
use hisyocode_core::file_view::{self, Kind};

use super::{RootView, SelectableText, TextRegion, Theme};

pub(super) struct PreviewLines {
    text: Arc<str>,
    ranges: Vec<Range<usize>>,
    widest: usize,
    prose: ListState,
    fenced: Vec<bool>,
    revision: u64,
    code_scroll: UniformListScrollHandle,
    target: Option<usize>,
}

impl Default for PreviewLines {
    fn default() -> Self {
        Self {
            text: Arc::default(),
            ranges: Vec::new(),
            widest: 0,
            prose: ListState::new(0, ListAlignment::Top, px(200.)),
            fenced: Vec::new(),
            revision: 0,
            code_scroll: UniformListScrollHandle::default(),
            target: None,
        }
    }
}

impl PreviewLines {
    pub(super) fn remeasure_prose(&self, scale_change: f32) {
        crate::theme::remeasure_text_rows(&self.prose, scale_change);
    }

    fn set_text(&mut self, text: &str, markdown: bool) {
        self.text = text.into();
        self.revision += 1;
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
        self.load_file_view_at(&path, line)
    }

    fn load_file_view_at(&mut self, path: &Path, line: Option<usize>) -> Result<(), String> {
        let mut file = file_view::load(path)?;
        if file.kind == Kind::Pdf {
            file.text = file_view::open_external(path)?;
        }
        self.file_lines.set_text(&file.text, markdown_path(path));
        self.file_lines.code_scroll = UniformListScrollHandle::default();
        self.file_lines.target = line.map(|line| line.saturating_sub(1).min(self.file_lines.ranges.len() - 1));
        if let Some(index) = self.file_lines.target {
            if is_prose(&file) {
                self.file_lines.prose.scroll_to(ListOffset { item_ix: index, offset_in_item: px(0.) });
            } else {
                self.file_lines.code_scroll.scroll_to_item_strict(index, ScrollStrategy::Center);
            }
        }
        self.file_view = Some(file);
        self.clear_readonly_selection();
        self.context_menu = None;
        self.project_files.opened_project = None;
        Ok(())
    }

    pub(super) fn close_file_view(&mut self) {
        self.file_view = None;
        self.file_lines.text = Arc::default();
        self.file_lines.ranges.clear();
        self.clear_readonly_selection();
        self.context_menu = None;
        self.project_files.opened_project = None;
    }

    pub(super) fn render_file_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let focus = self.readonly_focus(cx);
        let Some(file) = &self.file_view else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let path = file.path.display().to_string();
        let name = file
            .path
            .file_name()
            .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
        let path_selection = SelectableText::new(TextRegion::FileName(self.file_lines.revision), path.as_str().into(), None, cx);
        let preview_name = path_selection.span(0..path.len()).atom(
            crate::theme::single_line(self.file_lines.target.map_or_else(
                || name.clone(), |index| format!("{name}:{}", index + 1),
            )),
        ).id("file-preview-name").tooltip(crate::theme::tooltip(path)).flex_1().min_w_0();
        let preview_name = path_selection.with_context_menu(preview_name, None);
        let selection = SelectableText::new(TextRegion::File(self.file_lines.revision), self.file_lines.text.clone(), None, cx);
        let content = match file.kind {
            Kind::Image => img(file.path.clone())
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            Kind::Pdf => div().p_4().child(file.text.clone()).into_any_element(),
            Kind::Html | Kind::Text if is_prose(file) => {
                let digits = self.file_lines.ranges.len().to_string().len();
                let text = selection.clone();
                list(self.file_lines.prose.clone(), cx.processor(move |root, index: usize, _, _| {
                    let Some((range, line)) = root.file_lines.ranges.get(index)
                        .and_then(|range| Some((range, root.file_lines.text.get(range.clone())?))) else {
                        return div().into_any_element();
                    };
                    let span = text.span(range.clone());
                    div().flex().items_start().w_full().min_w_0().gap_3().pr_3()
                        .when(root.file_lines.target == Some(index), |row| row
                            .debug_selector(|| "file-preview-target".into()).bg(Theme::tint(theme.accent)))
                        .child(div().text_right().text_color(rgb(theme.fg[2]))
                            .w(crate::theme::text_units((digits as f32 + 1.5) * 8.)).flex_shrink_0()
                            .child((index + 1).to_string()))
                        .child(if root.file_lines.fenced[index] {
                            div().id(("file-preview-code", index)).flex_1().min_w_0().overflow_x_scroll()
                                .font_family(crate::theme::font_mono()).whitespace_nowrap()
                                .child(span.file_line(line, line.replace('\t', "    "), Vec::new())).into_any_element()
                        } else {
                            div().flex_1().min_w_0().child(crate::prose::Prose::new(line, Vec::new()).selectable(span)).into_any_element()
                        })
                        .into_any_element()
                }))
                .text_size(crate::theme::TEXT_XS).flex_1().w_full().min_h_0().into_any_element()
            }
            Kind::Text | Kind::Html => {
                let digits = self.file_lines.ranges.len().to_string().len();
                let syntax = if file.kind == Kind::Text {
                    Syntax::for_path(&file.path)
                } else {
                    None
                };
                let text = selection.clone();
                uniform_list(
                    ("file-preview-lines", self.file_lines.revision),
                    self.file_lines.ranges.len(),
                    cx.processor(move |this, indices: Range<usize>, _, _| {
                        indices
                            .filter_map(|index| {
                                let range = this.file_lines.ranges.get(index)?.clone();
                                let line = this.file_lines.text.get(range.clone())?;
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
                                        .when(this.file_lines.target == Some(index), |row| row
                                            .debug_selector(|| "file-preview-target".into()).bg(Theme::tint(theme.accent)))
                                        .child(
                                            div()
                                                .text_right()
                                                .text_color(rgb(theme.fg[2]))
                                                .w(crate::theme::text_units((digits as f32 + 1.5) * 8.))
                                                .flex_shrink_0()
                                                .child((index + 1).to_string()),
                                        )
                                        .child(text.span(range).file_line(line, display, highlight)),
                                )
                            })
                            .collect()
                    }),
                )
                .track_scroll(self.file_lines.code_scroll.clone())
                .with_width_from_item(Some(self.file_lines.widest))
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
            .track_focus(&focus)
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
                    .child(
                        super::toolbar_button("file-view-close", "×", "ファイルを閉じる", theme)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let _ = this.dispatch("file.close");
                                this.ensure_focus(cx).focus(window);
                                cx.notify();
                            })),
                    ),
            )
            .child(content)
            .into_any_element()
    }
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
