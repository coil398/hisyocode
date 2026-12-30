use super::*;
use hisyocode_core::subagents::agy_swarm::{
    self, SwarmMember, SwarmMemberStatus, SwarmMessage, SwarmPlan, SwarmState,
};

const LONG_MESSAGE_CHARS: usize = 140;

#[derive(Default)]
pub(super) struct SwarmPanel {
    pub(super) source: Option<PanelSource<AgySource>>,
    pub(super) state: Option<SwarmState>,
    pub(super) checked_at: Option<Instant>,
    pub(super) reading: bool,
    pub(super) error: Option<String>,
}

impl RootView {
    pub(in crate::root) fn sync_agy_swarm(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Swarm) {
            return;
        }
        let source = self.agy_source();
        let state = &mut self.right_panel.swarm;
        if state
            .source
            .as_ref()
            .zip(source.as_ref())
            .is_some_and(|(old, new)| old != new && old.same_thread(new))
        {
            state.source = source.clone();
            state.checked_at = None;
        }
        if state.source != source {
            *state = SwarmPanel {
                source: source.clone(),
                reading: state.reading,
                ..Default::default()
            };
        }
        if state.reading
            || state.checked_at.is_some_and(|at| {
                at.elapsed() < Duration::from_millis(super::super::REFRESH_TICK_MS)
            })
        {
            return;
        }
        let Some(PanelSource::Local(query)) = source.clone() else {
            return;
        };
        let Some(home) = self.term_base.clone() else {
            return;
        };
        state.reading = true;
        let previous_error = state.error.clone();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let result = agy_swarm::read_swarm(
                        &home,
                        query.location,
                        &query.thread_id,
                        query.native_id.as_deref(),
                    );
                    if let Err(error) = &result {
                        let message = format!("Swarm の読み込みに失敗しました: {error}");
                        if previous_error.as_deref() != Some(message.as_str()) {
                            hisyocode_core::dlog::err(
                                "agy.swarm.read",
                                &format!("thread={} {error}", query.thread_id),
                            );
                        }
                    }
                    result
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.swarm;
                state.reading = false;
                if state.source.as_ref() != source.as_ref() {
                    root.notify_right_panel(cx);
                    root.sync_agy_swarm(cx);
                    return;
                }
                let first_read = state.checked_at.replace(Instant::now()).is_none();
                match result {
                    Ok(next) => {
                        let recovered = state.error.take().is_some();
                        if state.state != next || first_read || recovered {
                            state.state = next;
                            root.notify_right_panel(cx);
                        }
                    }
                    Err(error) => {
                        let message = format!("Swarm の読み込みに失敗しました: {error}");
                        let changed = first_read || state.error.as_deref() != Some(message.as_str());
                        state.error = Some(message);
                        if changed {
                            root.notify_right_panel(cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn render_swarm_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = panel_scroll("right-panel-swarm-scroll")
            .debug_selector(|| "right-panel-swarm-scroll".into())
            .gap(theme::SP_1);
        if matches!(self.agy_source(), Some(PanelSource::Remote(_))) {
            return rows
                .child(panel_message(
                    "リモートスレッドの Swarm ボードは未対応です",
                    theme,
                ))
                .into_any_element();
        }
        let Some(parent) = self.panel_session() else {
            return rows
                .child(panel_message("Antigravity の会話を選んでください", theme))
                .into_any_element();
        };
        let swarm = &self.right_panel.swarm;
        if let Some(error) = &swarm.error {
            rows = rows.child(
                div().pt(theme::SP_2).child(
                    ui::error_banner_shell(theme)
                        .id("agy-swarm-error")
                        .debug_selector(|| "agy-swarm-error".into())
                        .child(error.clone()),
                ),
            );
        }
        let Some(state) = &swarm.state else {
            if swarm.error.is_none() {
                if swarm.reading && swarm.checked_at.is_none() {
                    rows = rows.child(panel_message("読み込み中…", theme));
                } else {
                    rows = rows.child(
                        div()
                            .id("agy-swarm-empty")
                            .debug_selector(|| "agy-swarm-empty".into())
                            .flex()
                            .flex_col()
                            .gap(theme::SP_1)
                            .py(theme::SP_2)
                            .child(
                                div()
                                    .text_size(theme::TEXT_SM)
                                    .text_color(rgb(theme.fg[1]))
                                    .child("この会話に Swarm はありません"),
                            )
                            .child(
                                div()
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[2]))
                                    .child("/swarm で始めると進行状況がここに表示されます"),
                            ),
                    );
                }
            }
            return rows.into_any_element();
        };

        rows = rows.child(swarm_summary_card(state, theme));

        if let Some(plan) = &state.plan {
            rows = rows
                .child(panel_heading("計画", theme))
                .child(swarm_plan_card(plan, theme));
        }

        if !state.members.is_empty() {
            rows = rows.child(panel_heading("メンバー", theme)).child(
                div()
                    .id("agy-swarm-members")
                    .debug_selector(|| "agy-swarm-members".into())
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(theme::SP_1)
                    .children(state.members.iter().enumerate().map(|(index, member)| {
                        let task = state
                            .plan
                            .as_ref()
                            .and_then(|plan| plan.tasks.get(&member.name))
                            .map(String::as_str);
                        swarm_member_row(index, member, task, theme)
                    })),
            );
        }

        rows = rows.child(panel_heading("ボード", theme));
        if state.messages.is_empty() {
            rows = rows.child(panel_message("まだメッセージはありません", theme));
        } else {
            let parent_key = self.panel_key().unwrap_or_else(|| ThreadKey::of(parent));
            let mut board = div()
                .id("agy-swarm-board")
                .debug_selector(|| "agy-swarm-board".into())
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1);
            for message in state.messages.iter().rev() {
                let key = (parent_key.clone(), format!("swarm-msg:{}", message.seq));
                let long = is_long_message(&message.text);
                let expanded = long && self.right_panel.expanded.contains(&key);
                let card = swarm_message_card(message, long, expanded, theme);
                board = board.child(if long {
                    expandable_panel_row(card, key, cx).into_any_element()
                } else {
                    card.into_any_element()
                });
            }
            rows = rows.child(board);
        }

        rows.into_any_element()
    }
}

