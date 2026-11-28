use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gpui::prelude::*;
use gpui::{ClickEvent, Context, FontWeight, SharedString, Styled, Window, div, px, rgb};
use crate::root::{TranscriptMessage, TranscriptText};
use hisyocode_core::event_replay;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::tool_view::CommandStatus;
use hisyocode_core::session::{
    AgentKind, ApprovalKind, ErrorClass, PlanStep, Session,
    TurnItem, TurnStatus,
};

pub fn load_sessions() -> Vec<Session> {
    load_list().sessions
}

pub fn load_list() -> SessionList {
    load_owned(&hisyocode_core::sys::home_dir(), None)
}

pub(crate) fn load_owned(home: &Path, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> SessionList {
    SessionList::new(event_replay::list_thread_ids(home).iter()
        .filter_map(|id| load_thread(home, id, supervisor))
        .collect())
}

pub(crate) fn load_thread(home: &Path, id: &str, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> Option<Session> {
    let mut session = event_replay::replay_with_supervisor(home, id, supervisor).ok()?;
    if session.title.is_none() {
        session.title = hisyocode_core::titles::suggest(&session);
    }
    if session.agent == AgentKind::OpenCode && session.id.0 != id
        && session.turns.iter().any(|turn| turn.usage.is_none())
    {
        use hisyocode_core::agent::location::Location;
        let data_home = match session.location.as_ref() {
            Some(Location::Wsl { distro }) => hisyocode_core::agent::location::wsl_home(distro).ok().map(|home| {
                std::path::PathBuf::from(format!(r"\wsl.localhost\{}", distro))
                    .join(home.trim_start_matches('/')).join(".local/share")
            }),
            _ => Some(std::env::var_os("XDG_DATA_HOME").filter(|path| !path.is_empty())
                .map(std::path::PathBuf::from).unwrap_or_else(|| home.join(".local/share"))),
        };
        if let Some(path) = data_home.map(|base| base.join("opencode/opencode.db")).filter(|path| path.is_file()) {
            if let Err(error) = hisyocode_core::scan::read_opencode_usage(&path, &mut session) {
                hisyocode_core::dlog::err("app.owned.opencode-usage", &format!("thread={id} {error}"));
            }
        }
    }
    session.id.0 = id.to_owned();
    Some(session)
}

pub struct SessionList {
    pub sessions: Vec<Session>,
    pub selected: Option<usize>,
    detail: Option<(usize, Session)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DetailRequest {
    pub key: ThreadKey,
    id: String,
}

impl DetailRequest {
    pub fn load(&self, home: &Path, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> Option<Session> {
        load_thread(home, &self.id, supervisor)
    }
}

impl SessionList {
    pub fn new(sessions: Vec<Session>) -> Self {
        Self { sessions, selected: None, detail: None }
    }

    pub fn select(&mut self, index: usize) {
        if index < self.sessions.len() {
            if self.selected != Some(index) {
                self.detail = None;
            }
            self.selected = Some(index);
        }
    }

    pub(crate) fn detail_request(&self) -> Option<DetailRequest> {
        let session = self.sessions.get(self.selected?)?;
        let id = session.id.0.clone();
        Some(DetailRequest { key: ThreadKey::of(session), id })
    }

    pub(crate) fn has_detail(&self) -> bool {
        self.detail.as_ref().is_some_and(|(index, _)| self.selected == Some(*index))
    }

    pub(crate) fn take_detail(&mut self) -> Option<Session> {
        self.detail.take().map(|(_, detail)| detail)
    }

    pub(crate) fn set_detail(&mut self, detail: Session) {
        self.detail = self.selected.map(|index| (index, detail));
    }

    pub fn selected_session(&self) -> Option<&Session> {
        let index = self.selected?;
        match &self.detail {
            Some((loaded, detail)) if *loaded == index => Some(detail),
            _ => self.sessions.get(index),
        }
    }

    pub fn selected_session_mut(&mut self) -> Option<&mut Session> {
        let index = self.selected?;
        match &mut self.detail {
            Some((loaded, detail)) if *loaded == index => Some(detail),
            _ => self.sessions.get_mut(index),
        }
    }

    pub fn index_of(&self, key: &ThreadKey) -> Option<usize> {
        self.sessions.iter().position(|session| ThreadKey::of(session) == *key)
    }
}

pub(crate) fn session_detail(
    session: &Session,
    sessions: &[Session],
    expand_all: bool,
    find_hit: Option<(u32, usize)>,
    find_query: Option<&str>,
    expanded: &BTreeSet<(u32, usize)>,
    expanded_groups: &BTreeSet<(u32, usize)>,
    cx: &mut Context<crate::root::RootView>,
) -> impl IntoElement {
    let thread = ThreadKey::of(session);
    let theme = crate::theme::Theme::current();
    let mut body = div()
        .id("session-detail")
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.))
        .gap(crate::theme::SP_4);
    let children: Vec<_> = sessions.iter()
        .filter(|child| child.id != session.id && child.parent.as_ref() == Some(&session.id))
        .collect();
    if !children.is_empty() {
        body = body.child(wrapped_line(format!("サブ {}", children.len())));
    }
    for child in children {
        let key = ThreadKey::of(child);
        body = body.child(
            div().id(SharedString::from(format!("sub-{}", key.0))).cursor_pointer()
                .flex().items_center().justify_between().gap_2()
                .child(crate::theme::single_line(display_title(child).to_owned()).flex_1())
                .child(status_badge(row_status(child), theme))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.select_key(&key);
                    cx.notify();
                })),
        );
    }
    for turn in &session.turns {
        let interrupted = interrupted_message_index(turn);
        let mut items = turn.items.iter().enumerate()
            .filter(|(_, item)| shows_in_detail(item))
            .peekable();
        while let Some((index, item)) = items.next() {
            let key = (turn.index, index);
            let hit = find_hit == Some(key);
            if !tool_context_item(item) {
                body = append_turn_item(body, &thread, turn.index, index, item, theme, hit, find_query, expanded, interrupted == Some(index), cx);
                continue;
            }

            let mut context = vec![(index, item)];
            while let Some(entry) = items.next_if(|(_, item)| tool_context_item(item)) {
                context.push(entry);
            }
            let tool_count = context.iter().filter(|(_, item)| tool_kind(item).is_some()).count();
            let mut group = div().flex().flex_col().gap_1().w_full().min_w_0();
            if tool_count > 1 {
                let hit = find_hit.is_some_and(|(t, i)| t == turn.index
                    && context.iter().any(|(index, _)| *index == i));
                let open = hit || (expand_all ^ expanded_groups.contains(&key));
                let failed = context.iter()
                    .filter(|(_, item)| matches!(command_status_in_turn(item, &turn.status),
                        Some(CommandStatus::Failed(_) | CommandStatus::Rejected)))
                    .count();
                let summary = if failed == 0 { String::new() } else { format!("失敗 {failed} 件") };
                body = body.child(disclosure(
                    format!("tool-group-{}-{index}", turn.index),
                    open,
                    ">_",
                    format!("ツール {tool_count} 件"),
                    summary,
                    if failed > 0 { theme.danger } else { theme.fg[1] },
                    theme,
                    cx,
                    move |root| root.toggle_tool_group(key),
                ));
                if !open {
                    continue;
                }
                group = group.pl_3();
            }
            for (index, item) in context {
                let key = (turn.index, index);
                let hit = find_hit == Some(key);
                group = if tool_kind(item).is_some() {
                    group.child(tool_row(
                        key, item, &turn.status,
                        hit || (expand_all ^ expanded.contains(&key)),
                        hit, find_query, theme, cx,
                    ))
                } else {
                    append_turn_item(group, &thread, turn.index, index, item, theme, hit, find_query, expanded, false, cx)
                };
            }
            body = body.child(group);
        }
    }
    body
}

