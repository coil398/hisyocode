use super::*;

/// scan が埋めた項目を移す。git と checkpoint は空。service tier はログから読まない。
pub fn from_agent(agent: &Agent) -> Session {
    Session {
        goal: agent.thread_goal.clone(),
        id: session_id(agent),
        agent: agent_kind(&agent.runtime),
        title: nonempty(&agent.name),
        title_from_provider: agent.title_from_provider,
        cwd: nonempty(&agent.cwd).map(PathBuf::from),
        location: crate::agent::location::unc_linux(&agent.path)
            .map(|(distro, _)| crate::agent::location::Location::Wsl { distro }),
        git: None,
        parent: nonempty(&agent.parent_id).map(SessionId),
        model: ModelSelection {
            model: nonempty(&agent.model),
            effort: agent.codex.effort.clone().or(agent.claude.effort.clone()),
            service_tier: None,
            provider: nonempty(&agent.provider),
        },
        turns: turns_from(agent),
        pending_approvals: approvals(&agent.permit),
        usage: usage_of(agent),
        context: context_window(agent),
        context_updated_at: agent.codex.context_at.or(agent.claude.context_at),
        compacting_since: None,
        started_at: stamp(agent.started_at),
        updated_at: stamp(agent.last_beat_at),
    }
}

fn context_window(agent: &Agent) -> Option<ContextWindow> {
    if let Some(used) = agent.codex.context_used.filter(|_| agent.codex.saw_window) {
        return Some(ContextWindow {
            used,
            max: Some(agent.codex.context_max),
            auto_compact_threshold: None,
        });
    }
    if let Some(used) = agent.claude.context_used {
        return Some(ContextWindow {
            used,
            max: None,
            auto_compact_threshold: None,
        });
    }
    if agent.grok.context_used > 0 {
        return Some(ContextWindow {
            used: agent.grok.context_used,
            max: None,
            auto_compact_threshold: None,
        });
    }
    if agent.opencode.context_used > 0 {
        return Some(ContextWindow {
            used: agent.opencode.context_used,
            max: None,
            auto_compact_threshold: None,
        });
    }
    None
}

pub(super) fn session_id(agent: &Agent) -> SessionId {
    SessionId(crate::scan::scan_session_id(agent).to_owned())
}

pub(super) fn agent_kind(runtime: &str) -> AgentKind {
    match runtime.to_ascii_lowercase().as_str() {
        "codex" => AgentKind::Codex,
        "claude" => AgentKind::Claude,
        "cursor" => AgentKind::Cursor,
        "grok" => AgentKind::Grok,
        "opencode" => AgentKind::OpenCode,
        "devin" => AgentKind::Devin,
        "deepseek" => AgentKind::DeepSeek,
        "sakana" => AgentKind::Sakana,
        _ => AgentKind::Other(runtime.to_string()),
    }
}

pub(super) fn nonempty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// scan は未設定の時刻を 0 にする。
pub(super) fn stamp(ms: u64) -> Option<Timestamp> {
    if ms == 0 {
        None
    } else {
        Some(ms)
    }
}

/// scan の状態はセッション全体で一つ。最後の turn にだけ載せる。
/// idle と done は完了。interrupted は中断。
/// error は種別が無いので Failed(Unknown)。waiting は承認待ち以外の待ちも含む。
fn turn_status(status: &str) -> TurnStatus {
    match status {
        "running" => TurnStatus::Running,
        "waiting" => TurnStatus::WaitingApproval,
        "idle" | "done" => TurnStatus::Completed,
        "interrupted" => TurnStatus::Interrupted,
        "error" => TurnStatus::Failed(ErrorClass::Unknown),
        _ => TurnStatus::Unknown,
    }
}

/// `cached` は cache read と cache creation の合算。cache_write は分かれていない。
pub(super) fn usage_of(agent: &Agent) -> TokenUsage {
    let stats = &agent.token_stats;
    TokenUsage {
        input: stats.input,
        cached_input: stats.cached,
        cache_write: 0,
        output: stats.output,
        reasoning: stats.reason,
    }
}

