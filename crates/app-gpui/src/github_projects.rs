//! GitHub Projects のボード。列は Status の選択肢で、カードの列を変えたり会話を始めたりできる。

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement, ClickEvent, Context, Div, FontWeight};
use hisyocode_core::github::{self, Data, ProjectBoard, ProjectItem, Query, Repository, StatusOption};

use super::github_panel::{actions, message};
use super::{RootView, Theme};
use crate::{
    theme,
    ui::{self, ButtonVariant},
};

#[derive(Default)]
pub(super) struct ProjectState {
    selected: Option<String>,
}

impl RootView {
    fn move_project_card(
        &mut self,
        project: String,
        field: String,
        item: String,
        column: StatusOption,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.github.repo().cloned() else { return };
        self.run_github(
            move || github::move_project_item(&repo, &project, &field, &item, &column.id),
            |root, ()| {
                root.github.refresh_now = true;
                root.fill.note("カードを動かしました");
            },
            cx,
        );
    }

    pub(super) fn render_projects(&self, data: &Data, repo: &Repository, theme: Theme, cx: &mut Context<Self>) -> Div {
        match data {
            Data::Projects(projects) => {
                let rows = projects.iter().enumerate().map(|(index, project)| {
                    let number = project.number;
                    div()
                        .id(("github-project", index))
                        .flex()
                        .items_baseline()
                        .gap(theme::SP_2)
                        .px(theme::SP_3)
                        .py(theme::SP_2_5)
                        .when(index > 0, |row| row.border_t_1().border_color(rgb(theme.line)))
                        .cursor_pointer()
                        .hover(|row| row.bg(rgb(theme.bg[2])))
                        .child(
                            div()
                                .font_family(theme::font_mono())
                                .text_size(theme::TEXT_XS)
                                .text_color(rgb(theme.fg[2]))
                                .child(format!("#{number}")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(theme::TEXT_SM)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.fg[0]))
                                .child(project.title.clone()),
                        )
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.github.projects.selected = None;
                            root.show_github_detail(Query::Project(number), cx);
                        }))
                        .into_any_element()
                });
                div().w_full().max_w(gpui::px(960.)).flex().flex_col().when(!projects.is_empty(), |list| {
                    list.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .rounded(theme::R_MD)
                            .border_1()
                            .border_color(rgb(theme.line))
                            .bg(rgb(theme.card))
                            .overflow_hidden()
                            .children(rows),
                    )
                })
            }
            Data::Project(board) => self.render_project_board(board, repo, theme, cx),
            _ => div(),
        }
    }

    fn render_project_board(&self, board: &ProjectBoard, repo: &Repository, theme: Theme, cx: &mut Context<Self>) -> Div {
        let known: Vec<&str> = board.columns.iter().map(|column| column.name.as_str()).collect();
        let unset: Vec<&ProjectItem> = board
            .items
            .iter()
            .filter(|item| item.status.as_deref().is_none_or(|status| !known.contains(&status)))
            .collect();
        let mut groups: Vec<(String, Option<&StatusOption>, Vec<&ProjectItem>)> = board
            .columns
            .iter()
            .map(|column| {
                let items = board.items.iter().filter(|item| item.status.as_deref() == Some(column.name.as_str())).collect();
                (column.name.clone(), Some(column), items)
            })
            .collect();
        if !unset.is_empty() {
            groups.push(("未設定".to_owned(), None, unset));
        }
        let mut next_id = 0usize;
        div()
            .w_full()
            .max_w(theme::CHAT_W)
            .flex()
            .flex_col()
            .gap(theme::SP_4)
            .pt(theme::SP_1)
            .pb(theme::SP_4)
            .child(ui::section_heading(board.title.clone(), theme))
            .when(board.items.is_empty(), |panel| panel.child(message("カードがありません", theme)))
            .children(groups.into_iter().map(|(name, _, items)| {
                let cards: Vec<AnyElement> = items
                    .into_iter()
                    .map(|item| {
                        next_id += 1;
                        self.render_project_card(board, repo, item, next_id, theme, cx)
                    })
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::SP_2)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::SP_2)
                            .child(ui::section_heading(name, theme))
                            .child(
                                div()
                                    .text_size(theme::TEXT_MICRO)
                                    .font_family(theme::font_mono())
                                    .text_color(rgb(theme.fg[2]))
                                    .child(format!("{} 件", cards.len())),
                            ),
                    )
                    .when(!cards.is_empty(), |column| {
                        column.child(
                            div()
                                .flex()
                                .flex_col()
                                .rounded(theme::R_MD)
                                .border_1()
                                .border_color(rgb(theme.line))
                                .bg(rgb(theme.card))
                                .overflow_hidden()
                                .children(cards),
                        )
                    })
            }))
    }

    fn render_project_card(
        &self,
        board: &ProjectBoard,
        repo: &Repository,
        item: &ProjectItem,
        id: usize,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.github.projects.selected.as_deref() == Some(item.id.as_str());
        let item_id = item.id.clone();
        let draft = match item.url.as_deref() {
            Some(url) => format!("# {}\n\n{url}", item.title),
            None => format!("# {}", item.title),
        };
        let own_issue = item.kind == "Issue"
            && item.number.is_some()
            && item.repository.as_deref().is_some_and(|name| repo.slug.ends_with(&format!("/{name}")));
        div()
            .id(("github-project-card", id))
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .px(theme::SP_3)
            .py(theme::SP_2_5)
            .when(id > 1, |card| card.border_t_1().border_color(rgb(theme.line)))
            .when(selected, |card| card.bg(rgb(theme.bg[2])))
            .child(
                div()
                    .id(("github-project-card-head", id))
                    .flex()
                    .items_baseline()
                    .gap(theme::SP_2)
                    .cursor_pointer()
                    .when_some(item.number, |head, number| {
                        head.child(
                            div()
                                .font_family(theme::font_mono())
                                .text_size(theme::TEXT_XS)
                                .text_color(rgb(theme.fg[2]))
                                .child(format!("#{number}")),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(theme::TEXT_SM)
                            .text_color(rgb(theme.fg[0]))
                            .whitespace_normal()
                            .child(item.title.clone()),
                    )
                    .on_click(cx.listener({
                        let item_id = item_id.clone();
                        move |root, _: &ClickEvent, _, cx| {
                            let selected = &mut root.github.projects.selected;
                            *selected = if selected.as_deref() == Some(item_id.as_str()) { None } else { Some(item_id.clone()) };
                            cx.notify();
                        }
                    })),
            )
            .when(selected, |card| {
                let mut bar = actions();
                if let Some(field) = board.status_field.as_deref() {
                    for (index, column) in board
                        .columns
                        .iter()
                        .enumerate()
                        .filter(|(_, column)| item.status.as_deref() != Some(column.name.as_str()))
                    {
                        let (project, field, item_id, column) =
                            (board.id.clone(), field.to_owned(), item_id.clone(), column.clone());
                        bar = bar.child(
                            ui::compact_button(
                                gpui::SharedString::from(format!("github-project-move-{id}-{index}")),
                                column.name.clone(),
                                ButtonVariant::Secondary,
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.move_project_card(project.clone(), field.clone(), item_id.clone(), column.clone(), cx);
                            })),
                        );
                    }
                }
                let target = repo.clone();
                let thread_draft = draft.clone();
                bar = bar.child(
                    ui::compact_button(("github-project-thread", id), "会話を始める", ButtonVariant::Secondary, false, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.github_draft(&target.project, thread_draft.clone()).err();
                            cx.notify();
                        })),
                );
                if let Some(number) = item.number.filter(|_| own_issue) {
                    let target = repo.clone();
                    bar = bar.child(
                        ui::compact_button(("github-project-worktree", id), "worktree で新規スレッド", ButtonVariant::Secondary, false, true, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                let (project, repo) = (target.project.clone(), target.clone());
                                root.start_worktree_thread(project, move || github::worktree_start(&repo, &github::WorktreeSource::Issue { number }), draft.clone(), cx);
                            })),
                    );
                }
                card.child(bar)
            })
            .into_any_element()
    }
}