fn interrupted_message_index(turn: &hisyocode_core::session::Turn) -> Option<usize> {
    if turn.status != TurnStatus::Interrupted {
        return None;
    }
    let (index, item) = turn.items.iter().enumerate().rev()
        .find(|(_, item)| shows_in_detail(item) && !matches!(item, TurnItem::Error { .. }))?;
    matches!(item, TurnItem::AssistantMessage { .. }).then_some(index)
}

fn append_turn_item<E: ParentElement>(
    body: E,
    thread: &ThreadKey,
    turn: u32,
    item_index: usize,
    item: &TurnItem,
    theme: crate::theme::Theme,
    hit: bool,
    find_query: Option<&str>,
    expanded: &BTreeSet<(u32, usize)>,
    interrupted: bool,
    cx: &mut Context<crate::root::RootView>,
) -> E {
    match item {
        TurnItem::UserMessage { text } | TurnItem::AssistantMessage { text } => {
            use hisyocode_core::scan::{decode_message_entities, injected_user_turn};
            let mine = matches!(item, TurnItem::UserMessage { .. });
            let key = (turn, item_index);
            if let Some(label) = mine.then(|| injected_user_turn(text)).flatten() {
                let expanded = hit || expanded.contains(&key);
                let summary = text.split_once("<summary>").and_then(|(_, rest)| rest.split_once("</summary>"))
                    .and_then(|(summary, _)| summary.trim().lines().next())
                    .filter(|line| !line.is_empty())
                    .map_or_else(|| label.to_owned(), |line| format!("{label} · {}", decode_message_entities(line)));
                return body.child(div().w_full().min_w_0()
                    .child(disclosure(format!("system-note-{turn}-{item_index}"), expanded, "", summary,
                        String::new(), theme.fg[2], theme, cx, move |root| root.toggle_tool(turn, item_index)))
                    .when(expanded, |note| note.child(div().pl_4().text_color(rgb(theme.fg[1]))
                        .child(stacked_text(&decode_message_entities(text), theme, find_query)))));
            }
            let text = decode_message_entities(text);
            let speaker = if mine {
                "あなた"
            } else if interrupted {
                "アシスタント · 中断"
            } else {
                "アシスタント"
            };
            let selection = TranscriptText::new(TranscriptMessage(thread.clone(), turn, item_index), cx);
            let content = message_content(&text, key, theme, find_query, &selection);
            body.child(message_bubble(
                mine,
                is_short_message(&text),
                speaker_row(speaker, &text, turn, item_index, mine, theme, cx),
                mark_hit(selection.wrap(content, cx), hit, theme),
                theme,
            ))
        }
        other => match item_text(other) {
            Some(text) => body.child(mark_hit(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(if matches!(other, TurnItem::Error { .. }) {
                        theme.danger
                    } else {
                        theme.fg[1]
                    }))
                    .child(stacked_text(&text, theme, find_query)),
                hit,
                theme,
            )),
            None => body,
        },
    }
}

/// 一行で収まる短い発言。折り返さずに中身の幅で吹き出しを作る。
pub(crate) fn is_short_message(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && !text.contains('\n')
        && !text.contains('$')
        && !text.contains('`')
        && !text.starts_with('#')
        && !text.starts_with("- ")
        && text.chars().count() <= 40
}

fn message_content(
    text: &str,
    key: (u32, usize),
    theme: crate::theme::Theme,
    find_query: Option<&str>,
    selection: &TranscriptText,
) -> gpui::Div {
    if is_short_message(text) {
        selectable_prose(text.trim(), theme, find_query, Some(selection))
            .w_auto()
    } else {
        markdown_blocks(text, key, theme, find_query, selection)
    }
}