pub(super) fn approvals(permit: &Permit) -> Vec<ApprovalRequest> {
    if permit.kind.is_empty() {
        return Vec::new();
    }
    let (kind, detail) = match permit.kind.as_str() {
        "exec" => (ApprovalKind::Command, permit_detail(permit)),
        "patch" => (ApprovalKind::FilePatch, permit_detail(permit)),
        "perm" => (ApprovalKind::Permissions, permit_detail(permit)),
        "input" => (ApprovalKind::UserInput, permit_detail(permit)),
        other => {
            let detail = permit_detail(permit);
            let detail = if detail.is_empty() {
                other.to_string()
            } else {
                format!("{other}: {detail}")
            };
            (ApprovalKind::Command, detail)
        }
    };
    vec![ApprovalRequest {
        kind,
        detail,
        requested_at: None,
        call_id: permit.call_id.clone(),
    }]
}

fn permit_detail(permit: &Permit) -> String {
    if !permit.detail.is_empty() {
        permit.detail.clone()
    } else {
        permit.title.clone()
    }
}

/// Codex に task 境界があるときは発話の区切りよりそちらを使う。無いときは 1 user 発話が 1 turn。
fn turns_from(agent: &Agent) -> Vec<Turn> {
    if agent.runtime.eq_ignore_ascii_case("codex") && !agent.codex.markers.is_empty() {
        return native_codex_turns(agent);
    }
    if agent.runtime.eq_ignore_ascii_case("claude") && !agent.claude.markers.is_empty() {
        return claude_turns(agent);
    }
    if agent.runtime.eq_ignore_ascii_case("grok") && !agent.grok.markers.is_empty() {
        return grok_turns(agent);
    }
    if agent.runtime.eq_ignore_ascii_case("opencode")
        && (!agent.opencode.items.is_empty() || !agent.opencode.markers.is_empty())
    {
        return opencode_turns(agent);
    }
    utterance_turns(agent)
}

/// 発話 turn のまま。bash/shell、file 変更、todowrite の Plan は part 時刻が [started, next.started) の turn へ入る。
fn opencode_turns(agent: &Agent) -> Vec<Turn> {
    let mut groups = utterance_groups(agent);
    let last_status = turn_status(&agent.status);
    if groups.is_empty() {
        let mut turn = synthetic_turn(0, agent.started_at, Vec::new());
        turn.status = last_status;
        let mut items = agent.opencode.items.clone();
        items.sort_by_key(|(at, _)| *at);
        turn.items = items.iter().map(|(_, item)| item.clone()).collect();
        for (slot, (at, _)) in items.iter().enumerate() { turn.record_item_time(slot, *at); }
        if let Some((at, class)) = agent.opencode.failed.last() {
            turn.status = TurnStatus::Failed(class.clone());
            turn.completed_at = stamp(*at).or(turn.completed_at);
        }
        return vec![turn];
    }
    let starts: Vec<u64> = groups
        .iter()
        .map(|group| {
            group
                .iter()
                .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
                .or(group.first())
                .map(|(at, _)| *at)
                .unwrap_or(0)
        })
        .collect();
    for timed in &agent.opencode.items {
        if let Some(index) = starts.iter().rposition(|start| timed.0 >= *start) {
            groups[index].push(timed.clone());
        }
    }
    let last = groups.len().saturating_sub(1);
    groups
        .into_iter()
        .enumerate()
        .map(|(index, mut group)| {
            let commands = group
                .iter()
                .filter(|(_, item)| matches!(item, TurnItem::Command { .. }))
                .count();
            let files = group
                .iter()
                .filter(|(_, item)| matches!(item, TurnItem::FileChange { .. }))
                .count();
            let plans = group
                .iter()
                .filter(|(_, item)| matches!(item, TurnItem::Plan { .. }))
                .count();
            group.sort_by_key(|(at, _)| *at);
            let mut turn = turn_from_group(index as u32, group, index == last, &last_status);
            let mut timed: Vec<_> = turn.items.iter().enumerate().map(|(slot, item)|
                (turn.item_times.get(&slot).map_or(0, |time| time.started_at), item.clone())).collect();
            drop_claude_tool_dupes(&mut timed, commands, opencode_shell_name);
            drop_claude_tool_dupes(&mut timed, files, opencode_file_name);
            drop_claude_tool_dupes(&mut timed, plans, opencode_plan_name);
            set_timed_items_except(&mut turn, timed, None);
            let next = starts.get(index + 1).copied();
            if let Some(marker) = opencode_turn_marker(&agent.opencode.markers, index, starts[index], next) {
                apply_opencode_marker(&mut turn, marker, index == last, &last_status);
            }
            if let Some((at, class)) = opencode_turn_failure(&agent.opencode.failed, starts[index], next) {
                turn.status = TurnStatus::Failed(class);
                turn.completed_at = stamp(at).or(turn.completed_at);
            }
            turn
        })
        .collect()
}

