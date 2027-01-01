//! GPUI rendering for `CodeReaderStore` (single or split code reader panes).

use std::path::Path;

use gpui::prelude::*;
use gpui::{
    KeyDownEvent, ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, MouseMoveEvent,
    Render, StyledText, Window, canvas, div, px, rgb, uniform_list,
};

use crate::theme::{self, Theme};
use crate::ui::{self, ButtonVariant, Icon};

use super::highlight::{self, MAX_HIGHLIGHT_LINE_BYTES, TokenKind};
use super::lsp_ui;
use super::store::{
    CodeReaderStore, PaneId, ReaderLayout, SplitAxis, display_line, display_prefix,
    line_token_highlights,
};

const SPLIT_DIVIDER_PX: f32 = 6.;

/// Token kind covering byte `at` in one line's ascending token list.
fn token_kind_at(tokens: &[(std::ops::Range<u32>, TokenKind)], at: usize) -> Option<TokenKind> {
    let at = u32::try_from(at).ok()?;
    tokens
        .iter()
        .find(|(range, _)| range.start <= at && at < range.end)
        .map(|(_, kind)| *kind)
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub(in crate::root) fn is_jump_back_key(event: &KeyDownEvent) -> bool {
    let m = event.keystroke.modifiers;
    let key = event.keystroke.key.as_str();
    let alt_left = m.alt && !m.control && !m.platform && !m.shift && key == "left";
    let mac_ctrl_minus = cfg!(target_os = "macos")
        && m.control
        && !m.alt
        && !m.platform
        && !m.shift
        && key == "-";
    alt_left || mac_ctrl_minus
}

pub(in crate::root) fn is_jump_forward_key(event: &KeyDownEvent) -> bool {
    let m = event.keystroke.modifiers;
    let key = event.keystroke.key.as_str();
    let alt_right = m.alt && !m.control && !m.platform && !m.shift && key == "right";
    let mac_ctrl_shift_minus = cfg!(target_os = "macos")
        && m.control
        && !m.alt
        && !m.platform
        && m.shift
        && matches!(key, "-" | "_");
    alt_right || mac_ctrl_shift_minus
}

impl CodeReaderStore {
    fn render_pane(
        &mut self,
        pane_id: PaneId,
        is_split: bool,
        axis: Option<SplitAxis>,
        is_active: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(pane) = self.panes.get_mut(&pane_id.0) else {
            return div().into_any_element();
        };
        let focus = pane
            .focus_handle
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        let can_back = pane.jump_stack.can_go_back();
        let can_forward = pane.jump_stack.can_go_forward();
        let has_selection = pane.selection.is_some();
        let selection_label = pane.selection.map(|sel| {
            let (s, e) = sel.one_based_bounds();
            if s == e {
                format!("{s} 行目を選択中")
            } else {
                format!("{s}–{e} 行目を選択中")
            }
        });
        let tab_scroll = pane.tab_scroll.clone();
        let active_tab_index = pane.active;
        let last_error = pane.last_error.clone();
        let selection_state = pane.selection;

        let tab_items: Vec<_> = pane
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let name = file_name(&tab.path);
                let label = tab
                    .snapshot_label
                    .map_or_else(|| name.clone(), |side| format!("{name} ({side})"));
                let full_path = tab.path.display().to_string();
                let selected = active_tab_index == Some(index);
                (index, label, full_path, selected)
            })
            .collect();

        let active_header_info = pane.active_tab().map(|tab| {
            let name = file_name(&tab.path);
            let mut label = tab
                .target
                .map_or_else(|| name.clone(), |idx| format!("{name}:{}", idx + 1));
            if let Some(side) = tab.snapshot_label {
                label.push_str(&format!(" ({side})"));
            }
            (label, tab.path.display().to_string(), tab.remote, tab.snapshot_label.is_some())
        });

        let active_body = pane.active_tab().cloned();
        let lsp_badge = active_body
            .as_ref()
            .filter(|tab| !tab.snapshot_label.is_some() && tab.kind == hisyocode_core::text::file_view::Kind::Text)
            .and_then(|tab| self.lsp_badge_for_path(&tab.path));
        let lsp_notice = self.lsp_notice_banner(theme, cx);
        let lsp_popover = self.render_lsp_popover(pane_id, theme, cx);
        let has_active_text = active_body
            .as_ref()
            .is_some_and(|tab| tab.kind == hisyocode_core::text::file_view::Kind::Text);

        let strip = ui::tabs(("code-reader-tabs", pane_id.0), theme);
        let tab_strip = (!tab_items.is_empty()).then(|| {
            let items = div()
                .id(("code-reader-tab-scroll", pane_id.0))
                .flex()
                .flex_1()
                .min_w_0()
                .gap(theme::SP_1)
                .overflow_x_scroll()
                .track_scroll(&tab_scroll)
                .children(tab_items.into_iter().map(|(index, label, full_path, selected)| {
                    strip
                        .item(("code-reader-tab", pane_id.0 * 1024 + index), label, selected, true)
                        .debug_selector(move || format!("code-reader-tab-{}-{}", pane_id.0, index))
                        .max_w(theme::MENU_W_MIN)
                        .flex_shrink_0()
                        .tooltip(theme::tooltip(full_path))
                        .on_click(cx.listener(move |store, _, _, cx| {
                            store.select_tab_in_pane(pane_id, index, cx);
                        }))
                        .on_mouse_up(
                            MouseButton::Middle,
                            cx.listener(move |store, _, _, cx| {
                                store.close_tab_in_pane(pane_id, index, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .child(
                            ui::icon_close_button(
                                ("code-reader-tab-close", pane_id.0 * 1024 + index),
                                "閉じる",
                                theme,
                            )
                            .on_click(cx.listener(
                                move |store, _, _, cx| {
                                    store.close_tab_in_pane(pane_id, index, cx);
                                    cx.stop_propagation();
                                },
                            )),
                        )
                }));
            strip
                .row([items.into_any_element()])
                .flex_shrink_0()
                .w_full()
                .min_w_0()
                .px(theme::SP_2)
                .py(theme::SP_1)
                .border_b_1()
                .border_color(rgb(theme.line))
        });

        let header = div()
            .flex()
            .items_center()
            .gap(theme::SP_1)
            .px(theme::SP_2)
            .min_h(theme::TOPBAR_H)
            .flex_shrink_0()
            .bg(rgb(theme.card))
            .border_b_1()
            .border_color(rgb(if is_active && is_split {
                theme.ring
            } else {
                theme.line
            }))
            .child(
                ui::icon_button(
                    ("code-reader-back", pane_id.0),
                    Icon::ArrowLeft,
                    "戻る (Alt+Left)",
                    ButtonVariant::Ghost,
                    false,
                    can_back,
                    theme,
                )
                .debug_selector(move || format!("code-reader-back-{}", pane_id.0))
                .when(can_back, |btn| {
                    btn.on_click(cx.listener(move |store, _, _, cx| {
                        store.go_back(pane_id, cx);
                    }))
                }),
            )
            .child(
                ui::icon_button(
                    ("code-reader-forward", pane_id.0),
                    Icon::ArrowRight,
                    "進む (Alt+Right)",
                    ButtonVariant::Ghost,
                    false,
                    can_forward,
                    theme,
                )
                .debug_selector(move || format!("code-reader-forward-{}", pane_id.0))
                .when(can_forward, |btn| {
                    btn.on_click(cx.listener(move |store, _, _, cx| {
                        store.go_forward(pane_id, cx);
                    }))
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when_some(active_header_info.clone(), |el, (label, path, _, _)| {
                        el.child(
                            theme::single_line(label)
                                .id(("code-reader-title", pane_id.0))
                                .text_size(theme::TEXT_SM)
                                .text_color(rgb(theme.fg[0]))
                                .tooltip(theme::tooltip(path)),
                        )
                    })
                    .when(active_header_info.is_none(), |el| {
                        el.child(
                            theme::single_line("コードリーダー")
                                .text_size(theme::TEXT_SM)
                                .text_color(rgb(theme.fg[2])),
                        )
                    }),
            )
            .when_some(lsp_badge, |bar, badge| {
                let click_badge = badge.clone();
                bar.child(
                    lsp_ui::render_lsp_badge(
                        ("code-reader-lsp-badge", pane_id.0),
                        format!("code-reader-lsp-badge-{}", pane_id.0),
                        &badge,
                        theme,
                    )
                    .on_click(cx.listener(move |store, _, _, cx| {
                        store.toggle_status_menu(pane_id, click_badge.clone(), cx);
                    })),
                )
            })
            .when(has_active_text, |bar| {
                bar.child(
                    ui::icon_button(
                        ("code-reader-symbols", pane_id.0),
                        Icon::ListOrdered,
                        "シンボル一覧 (Ctrl+Shift+R)",
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(move || format!("code-reader-symbols-{}", pane_id.0))
                    .on_click(cx.listener(move |store, _, _, cx| {
                        store.open_symbols(pane_id, cx);
                    })),
                )
            })
            .when_some(
                active_header_info
                    .as_ref()
                    .filter(|(_, _, remote, head)| !remote && !head),
                |bar, _| {
                    bar.child(
                        ui::icon_button(
                            ("code-reader-open-editor", pane_id.0),
                            Icon::ExternalLink,
                            "エディタで開く",
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .debug_selector(move || format!("code-reader-open-editor-{}", pane_id.0))
                        .on_click(cx.listener(move |store, _, _, cx| {
                            store.open_pane_in_editor(pane_id, cx);
                        })),
                    )
                },
            )
            .when(!is_split, |bar| {
                bar.child(
                    ui::icon_button(
                        ("code-reader-split", pane_id.0),
                        Icon::Columns2,
                        "右に分割",
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(move || format!("code-reader-split-{}", pane_id.0))
                    .on_click(cx.listener(|store, _, _, cx| {
                        store.split_right(cx);
                    })),
                )
            })
            .when(is_split, |bar| {
                let axis_label = if axis == Some(SplitAxis::Horizontal) {
                    "上下に分割を切替"
                } else {
                    "左右に分割を切替"
                };
                bar.child(
                    ui::icon_button(
                        ("code-reader-toggle-axis", pane_id.0),
                        Icon::ArrowUpDown,
                        axis_label,
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(move || format!("code-reader-toggle-axis-{}", pane_id.0))
                    .on_click(cx.listener(|store, _, _, cx| {
                        store.toggle_split_axis(cx);
                    })),
                )
                .child(
                    ui::icon_close_button(
                        ("code-reader-close-split", pane_id.0),
                        "分割を閉じる",
                        theme,
                    )
                    .debug_selector(move || format!("code-reader-close-split-{}", pane_id.0))
                    .on_click(cx.listener(|store, _, _, cx| {
                        store.close_split(cx);
                    })),
                )
            });

        let selection_bar = (has_selection).then(|| {
            div()
                .id(("code-reader-selection-bar", pane_id.0))
                .debug_selector(move || format!("code-reader-selection-bar-{}", pane_id.0))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(theme::SP_2)
                .px(theme::SP_2)
                .py(theme::SP_1)
                .flex_shrink_0()
                .bg(rgb(theme.bg[2]))
                .border_b_1()
                .border_color(rgb(theme.line))
                .children(selection_label.map(|label| {
                    div()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(label)
                }))
                .child(
                    ui::compact_button(
                        ("code-reader-attach-context", pane_id.0),
                        "会話に添える",
                        ButtonVariant::Secondary,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(move || format!("code-reader-attach-context-{}", pane_id.0))
                    .on_click(cx.listener(move |store, _, _, cx| {
                        store.send_selection_to_composer(pane_id, false, cx);
                    })),
                )
                .child(
                    ui::compact_button(
                        ("code-reader-ask-ai", pane_id.0),
                        "AI に質問・修正を頼む",
                        ButtonVariant::Primary,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(move || format!("code-reader-ask-ai-{}", pane_id.0))
                    .on_click(cx.listener(move |store, _, _, cx| {
                        store.send_selection_to_composer(pane_id, true, cx);
                    })),
                )
                .child(
                    ui::compact_button(
                        ("code-reader-clear-selection", pane_id.0),
                        "選択を解除",
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(move |store, _, _, cx| {
                        store.clear_line_selection(pane_id, cx);
                    })),
                )
        });

        let body = if let Some(tab) = active_body {
            let line_count = tab.line_ranges.len();
            let digits = line_count.max(1).to_string().len();
            let scroll = tab.scroll.clone();
            let bar = scroll.0.borrow().base_handle.clone();
            let entity = cx.entity();
            let widest_index = tab.widest_line;
            let row_text = tab.text.clone();
            let row_ranges = tab.line_ranges.clone();
            let row_path = tab.path.clone();
            let row_highlights = tab.highlights.clone();
            let row_target = tab.target;
            let make_row = move |index: usize| {
                let range = row_ranges.get(index)?.clone();
                let original = row_text.get(range.clone())?;
                let (shown, display) = display_line(original);
                let highlights = match &row_highlights {
                    Some(lines) => lines
                        .get(index)
                        .map(|tokens| line_token_highlights(shown, tokens, &theme))
                        .unwrap_or_default(),
                    None => {
                        let fallback = highlight::fast_fallback_line(&row_path, original);
                        line_token_highlights(shown, &fallback, &theme)
                    }
                };
                let selected = selection_state.is_some_and(|sel| sel.contains(index));
                let targeted = row_target == Some(index);
                let row_bg = if selected {
                    Some(Theme::mix(theme.accent, theme.log, 22))
                } else if targeted {
                    Some(rgb(theme.bg[2]))
                } else {
                    None
                };
                let line_entity = entity.clone();
                let move_entity = entity.clone();
                let click_entity = entity.clone();
                let hover_entity = entity.clone();
                let (click_text, click_range, click_path) =
                    (row_text.clone(), range.clone(), row_path.clone());
                let (hover_text, hover_range, hover_path, hover_highlights) = (
                    row_text.clone(),
                    range,
                    row_path.clone(),
                    row_highlights.clone(),
                );
                let styled = StyledText::new(display).with_highlights(highlights);
                let text_layout = styled.layout().clone();
                let hover_layout = text_layout.clone();
                let num_cell = div()
                    .id(("code-reader-line-num", pane_id.0 * 1_000_000 + index))
                    .debug_selector(move || {
                        format!("code-reader-line-{}-{}", pane_id.0, index + 1)
                    })
                    .text_right()
                    .text_color(rgb(if selected {
                        theme.accent
                    } else {
                        theme.fg[2]
                    }))
                    .w(theme::text_units((digits as f32 + 1.5) * 8.))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .child((index + 1).to_string())
                    .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, cx| {
                        let extend = event.modifiers.shift;
                        line_entity.update(cx, |store, cx| {
                            store.begin_line_drag(pane_id, index, extend, cx);
                        });
                        cx.stop_propagation();
                    });
                Some(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .gap(theme::SP_3)
                        .pr(theme::SP_3)
                        .h(theme::text_units(19.))
                        .when_some(row_bg, |row, bg| row.bg(bg))
                        .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                            if event.dragging() {
                                move_entity.update(cx, |store, cx| {
                                    store.extend_line_drag(pane_id, index, cx);
                                });
                            }
                        })
                        .child(num_cell)
                        .child(
                            div()
                                .id(("code-reader-text-line", pane_id.0 * 1_000_000 + index))
                                .debug_selector(move || {
                                    format!("code-reader-text-{}-{}", pane_id.0, index + 1)
                                })
                                .whitespace_nowrap()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    move |event: &MouseDownEvent, _, cx| {
                                        let line = &click_text[click_range.clone()];
                                        let (shown, _) = display_prefix(line);
                                        let disp_idx = text_layout
                                            .index_for_position(event.position)
                                            .unwrap_or(0);
                                        let byte_col =
                                            lsp_ui::display_byte_to_original_byte(shown, disp_idx);
                                        let jump_mod =
                                            event.modifiers.control || event.modifiers.platform;
                                        if jump_mod {
                                            cx.stop_propagation();
                                            // Minified lines: no token scan, no definition request.
                                            if line.len() > MAX_HIGHLIGHT_LINE_BYTES {
                                                return;
                                            }
                                            let split = event.modifiers.alt;
                                            let (symbol, start_col) =
                                                lsp_ui::word_at_byte(line, byte_col)
                                                    .map(|(w, s)| (Some(w), s))
                                                    .unwrap_or((None, byte_col));
                                            let target_path = click_path.to_path_buf();
                                            click_entity.update(cx, |store, cx| {
                                                store.set_cursor_position(pane_id, index, start_col);
                                                store.goto_definition_at(
                                                    pane_id,
                                                    target_path,
                                                    index,
                                                    start_col,
                                                    symbol,
                                                    split,
                                                    cx,
                                                );
                                            });
                                        } else {
                                            click_entity.update(cx, |store, _| {
                                                store.set_cursor_position(pane_id, index, byte_col);
                                            });
                                        }
                                    },
                                )
                                .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                                    if event.dragging() {
                                        return;
                                    }
                                    let line = &hover_text[hover_range.clone()];
                                    let word = (line.len() <= MAX_HIGHLIGHT_LINE_BYTES)
                                        .then(|| hover_layout.index_for_position(event.position).ok())
                                        .flatten()
                                        .and_then(|disp_idx| {
                                            let byte_col =
                                                lsp_ui::display_byte_to_original_byte(line, disp_idx);
                                            lsp_ui::word_range_at_byte(line, byte_col)
                                        });
                                    let Some(word) = word else {
                                        hover_entity.update(cx, |store, _| {
                                            store.lsp_state.cancel_hover();
                                        });
                                        return;
                                    };
                                    hover_entity.update(cx, |store, cx| {
                                        if store.lsp_state.hover_target_is(pane_id, index, word.start) {
                                            return;
                                        }
                                        let kind = match &hover_highlights {
                                            Some(lines) => lines
                                                .get(index)
                                                .and_then(|tokens| token_kind_at(tokens, word.start)),
                                            None => token_kind_at(
                                                &highlight::fast_fallback_line(&hover_path, line),
                                                word.start,
                                            ),
                                        };
                                        if matches!(kind, Some(TokenKind::Comment | TokenKind::String)) {
                                            store.lsp_state.cancel_hover();
                                            return;
                                        }
                                        store.schedule_hover_at(
                                            pane_id,
                                            hover_path.to_path_buf(),
                                            index,
                                            word.start,
                                            line[word].to_owned(),
                                            cx,
                                        );
                                    });
                                })
                                .child(styled),
                        ),
                )
            };
            let widest = make_row(widest_index);
            let list_id = ("code-reader-lines", pane_id.0);
            div()
                .flex()
                .flex_col()
                .flex_1()
                .w_full()
                .min_w_0()
                .min_h_0()
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_XS)
                .child(
                    uniform_list(list_id, line_count, move |range, _, _| {
                        range.filter_map(|index| make_row(index)).collect()
                    })
                    .track_scroll(scroll)
                    .with_width_from_item(Some(widest_index))
                    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                    .flex_1()
                    .w_full()
                    .min_h_0(),
                )
                .child(ui::HorizontalScrollbarRow::new(
                    ("code-reader-hscroll", pane_id.0),
                    bar,
                    div().children(widest),
                    theme,
                ))
                .into_any_element()
        } else {
            ui::empty_message(Some("ファイルを選んでください".into()), theme).into_any_element()
        };

        div()
            .id(("code-reader-pane", pane_id.0))
            .debug_selector(move || format!("code-reader-pane-{}", pane_id.0))
            .track_focus(&focus)
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(rgb(theme.log))
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |store, _, window, cx| {
                    if let Some(handle) = store
                        .panes
                        .get(&pane_id.0)
                        .and_then(|pane| pane.focus_handle.clone())
                    {
                        handle.focus(window);
                    }
                    store.set_active_pane(pane_id, cx);
                }),
            )
            .on_key_down(cx.listener(move |store, event: &KeyDownEvent, _, cx| {
                if store.handle_reader_lsp_key(
                    pane_id,
                    event.keystroke.key.as_str(),
                    event.keystroke.modifiers,
                    cx,
                ) {
                    cx.stop_propagation();
                } else if is_jump_back_key(event) {
                    store.go_back(pane_id, cx);
                    cx.stop_propagation();
                } else if is_jump_forward_key(event) {
                    store.go_forward(pane_id, cx);
                    cx.stop_propagation();
                } else if event.keystroke.key == "escape" {
                    store.clear_line_selection(pane_id, cx);
                    cx.stop_propagation();
                }
            }))
            .children(tab_strip)
            .child(header)
            .children(lsp_notice)
            .when_some(last_error, |el, error| {
                el.child(
                    div()
                        .p(theme::SP_2)
                        .child(ui::error_banner_shell(theme).child(error)),
                )
            })
            .children(selection_bar)
            .child(body)
            .children(lsp_popover)
            .into_any_element()
    }
}

impl Render for CodeReaderStore {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let layout = self.layout.clone();
        let active_pane = self.active_pane;
        let extent_cell = self.last_divider_extent.clone();

        let root = div()
            .id("code-reader-root")
            .debug_selector(|| "code-reader-root".into())
            .relative()
            .flex()
            .flex_1()
            .w_full()
            .h_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .on_mouse_move(cx.listener(|store, event: &MouseMoveEvent, _, cx| {
                if let Some((start, start_ratio, total)) = store.divider_drag {
                    if !event.dragging() {
                        store.commit_split_ratio(cx);
                        return;
                    }
                    let delta = match store.layout.split_axis() {
                        Some(SplitAxis::Vertical) => f32::from(event.position.y - start),
                        _ => f32::from(event.position.x - start),
                    };
                    if total > 1. {
                        store.set_split_ratio(start_ratio + delta / total, cx);
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|store, _, _, cx| {
                    store.finish_line_drag();
                    if store.divider_drag.is_some() {
                        store.commit_split_ratio(cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|store, _, _, cx| {
                    store.finish_line_drag();
                    if store.divider_drag.is_some() {
                        store.commit_split_ratio(cx);
                    }
                }),
            );

        match layout {
            ReaderLayout::Single(primary) => root
                .flex_col()
                .child(self.render_pane(primary, false, None, true, theme, cx)),
            ReaderLayout::Split {
                axis,
                ratio,
                primary,
                secondary,
            } => {
                let horizontal = axis == SplitAxis::Horizontal;
                let primary_el =
                    self.render_pane(primary, true, Some(axis), active_pane == primary, theme, cx);
                let secondary_el = self.render_pane(
                    secondary,
                    true,
                    Some(axis),
                    active_pane == secondary,
                    theme,
                    cx,
                );
                let divider = div()
                    .id("code-reader-split-divider")
                    .debug_selector(|| "code-reader-split-divider".into())
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(horizontal, |d| {
                        d.w(px(SPLIT_DIVIDER_PX))
                            .h_full()
                            .cursor(gpui::CursorStyle::ResizeLeftRight)
                            .child(div().w(px(1.)).h_full().bg(rgb(theme.line)))
                    })
                    .when(!horizontal, |d| {
                        d.h(px(SPLIT_DIVIDER_PX))
                            .w_full()
                            .cursor(gpui::CursorStyle::ResizeUpDown)
                            .child(div().h(px(1.)).w_full().bg(rgb(theme.line)))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |store, event: &MouseDownEvent, _, cx| {
                            let start = if horizontal {
                                event.position.x
                            } else {
                                event.position.y
                            };
                            let total = store.last_divider_extent.get().max(1.);
                            store.divider_drag = Some((start, ratio, total));
                            cx.stop_propagation();
                        }),
                    );
                let measure = canvas(
                    move |bounds, _, _| {
                        let span = if horizontal {
                            f32::from(bounds.size.width) - SPLIT_DIVIDER_PX
                        } else {
                            f32::from(bounds.size.height) - SPLIT_DIVIDER_PX
                        };
                        extent_cell.set(span.max(1.));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0();
                let primary_container = div()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_grow()
                    .when(horizontal, |d| d.h_full().w(gpui::relative(ratio)))
                    .when(!horizontal, |d| d.w_full().h(gpui::relative(ratio)))
                    .child(primary_el);
                let secondary_container = div()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_grow()
                    .when(horizontal, |d| d.h_full().w(gpui::relative(1. - ratio)))
                    .when(!horizontal, |d| d.w_full().h(gpui::relative(1. - ratio)))
                    .child(secondary_el);
                root.when(horizontal, |r| r.flex_row())
                    .when(!horizontal, |r| r.flex_col())
                    .child(measure)
                    .child(primary_container)
                    .child(divider)
                    .child(secondary_container)
            }
        }
    }
}