/// 自分の発言は右寄せの吹き出し、相手の発言は左寄せの本文。
fn message_bubble(
    mine: bool,
    short: bool,
    header: gpui::Div,
    content: gpui::Div,
    theme: crate::theme::Theme,
) -> gpui::Div {
    let bubble = div()
        .flex()
        .flex_col()
        .gap(crate::theme::SP_1)
        .max_w(gpui::relative(if mine { 0.88 } else { 1. }))
        .min_w(px(0.))
        // 長い発言は幅を決めてから折り返す（縮む箱のままだと高さを狭い幅で測ってしまう）。
        .when(!short || !mine, |bubble| bubble.w(gpui::relative(if mine { 0.88 } else { 1. })))
        .px(crate::theme::SP_3)
        .py(crate::theme::SP_2)
        .rounded(crate::theme::R_MD)
        .text_size(crate::theme::TEXT_BASE)
        .line_height(gpui::relative(1.55))
        .child(header)
        .child(content);
    // 相手の発言は囲まずに本文として置く（カードを重ねない）。自分の発言だけ控えめな面に載せる。
    let bubble = if mine {
        bubble.bg(rgb(theme.bg[2]))
    } else {
        bubble.px(px(0.))
    };
    div()
        .flex()
        .w_full()
        .min_w(px(0.))
        .when(mine, |row| row.justify_end())
        .child(bubble)
}

fn tool_context_item(item: &TurnItem) -> bool {
    tool_kind(item).is_some() || matches!(item, TurnItem::Reasoning { .. })
}

fn tool_kind(item: &TurnItem) -> Option<(&'static str, &'static str)> {
    match item {
        TurnItem::Command { .. } => Some((">_", "コマンド")),
        TurnItem::FileChange { .. } => Some(("±", "ファイル")),
        TurnItem::McpCall { .. } => Some(("◇", "MCP")),
        TurnItem::OtherTool { .. } => Some(("·", "ツール")),
        _ => None,
    }
}

fn command_status_in_turn(item: &TurnItem, turn_status: &TurnStatus) -> Option<CommandStatus> {
    let TurnItem::Command { exit_code, end, .. } = item else { return None };
    let status = hisyocode_core::tool_view::command_status(*exit_code, *end);
    Some(match status {
        CommandStatus::Running if !matches!(turn_status, TurnStatus::Running) => CommandStatus::Unknown,
        status => status,
    })
}

fn tool_row(
    key: (u32, usize),
    item: &TurnItem,
    turn_status: &TurnStatus,
    open: bool,
    hit: bool,
    find_query: Option<&str>,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let (turn, index) = key;
    let (icon, kind) = tool_kind(item).expect("tool row");
    let status = command_status_in_turn(item, turn_status);
    let (label, color) = match status.as_ref() {
        Some(CommandStatus::Running) => ("実行中".into(), theme.info),
        Some(CommandStatus::Exited(_) | CommandStatus::Succeeded) => ("成功".into(), theme.fg[1]),
        Some(CommandStatus::Failed(Some(code))) => (format!("失敗 exit {code}"), theme.danger),
        Some(CommandStatus::Failed(None)) => ("失敗".into(), theme.danger),
        Some(CommandStatus::Rejected) => ("拒否".into(), theme.danger),
        Some(CommandStatus::Unknown) | None => (String::new(), theme.fg[1]),
    };
    let (title, output) = match item {
        TurnItem::Command { command, output, .. } => (command.clone(), output.as_deref()),
        _ => (item_text(item).unwrap_or_default(), None),
    };
    let summary = match output {
        Some(text) if label.is_empty() => format!("{} 行", text.lines().count()),
        Some(text) => format!("{label} · {} 行", text.lines().count()),
        None => label,
    };
    let first_line = title.lines().next().filter(|line| !line.is_empty()).unwrap_or(kind);
    let preview = if title.lines().nth(1).is_some() { format!("{first_line}…") } else { first_line.to_owned() };
    let mut row = div().flex().flex_col().gap_1().w_full().min_w_0().rounded(crate::theme::R_SM)
        .bg(rgb(theme.log))
        .child(disclosure(
            format!("tool-toggle-{turn}-{index}"), open, icon, preview, summary, color, theme, cx,
            move |root| root.toggle_tool(turn, index),
        ));
    if open {
        row = row.child(code_block(format!("tool-command-{turn}-{index}"), None, &title, theme, find_query, None));
        if let Some(output) = output.filter(|output| !output.is_empty()) {
            row = row.child(code_block(format!("tool-output-{turn}-{index}"), None, output, theme, find_query, None));
        }
    }
    mark_hit(row, hit, theme)
}

fn disclosure(
    id: String,
    open: bool,
    icon: &'static str,
    title: String,
    summary: String,
    color: u32,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
    toggle: impl Fn(&mut crate::root::RootView) + Copy + 'static,
) -> gpui::Stateful<gpui::Div> {
    let group = id.starts_with("tool-group-");
    div().id(SharedString::from(id))
        .debug_selector(move || if group { "tool-group" } else if icon.is_empty() { "system-note" } else { "tool-row" }.into())
        .key_context("tool-disclosure")
        .tab_index(0)
        .cursor_pointer()
        .flex().items_center().gap_2().w_full().min_w_0()
        .px(crate::theme::SP_2_5).py(crate::theme::SP_1)
        .rounded(crate::theme::R_SM)
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .hover(move |style| style.bg(rgb(theme.bg[2])))
        .focus(move |style| style.bg(rgb(theme.bg[2])).text_color(rgb(theme.accent)))
        .child(div().flex_shrink_0().child(if open { "▾" } else { "▸" }))
        .when(!icon.is_empty(), |row| row.child(div().flex_shrink_0().child(icon)))
        .child(crate::theme::single_line(title).flex_1())
        .when(!summary.is_empty(), |row| row.child(div().flex_shrink_0().whitespace_nowrap()
            .text_color(rgb(color)).child(SharedString::from(summary))))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            toggle(root);
            cx.notify();
        }))
        .on_key_down(cx.listener(move |root, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
                toggle(root);
                cx.stop_propagation();
                cx.notify();
            }
        }))
}