fn opencode_turn_marker(
    markers: &[OpenCodeMarker],
    index: usize,
    start: u64,
    next: Option<u64>,
) -> Option<&OpenCodeMarker> {
    markers
        .iter()
        .rev()
        .find(|marker| marker.started_at >= start && next.map(|end| marker.started_at < end).unwrap_or(true))
        .or_else(|| markers.get(index))
}

/// Failed は呼び出し側が後から載せる。finish=stop だけで `time.completed` が無い最後の turn は last_status。
fn apply_opencode_marker(turn: &mut Turn, marker: &OpenCodeMarker, is_last: bool, last_status: &TurnStatus) {
    turn.usage = marker.usage.clone();
    turn.started_at = stamp(marker.started_at).or(turn.started_at);
    let closed = match marker.end {
        OpenCodeEnd::Interrupted => true,
        OpenCodeEnd::Completed => marker.completed_at != 0,
        OpenCodeEnd::Open => false,
    };
    if closed {
        turn.status = match marker.end {
            OpenCodeEnd::Interrupted => TurnStatus::Interrupted,
            _ => TurnStatus::Completed,
        };
        turn.completed_at = stamp(marker.completed_at).or(turn.completed_at);
        return;
    }
    if is_last {
        turn.status = last_status.clone();
        if matches!(turn.status, TurnStatus::Running | TurnStatus::WaitingApproval) {
            turn.completed_at = None;
        }
    }
}

/// この発話の assistant finish/error。ツールの Error 項目では落とさない。
fn opencode_turn_failure(
    failed: &[(u64, ErrorClass)],
    start: u64,
    next: Option<u64>,
) -> Option<(u64, ErrorClass)> {
    failed.iter().rev().find_map(|(at, class)| {
        let in_turn = *at >= start && next.map(|end| *at < end).unwrap_or(true);
        if in_turn { Some((*at, class.clone())) } else { None }
    })
}

pub(super) fn opencode_shell_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "bash" || name == "shell" || name.starts_with("bash ") || name.starts_with("shell ")
}

pub(super) fn opencode_file_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    let head = name.split_once(' ').map(|(head, _)| head).unwrap_or(&name);
    matches!(head, "edit" | "write" | "patch")
}

pub(super) fn opencode_plan_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "todowrite" || name.starts_with("todowrite ")
}

/// 区切りは発話のまま。状態と時刻は updates.jsonl の印を添字で重ねる。
fn grok_turns(agent: &Agent) -> Vec<Turn> {
    let groups = utterance_groups(agent);
    let last = groups.len().saturating_sub(1);
    let last_status = turn_status(&agent.status);
    groups
        .into_iter()
        .enumerate()
        .map(|(index, group)| {
            let is_last = index == last;
            let mut turn = turn_from_group(index as u32, group.clone(), is_last, &last_status);
            if let Some(marker) = agent.grok.markers.get(index) {
                overlay_grok(&mut turn, &group, marker, is_last, &last_status, agent.last_beat_at);
            }
            turn
        })
        .collect()
}