fn swarm_summary_card(state: &SwarmState, theme: Theme) -> gpui::Stateful<gpui::Div> {
    let working = state
        .members
        .iter()
        .filter(|member| member.status == SwarmMemberStatus::Working)
        .count();
    let title = state.title.as_deref().unwrap_or("Swarm");
    let summary = format!(
        "稼働 {working} / 全体 {} ・ メッセージ {}",
        state.members.len(),
        state.messages.len()
    );
    div()
        .id("agy-swarm-summary")
        .debug_selector(|| "agy-swarm-summary".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::SP_1)
        .mt(theme::SP_1)
        .p(theme::SP_2)
        .rounded(theme::R_SM)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme::SP_2)
                .children(ui::provider_logo("agy", px(14.)))
                .child(
                    single_line(title.to_owned())
                        .flex_1()
                        .text_size(theme::TEXT_SM)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.fg[0])),
                ),
        )
        .child(
            single_line(summary)
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1])),
        )
}

fn swarm_plan_card(plan: &SwarmPlan, theme: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("agy-swarm-plan")
        .debug_selector(|| "agy-swarm-plan".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::SP_1_5)
        .p(theme::SP_2)
        .rounded(theme::R_SM)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
        .when_some(plan.goal_title.as_ref(), |card, title| {
            card.child(
                div()
                    .text_size(theme::TEXT_SM)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.fg[0]))
                    .whitespace_normal()
                    .child(title.clone()),
            )
        })
        .when_some(plan.goal_line.as_ref(), |card, line| {
            card.child(
                div()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .whitespace_normal()
                    .child(line.clone()),
            )
        })
        .children(plan.threads.iter().enumerate().map(|(index, thread)| {
            div()
                .id(("agy-swarm-plan-thread", index))
                .flex()
                .flex_col()
                .gap(theme::SP_HALF)
                .pt(theme::SP_1)
                .when(index > 0, |row| row.border_t_1().border_color(rgb(theme.line)))
                .child(
                    div()
                        .text_size(theme::TEXT_XS)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.fg[0]))
                        .whitespace_normal()
                        .child(thread.title.clone()),
                )
                .when_some(thread.goal.as_ref(), |row, goal| {
                    row.child(
                        div()
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .whitespace_normal()
                            .child(goal.clone()),
                    )
                })
                .children(thread.tasks.iter().map(|task| {
                    div()
                        .flex()
                        .items_start()
                        .gap(theme::SP_1_5)
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(div().flex_shrink_0().text_color(rgb(theme.fg[2])).child("・"))
                        .child(div().flex_1().min_w_0().whitespace_normal().child(task.clone()))
                }))
        }))
}

