use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui::prelude::FluentBuilder;
use gpui::{
    canvas, div, point, px, rgb, size, App, Bounds, ClickEvent, Context, DispatchPhase,
    Div, FontWeight, HitboxBehavior, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, RenderOnce,
    ScrollHandle, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
};
use hisyocode_core::agent::location::{unc_linux, Location};
use hisyocode_core::conversation_image::ConversationImage;
use hisyocode_core::session::Session;
use pulldown_cmark::Alignment;

use crate::{
    prose::{OpenLink, Prose, RichText},
    root::{LinkItem, RootView, SelectableText, TextRegion},
    theme::{self, Theme},
    transcript_link::Target,
    transcript_markdown::{Block, Document, Item, Line},
};

fn image_group((turn, item): (u32, usize), block: usize) -> String {
    format!("markdown-{turn}-{item}-{block}")
}

/// Visit a message's images under the group IDs that `MarkdownView` draws them with.
pub(crate) fn image_groups(
    blocks: &[Block], message: (u32, usize), next: &mut usize, visit: &mut impl FnMut(&str, &[ConversationImage]),
) {
    for block in blocks {
        let id = *next;
        *next += 1;
        match block {
            Block::Quote(blocks) => image_groups(blocks, message, next, visit),
            Block::List(items) => items.iter().for_each(|item| image_groups(&item.blocks, message, next, visit)),
            Block::Images(images) => visit(&image_group(message, id), images),
            _ => {}
        }
    }
}