fn overlay_grok(
    turn: &mut Turn,
    group: &[(u64, TurnItem)],
    marker: &GrokMarker,
    is_last: bool,
    last_status: &TurnStatus,
    last_beat_at: u64,
) {
    if !marker.items.is_empty() {
        let mut merged = group.to_vec();
        merged.extend(marker.items.iter().cloned());
        merged.sort_by_key(|(at, _)| *at);
        let commands = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Command { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, commands, grok_exec_tool);
        let files = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::FileChange { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, files, grok_file_tool);
        let plans = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Plan { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, plans, grok_plan_tool);
        set_timed_items_except(turn, merged, Some(last_beat_at));
    } else {
        set_timed_items_except(turn, group.to_vec(), Some(last_beat_at));
    }
    turn.usage = marker.usage.clone();
    if matches!(marker.end, GrokEnd::Open) && is_last {
        turn.status = last_status.clone();
    } else {
        turn.status = match &marker.end {
            GrokEnd::Interrupted => TurnStatus::Interrupted,
            GrokEnd::Completed => TurnStatus::Completed,
            GrokEnd::Failed(class) => TurnStatus::Failed(class.clone()),
            GrokEnd::Open => turn.status.clone(),
        };
    }
    turn.completed_at = match turn.status {
        TurnStatus::Running | TurnStatus::WaitingApproval => None,
        _ => stamp(marker.completed_at).or(turn.completed_at),
    };
    // 時刻の無い chat_history 行は全員 last_beat_at になる。それは発話の開始時刻ではない。
    let user_at = group
        .iter()
        .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
        .map(|(at, _)| *at)
        .filter(|at| *at != 0 && *at != last_beat_at);
    turn.started_at = user_at
        .and_then(stamp)
        .or_else(|| stamp(marker.started_at))
        .or(turn.started_at);
}

/// 区切りは発話のまま。状態・終了時刻・エラーを parser の印から重ねる。印は user 行の時刻で突き合わせる。
fn claude_turns(agent: &Agent) -> Vec<Turn> {
    let groups = utterance_groups(agent);
    let last = groups.len().saturating_sub(1);
    let last_status = turn_status(&agent.status);
    groups
        .into_iter()
        .enumerate()
        .map(|(index, group)| {
            let user_at = group
                .iter()
                .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
                .map(|(at, _)| *at);
            let marker = user_at.and_then(|at| agent.claude.markers.iter().find(|m| m.started_at == at));
            let is_last = index == last;
            let mut turn = turn_from_group(index as u32, group.clone(), is_last, &last_status);
            if let Some(marker) = marker {
                overlay_claude(&mut turn, &group, marker, is_last, &last_status);
            }
            turn
        })
        .collect()
}

fn overlay_claude(
    turn: &mut Turn,
    timed: &[(u64, TurnItem)],
    marker: &ClaudeMarker,
    is_last: bool,
    last_status: &TurnStatus,
) {
    if !marker.items.is_empty() {
        let mut merged = timed.to_vec();
        merged.extend(marker.items.iter().cloned());
        merged.sort_by_key(|(at, _)| *at);
        // ツール名だけの複製を、足した本数だけ外す。
        let commands = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Command { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, commands, |name| name == "Bash");
        let files = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::FileChange { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, files, claude_edit_tool);
        let plans = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Plan { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, plans, |name| name == "TodoWrite");
        set_timed_items_except(turn, merged, None);
    }
    turn.usage = marker.usage.clone();
    turn.reported_usage = marker.reported_usage.clone();
    for error in &marker.errors {
        let slot = turn.items.len();
        turn.items.push(error.clone());
        turn.record_item_time(slot, marker.completed_at);
    }
    let live = is_last && matches!(last_status, TurnStatus::Running | TurnStatus::WaitingApproval);
    turn.status = match &marker.end {
        ClaudeEnd::Failed(class) => TurnStatus::Failed(class.clone()),
        ClaudeEnd::Interrupted => TurnStatus::Interrupted,
        _ if live => last_status.clone(),
        ClaudeEnd::Completed => TurnStatus::Completed,
        ClaudeEnd::Open => turn.status.clone(),
    };
    turn.completed_at = match turn.status {
        TurnStatus::Running | TurnStatus::WaitingApproval => None,
        _ => stamp(marker.completed_at).or(turn.completed_at),
    };
}