fn speaker_row(
    label: &str,
    text: &str,
    turn: u32,
    item_index: usize,
    mine: bool,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let cited = text.to_string();
    div()
        .flex()
        .items_center()
        .gap_2()
        .w_full()
        .min_w(px(0.))
        .text_size(crate::theme::TEXT_MICRO)
        .child(speaker_label(label, theme))
        .when(mine, |row| row.child(div().id(SharedString::from(format!("edit-from-{turn}-{item_index}")))
            .flex_shrink_0().cursor_pointer().text_color(rgb(theme.fg[2]))
            .hover(|style| style.text_color(rgb(theme.fg[0])))
            .child("ここから編集")
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.edit_from_turn(turn).err();
                cx.notify();
            }))))
        .child(
            div()
                .id(SharedString::from(format!("cite-{turn}-{item_index}")))
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_color(rgb(theme.fg[2]))
                .hover(|style| style.text_color(rgb(theme.fg[0])))
                .child(SharedString::from("引用"))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.composer.cite(&cited);
                    this.focus = crate::root::Focus::Composer;
                    cx.notify();
                })),
        )
}

fn mark_hit(block: gpui::Div, hit: bool, theme: crate::theme::Theme) -> gpui::Div {
    if hit {
        div()
            .border_1()
            .border_color(rgb(theme.ring))
            .rounded(crate::theme::R_MD)
            .p(crate::theme::SP_1)
            .w_full()
            .min_w(px(0.))
            .child(block)
    } else {
        block
    }
}


fn speaker_label(label: &str, theme: crate::theme::Theme) -> gpui::Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .whitespace_nowrap()
        .text_color(rgb(theme.fg[2]))
        .child(SharedString::from(label.to_string()))
}

fn wrapped_line(text: String) -> gpui::Div {
    stacked_text(&text, crate::theme::Theme::current(), None)
}

fn highlight_line(
    line: &str,
    theme: crate::theme::Theme,
    find_query: Option<&str>,
    selection: Option<&TranscriptText>,
) -> gpui::Div {
    let text = gpui::StyledText::new(if line.is_empty() { " ".to_owned() } else { line.to_owned() })
        .with_highlights(text_highlights(line, theme, find_query));
    let layout = text.layout().clone();
    div().relative().w_full().min_w_0().whitespace_normal().child(text)
        .when_some(selection, |row, selection| row.child(selection.span(line).styled(layout)))
}

pub(crate) fn prose_line(line: &str, theme: crate::theme::Theme, find_query: Option<&str>) -> gpui::Div {
    selectable_prose(line, theme, find_query, None)
}

fn selectable_prose(
    line: &str, theme: crate::theme::Theme, find_query: Option<&str>, selection: Option<&TranscriptText>,
) -> gpui::Div {
    let prose = crate::prose::Prose::new(line, text_highlights(line, theme, find_query));
    let prose = if let Some(selection) = selection {
        prose.selectable(selection.span(line))
    } else {
        prose
    };
    div().w_full().min_w_0().whitespace_normal().child(prose)
}

fn text_highlights(
    line: &str, theme: crate::theme::Theme, query: Option<&str>,
) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
    use hisyocode_core::search::{match_spans, Query};

    let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) else {
        return Vec::new();
    };
    let highlight = gpui::HighlightStyle {
        background_color: Some(crate::theme::Theme::tint(theme.warn).into()),
        ..Default::default()
    };
    match_spans(line, &Query::parse(query)).into_iter()
        .map(|(start, end)| (start..end, highlight)).collect()
}

pub(crate) fn stacked_text(text: &str, theme: crate::theme::Theme, find_query: Option<&str>) -> gpui::Div {
    selectable_stacked(text, theme, find_query, None)
}

fn selectable_stacked(
    text: &str, theme: crate::theme::Theme, find_query: Option<&str>, selection: Option<&TranscriptText>,
) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.))
        .children(text.split('\n').enumerate().map(|(index, line)| {
            if let Some(selection) = selection.filter(|_| index > 0) {
                selection.separator("\n");
            }
            selectable_prose(line, theme, find_query, selection)
        }))
}

fn markdown_blocks(
    text: &str,
    (turn, item): (u32, usize),
    theme: crate::theme::Theme,
    find_query: Option<&str>,
    selection: &TranscriptText,
) -> gpui::Div {
    use hisyocode_core::markdown::Block;
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(crate::theme::SP_2)
        .children(hisyocode_core::markdown::parse(text).into_iter().enumerate().map(
            |(index, block)| {
                if index > 0 {
                    selection.separator("\n\n");
                }
                match block {
                    Block::Heading { level, text } => math_paragraph(&text, theme, find_query, selection)
                        .mt_1()
                        .text_size(if level <= 2 { crate::theme::TEXT_LG } else { crate::theme::TEXT_BASE })
                        .font_weight(FontWeight::BOLD),
                    Block::Paragraph(text) => math_paragraph(&text, theme, find_query, selection),
                    Block::List(items) => markdown_list(items.into_iter().map(|item| ("•".into(), item)), theme, find_query, selection),
                    Block::OrderedList(items) => markdown_list(items, theme, find_query, selection),
                    Block::Code { lang, text } => {
                        code_block(format!("code-{turn}-{item}-{index}"), lang, &text, theme, find_query, Some(selection))
                    }
                    Block::Math { text, .. } => selection.span(&text).atom(display_math(&text, theme)),
                }
            },
        ))
}

fn markdown_list(
    items: impl IntoIterator<Item = (String, String)>,
    theme: crate::theme::Theme,
    find_query: Option<&str>,
    selection: &TranscriptText,
) -> gpui::Div {
    div().flex().flex_col().w_full().min_w_0().gap_1().pl_2()
        .children(items.into_iter().enumerate().map(|(index, (marker, item))| {
            if index > 0 {
                selection.separator("\n");
            }
            let marker_span = selection.span(&marker);
            selection.separator(" ");
            div().flex().items_start().gap_2().w_full().min_w_0()
                .child(marker_span.atom(div().flex_shrink_0().text_color(rgb(theme.fg[1])).child(marker)))
                .child(math_paragraph(&item, theme, find_query, selection).flex_1())
        }))
}

