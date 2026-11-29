use std::{rc::Rc, sync::Arc};

use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, rgb, ClickEvent, ClipboardItem, Context, Div, FontWeight, InteractiveElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled,
};
use hisyocode_core::agent::location::{unc_linux, Location};
use hisyocode_core::session::Session;
use pulldown_cmark::Alignment;

use crate::{
    prose::{BuildLinkDrag, ContextLink, OpenLink, Prose, RichText},
    root::{LinkItem, RootView, TranscriptMessage, TranscriptText},
    theme::{self, Theme},
    transcript_link::Target,
    transcript_markdown::{Block, Document, Item, Line},
};

pub(crate) struct MarkdownView<'a> {
    theme: Theme,
    find_query: Option<&'a str>,
    thread: hisyocode_core::threads::ThreadKey,
    entity: gpui::WeakEntity<RootView>,
    open: OpenLink,
    context: ContextLink,
    drag: BuildLinkDrag,
    mono: SharedString,
}

fn transcript_link_item(
    target: &Target,
    authored: &str,
    cwd: Option<&std::path::Path>,
    location: &Location,
) -> LinkItem {
    let label = target.label(authored);
    match target {
        Target::Web(url) => LinkItem::web(label, url.clone()),
        Target::File { path, line } => LinkItem::file(
            label,
            target.tooltip(),
            path.clone(),
            *line,
            cwd.map(std::path::Path::to_path_buf),
            location.clone(),
        ),
    }
}

impl<'a> MarkdownView<'a> {
    pub(crate) fn new(
        session: &Session,
        theme: Theme,
        find_query: Option<&'a str>,
        mono: SharedString,
        cx: &Context<RootView>,
    ) -> Self {
        let entity = cx.entity().downgrade();
        let open_entity = entity.clone();
        let ctx_entity = entity.clone();
        let cwd = session.cwd.clone();
        let location = session
            .location
            .clone()
            .or_else(|| {
                let (distro, _) = unc_linux(&cwd.as_ref()?.to_string_lossy())?;
                Some(Location::Wsl { distro })
            })
            .unwrap_or_default();
        let open_cwd = cwd.clone();
        let open_location = location.clone();
        let open = Rc::new(
            move |target: &Target, _: &mut gpui::Window, cx: &mut gpui::App| {
                let _ = open_entity.update(cx, |root, cx| {
                    root.last_error = match target {
                        Target::Web(url) => hisyocode_core::sys::open_url(url),
                        Target::File { path, line } => root.open_transcript_file(
                            path,
                            *line,
                            open_cwd.as_deref(),
                            &open_location,
                        ),
                    }
                    .err();
                    cx.notify();
                });
            },
        );
        let ctx_cwd = cwd.clone();
        let ctx_location = location.clone();
        let context = Rc::new(
            move |target: &Target,
                  authored: &str,
                  position,
                  _: &mut gpui::Window,
                  cx: &mut gpui::App| {
                let item = transcript_link_item(
                    target,
                    authored,
                    ctx_cwd.as_deref(),
                    &ctx_location,
                );
                let _ = ctx_entity.update(cx, |root, cx| {
                    root.open_link_menu(item, position);
                    cx.notify();
                });
            },
        );
        let drag = Rc::new(move |target: &Target, authored: &str| {
            transcript_link_item(target, authored, cwd.as_deref(), &location).drag()
        });
        Self {
            theme,
            find_query,
            thread: hisyocode_core::threads::ThreadKey::of(session),
            entity,
            open,
            context,
            drag,
            mono,
        }
    }

    pub(crate) fn render(&self, doc: &Document, key: (u32, usize), short: bool, cx: &mut Context<RootView>) -> Div {
        let selection = TranscriptText::new(
            TranscriptMessage::TurnItem(self.thread.clone(), key.0, key.1), doc.plain.clone(), cx,
        );
        let mut blocks = self.blocks(&doc.blocks, &selection, &mut 0);
        if short {
            blocks = blocks.w_auto();
        }
        div()
            .w_full()
            .min_w_0()
            .when(short, |row| row.w_auto())
            .child(
                div()
                    .id(SharedString::from(format!("markdown-{}-{}", key.0, key.1)))
                    .child(selection.wrap(blocks, cx)),
            )
    }

    fn blocks(&self, blocks: &[Block], selection: &TranscriptText, next: &mut usize) -> Div {
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(theme::SP_2)
            .children(blocks.iter().map(|block| self.block(block, selection, next)))
    }

    fn block(&self, block: &Block, selection: &TranscriptText, next: &mut usize) -> Div {
        let id = *next;
        *next += 1;
        let theme = self.theme;
        let content = match block {
            Block::Text { heading, lines } => div()
                .flex()
                .flex_col()
                .min_w_0()
                .when(*heading > 0, |block| {
                    block
                        .mt_1()
                        .font_weight(FontWeight::BOLD)
                        .text_size(match heading {
                            1 => theme::TEXT_XL,
                            2 => theme::TEXT_LG,
                            _ => theme::TEXT_BASE,
                        })
                })
                .children(
                    lines
                        .iter()
                        .enumerate()
                        .map(|(i, line)| self.line(i, line, selection)),
                ),
            Block::Quote(blocks) => div()
                .border_l_2()
                .border_color(rgb(theme.fg[2]))
                .pl_3()
                .text_color(rgb(theme.fg[1]))
                .child(self.blocks(blocks, selection, next)),
            Block::List(items) => self.list(items, selection, next),
            Block::Code {
                language,
                text,
                lines,
            } => self.code(id, language.as_deref(), text, lines, selection),
            Block::Math { text, range } => selection.span(range.clone())
                .atom(crate::session_list::display_math(text, theme)),
            Block::Table {
                align,
                rows,
                widths,
            } => self.table(align, rows, widths, selection),
            Block::Rule => div().my_2().h(px(1.)).bg(rgb(theme.line)),
        };
        div()
            .w_full()
            .min_w_0()
            .child(div().id(("md-block", id)).child(content))
    }