pub(crate) struct MarkdownView<'a> {
    theme: Theme,
    find_query: Option<&'a str>,
    thread: hisyocode_core::threads::ThreadKey,
    entity: gpui::WeakEntity<RootView>,
    open: OpenLink,
    cwd: Option<std::path::PathBuf>,
    location: Location,
    mono: SharedString,
    image_context: Arc<hisyocode_core::conversation_image::ImageContext>,
    local: bool,
    copied: Option<(TextRegion, usize)>,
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
        local: bool,
        copied: Option<(TextRegion, usize)>,
        cx: &Context<RootView>,
    ) -> Self {
        let entity = cx.entity().downgrade();
        let open_entity = entity.clone();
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
                        Target::Web(url) => {
                            if root.open_pull_link(url, cx) {
                                Ok(())
                            } else {
                                hisyocode_core::sys::open_url(url)
                            }
                        }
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
        Self {
            theme,
            find_query,
            thread: hisyocode_core::threads::ThreadKey::of(session),
            entity,
            open,
            cwd,
            location,
            mono,
            image_context: Arc::new(session.into()),
            local,
            copied,
        }
    }

    pub(crate) fn for_document(theme: Theme, cx: &Context<RootView>) -> Self {
        Self {
            theme,
            find_query: None,
            thread: hisyocode_core::threads::ThreadKey(String::new()),
            entity: cx.entity().downgrade(),
            open: Rc::new(|target, _, _| {
                if let Target::Web(url) = target {
                    let _ = hisyocode_core::sys::open_url(url);
                }
            }),
            cwd: None,
            location: Location::default(),
            mono: theme::font_mono().into(),
            image_context: Arc::new(hisyocode_core::conversation_image::ImageContext {
                cwd: None,
                location: Location::default(),
            }),
            local: false,
            copied: None,
        }
    }

    pub(crate) fn selection(
        &self, key: (u32, usize), text: Arc<str>, markdown: Arc<str>, cx: &Context<RootView>,
    ) -> SelectableText {
        SelectableText::new(TextRegion::Message(self.thread.clone(), key.0, key.1), text, Some(markdown), cx)
    }

    pub(crate) fn render(
        &self, doc: &Document, key: (u32, usize), short: bool, selection: &SelectableText, cx: &mut Context<RootView>,
    ) -> Div {
        let mut blocks = self.blocks(&doc.blocks, selection, &mut 0);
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

    pub(crate) fn images(&self, images: &[ConversationImage], id: &str) -> Div {
        if self.local {
            crate::transcript_image::Gallery::new(images, self.image_context.clone(), self.thread.clone(), id)
                .thumbnails(self.entity.clone(), self.theme, id)
        } else {
            div().flex().flex_col().children(images.iter().map(|image| div()
                .text_color(rgb(self.theme.fg[1])).child(image.label.clone())))
        }
    }

    fn blocks(&self, blocks: &[Block], selection: &SelectableText, next: &mut usize) -> Div {
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(theme::SP_3)
            .children(blocks.iter().map(|block| self.block(block, selection, next)))
    }

    fn block(&self, block: &Block, selection: &SelectableText, next: &mut usize) -> Div {
        let id = *next;
        *next += 1;
        let theme = self.theme;
        let content = match block {
            // The lines are stacked at the paragraph width. Block layout avoids
            // the flex sizing passes that remeasure prose during scrolling.
            Block::Text { heading, lines } => div()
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
                        .map(|line| self.line(line, selection, None)),
                ),
            Block::Quote(blocks) => div()
                .bg(rgb(theme.bg[2]))
                .rounded(theme::R_SM)
                .px(theme::SP_3)
                .py(theme::SP_2)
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
                numeric,
            } => self.table(id, align, rows, widths, numeric, selection),
            Block::Images(images) => {
                let group = match selection.region() {
                    TextRegion::Message(_, turn, item) => image_group((*turn, *item), id),
                    _ => format!("markdown-{id}"),
                };
                self.images(images, &group)
            }
            Block::Rule => div().my_2().h(px(1.)).bg(rgb(theme.line)),
        };
        div()
            .w_full()
            .min_w_0()
            .child(div().id(("md-block", id)).child(content))
    }

    fn line(&self, line: &Arc<Line>, selection: &SelectableText, code: Option<Arc<str>>) -> Div {
        let theme = self.theme;
        let mut line = line.clone();
        if matches!(selection.region(), TextRegion::File(_)) && line.links.iter().any(|(_, link)| matches!(link, Target::File { .. })) {
            Arc::make_mut(&mut line).links.retain(|(_, link)| matches!(link, Target::Web(_)));
        }
        let span = selection.span(line.offset..line.offset + line.text.len());
        let links = line.links.iter().map(|(range, target)| {
            let authored = &line.text[range.clone()];
            let link = transcript_link_item(target, authored, self.cwd.as_deref(), &self.location);
            span.record_link(range, link.clone());
            link
        }).collect();
        if let Some(code) = &code {
            span.record_code(code.clone());
        }
        div().debug_selector(|| "transcript-prose-line".into())
            .min_w_0().child(Prose::rich(
            RichText {
                line: line.clone(),
                open: self.open.clone(),
                links,
                code,
                mono: self.mono.clone(),
                theme,
            },
            span,
            crate::session_list::text_highlights(&line.text, theme, self.find_query),
        ))
    }

    fn list(&self, items: &[Item], selection: &SelectableText, next: &mut usize) -> Div {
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
        selection: &SelectableText,
    ) -> Div {
        let theme = self.theme;
        let entity = self.entity.clone();
        let region = selection.region().clone();
        let checked = self.copied.as_ref().is_some_and(|(copied, index)| *copied == region && *index == id);
        let copied = text.clone();
        let toolbar = div()
            .flex()
            .items_center()
            .gap(theme::SP_3)
            .px(theme::SP_3)
            .h(theme::CODE_HEADER_H)
            .border_b_1()
            .border_color(rgb(theme.line))
            .text_size(theme::TEXT_XS)
            .text_color(rgb(theme.fg[2]))
            .child(language.unwrap_or("コード").to_owned());
        let copy = crate::ui::button_shell(("copy-code", id), crate::ui::ButtonVariant::Ghost, false, true, theme)
            .debug_selector(|| "transcript-copy-code".into())
            .h(theme::CONTROL_SM_H).px(theme::SP_2).gap(theme::SP_1)
            .text_size(theme::TEXT_XS)
            .child(crate::ui::icon(if checked { crate::ui::Icon::Check } else { crate::ui::Icon::Copy }, theme::SP_3, theme.fg[1]))
            .child(if checked { "コピーしました" } else { "コピー" })
            .on_click(move |_: &ClickEvent, _, cx| {
                let _ = entity.update(cx, |root, cx| root.copy_markdown_block(region.clone(), id, &copied, cx));
            });
        let viewport = div()
            .id(("code-scroll", id))
            .debug_selector(|| "transcript-code".into())
            .child(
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
                    .children(lines.iter().map(|line| self.line(line, selection, Some(text.clone())))),
            );
        let block = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .border_1()
            .border_color(rgb(theme.line))
            .rounded(theme::R_MD)
            .bg(rgb(theme.log))
            .child(HorizontalMarkdownBlock { theme, toolbar, copy, viewport });
        selection.with_context_menu(block, Some(text.clone()))
    }

    fn table(
        &self,
        id: usize,
        align: &[Alignment],
        rows: &[Vec<Arc<Line>>],
        widths: &[f32],
        numeric: &[bool],
        selection: &SelectableText,
    ) -> Div {
        let theme = self.theme;
        let scroll = div()
            .id("table-scroll")
            .debug_selector(|| "transcript-table".into());
        let entity = self.entity.clone();
        let region = selection.region().clone();
        let checked = self.copied.as_ref().is_some_and(|(copied, index)| *copied == region && *index == id);
        let cells: Vec<Vec<Arc<Line>>> = rows.to_vec();
        let copy = crate::ui::button_shell(("copy-table", id), crate::ui::ButtonVariant::Ghost, false, true, theme)
            .debug_selector(|| "transcript-copy-table".into())
            .h(theme::CONTROL_SM_H).px(theme::SP_2).gap(theme::SP_1)
            .text_size(theme::TEXT_XS)
            .child(crate::ui::icon(if checked { crate::ui::Icon::Check } else { crate::ui::Icon::Copy }, theme::SP_3, theme.fg[1]))
            .child(if checked { "コピーしました" } else { "表をコピー" })
            .on_click(move |_: &ClickEvent, _, cx| {
                let text = table_text(&cells);
                let _ = entity.update(cx, |root, cx| root.copy_markdown_block(region.clone(), id, &text, cx));
            });
        let toolbar = div().flex().items_center().gap(theme::SP_3).pb(theme::SP_1);
        div().w_full().min_w_0().child(HorizontalMarkdownBlock {
            theme,
            toolbar,
            copy,
            viewport: scroll.child(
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
                                header.bg(rgb(theme.bg[2])).font_weight(FontWeight::SEMIBOLD)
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
                                        .when(numeric[j] || *alignment == Alignment::Right, |cell| cell.justify_end())
                                        .when(numeric[j] && i > 0, |cell| cell.font_family(self.mono.clone()))
                                        .when(!numeric[j] && *alignment == Alignment::Center, |cell| {
                                            cell.justify_center()
                                        })
                                        .child(self.line(cell, selection, None))
                                },
                            ))
                    })),
            ),
        })
    }
}