pub(super) fn claude_edit_tool(name: &str) -> bool {
    matches!(name, "Edit" | "MultiEdit" | "Write" | "NotebookEdit")
}

fn grok_exec_tool(name: &str) -> bool {
    matches!(name, "execute" | "run_terminal_command")
}

pub(super) fn grok_file_tool(name: &str) -> bool {
    matches!(name, "edit" | "search_replace" | "write")
}

pub(super) fn grok_plan_tool(name: &str) -> bool {
    matches!(name, "plan" | "todo_write" | "think")
}

/// 同じツール名の OtherTool と、ツール名だけの AssistantMessage を `count` 件外す。
fn drop_claude_tool_dupes(items: &mut Vec<(u64, TurnItem)>, count: usize, is_name: impl Fn(&str) -> bool) {
    if count == 0 {
        return;
    }
    let mut tools = count;
    let mut names = count;
    items.retain(|item| {
        if tools > 0 && matches!(&item.1, TurnItem::OtherTool { name } if is_name(name)) {
            tools -= 1;
            return false;
        }
        if names > 0 && matches!(&item.1, TurnItem::AssistantMessage { text } if is_name(text)) {
            names -= 1;
            return false;
        }
        true
    });
}

fn set_timed_items_except(turn: &mut Turn, timed: Vec<(u64, TurnItem)>, excluded: Option<u64>) {
    turn.items.clear(); turn.item_times.clear();
    for (at, item) in timed { let slot = turn.items.len(); turn.items.push(item); if excluded != Some(at) { turn.record_item_time(slot, at); } }
}

fn native_codex_turns(agent: &Agent) -> Vec<Turn> {
    let markers = &agent.codex.markers;
    let utterances = timed_items(agent);
    let starts: Vec<u64> = markers.iter().map(|marker| marker.started_at.unwrap_or(marker.at)).collect();
    let last = markers.len().saturating_sub(1);
    let permit = !agent.permit.kind.is_empty();
    markers
        .iter()
        .enumerate()
        .map(|(index, marker)| {
            let in_span = |at: u64| {
                let before_next = starts.get(index + 1).map(|next| at < *next).unwrap_or(true);
                (index == 0 || at >= starts[index]) && before_next
            };
            let mut timed: Vec<(u64, TurnItem)> = utterances
                .iter()
                .filter(|(at, _)| in_span(*at))
                .cloned()
                .collect();
            timed.extend(agent.codex.extras.iter().filter(|(at, _)| in_span(*at)).cloned());
            timed.sort_by_key(|(at, _)| *at);
            let usage = sum_usage(&agent.codex.usages, in_span);
            let items: Vec<TurnItem> = timed.iter().map(|(_, item)| item.clone()).collect();
            let item_times = timed.iter().enumerate().filter(|(_, (at, _))| *at > 0)
                .map(|(slot, (at, _))| (slot, ItemTime { started_at: *at, updated_at: *at })).collect();
            let status = codex_status(
                &marker.end,
                &items,
                index == last && permit,
                index == last && agent.status == "running",
            );
            let completed_at = match status {
                TurnStatus::Running | TurnStatus::WaitingApproval => None,
                _ => marker.completed_at.and_then(stamp),
            };
            Turn {
                index: index as u32,
                status,
                started_at: stamp(starts[index]),
                completed_at,
                items,
                item_times,
                usage,
                user_message_sends: Default::default(),
                tool_updates: Default::default(),
                event_ids: Default::default(),
                reported_usage: Vec::new(),
                checkpoint: None,
            }
        })
        .collect()
}