    fn line(&self, id: usize, line: &Arc<Line>, selection: &TranscriptText) -> gpui::Stateful<Div> {
        let theme = self.theme;
        div().id(("md-line", id)).debug_selector(|| "transcript-prose-line".into())
            .min_w_0().child(Prose::rich(
            RichText {
                line: line.clone(),
                span: selection.span(line.offset..line.offset + line.text.len()),
                open: self.open.clone(),
                context: self.context.clone(),
                drag: self.drag.clone(),
                mono: self.mono.clone(),
                theme,
            },
            crate::session_list::text_highlights(&line.text, theme, self.find_query),
        ))
    }

    fn list(&self, items: &[Item], selection: &TranscriptText, next: &mut usize) -> Div {
        let theme = self.theme;
        let digits = items
            .last()
            .map_or(1, |item| item.marker.len().saturating_sub(1).max(1));
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap_1()
            .children(items.iter().map(|item| {
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(9. * digits as f32 + 7.))
                            .text_right()
                            .text_color(rgb(match item.checked {
                                Some(true) => theme.accent,
                                Some(false) => theme.fg[2],
                                None => theme.fg[1],
                            }))
                            .child(item.checked.map_or_else(
                                || item.marker.clone(),
                                |checked| {
                                    if checked {
                                        "☑".into()
                                    } else {
                                        "☐".into()
                                    }
                                },
                            )),
                    )
                    .child(self.blocks(&item.blocks, selection, next).flex_1())
            }))
    }

    fn code(
        &self,
        id: usize,
        language: Option<&str>,
        text: &Arc<str>,
        lines: &[Arc<Line>],
        selection: &TranscriptText,
    ) -> Div {
        let theme = self.theme;
        let copied = text.clone();
        let entity = self.entity.clone();
        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(rgb(theme.line))
            .text_size(theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[2]))
            .child(language.unwrap_or("コード").to_owned())
            .child(
                div()
                    .id(("copy-code", id))
                    .px_2()
                    .rounded(theme::R_SM)
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0])))
                    .child("コピー")
                    .on_click(move |_: &ClickEvent, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copied.to_string()));
                        let _ = entity.update(cx, |root, cx| {
                            root.fill.note("コードをコピー");
                            cx.notify();
                        });
                    }),
            );
        let mut scroll = div()
            .id(("code-scroll", id))
            .debug_selector(|| "transcript-code".into())
            .flex()
            .w_full()
            .min_w_0()
            .overflow_x_scroll();
        scroll.style().restrict_scroll_to_axis = Some(true);
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .border_1()
            .border_color(rgb(theme.line))
            .rounded(theme::R_MD)
            .bg(rgb(theme.log))
            .child(toolbar)
            .child(
                scroll.child(
                    div()
                        .id("code-text")
                        .debug_selector(|| "transcript-code-text".into())
                        .flex()
                        .flex_col()
                        .flex_shrink_0()
                        .min_w(gpui::relative(1.))
                        .px_3()
                        .py_2()
                        .font_family(self.mono.clone())
                        .text_size(theme::TEXT_XS)
                        .whitespace_nowrap()
                        .children(
                            lines
                                .iter()
                                .enumerate()
                                .map(|(i, line)| self.line(i, line, selection)),
                        ),
                ),
            )
    }

    fn table(
        &self,
        align: &[Alignment],
        rows: &[Vec<Arc<Line>>],
        widths: &[f32],
        selection: &TranscriptText,
    ) -> Div {
        let theme = self.theme;
        let mut scroll = div()
            .id("table-scroll")
            .debug_selector(|| "transcript-table".into())
            .flex()
            .w_full()
            .min_w_0()
            .overflow_x_scroll();
        scroll.style().restrict_scroll_to_axis = Some(true);
        div().w_full().min_w_0().child(
            scroll.child(
                div()
                    .id("table-grid")
                    .debug_selector(|| "transcript-table-grid".into())
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .rounded(theme::R_MD)
                    .overflow_hidden()
                    .border_1()
                    .border_color(rgb(theme.line))
                    .children(rows.iter().enumerate().map(|(i, row)| {
                        div()
                            .flex()
                            .when(i == 0, |header| {
                                header.bg(rgb(theme.bg[2])).font_weight(FontWeight::BOLD)
                            })
                            .when(i > 0, |row| row.border_t_1().border_color(rgb(theme.line)))
                            .children(row.iter().zip(align.iter().zip(widths)).enumerate().map(
                                |(j, (cell, (alignment, width)))| {
                                    div()
                                        .flex()
                                        .items_center()
                                        .w(px(*width))
                                        .flex_shrink_0()
                                        .px_3()
                                        .py_1()
                                        .when(j > 0, |cell| {
                                            cell.border_l_1().border_color(rgb(theme.line))
                                        })
                                        .when(*alignment == Alignment::Right, |cell| {
                                            cell.justify_end()
                                        })
                                        .when(*alignment == Alignment::Center, |cell| {
                                            cell.justify_center()
                                        })
                                        .child(self.line(i * align.len() + j, cell, selection))
                                },
                            ))
                    })),
            ),
        )
    }
}