#[derive(IntoElement)]
struct HorizontalMarkdownBlock {
    theme: Theme,
    toolbar: Div,
    copy: Stateful<Div>,
    viewport: Stateful<Div>,
}

impl RenderOnce for HorizontalMarkdownBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_state(cx, |_, _| (ScrollHandle::new(), Rc::new(Cell::new(None))));
        let (scroll, drag) = state.read(cx).clone();
        let mut viewport = self.viewport.flex().w_full().min_w_0().overflow_x_scroll().track_scroll(&scroll);
        viewport.style().restrict_scroll_to_axis = Some(true);
        let theme = self.theme;
        let scrollbar = div()
            .debug_selector(|| "markdown-horizontal-scrollbar".into())
            .flex_1()
            .min_w_0()
            .h(theme::CONTROL_SM_H)
            .child(canvas(
                |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                move |bounds, hitbox, window, _| {
                    let max = scroll.max_offset().width;
                    if max <= px(0.) || bounds.size.width <= px(0.) {
                        return;
                    }
                    let visible = scroll.bounds().size.width;
                    let thumb_width = (bounds.size.width * (visible / (visible + max)))
                        .clamp(theme::SP_4.min(bounds.size.width / 2.), bounds.size.width);
                    let travel = bounds.size.width - thumb_width;
                    if travel <= px(0.) {
                        return;
                    }
                    window.set_cursor_style(gpui::CursorStyle::PointingHand, &hitbox);
                    let thumb_left = bounds.left() + travel * (-scroll.offset().x / max);
                    let track = Bounds::new(
                        point(bounds.left(), bounds.center().y - theme::SP_1_5 / 2.),
                        size(bounds.size.width, theme::SP_1_5),
                    );
                    window.paint_quad(gpui::fill(track, rgb(theme.line)).corner_radii(theme::R_FULL));
                    window.paint_quad(gpui::fill(
                        Bounds::new(point(thumb_left, track.top()), size(thumb_width, track.size.height)),
                        rgb(theme.fg[2]),
                    ).corner_radii(theme::R_FULL));

                    let view = window.current_view();
                    let scroll_to = move |x: Pixels, grab: Pixels, cx: &mut App| {
                        let fraction = ((x - bounds.left() - grab) / travel).clamp(0., 1.);
                        scroll.set_offset(point(-max * fraction, px(0.)));
                        cx.notify(view);
                    };
                    window.on_mouse_event({
                        let drag = drag.clone();
                        let scroll_to = scroll_to.clone();
                        move |event: &MouseDownEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left
                                || !hitbox.is_hovered(window)
                            {
                                return;
                            }
                            let grab = event.position.x - thumb_left;
                            let grab = if (px(0.)..=thumb_width).contains(&grab) {
                                grab
                            } else {
                                thumb_width / 2.
                            };
                            drag.set(Some(grab));
                            scroll_to(event.position.x, grab, cx);
                            cx.stop_propagation();
                        }
                    });
                    window.on_mouse_event({
                        let drag = drag.clone();
                        move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture && event.dragging() {
                                if let Some(grab) = drag.get() {
                                    scroll_to(event.position.x, grab, cx);
                                }
                            }
                        }
                    });
                    let drag = drag.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
                        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                            drag.set(None);
                        }
                    });
                },
            ).size_full());
        div().w_full().min_w_0().flex().flex_col()
            .child(self.toolbar.child(scrollbar).child(self.copy.flex_shrink_0()))
            .child(viewport)
    }
}

/// 表計算やドキュメントに貼れるタブ区切りの表。
fn table_text(rows: &[Vec<Arc<Line>>]) -> String {
    rows.iter()
        .map(|row| row.iter()
            .map(|cell| cell.text.replace(['\t', '\n', '\r'], " "))
            .collect::<Vec<_>>()
            .join("\t"))
        .collect::<Vec<_>>()
        .join("\n")
}
