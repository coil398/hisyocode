//! PR の差分で行にコメントを書きため、まとめてレビューとして出す。読む順番の案内もここ。

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{div, px, rgb, AnyElement, ClickEvent, Context, Div};
use hisyocode_core::git::githost::GitHost;
use hisyocode_core::git::github::{self, Data, LineComment, Query, Repository, ReviewEvent};
use hisyocode_core::generate::GuideItem;
use hisyocode_core::git::pr_diff::{DiffFile, LineKind, Side};

use super::github_panel::{actions, message};
use super::{RootView, Theme};
use crate::{
    theme::{self, single_line},
    ui::{self, ButtonVariant},
};

/// 一つのファイルで一度に出す行数。
const PAGE_LINES: usize = 600;

#[derive(Default)]
pub(in crate::root) struct ReviewState {
    pending: HashMap<(String, u64), Vec<LineComment>>,
    target: Option<(String, u32, Side)>,
    event: ReviewEvent,
    open: HashSet<String>,
    only: Option<String>,
    extra: HashMap<String, usize>,
    guide: HashMap<(String, u64), Vec<GuideItem>>,
    guiding: bool,
}

impl ReviewState {
    pub(in crate::root) fn clear(&mut self) {
        *self = Self { pending: std::mem::take(&mut self.pending), ..Self::default() };
    }

    pub(in crate::root) fn guiding(&self) -> bool {
        self.guiding
    }
}

impl RootView {
    pub(in crate::root) fn show_pull_diff(&mut self, number: u64, only: Option<String>, cx: &mut Context<Self>) {
        if let Some(path) = &only {
            self.github.review.open.insert(path.clone());
        }
        self.github.review.only = only;
        self.github.review.target = None;
        self.show_github_detail(Query::PullDiff(number), cx);
    }

    pub(in crate::root) fn generate_guide(&mut self, number: u64, title: String, body: String, cx: &mut Context<Self>) {
        let Some(home) = self.term_base.clone() else { return };
        let Some(repo) = self.github.repo().cloned() else { return };
        let session = self.list.selected_session();
        let agent = session
            .map(|session| session.agent.clone())
            .filter(hisyocode_core::session::titles::supported)
            .unwrap_or(hisyocode_core::session::AgentKind::Claude);
        let native_id = session.map(|session| session.id.0.clone());
        self.github.review.guiding = true;
        let key = self.github.pr_key(number);
        self.run_github(
            move || {
                let account = native_id
                    .and_then(|id| hisyocode_core::event_replay::load_meta(&home, &id))
                    .and_then(|meta| meta.account_profile);
                Ok((|| {
                    let Data::PullDiff(files) = github::read(&repo, &Query::PullDiff(number))? else {
                        return Err("差分を読み込めませんでした".to_owned());
                    };
                    let prompt = hisyocode_core::generate::guide_prompt(&title, &body, &files);
                    let output = hisyocode_core::session::titles::TitleCli
                        .complete(&home, &agent, &repo.project.location, account.as_deref(), &prompt, 90, 16 * 1024)
                        .map_err(|_| "読む順番を作れませんでした".to_owned())?;
                    let items = hisyocode_core::generate::parse_guide(&output, &files);
                    if items.is_empty() {
                        return Err("読む順番を作れませんでした".to_owned());
                    }
                    Ok(items)
                })())
            },
            move |root, result| {
                root.github.review.guiding = false;
                match result {
                    Ok(items) => {
                        root.github.review.guide.insert(key, items);
                    }
                    Err(error) => root.last_error = Some(error),
                }
            },
            cx,
        );
    }

    fn add_line_comment(&mut self, number: u64) {
        let Some((path, line, side)) = self.github.review.target.clone() else { return };
        let body = self.github.draft("review-line").trim().to_owned();
        if body.is_empty() {
            return;
        }
        let key = self.github.pr_key(number);
        self.github.review.pending.entry(key)
            .or_default()
            .push(LineComment { path, line, side, body });
        self.github.drafts_remove("review-line");
        self.github.review.target = None;
    }

