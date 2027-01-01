use super::*;

pub(super) fn prompt_heading(id: &'static str, title: impl Into<gpui::SharedString>, theme: Theme) -> gpui::Div {
    ui::section_heading(title, theme).debug_selector(move || id.into())
        .flex_shrink_0().mt(theme::SP_2)
}

pub(super) fn prompt_row<'a>(
    key: (ThreadKey, String),
    title: String,
    text: impl Iterator<Item = (Option<&'a str>, &'a str)> + Clone,
    selector: &'static str,
    root: &RootView,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Div {
    let open = root.right_panel.expanded.contains(&key);
    let mut blocks = 0;
    let tokens = text.clone().map(|(_, block)| {
        blocks += 1;
        approximate_prompt_tokens(block)
    }).sum();
    let header = crate::ui::button_shell(gpui::SharedString::from(key.1.clone()), ButtonVariant::Ghost, false, true, theme)
        .debug_selector(move || selector.into())
        .w_full().min_w_0().justify_start().gap_1()
        .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
        .child(single_line(title.clone()).min_w_0().flex_1().text_size(crate::theme::TEXT_XS))
        .when(blocks > 0, |header| header.child(prompt_token_label(tokens, theme)))
        .tooltip(crate::theme::tooltip(title));
    let motion_id = gpui::SharedString::from(format!("prompt-content-{}", key.1));
    div().flex().flex_col().flex_shrink_0().min_w_0()
        .child(expandable_panel_row(header, key, cx))
        .when(open, |row| row.child(ui::surface_motion(
            motion_id, panel_row_text(format!("{selector}-text"), theme)
                .children(text.map(|(event, part)| {
                    div().flex().flex_col().min_w_0()
                        .when_some(event, |row, event| row.child(
                            div().debug_selector(|| "prompt-hook-event".into())
                                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                                .child(event.to_owned()),
                        ))
                        .when(blocks > 1, |block| block.child(prompt_token_label(approximate_prompt_tokens(part), theme)))
                        .child(div().min_w_0().child(part.to_owned()))
                })),
            theme::MOTION_BASE, px(0.),
        )))
}

fn approximate_prompt_tokens(text: &str) -> u64 {
    text.len().div_ceil(4) as u64
}

fn prompt_token_label(tokens: u64, theme: Theme) -> gpui::Div {
    div().flex_shrink_0().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
        .child(format!("約 {} トークン", hisyocode_core::usage::format_tokens(tokens)))
}

pub(super) fn panel_row_text(selector: impl Into<String>, theme: Theme) -> gpui::Div {
    let selector = selector.into();
    div().debug_selector(move || selector)
        .flex().flex_col().gap_2().px_2().pb_2().min_w_0()
        .text_size(crate::theme::TEXT_SM).text_color(rgb(theme.fg[0]))
}

pub(super) fn provider_status(status: subagents::Status) -> session_list::RowStatus {
    use session_list::{AttentionReason, RowStatus};
    match status {
        subagents::Status::Running => RowStatus::Running,
        subagents::Status::Attention => RowStatus::Attention(AttentionReason::Failure),
        subagents::Status::Completed => RowStatus::Completed,
    }
}

pub(super) fn expandable_panel_row(
    row: gpui::Stateful<gpui::Div>,
    key: (ThreadKey, String),
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    row.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
        if !root.right_panel.expanded.remove(&key) {
            root.right_panel.expanded.insert(key.clone());
        }
        root.notify_right_panel(cx);
    }))
}

pub(super) fn agy_subagent_detail(child: &agy::Child, now: Timestamp, theme: Theme) -> gpui::Div {
    let transcript = &child.transcript;
    let activity = elapsed_time(transcript.updated_at, Some(now)).map(|time| format!("更新 {time}前"));
    let steps = (transcript.steps > 0).then(|| format!("{} ステップ", transcript.steps));
    let meta = Some(child.type_name.as_str()).filter(|kind| !kind.is_empty()).into_iter()
        .chain(steps.as_deref()).chain(activity.as_deref()).collect::<Vec<_>>().join(" · ");
    let id = child.id.clone();
    div()
        .debug_selector(move || format!("agy-child-detail-{id}"))
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .text_color(rgb(theme.fg[1]))
        .when(!meta.is_empty(), |detail| detail.child(meta))
        .when(!transcript.task.is_empty(), |detail| detail.child(transcript.task.clone()))
        .children(transcript.items.iter().filter_map(|item| match item {
            TurnItem::OtherTool { name } => Some(format!("ツール · {name}")),
            _ => session_list::item_text(item),
        }))
}

pub(in crate::root) fn panel_scroll(id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .px(theme::SP_3)
        .pb(theme::SP_2)
}

pub(super) fn panel_message(text: &'static str, theme: Theme) -> gpui::Div {
    div().py(theme::SP_2).text_size(theme::TEXT_SM).text_color(rgb(theme.fg[2])).child(text)
}

pub(super) fn panel_heading(text: &'static str, theme: Theme) -> gpui::Div {
    ui::section_heading(text, theme).flex_shrink_0().pt(theme::SP_2).pb(theme::SP_1)
}

pub(super) fn subagent_row(
    id: impl Into<gpui::ElementId>,
    title: &str,
    (provider_id, provider_label): (&str, &str),
    badge: gpui::Stateful<gpui::Div>,
    elapsed: Option<gpui::Div>,
    activity: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let activity = activity
        .lines()
        .find(|line| !line.trim().is_empty());
    ui::menu_row_shell(id, true, theme)
        .h_auto().min_h(theme::CONTROL_H).min_w_0()
        .flex_col().items_start().justify_center().gap(theme::SP_1)
        .px(theme::SP_2).py(theme::SP_2)
        .child(single_line(title.to_owned()).w_full().text_color(rgb(theme.fg[0])))
        .child(
            div()
                .flex()
                .w_full()
                .items_center()
                .gap(theme::SP_1_5)
                .children(ui::provider_logo(provider_id, theme::SP_2 + theme::SP_1_5))
                .child(
                    div().flex().items_center().min_w_0().whitespace_nowrap()
                        .flex_1()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(single_line(provider_label.to_owned()))
                        .when_some(elapsed, |label, elapsed| label.child(" · ").child(elapsed)),
                )
                .child(badge),
        )
        .when_some(activity, |row, activity| row.child(
            single_line(activity.to_owned())
                .w_full()
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[1])),
        ))
}

pub(super) fn elapsed_time(start: Option<Timestamp>, end: Option<Timestamp>) -> Option<String> {
    let seconds = end?.saturating_sub(start?) / 1000;
    if seconds == 0 {
        None
    } else if seconds < 60 {
        Some(format!("{seconds}秒"))
    } else if seconds < 3600 {
        let remainder = seconds % 60;
        Some(if remainder == 0 { format!("{}分", seconds / 60) } else {
            format!("{}分{remainder}秒", seconds / 60)
        })
    } else {
        let remainder = (seconds / 60) % 60;
        Some(if remainder == 0 { format!("{}時間", seconds / 3600) } else {
            format!("{}時間{remainder}分", seconds / 3600)
        })
    }
}