fn code_block(
    id: String,
    lang: Option<String>,
    text: &str,
    theme: crate::theme::Theme,
    find_query: Option<&str>,
    selection: Option<&TranscriptText>,
) -> gpui::Div {
    let mut block = div()
        .flex().flex_col().w_full().min_w_0()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.log))
        .text_size(crate::theme::TEXT_XS)
        .font_family(crate::theme::font_mono());
    if let Some(lang) = lang.filter(|name| !name.is_empty()) {
        block = block.child(div().px_3().pt_2().text_color(rgb(theme.fg[2])).child(lang));
    }
    let mut scroll = div().id(SharedString::from(id))
        .debug_selector(|| "transcript-code".into())
        .flex().w_full().min_w_0()
        .overflow_x_scroll();
    scroll.style().restrict_scroll_to_axis = Some(true);
    block.child(scroll.child(
        div().id("code-text").debug_selector(|| "transcript-code-text".into())
            .flex().flex_col().flex_shrink_0().min_w(gpui::relative(1.)).px_3().py_2()
            .children(text.split('\n').enumerate().map(|(index, line)| {
                if let Some(selection) = selection.filter(|_| index > 0) {
                    selection.separator("\n");
                }
                highlight_line(line, theme, find_query, selection).whitespace_nowrap().w_auto()
            })),
    ))
}

/// 会話の本文に出すか。計画は計画カード側だけに出す（本文と二重にしない）。
pub fn shows_in_detail(item: &TurnItem) -> bool {
    !matches!(item, TurnItem::Plan { .. } | TurnItem::ProviderSubagent(_) | TurnItem::Attachment { .. })
}

pub fn item_text(item: &TurnItem) -> Option<String> {

    match item {
        TurnItem::UserMessage { text }
        | TurnItem::AssistantMessage { text }
        | TurnItem::Reasoning { text } => Some(text.clone()),
        TurnItem::Command {
            command,
            exit_code,
            output,
            end,
        } => Some(command_text(command, *exit_code, output, *end)),
        TurnItem::FileChange {
            path,
            additions,
            deletions,
        } => Some(file_change_text(path, *additions, *deletions)),
        TurnItem::Plan { steps } => Some(plan_text(steps)),
        TurnItem::Error { class, message } => Some(error_text(class, message)),
        TurnItem::McpCall { server, tool } => Some(format!("{server} / {tool}")),
        TurnItem::OtherTool { name } => Some(name.clone()),
        TurnItem::Subagent { .. } | TurnItem::ProviderSubagent(_) | TurnItem::Attachment { .. } => None,
    }
}

fn command_text(command: &str, exit_code: Option<i32>, output: &Option<String>, end: hisyocode_core::session::CommandEnd) -> String {
    let status = hisyocode_core::tool_view::command_status(exit_code, end);
    hisyocode_core::tool_view::full_text(command, &status, output)
}


fn file_change_text(path: &Path, additions: Option<u32>, deletions: Option<u32>) -> String {
    let mut text = path.display().to_string();
    if let Some(additions) = additions {
        text.push_str(&format!(" +{additions}"));
    }
    if let Some(deletions) = deletions {
        text.push_str(&format!(" -{deletions}"));
    }
    text
}


fn math_paragraph(text: &str, theme: crate::theme::Theme, find_query: Option<&str>, selection: &TranscriptText) -> gpui::Div {
    use hisyocode_core::markdown::MathPart;
    let parts = hisyocode_core::markdown::math_parts(text);
    if !parts.iter().any(|part| matches!(part, MathPart::Math { .. })) {
        let text: String = parts
            .into_iter()
            .map(|part| match part {
                MathPart::Text(body) => body,
                MathPart::Math { text, .. } => text,
            })
            .collect();
        return selectable_stacked(&text, theme, find_query, Some(selection));
    }
    let mut col = div().flex().flex_col().w_full().min_w(px(0.));
    let mut inline: Option<gpui::Div> = None;
    for (index, part) in parts.into_iter().enumerate() {
        match part {
            MathPart::Text(body) if body.is_empty() => {}
            MathPart::Text(body) => {
                for (line_i, line) in body.split('\n').enumerate() {
                    if line_i > 0 {
                        selection.separator("\n");
                        col = flush_math_inline(col, &mut inline);
                    }
                    if !line.is_empty() {
                        inline = Some(push_math_inline(
                            inline,
                            div()
                                .id(SharedString::from(format!("math-text-{index}-{line_i}")))
                                .max_w_full().min_w(px(0.))
                                .child(selectable_prose(line, theme, find_query, Some(selection))),
                        ));
                    }
                }
            }
            MathPart::Math { display, text: body } => {
                if body.is_empty() {
                    continue;
                }
                if display {
                    selection.separator("\n");
                }
                let expr = selection.span(&body).atom(math_view(&hisyocode_core::math::parse_tex(&body), theme));
                if display {
                    selection.separator("\n");
                    col = flush_math_inline(col, &mut inline);
                    col = col.child(
                        div()
                            .id(SharedString::from(format!("math-display-{index}")))
                            .flex()
                            .justify_center()
                            .w_full()
                            .overflow_x_scroll()
                            .child(expr),
                    );
                } else {
                    inline = Some(push_math_inline(
                        inline,
                        div()
                            .id(SharedString::from(format!("math-inline-{index}")))
                            .child(expr),
                    ));
                }
            }
        }
    }
    flush_math_inline(col, &mut inline)
}

fn push_math_inline(inline: Option<gpui::Div>, child: impl IntoElement) -> gpui::Div {
    inline
        .unwrap_or_else(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .w_full()
                .min_w(px(0.))
        })
        .child(child)
}

fn flush_math_inline(col: gpui::Div, inline: &mut Option<gpui::Div>) -> gpui::Div {
    match inline.take() {
        Some(row) => col.child(row),
        None => col,
    }
}

fn display_math(text: &str, theme: crate::theme::Theme) -> gpui::Div {
    if text.is_empty() {
        return div();
    }
    div()
        .flex()
        .justify_center()
        .w_full()
        .child(math_view(&hisyocode_core::math::parse_tex(text), theme))
}

fn math_view(expr: &hisyocode_core::math::MathExpr, theme: crate::theme::Theme) -> gpui::Div {
    math_nodes(expr, theme)
        .font_family(crate::theme::font_mono())
        .text_color(rgb(theme.fg[0]))
}

