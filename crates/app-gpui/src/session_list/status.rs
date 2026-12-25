use super::*;

pub(crate) fn runtime_name(agent: &AgentKind) -> &str {
    agent.runtime_name()
}

pub fn agent_label(kind: &AgentKind) -> String {
    match kind {
        AgentKind::Codex => "Codex".into(),
        AgentKind::Claude => "Claude".into(),
        AgentKind::Cursor => "Cursor".into(),
        AgentKind::Grok => "Grok".into(),
        AgentKind::OpenCode => "OpenCode".into(),
        AgentKind::Devin => "Devin".into(),
        AgentKind::DeepSeek => "DeepSeek".into(),
        AgentKind::Sakana => "Sakana Code".into(),
        AgentKind::Other(name) => crate::live::provider_label(name).to_owned(),
    }
}

pub(crate) fn join_meta(parts: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut text = String::new();
    for part in parts {
        let part = part.as_ref();
        if part.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push_str(" · ");
        }
        text.push_str(part);
    }
    text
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
    Stopped,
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
            Self::Attention(_) => hisyocode_core::session::thread_status_label("attention"),
            Self::Running => hisyocode_core::session::thread_status_label("running"),
            Self::Completed => hisyocode_core::session::thread_status_label("completed"),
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
            Self::Attention(AttentionReason::Stopped) => Some("停止".into()),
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

pub(super) fn pending_counts(session: &Session) -> (usize, usize) {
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

/// `launchers` はエージェントが始めたスレッドと、その始めた側。
/// プロバイダーの親が一覧にないときだけ、始めた側を親にする。
pub(crate) fn thread_tree(
    sessions: &[Session], visible: &BTreeSet<ThreadKey>, launchers: &BTreeMap<ThreadKey, ThreadKey>,
) -> (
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
            .and_then(|id| ids.get(id))
            .filter(|key| visible.contains(*key))
            .or_else(|| launchers.get(&key).filter(|parent| visible.contains(*parent)));
        let Some(parent) = parent else { continue };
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

pub(crate) fn status_badge(status: RowStatus, theme: crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
    status_badge_label(status, status.label(), theme)
}

pub(crate) fn status_badge_label(status: RowStatus, label: &'static str, theme: crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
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
        .child(crate::theme::single_line(label).id("status-label")
            .debug_selector(|| "status-label".into()))
        .when_some(status.reason(), |badge, reason| badge.tooltip(crate::theme::tooltip(reason)))
}

pub(crate) fn sidebar_attention(status: RowStatus, theme: crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
    let color = theme.status_bar(status.tone());
    div().id("status-badge").flex().items_center().justify_end().flex_shrink_0()
        .debug_selector(|| "status-badge".into())
        .gap(crate::theme::SP_1).text_size(crate::theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .child(crate::theme::dot(color).id("status-dot")
            .transition_colors(crate::theme::MOTION_DELIBERATE, crate::theme::ease_out,
                |cx| !crate::theme::reduce_motion(cx)))
        .child(crate::theme::single_line(status.label()).id("status-label")
            .debug_selector(|| "status-label".into()))
        .tooltip(crate::theme::tooltip(status.text()))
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
    token_usage_text(&session.usage)
}

pub(crate) fn token_usage_text(usage: &hisyocode_core::session::TokenUsage) -> String {
    use hisyocode_core::usage::format_context_tokens;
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
        parts.push(format!("入力 {}", format_context_tokens(Some(usage.input))));
    }
    if usage.cached_input != 0 {
        parts.push(format!("キャッシュ読込 {}", format_context_tokens(Some(usage.cached_input))));
    }
    if usage.cache_write != 0 {
        parts.push(format!("キャッシュ書込 {}", format_context_tokens(Some(usage.cache_write))));
    }
    if usage.output != 0 {
        parts.push(format!("出力 {}", format_context_tokens(Some(usage.output))));
    }
    if usage.reasoning != 0 {
        parts.push(format!("推論 {}", format_context_tokens(Some(usage.reasoning))));
    }
    join_meta(parts)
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
                "{} {}  今回だけ許可 / このセッションで許可 / 拒否",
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