fn swarm_member_row(
    index: usize,
    member: &SwarmMember,
    task: Option<&str>,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let (status_label, tone) = match member.status {
        SwarmMemberStatus::Working => ("稼働中", theme::StatusTone::Running),
        SwarmMemberStatus::Waiting => ("待機中", theme::StatusTone::Waiting),
        SwarmMemberStatus::Killed => ("終了", theme::StatusTone::Idle),
    };
    let role_label = if member.name == "coordinator" || member.role == "coordinator" {
        "親"
    } else if member.role == "worker" || member.role.is_empty() {
        "ワーカー"
    } else {
        member.role.as_str()
    };
    div()
        .id(("agy-swarm-member", index))
        .debug_selector(move || format!("agy-swarm-member-{index}"))
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::SP_1)
        .p(theme::SP_2)
        .rounded(theme::R_SM)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme::SP_1_5)
                .min_w_0()
                .child(
                    single_line(member.name.clone())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[0])),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(theme::SP_1)
                        .rounded(theme::R_SM)
                        .bg(rgb(theme.bg[2]))
                        .text_size(theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[1]))
                        .child(role_label.to_owned()),
                )
                .child(div().flex_1())
                .when(member.unread > 0, |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .px(theme::SP_1)
                            .rounded(theme::R_SM)
                            .bg(rgb(theme.bg[2]))
                            .text_size(theme::TEXT_MICRO)
                            .text_color(rgb(theme.accent))
                            .child(format!("未読 {}", member.unread)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .gap(theme::SP_1)
                        .text_size(theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[1]))
                        .child(theme::dot(theme.status_bar(tone)))
                        .child(status_label),
                ),
        )
        .when_some(member.model.as_ref(), |row, model| {
            row.child(
                single_line(model.clone())
                    .text_size(theme::TEXT_MICRO)
                    .text_color(rgb(theme.fg[2])),
            )
        })
        .when_some(task, |row, task| {
            row.child(
                div()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .whitespace_normal()
                    .child(task.to_owned()),
            )
        })
}

fn is_long_message(text: &str) -> bool {
    text.contains('\n') || text.chars().count() > LONG_MESSAGE_CHARS
}

fn swarm_message_card(
    message: &SwarmMessage,
    long: bool,
    expanded: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let seq = message.seq;
    let is_brief = message.kind.as_deref() == Some("brief");
    let preview = message
        .text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(&message.text);
    div()
        .id(gpui::SharedString::from(format!("agy-swarm-msg-{seq}")))
        .debug_selector(move || format!("agy-swarm-msg-{seq}"))
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::SP_1)
        .p(theme::SP_2)
        .rounded(theme::R_SM)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
        .when(long, |card| card.hover(|style| style.bg(rgb(theme.bg[2]))))
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme::SP_1_5)
                .min_w_0()
                .text_size(theme::TEXT_MICRO)
                .when(long, |header| {
                    header.child(ui::animated_disclosure_icon(
                        expanded,
                        theme::SP_2 + theme::SP_1_5,
                        theme.fg[2],
                    ))
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(rgb(theme.fg[2]))
                        .child(format!("#{seq}")),
                )
                .child(
                    single_line(message.agent.clone())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.fg[0])),
                )
                .when(is_brief, |header| {
                    header.child(
                        div()
                            .flex_shrink_0()
                            .px(theme::SP_1)
                            .rounded(theme::R_SM)
                            .bg(rgb(theme.bg[2]))
                            .text_color(rgb(theme.info))
                            .child("指示"),
                    )
                })
                .child(div().flex_1())
                .when_some(message.time.as_ref(), |header, time| {
                    header.child(
                        single_line(time.clone())
                            .flex_shrink_0()
                            .text_color(rgb(theme.fg[2])),
                    )
                }),
        )
        .when(long && !expanded, |card| {
            card.child(
                single_line(preview.to_owned())
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1])),
            )
        })
        .when(!long || expanded, |card| {
            card.child(
                div()
                    .debug_selector(move || format!("agy-swarm-msg-body-{seq}"))
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(message.text.clone()),
            )
        })
}