fn math_nodes(expr: &hisyocode_core::math::MathExpr, theme: crate::theme::Theme) -> gpui::Div {
    use hisyocode_core::math::MathExpr;
    let color = rgb(theme.fg[0]);
    let leaf = |s: &str, italic: bool| {
        let mut el = div().text_color(color).child(SharedString::from(s.to_string()));
        if italic {
            el = el.italic();
        }
        el
    };
    match expr {
        MathExpr::Row(items) => {
            let mut children = Vec::new();
            for (i, item) in items.iter().enumerate() {
                if i > 0
                    && matches!(items[i - 1], MathExpr::Function(_))
                    && matches!(
                        item,
                        MathExpr::Ident(_)
                            | MathExpr::Number(_)
                            | MathExpr::Frac { .. }
                            | MathExpr::Sqrt { .. }
                            | MathExpr::SubSup { .. }
                    )
                {
                    children.push(leaf(" ", false));
                }
                children.push(math_nodes(item, theme));
            }
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .children(children)
        }
        MathExpr::Ident(s) => leaf(s, true),
        MathExpr::Number(s)
        | MathExpr::Operator(s)
        | MathExpr::Function(s)
        | MathExpr::Roman(s)
        | MathExpr::Space(s) => leaf(s, false),
        MathExpr::SubSup { base, sub, sup } => {
            let mut row = div().flex();
            row = match (sub.is_some(), sup.is_some()) {
                (true, false) => row.items_end(),
                (false, true) => row.items_start(),
                _ => row.items_center(),
            };
            row = row.child(math_nodes(base, theme));
            if sub.is_some() || sup.is_some() {
                let mut scripts = div().flex().flex_col();
                if let Some(sup) = sup {
                    scripts = scripts.child(
                        math_nodes(sup, theme).text_size(crate::theme::TEXT_MICRO),
                    );
                }
                if let Some(sub) = sub {
                    scripts = scripts.child(
                        math_nodes(sub, theme).text_size(crate::theme::TEXT_MICRO),
                    );
                }
                row = row.child(scripts);
            }
            row
        }
        MathExpr::Frac { num, den } => div()
            .flex()
            .flex_col()
            .items_center()
            .child(
                math_nodes(num, theme)
                    .border_b_1()
                    .border_color(rgb(theme.fg[0])),
            )
            .child(math_nodes(den, theme)),
        MathExpr::Sqrt { index, body } => {
            let mut row = div().flex().items_center();
            if let Some(index) = index {
                row = row.child(math_nodes(index, theme).text_size(crate::theme::TEXT_MICRO));
            }
            row.child(SharedString::from("√")).child(
                math_nodes(body, theme)
                    .border_t_1()
                    .border_color(rgb(theme.fg[0])),
            )
        }
    }
}

pub(crate) fn markdown_visible_text(text: &str) -> String {
    use hisyocode_core::markdown::Block;
    let mut out = String::new();
    for block in hisyocode_core::markdown::parse(text) {
        if !out.is_empty() {
            out.push('\n');
        }
        match block {
            Block::Heading { text, .. } | Block::Paragraph(text) => {
                out.push_str(&hisyocode_core::markdown::plain_with_math(&text));
            }
            Block::List(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push('・');
                    out.push_str(&hisyocode_core::markdown::plain_with_math(item));
                }
            }
            Block::OrderedList(items) => {
                for (i, (number, item)) in items.into_iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str(&number);
                    out.push(' ');
                    out.push_str(&hisyocode_core::markdown::plain_with_math(&item));
                }
            }
            Block::Code { text, .. } => out.push_str(&text),
            Block::Math { text, .. } => out.push_str(&hisyocode_core::math::plain(&text)),
        }
    }
    out
}

fn plan_text(steps: &[PlanStep]) -> String {
    hisyocode_core::plan_card::format(steps)
}

fn error_text(class: &ErrorClass, message: &str) -> String {
    let label = error_class_label(class);
    if message.is_empty() {
        label.to_string()
    } else {
        format!("{label} {message}")
    }
}

fn error_class_label(class: &ErrorClass) -> &'static str {
    match class {
        ErrorClass::UsageLimit => "usage_limit",
        ErrorClass::Provider => "provider",
        ErrorClass::Transport => "transport",
        ErrorClass::Permission => "permission",
        ErrorClass::Unknown => "unknown",
    }
}

pub(crate) fn runtime_name(agent: &AgentKind) -> &str {
    match agent {
        AgentKind::Codex => "codex",
        AgentKind::Claude => "claude",
        AgentKind::Cursor => "cursor",
        AgentKind::Grok => "grok",
        AgentKind::OpenCode => "opencode",
        AgentKind::Devin => "devin",
        AgentKind::Other(name) => name,
    }
}

pub fn agent_label(kind: &AgentKind) -> String {
    match kind {
        AgentKind::Codex => "Codex".into(),
        AgentKind::Claude => "Claude".into(),
        AgentKind::Cursor => "Cursor".into(),
        AgentKind::Grok => "Grok".into(),
        AgentKind::OpenCode => "OpenCode".into(),
        AgentKind::Devin => "Devin".into(),
        AgentKind::Other(name) => crate::live::provider_label(name).to_owned(),
    }
}