fn codex_status(end: &CodexEnd, items: &[TurnItem], permit: bool, running: bool) -> TurnStatus {
    if let Some(class) = items.iter().rev().find_map(|item| match item {
        TurnItem::Error { class, .. } => Some(class.clone()),
        _ => None,
    }) {
        return TurnStatus::Failed(class);
    }
    match end {
        CodexEnd::Failed(class) => TurnStatus::Failed(class.clone()),
        CodexEnd::Interrupted => TurnStatus::Interrupted,
        CodexEnd::Completed => TurnStatus::Completed,
        CodexEnd::Open if permit => TurnStatus::WaitingApproval,
        CodexEnd::Open if running => TurnStatus::Running,
        CodexEnd::Open => TurnStatus::Interrupted,
    }
}

fn sum_usage(events: &[(u64, TokenUsage)], in_span: impl Fn(u64) -> bool) -> Option<TokenUsage> {
    let mut total = TokenUsage {
        input: 0,
        cached_input: 0,
        cache_write: 0,
        output: 0,
        reasoning: 0,
    };
    let mut saw = false;
    for (at, usage) in events {
        if !in_span(*at) {
            continue;
        }
        saw = true;
        total.input = total.input.saturating_add(usage.input);
        total.cached_input = total.cached_input.saturating_add(usage.cached_input);
        total.cache_write = total.cache_write.saturating_add(usage.cache_write);
        total.output = total.output.saturating_add(usage.output);
        total.reasoning = total.reasoning.saturating_add(usage.reasoning);
    }
    if saw { Some(total) } else { None }
}

/// user より前の項目は UserMessage 無しの turn 0。
fn utterance_turns(agent: &Agent) -> Vec<Turn> {
    let items = timed_items(agent);
    let mut turns = if items.is_empty() {
        if agent.status.is_empty() {
            Vec::new()
        } else {
            let mut turn = synthetic_turn(0, agent.started_at, Vec::new());
            turn.status = turn_status(&agent.status);
            vec![turn]
        }
    } else {
        let groups = group_by_utterance(items);
        let last = groups.len().saturating_sub(1);
        let last_status = turn_status(&agent.status);
        groups
            .into_iter()
            .enumerate()
            .map(|(index, group)| turn_from_group(index as u32, group, index == last, &last_status))
            .collect()
    };
    // Devin の message 合計は token_stats に既にある。発話が一つのときだけ turn に載せる。
    if agent.runtime.eq_ignore_ascii_case("devin") && turns.len() == 1 {
        let usage = usage_of(agent);
        if usage.input > 0 || usage.cached_input > 0 || usage.output > 0 || usage.reasoning > 0 {
            turns[0].usage = Some(usage);
        }
    }
    turns
}

fn utterance_groups(agent: &Agent) -> Vec<Vec<(u64, TurnItem)>> {
    group_by_utterance(timed_items(agent))
}