    fn submit_review(&mut self, number: u64, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned() else { return };
        let key = self.github.pr_key(number);
        let comments = self.github.review.pending.get(&key).cloned().unwrap_or_default();
        let body = self.github.draft("review-body").trim().to_owned();
        let event = self.github.review.event;
        self.run_github(
            move || github::submit_review(&repo, number, event, &body, &comments),
            move |root, ()| {
                root.github.review.pending.remove(&key);
                root.github.drafts_remove("review-body");
                root.github.refresh_now = true;
                root.focus_composer();
                root.fill.note("レビューを出しました");
            },
            cx,
        );
    }

    pub(in crate::root) fn react_to(&mut self, subject: String, reaction: github::Reaction, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned() else { return };
        self.run_github(
            move || github::react(&repo, &subject, reaction),
            |root, ()| {
                root.github.refresh_now = true;
                root.fill.note("リアクションを付けました");
            },
            cx,
        );
    }

    pub(in crate::root) fn render_guide(&self, number: u64, theme: Theme, cx: &mut Context<Self>) -> Option<Div> {
        let items = self.github.review.guide.get(&self.github.pr_key(number)).filter(|items| !items.is_empty())?;
        Some(
            div()
                .flex()
                .flex_col()
                .gap(theme::SP_2)
                .child(ui::section_heading("読む順番", theme))
                .child(
                    div()
                        .rounded(theme::R_MD)
                        .border_1()
                        .border_color(rgb(theme.line))
                        .bg(rgb(theme.card))
                        .overflow_hidden()
                        .children(items.iter().enumerate().map(|(index, item)| {
                            let path = item.path.clone();
                            div()
                                .id(("github-guide", index))
                                .flex()
                                .flex_col()
                                .gap(theme::SP_1)
                                .px(theme::SP_3)
                                .py(theme::SP_2)
                                .cursor_pointer()
                                .hover(|row| row.bg(rgb(theme.bg[2])))
                                .when(index > 0, |row| row.border_t_1().border_color(rgb(theme.line)))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(theme::SP_2)
                                        .child(
                                            div()
                                                .text_size(theme::TEXT_MICRO)
                                                .font_family(theme::font_mono())
                                                .text_color(rgb(theme.fg[2]))
                                                .child(format!("{}", index + 1)),
                                        )
                                        .child(
                                            single_line(item.path.clone())
                                                .min_w_0()
                                                .font_family(theme::font_mono())
                                                .text_size(theme::TEXT_XS)
                                                .text_color(rgb(theme.fg[0])),
                                        ),
                                )
                                .when(!item.note.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_size(theme::TEXT_XS)
                                            .text_color(rgb(theme.fg[1]))
                                            .child(item.note.clone()),
                                    )
                                })
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.show_pull_diff(number, Some(path.clone()), cx);
                                }))
                        })),
                ),
        )
    }

    pub(in crate::root) fn render_pull_diff(
        &self,
        number: u64,
        files: &[DiffFile],
        repo: &Repository,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let review = &self.github.review;
        let pending = review.pending.get(&self.github.pr_key(number)).map(Vec::as_slice).unwrap_or_default();
        let only = review.only.as_deref();
        let can_review = repo.host == GitHost::GitHub;
        let events = ui::segment_control("github-review-events", theme);
        div()
            .w_full()
            .max_w(theme::CHAT_W + px(260.))
            .flex()
            .flex_col()
            .gap(theme::SP_3)
            .pt(theme::SP_1)
            .pb(theme::SP_4)
            .child(
                actions()
                    .items_center()
                    .child(message(&format!("{} ファイル", files.len()), theme))
                    .when(only.is_some(), |bar| {
                        bar.child(
                            ui::compact_button("github-diff-all", "すべてのファイル", ButtonVariant::Secondary, false, true, theme)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.github.review.only = None;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .children(self.render_guide(number, theme, cx))
            .when(can_review && !pending.is_empty(), |panel| {
                panel.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::SP_2)
                        .p(theme::SP_3)
                        .rounded(theme::R_MD)
                        .border_1()
                        .border_color(rgb(theme.line))
                        .bg(rgb(theme.card))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(theme::SP_2)
                                .child(ui::section_heading("レビュー", theme))
                                .child(message(&format!("{} 件", pending.len()), theme))
                                .child(events.row([
                                    (ReviewEvent::Comment, "コメント"),
                                    (ReviewEvent::Approve, "承認"),
                                    (ReviewEvent::RequestChanges, "変更依頼"),
                                ].map(|(event, label)| {
                                    events
                                        .item(label, label, review.event == event, true)
                                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                            root.github.review.event = event;
                                            cx.notify();
                                        }))
                                }))),
                        )
                        .child(self.draft_field("github-review-body-field", "review-body", "全体へのコメント", theme, cx))
                        .child(actions().child(
                            ui::compact_button(
                                "github-review-submit",
                                "レビューを出す",
                                ButtonVariant::Primary,
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.submit_review(number, cx);
                            })),
                        )),
                )
            })
            .children(
                files
                    .iter()
                    .enumerate()
                    .filter(|(_, file)| only.is_none_or(|path| path == file.path))
                    .map(|(index, file)| self.render_diff_file(number, index, file, can_review, theme, cx)),
            )
    }

    fn render_diff_file(
        &self,
        number: u64,
        index: usize,
        file: &DiffFile,
        can_review: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let review = &self.github.review;
        let open = review.open.contains(&file.path) || review.only.as_deref() == Some(file.path.as_str());
        let pending = review.pending.get(&self.github.pr_key(number)).map(Vec::as_slice).unwrap_or_default();
        let count = pending.iter().filter(|comment| comment.path == file.path).count();
        let path = file.path.clone();
        let limit = PAGE_LINES + review.extra.get(&file.path).copied().unwrap_or(0);
        let more_path = file.path.clone();
        div()
            .rounded(theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.card))
            .overflow_hidden()
            .child(
                ui::button_shell(("github-diff-file", index), ButtonVariant::Ghost, false, true, theme)
                    .w_full()
                    .justify_start()
                    .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                    .child(
                        single_line(file.path.clone())
                            .flex_1()
                            .min_w_0()
                            .font_family(theme::font_mono())
                            .text_size(theme::TEXT_XS),
                    )
                    .when(count > 0, |row| {
                        row.child(
                            div()
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.accent))
                                .child(format!("コメント {count} 件")),
                        )
                    })
                    .when(file.added > 0, |row| {
                        row.child(
                            div()
                                .text_color(rgb(theme.success))
                                .text_size(theme::TEXT_MICRO)
                                .font_family(theme::font_mono())
                                .child(format!("+{}", file.added)),
                        )
                    })
                    .when(file.removed > 0, |row| {
                        row.child(
                            div()
                                .text_color(rgb(theme.danger))
                                .text_size(theme::TEXT_MICRO)
                                .font_family(theme::font_mono())
                                .child(format!("−{}", file.removed)),
                        )
                    })
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let open = &mut root.github.review.open;
                        if !open.remove(&path) {
                            open.insert(path.clone());
                        }
                        if root.github.review.only.as_deref() == Some(path.as_str()) {
                            root.github.review.only = None;
                        }
                        cx.notify();
                    })),
            )
            .when(open && file.binary, |card| card.child(message("バイナリ", theme)))
            .when(open && !file.binary, |card| {
                let block = || div().flex().flex_col().text_size(theme::TEXT_XS).font_family(theme::font_mono());
                let mut scroll = ui::HorizontalScroll::new(("github-diff-lines", index), theme);
                let mut lines = Vec::new();
                for (line_index, line) in file.lines.iter().enumerate().take(limit) {
                    let target = line.target().filter(|_| can_review);
                    let selected = target.is_some_and(|(number, side)| {
                        review.target.as_ref().is_some_and(|(path, line, selected_side)| {
                            *path == file.path && *line == number && *selected_side == side
                        })
                    });
                    let text = line.text.replace('\t', "    ").trim_end_matches('\r').to_owned();
                    let mark = match line.kind {
                        LineKind::Add => "+",
                        LineKind::Remove => "−",
                        _ => " ",
                    };
                    let number_label = |value: Option<u32>| value.map(|n| n.to_string()).unwrap_or_default();
                    let file_path = file.path.clone();
                    let row = div()
                        .id(gpui::SharedString::from(format!("github-diff-line-{index}-{line_index}")))
                        .flex()
                        .whitespace_nowrap()
                        .when(line.kind == LineKind::Hunk, |row| row.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[1])))
                        .when(line.kind == LineKind::Add, |row| row.bg(Theme::mix(theme.success, theme.card, 13)))
                        .when(line.kind == LineKind::Remove, |row| row.bg(Theme::mix(theme.danger, theme.card, 13)))
                        .when(selected, |row| row.bg(Theme::mix(theme.accent, theme.card, 22)))
                        .when(target.is_some(), |row| row.cursor_pointer().hover(|row| row.bg(rgb(theme.bg[2]))))
                        .when(line.kind == LineKind::Hunk, |row| row.child(div().px(theme::SP_2).child(line.text.clone())))
                        .when(line.kind != LineKind::Hunk, |row| {
                            row.children([line.old, line.new].map(|value| {
                                div().w(px(36.)).pr_1().flex_shrink_0().text_right().text_color(rgb(theme.fg[1])).child(number_label(value))
                            }))
                            .child(div().w(px(18.)).flex_shrink_0().child(mark))
                            .child(text)
                        })
                        .when_some(target, |row, (line_number, side)| {
                            row.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.github.review.target = Some((file_path.clone(), line_number, side));
                                root.focus_github_draft("review-line");
                                root.ensure_focus_for_window(window, cx).focus(window);
                                cx.notify();
                            }))
                        });
                    lines.push(row);
                    let mut notes = Vec::new();
                    if let Some((line_number, side)) = line.target() {
                        for (comment_index, comment) in pending
                            .iter()
                            .enumerate()
                            .filter(|(_, comment)| comment.path == file.path && comment.line == line_number && comment.side == side)
                        {
                            notes.push(self.render_line_comment(number, comment_index, comment, theme, cx));
                        }
                        if selected {
                            notes.push(self.render_line_editor(number, theme, cx));
                        }
                    }
                    if !notes.is_empty() {
                        scroll = scroll.content(block().children(lines.drain(..))).pinned(block().children(notes));
                    }
                }
                if !lines.is_empty() {
                    scroll = scroll.content(block().children(lines));
                }
                card.child(scroll).when(file.lines.len() > limit, |card| {
                    card.child(
                        actions().p(theme::SP_2).child(
                            ui::compact_button(
                                ("github-diff-more", index),
                                format!("続きを表示（残り {} 行）", file.lines.len() - limit),
                                ButtonVariant::Secondary,
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                *root.github.review.extra.entry(more_path.clone()).or_default() += PAGE_LINES;
                                cx.notify();
                            })),
                        ),
                    )
                })
            })
    }

    fn render_line_comment(
        &self,
        number: u64,
        index: usize,
        comment: &LineComment,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = self.github.pr_key(number);
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap(theme::SP_2)
            .px(theme::SP_3)
            .py(theme::SP_2)
            .bg(rgb(theme.bg[1]))
            .child(
                div()
                    .min_w_0()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[0]))
                    .child(comment.body.clone()),
            )
            .child(
                ui::compact_button(("github-review-remove", index), "消す", ButtonVariant::Ghost, false, true, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if let Some(list) = root.github.review.pending.get_mut(&key) {
                            if index < list.len() {
                                list.remove(index);
                            }
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_line_editor(&self, number: u64, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .p(theme::SP_2)
            .bg(rgb(theme.bg[1]))
            .child(self.draft_field("github-review-line-field", "review-line", "コメントを入力", theme, cx))
            .child(
                actions()
                    .child(
                        ui::compact_button("github-review-add", "追加", ButtonVariant::Primary, false, true, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.add_line_comment(number);
                                root.focus_composer();
                                cx.notify();
                            })),
                    )
                    .child(
                        ui::compact_button("github-review-cancel", "閉じる", ButtonVariant::Ghost, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.github.review.target = None;
                                root.focus_composer();
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }
}