pub fn repo_label(session: &Session) -> String {
    session
        .cwd
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .map(|name| name.to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "—".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionReason {
    Pending { approvals: usize, questions: usize },
    UsageLimit,
    Failure,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Attention(AttentionReason),
    Running,
    Completed,
}

impl RowStatus {
    pub(crate) fn pending(approvals: usize, questions: usize) -> Option<Self> {
        (approvals > 0 || questions > 0)
            .then_some(Self::Attention(AttentionReason::Pending { approvals, questions }))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Attention(_) => "要対応",
            Self::Running => "実行中",
            Self::Completed => "完了",
        }
    }

    pub fn reason(self) -> Option<String> {
        match self {
            Self::Attention(AttentionReason::Pending { approvals, questions }) => Some(match (approvals, questions) {
                (0, questions) => format!("質問 {questions}"),
                (approvals, 0) => format!("承認 {approvals}"),
                _ => format!("承認 {approvals} · 質問 {questions}"),
            }),
            Self::Attention(AttentionReason::UsageLimit) => Some("利用上限".into()),
            Self::Attention(AttentionReason::Failure) => Some("失敗".into()),
            Self::Attention(AttentionReason::Disconnected) => Some("切断".into()),
            _ => None,
        }
    }

    pub fn text(self) -> String {
        match self.reason() {
            Some(reason) => format!("{} · {reason}", self.label()),
            None => self.label().into(),
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Self::Attention(_) => 0,
            Self::Running => 1,
            Self::Completed => 2,
        }
    }

    pub fn tone(self) -> crate::theme::StatusTone {
        use crate::theme::StatusTone;
        match self {
            Self::Attention(AttentionReason::Failure | AttentionReason::Disconnected) => StatusTone::Error,
            Self::Attention(_) => StatusTone::Watching,
            Self::Running => StatusTone::Running,
            Self::Completed => StatusTone::Idle,
        }
    }
}

fn pending_counts(session: &Session) -> (usize, usize) {
    let questions = session.pending_approvals.iter().filter(|item| item.kind == ApprovalKind::UserInput).count();
    (session.pending_approvals.len() - questions, questions)
}

pub fn row_status(session: &Session) -> RowStatus {
    let (approvals, questions) = pending_counts(session);
    RowStatus::pending(approvals, questions).unwrap_or_else(|| match last_turn_status(session) {
        TurnStatus::WaitingApproval => RowStatus::Attention(AttentionReason::Pending { approvals: 1, questions: 0 }),
        TurnStatus::Failed(ErrorClass::UsageLimit) => RowStatus::Attention(AttentionReason::UsageLimit),
        TurnStatus::Failed(ErrorClass::Transport) => RowStatus::Attention(AttentionReason::Disconnected),
        TurnStatus::Failed(_) => RowStatus::Attention(AttentionReason::Failure),
        TurnStatus::Running => RowStatus::Running,
        _ => RowStatus::Completed,
    })
}

pub(crate) fn thread_tree(sessions: &[Session], visible: &BTreeSet<ThreadKey>) -> (
    BTreeMap<ThreadKey, ThreadKey>, BTreeMap<ThreadKey, Vec<ThreadKey>>,
) {
    let ids: std::collections::HashMap<_, _> = sessions.iter()
        .map(|session| (&session.id, ThreadKey::of(session)))
        .collect();
    let mut parents = BTreeMap::new();
    let mut children: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut ordered: Vec<_> = sessions.iter().map(|session| (ThreadKey::of(session), session))
        .filter(|(key, _)| visible.contains(key)).collect();
    ordered.sort_by_key(|(_, session)| std::cmp::Reverse(session.updated_at));
    for (key, session) in ordered {
        let parent = session.parent.as_ref()
            .filter(|id| *id != &session.id)
            .and_then(|id| ids.get(id));
        let Some(parent) = parent.filter(|key| visible.contains(*key)) else { continue };
        let mut ancestor = parent;
        while ancestor != &key {
            let Some(next) = parents.get(ancestor) else { break };
            ancestor = next;
        }
        if ancestor != &key {
            parents.insert(key.clone(), parent.clone());
            children.entry(parent.clone()).or_default().push(key);
        }
    }
    (parents, children)
}

pub(crate) fn rollup_status(
    key: &ThreadKey,
    children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
    own_status: &impl Fn(&ThreadKey) -> RowStatus,
) -> RowStatus {
    let own = own_status(key);
    std::iter::once(own)
        .chain(children.get(key).into_iter().flatten().map(|child| rollup_status(child, children, own_status)))
        .min_by_key(|status| status.priority())
        .unwrap_or(own)
}

pub(crate) const STATUS_SLOT: gpui::Pixels = px(54.);

pub(crate) fn status_badge(status: RowStatus, theme: crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("status-badge")
        .debug_selector(|| "status-badge".into())
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap(crate::theme::SP_1_5)
        .text_size(crate::theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .child(crate::theme::dot(theme.status_bar(status.tone())))
        .child(crate::theme::single_line(status.label()).id("status-label")
            .debug_selector(|| "status-label".into()))
        .when_some(status.reason(), |badge, reason| badge.tooltip(crate::theme::tooltip(reason)))
}

pub fn display_title(session: &Session) -> &str {
    match session.title.as_deref() {
        Some(title) if !title.is_empty() => title,
        _ => "無題",
    }
}

pub fn last_turn_status(session: &Session) -> TurnStatus {
    session
        .turns
        .last()
        .map(|turn| turn.status.clone())
        .unwrap_or(TurnStatus::Unknown)
}

pub fn model_text(session: &Session, name: &str) -> String {
    let name = Some(name).filter(|name| !name.is_empty());
    let effort = session
        .model
        .effort
        .as_ref()
        .map(crate::composer::effort_label)
        .filter(|text| !text.is_empty());
    match (name, effort) {
        (Some(name), Some(effort)) => format!("{name} {effort}"),
        (Some(name), None) => name.to_string(),
        (None, Some(effort)) => effort,
        (None, None) => String::new(),
    }
}

pub fn usage_text(session: &Session) -> String {
    let usage = &session.usage;
    let any_nonzero = usage.input != 0
        || usage.cached_input != 0
        || usage.cache_write != 0
        || usage.output != 0
        || usage.reasoning != 0;
    if !any_nonzero {
        return String::new();
    }
    let mut parts = Vec::new();
    if usage.input != 0 {
        parts.push(format!("入力 {}", usage.input));
    }
    if usage.cached_input != 0 {
        parts.push(format!("キャッシュ読込 {}", usage.cached_input));
    }
    if usage.cache_write != 0 {
        parts.push(format!("キャッシュ書込 {}", usage.cache_write));
    }
    if usage.output != 0 {
        parts.push(format!("出力 {}", usage.output));
    }
    if usage.reasoning != 0 {
        parts.push(format!("推論 {}", usage.reasoning));
    }
    parts.join("・")
}

pub fn context_text(session: &Session) -> String {
    let Some(context) = &session.context else {
        return String::new();
    };
    match context.max {
        Some(max) => format!("使用 {} / 上限 {}", context.used, max),
        None => format!("使用 {}", context.used),
    }
}

pub fn pending_count(session: &Session) -> usize {
    session.pending_approvals.len()
}

pub fn approval_lines(session: &Session) -> Vec<String> {
    session
        .pending_approvals
        .iter()
        .map(|approval| {
            format!(
                "{} {}  今回のみ / 常に許可 / 拒否",
                approval_kind_label(&approval.kind),
                approval.detail
            )
        })
        .collect()
}

fn approval_kind_label(kind: &ApprovalKind) -> &'static str {
    match kind {
        ApprovalKind::Command => "コマンド",
        ApprovalKind::FilePatch => "ファイル",
        ApprovalKind::Permissions => "権限",
        ApprovalKind::UserInput => "入力",
    }
}

impl Render for SessionList {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::theme::Theme::current();
        let sessions: BTreeMap<_, _> = self.sessions.iter().map(|session| (ThreadKey::of(session), session)).collect();
        let (_, children) = thread_tree(&self.sessions, &sessions.keys().cloned().collect());
        let own_status = |key: &ThreadKey| row_status(sessions[key]);
        let mut rows: Vec<_> = sessions.iter()
            .map(|(key, session)| (rollup_status(key, &children, &own_status), *session)).collect();
        rows.sort_by_key(|(status, _)| status.priority());
        div().flex().flex_col().children(rows.into_iter().map(|(status, session)| {
            div().flex().items_center().justify_between().gap_2().px_4().py_2()
                .child(div().min_w(px(0.)).flex().flex_col()
                    .child(div().truncate().child(display_title(session).to_owned()))
                    .child(div().truncate().text_size(crate::theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[1]))
                        .child(format!("{} · {}", repo_label(session), agent_label(&session.agent)))))
                .child(status_badge(status, theme))
        }))
    }
}