fn group_by_utterance(items: Vec<(u64, TurnItem)>) -> Vec<Vec<(u64, TurnItem)>> {
    let mut groups: Vec<Vec<(u64, TurnItem)>> = Vec::new();
    let mut cur: Vec<(u64, TurnItem)> = Vec::new();
    for (at, item) in items {
        if matches!(item, TurnItem::UserMessage { .. }) && !cur.is_empty() {
            groups.push(std::mem::take(&mut cur));
        }
        cur.push((at, item));
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    groups
}

fn timed_items(agent: &Agent) -> Vec<(u64, TurnItem)> {
    let mut items = Vec::new();
    for turn in &agent.turns {
        for item in items_of_turn(turn) {
            items.push((turn.at, item));
        }
    }
    for log in &agent.logs {
        if is_tool_log(agent, log) {
            items.push((
                log.at,
                TurnItem::OtherTool {
                    name: tool_name(&log.text),
                },
            ));
        } else if log.role == "reasoning" {
            if log.text.is_empty() || reasoning_kept(&agent.turns, &log.text) {
                continue;
            }
            items.push((
                log.at,
                TurnItem::Reasoning {
                    text: log.text.clone(),
                },
            ));
        }
    }
    // Cursor Desktop はヘッダーの並びを会話順として保存する。
    if !crate::scan::is_cursor_desktop(agent) {
        items.sort_by_key(|(at, _)| *at);
    }
    items
}

fn turn_from_group(
    index: u32,
    group: Vec<(u64, TurnItem)>,
    is_last: bool,
    last_status: &TurnStatus,
) -> Turn {
    let mut status = if is_last {
        last_status.clone()
    } else {
        TurnStatus::Completed
    };
    let started_at = group
        .iter()
        .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
        .or(group.first())
        .and_then(|(at, _)| stamp(*at));
    let completed_at = match status {
        TurnStatus::Running => None,
        _ => group.last().and_then(|(at, _)| stamp(*at)),
    };
    let item_times = group.iter().enumerate().filter(|(_, (at, _))| *at > 0)
        .map(|(slot, (at, _))| (slot, ItemTime { started_at: *at, updated_at: *at })).collect();
    let items: Vec<TurnItem> = group.into_iter().map(|(_, item)| item).collect();
    // failed の Error 項目があるとき、Unknown をその種別に置き換える。
    if is_last && matches!(status, TurnStatus::Failed(_)) {
        if let Some(class) = items.iter().rev().find_map(|item| match item {
            TurnItem::Error { class, .. } => Some(class.clone()),
            _ => None,
        }) {
            status = TurnStatus::Failed(class);
        }
    }
    Turn {
        index,
        status,
        started_at,
        completed_at,
        items,
        item_times,
        usage: None,
        user_message_sends: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        checkpoint: None,
    }
}

fn items_of_turn(turn: &ScanTurn) -> Vec<TurnItem> {
    let mut items = Vec::new();
    match turn.role.as_str() {
        "user" if !turn.text.is_empty() => items.push(TurnItem::UserMessage {
            text: turn.text.clone(),
        }),
        "assistant" if !turn.text.is_empty() => items.push(TurnItem::AssistantMessage {
            text: turn.text.clone(),
        }),
        "tool" => items.push(TurnItem::OtherTool {
            name: tool_name(&turn.text),
        }),
        "error" if !turn.text.is_empty() => items.push(TurnItem::Error {
            class: crate::scan::classify_error(&turn.text),
            message: turn.text.clone(),
        }),
        "reasoning" => {
            let text = if turn.reasoning.is_empty() {
                &turn.text
            } else {
                &turn.reasoning
            };
            if !text.is_empty() {
                items.push(TurnItem::Reasoning { text: text.clone() });
            }
        }
        _ => {}
    }
    if turn.role != "reasoning" && !turn.reasoning.is_empty() {
        items.push(TurnItem::Reasoning {
            text: turn.reasoning.clone(),
        });
    }
    items
}

pub(super) fn tool_name(text: &str) -> String {
    if text.is_empty() {
        "tool".into()
    } else {
        text.to_string()
    }
}

/// role が tool の行と、本文の turn に入っていない stream tool の行。
fn is_tool_log(agent: &Agent, log: &LogLine) -> bool {
    if log.text.is_empty() {
        return false;
    }
    let marked = log.role == "tool" || log.stream == "tool";
    marked && !agent.turns.iter().any(|turn| turn.text == log.text)
}

fn reasoning_kept(turns: &[ScanTurn], text: &str) -> bool {
    turns.iter().any(|turn| turn.reasoning.contains(text))
}

fn synthetic_turn(index: u32, at: u64, items: Vec<TurnItem>) -> Turn {
    Turn {
        index,
        status: TurnStatus::Completed,
        started_at: stamp(at),
        completed_at: None,
        items,
        usage: None,
        user_message_sends: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    }
}