#[cfg(test)]
mod tool_filter_tests {
    use super::*;
    use hisyocode_core::session::PlanStepStatus;

    #[test]
    fn short_messages_keep_their_width_and_long_ones_wrap() {
        assert!(is_short_message("ビルドして結果を見せて。"));
        assert!(!is_short_message("式 $a^2$ も確かめて"));
        assert!(!is_short_message("一行目\n二行目"));
        assert!(!is_short_message(&"長".repeat(41)));
        assert!(!is_short_message("   "));
    }

    #[test]
    fn interrupted_label_targets_only_the_last_partial_reply() {
        let mut session = crate::root::test_session("partial", "中断の例", TurnStatus::Interrupted);
        let turn = &mut session.turns[0];
        turn.items = vec![
            TurnItem::AssistantMessage { text: "前の返答".into() },
            TurnItem::UserMessage { text: "次の質問".into() },
            TurnItem::AssistantMessage { text: "`".into() },
        ];
        assert_eq!(interrupted_message_index(turn), Some(2));
        turn.status = TurnStatus::Completed;
        assert_eq!(interrupted_message_index(turn), None);
        turn.status = TurnStatus::Interrupted;
        turn.items.pop();
        assert_eq!(interrupted_message_index(turn), None);
    }

    #[test]
    fn markdown_visible_text_renders_math_in_paragraphs_and_lists() {
        let para = markdown_visible_text("式は $a^2 + b^2 = c^2$");
        assert!(!para.contains("$a^2"), "{para}");
        assert!(para.contains('²'), "{para}");

        let list = markdown_visible_text("- 式は正しい: $a^2 + b^2 = c^2$");
        assert!(!list.contains("$a^2"), "{list}");
        assert!(list.contains('²'), "{list}");

        let code = markdown_visible_text("```rs\n$x$\n```");
        assert!(code.contains("$x$"), "{code}");

        let heading = markdown_visible_text("# 式 $a^2$");
        assert!(!heading.contains("$a^2"), "{heading}");
        assert!(heading.contains('²'), "{heading}");

        let fence = markdown_visible_text("```math\na^2\n```");
        assert!(fence.contains('²'), "{fence}");
        assert!(!fence.contains('$'), "{fence}");

        let escaped = markdown_visible_text(r"cost is \$5");
        assert!(escaped.contains("$5"), "{escaped}");
        assert!(!escaped.contains('\\'), "{escaped}");
    }

    #[test]
    fn only_unfinished_commands_in_a_running_turn_are_running() {
        use hisyocode_core::session::CommandEnd;
        let command = |exit_code, end| TurnItem::Command {
            command: "git diff".into(),
            exit_code,
            output: Some("output".into()),
            end,
        };
        let unacknowledged = command(None, CommandEnd::Unspecified);
        assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Running), Some(CommandStatus::Running));
        assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Completed), Some(CommandStatus::Unknown));
        assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Interrupted), Some(CommandStatus::Unknown));
        assert_eq!(command_status_in_turn(&command(None, CommandEnd::Finished), &TurnStatus::Running), Some(CommandStatus::Unknown));
        assert_eq!(command_status_in_turn(&command(Some(0), CommandEnd::Finished), &TurnStatus::Running), Some(CommandStatus::Exited(0)));
        assert_eq!(command_status_in_turn(&command(Some(1), CommandEnd::Failed), &TurnStatus::Running), Some(CommandStatus::Failed(Some(1))));
    }

    #[test]
    fn plan_is_kept_for_search_but_not_shown_in_the_body() {
        let plan = TurnItem::Plan {
            steps: vec![PlanStep {
                text: "調べる".into(),
                status: PlanStepStatus::InProgress,
            }],
        };
        assert!(!shows_in_detail(&plan));
        let text = item_text(&plan).expect("find 用の本文は残す");
        assert!(text.contains("計画") && text.contains("[進行中] 調べる"), "{text}");
        assert!(shows_in_detail(&TurnItem::UserMessage { text: "直して".into() }));
    }
}
