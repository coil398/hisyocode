use super::*;

// bool は先頭と末尾の間に読んでいない範囲があるか。
pub(super) fn read_prefix_and_tail(path: &Path, max_head_lines: usize, extra_head: usize, tail_n: usize) -> Option<(String, String, bool)> {
    const FIRST_CAP: usize = 512 * 1024;
    let (head, head_bytes) = {
        let f = fs::File::open(path).ok()?;
        let mut reader = BufReader::new(f);
        let mut head = String::new();
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        if line.len() > FIRST_CAP {
            let n = line.floor_char_boundary(FIRST_CAP);
            line.truncate(n);
            line.push('\n');
        }
        head.push_str(&line);
        let mut used = n;
        for _ in 1..max_head_lines {
            line.clear();
            let n = reader.read_line(&mut line).ok()?;
            if n == 0 {
                break;
            }
            used += n;
            head.push_str(&line);
            if used >= extra_head {
                break;
            }
        }
        (head, used)
    };
    let len = fs::metadata(path).ok()?.len() as usize;
    if len <= head_bytes && max_head_lines > 0 {
        return Some((head, String::new(), false));
    }
    let tail_start = len.saturating_sub(tail_n);
    let start = if max_head_lines == 0 { tail_start } else { head_bytes.max(tail_start) };
    let has_gap = start > head_bytes;
    // 途中から読むときは、UTF-8 に変換する前に途中の行を落とす。
    let check_boundary = start > 0 && (has_gap || max_head_lines == 0);
    let mut f = fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start((start - usize::from(check_boundary)) as u64)).ok()?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail).ok()?;
    let tail = if check_boundary {
        let start = tail.iter().position(|byte| *byte == b'\n').map_or(tail.len(), |i| i + 1);
        &tail[start..]
    } else {
        &tail
    };
    Some((head, String::from_utf8_lossy(tail).into_owned(), has_gap))
}

fn read_terminal_edges(path: &Path) -> Option<(String, String, bool)> {
    const HEAD_BYTES: u64 = 512 * 1024;
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut head = Vec::new();
    (&mut file).take(HEAD_BYTES).read_to_end(&mut head).ok()?;
    if len <= HEAD_BYTES {
        return Some((String::from_utf8_lossy(&head).into_owned(), String::new(), false));
    }

    let head_end = head.iter().rposition(|&byte| byte == b'\n').map_or(0, |index| index + 1);
    let start = (head_end as u64).max(len.saturating_sub(LIST_TAIL as u64));
    file.seek(SeekFrom::Start(start - 1)).ok()?;
    let mut tail = Vec::new();
    file.take(LIST_TAIL as u64 + 1).read_to_end(&mut tail).ok()?;
    let tail_start = tail.iter().position(|&byte| byte == b'\n').map_or(tail.len(), |index| index + 1);
    Some((
        String::from_utf8_lossy(&head[..head_end]).into_owned(),
        String::from_utf8_lossy(&tail[tail_start..]).into_owned(),
        start > head_end as u64,
    ))
}

fn push_terminal_message(turns: &mut Vec<Turn>, role: &str, text: String, at: u64) {
    // 同じ発言を記録する Codex の response_item と event_msg をまとめる。
    if let Some(previous) = turns.last_mut().filter(|turn| turn.role == role) {
        if previous.text == text {
            return;
        }
        if role == "assistant" && (text.starts_with(&previous.text) || previous.text.starts_with(&text)) {
            if text.len() > previous.text.len() {
                previous.text = text;
                previous.at = at;
            }
            return;
        }
    }
    turns.push(Turn {
        id: format!("terminal-{}", turns.len()),
        role: role.to_owned(),
        text,
        at,
        reasoning: String::new(),
        images: Vec::new(),
    });
}

pub(super) fn parse_jsonl(path: &Path, runtime: &str, modified: u128, now: u128, full: bool) -> Option<Agent> {
    let mode = if full { JsonlMode::Detail } else { JsonlMode::List };
    parse_jsonl_mode(path, runtime, modified, now, mode)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum JsonlMode {
    List,
    Detail,
    TerminalList,
    TerminalDetail,
}

pub(super) fn parse_jsonl_mode(path: &Path, runtime: &str, modified: u128, now: u128, mode: JsonlMode) -> Option<Agent> {
    let full = mode == JsonlMode::Detail;
    let terminal_list = mode == JsonlMode::TerminalList;
    let terminal_detail = mode == JsonlMode::TerminalDetail;
    let claude_parent = claude_subagent_parent(path, runtime);
    let mut child_failed = false;
    let mut cwd = String::new();
    let mut terminal_first_cwd: Option<String> = None;
    let mut terminal_first_entrypoint_seen = false;
    let mut title: Option<String> = None;
    let mut claude_title = crate::providers::provider_titles::ClaudeTitle::default();
    let mut model = String::new();
    let mut last_text = String::new();
    let mut first_human = String::new();
    let mut recorded_branch = None;
    let mut last_role = String::new();
    let mut waiting = false;
    let mut first_ts = u64::MAX;
    let mut last_ts = modified as u64;
    let mut have_total = false;
    let mut token_stats = TokenUse::default();
    let mut logs: Vec<LogLine> = Vec::new();
    let mut turns: Vec<Turn> = Vec::new();
    let mut session_id = String::new();
    let mut beats: Vec<u64> = Vec::new();
    let mut pending_reason = String::new();
    use crate::session::ThreadGoal;
    let mut goal = String::new();
    let mut thread_goal = None;
    let mut permit: Option<Permit> = None;
    let mut parent_id = String::new();
    let mut agent_kind = String::new();
    let mut saw = false;
    let mut head_uuid = String::new();
    let mut tail_uuid = String::new();
    let from_tail = Cell::new(false);
    let terminal_excluded = Cell::new(false);
    let mut codex_build = CodexBuild::default();
    let mut codex_end_in_tail = None;
    let mut claude_build = ClaudeBuild::default();
    let mut grok_build = GrokBuild::default();

    let mut feed = |line: &str| {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if !terminal_detail && line.len() > 120_000
            && !(full && runtime == "codex" && line.contains("custom_tool_call_output") && line.contains("data:image/"))
            && !line.contains("user_message")
            && !line.contains("thread_goal")
            && !line.contains("\"role\":\"user\"")
            && !line.contains("/goal")
            && !line.contains("reason")
            && !line.contains("thinking")
            && !line.contains("summary_text")
            && !line.contains("\"model\"")
            && !line.contains("token_count")
            && !line.contains("total_token_usage")
            && !line.contains("exec_command")
            && !line.contains("patch_apply")
            && !line.contains("function_call")
            && !line.contains("apply_patch")
            && !line.contains("update_plan")
        {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            if model.is_empty() {
                if let Some(m) = sniff_model(line) {
                    model = m;
                }
            }
            return;
        };
        saw = true;
        if let Some(u) = v
            .get("uuid")
            .or(v.get("leafUuid"))
            .and_then(|x| x.as_str())
        {
            tail_uuid = u.to_string();
        }
        if head_uuid.is_empty() {
            if let Some(u) = v
                .get("leafUuid")
                .or(v.get("parentUuid"))
                .and_then(|x| x.as_str())
            {
                head_uuid = u.to_string();
            }
        }
        if let Some(t) = parse_time(v.get("timestamp")) {
            if t < first_ts {
                first_ts = t;
            }
            last_ts = t;
            if beats.len() < 80 {
                beats.push(t);
            }
        }
        if let Some(c) = v.get("cwd").and_then(|x| x.as_str()) {
            if terminal_list || terminal_detail {
                if terminal_first_cwd.is_none() {
                    terminal_first_cwd = Some(c.to_string());
                    cwd = c.to_string();
                }
            } else {
                cwd = c.to_string();
            }
        }
        if let Some(branch) = v.get("gitBranch").or_else(|| v.pointer("/payload/git/branch"))
            .and_then(Value::as_str)
            .filter(|branch| !branch.is_empty() && *branch != "HEAD")
        {
            recorded_branch = Some(branch.to_owned());
        }
        if runtime == "claude" && (terminal_list || terminal_detail) {
            if !terminal_first_entrypoint_seen {
                if let Some(entrypoint) = v.get("entrypoint").and_then(Value::as_str) {
                    terminal_first_entrypoint_seen = true;
                    claude_build.trace.non_interactive = matches!(entrypoint, "print" | "sdk-cli");
                }
            }
        } else if runtime == "claude" && matches!(v.get("entrypoint").and_then(Value::as_str), Some("print" | "sdk-cli")) {
            claude_build.trace.non_interactive = true;
        }
        if v.get("type").and_then(|x| x.as_str()) == Some("session_meta") {
            if let Some(c) = v.pointer("/payload/cwd").and_then(|x| x.as_str()) {
                if terminal_list || terminal_detail {
                    if terminal_first_cwd.is_none() {
                        terminal_first_cwd = Some(c.to_string());
                        cwd = c.to_string();
                    }
                } else {
                    cwd = c.to_string();
                }
            }
            if let Some(id) = v
                .pointer("/payload/id")
                .or(v.pointer("/payload/session_id"))
                .or(v.pointer("/payload/thread_id"))
                .and_then(|x| x.as_str())
            {
                session_id = id.to_string();
            }
            if title.is_none() {
                for key in [
                    "/payload/title",
                    "/payload/name",
                    "/payload/thread_title",
                    "/payload/thread_name",
                    "/payload/threadName",
                    "/payload/custom_title",
                ] {
                    if let Some(t) = v.pointer(key).and_then(|x| x.as_str()).map(str::trim).filter(|s| usable_name(s) && !looks_like_nudge(s) && !looks_like_identity(s)) {
                        title = Some(t.to_string());
                        break;
                    }
                }
            }
            if runtime == "codex" {
                codex_build.trace.non_interactive |= v.pointer("/payload/source").and_then(Value::as_str) == Some("exec")
                    || v.pointer("/payload/originator").and_then(Value::as_str) == Some("codex_exec");
                codex_build.trace.agent_role = v.pointer("/payload/agent_role")
                    .or_else(|| v.pointer("/payload/source/subagent/thread_spawn/agent_role"))
                    .and_then(Value::as_str)
                    .filter(|role| !role.is_empty())
                    .map(str::to_owned);
                if let Some(parent) = v.pointer("/payload/source/subagent/thread_spawn/parent_thread_id")
                    .and_then(Value::as_str)
                    .filter(|parent| !parent.is_empty() && *parent != session_id)
                {
                    parent_id = parent.to_owned();
                    agent_kind = "サブ".into();
                }
            }
            if let Some(s) = v
                .pointer("/payload/parent_thread_id")
                .or(v.pointer("/payload/parentSessionId"))
                .or(v.pointer("/payload/parent_session_id"))
                .or(v.pointer("/payload/parent_id"))
                .and_then(|x| x.as_str())
            {
                if parent_id.is_empty() && !s.is_empty() && s != session_id {
                    parent_id = s.to_string();
                }
            }
            if let Some(src) = v
                .pointer("/payload/source")
                .or(v.pointer("/payload/originator"))
                .and_then(|x| x.as_str())
            {
                if looks_like_sub_kind(src) && agent_kind.is_empty() {
                    agent_kind = "サブ".into();
                }
            }
            if v.pointer("/payload/subagent")
                .or(v.pointer("/payload/is_subagent"))
                .or(v.pointer("/payload/is_sub_agent"))
                .and_then(|x| x.as_bool())
                == Some(true)
                && agent_kind.is_empty()
            {
                agent_kind = "サブ".into();
            }
        }
        if (terminal_list || terminal_detail)
            && (claude_build.trace.non_interactive || codex_build.trace.non_interactive)
        {
            terminal_excluded.set(true);
            return;
        }
        if session_id.is_empty() {
            if let Some(id) = v
                .get("sessionId")
                .or(v.get("session_id"))
                .and_then(|x| x.as_str())
            {
                session_id = id.to_string();
            }
        }
        if runtime == "claude" {
            claude_title.observe(&v);
        }
        if runtime != "claude" && v.get("type").and_then(|x| x.as_str()) == Some("summary") {
            if let Some(t) = v
                .get("summary")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| usable_name(s) && !looks_like_nudge(s) && !looks_like_identity(s))
            {
                title = Some(t.to_string());
            }
        }
        if let Some(m) = json_model(&v) {
            model = m;
        }
        match pull_tokens(&v) {
            Some(Tok::Total(t)) => {
                have_total = true;
                if t.weight() >= token_stats.weight() {
                    token_stats = t;
                }
            }
            Some(Tok::Delta(t)) if !have_total => token_stats.add(&t),
            _ => {}
        }
        match extract_thread_goal(&v) {
            Some(updated) => {
                goal = updated.as_ref().map_or_else(String::new, goal_display_name);
                thread_goal = updated;
            }
            None => {
                if let Some(g) = extract_goal(&v) {
                    goal = g;
                }
            }
        }
        if let Some(p) = extract_permit(&v) {
            permit = Some(p);
        } else if clears_permit(&v) {
            permit = None;
        }
        if let Some(s) = v
            .get("parentSessionId")
            .or(v.get("parent_session_id"))
            .and_then(|x| x.as_str())
        {
            if parent_id.is_empty() && !s.is_empty() && s != session_id {
                parent_id = s.to_string();
            }
        }
        if let Some(s) = v
            .get("agentType")
            .or(v.get("agent_type"))
            .or(v.pointer("/payload/agent_type"))
            .or(v.pointer("/payload/agentType"))
            .and_then(|x| x.as_str())
        {
            if agent_kind.is_empty() && looks_like_sub_kind(s) {
                agent_kind = s.to_string();
            }
        }
        if v.get("isSidechain").and_then(|x| x.as_bool()) == Some(true) && agent_kind.is_empty() {
            agent_kind = "サブ".into();
        }
        let inner = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
        if inner.contains("sub_agent") && agent_kind.is_empty() {
            agent_kind = "サブ".into();
        }
        if runtime == "codex" {
            if v.get("type").and_then(Value::as_str) == Some("event_msg") {
                match inner {
                    "task_started" => codex_end_in_tail = None,
                    "task_complete" | "turn_aborted" | "interrupted" => {
                        codex_end_in_tail = Some(from_tail.get());
                    }
                    _ => {}
                }
            }
            if full {
                codex_build.note(&v, last_ts);
            }
        }
        if full && runtime == "claude" {
            claude_build.note_bash(&v, last_ts);
        }
        if runtime == "claude"
            && (v["attachment"]["type"] == "hook_additional_context"
                || matches!(v["subtype"].as_str(), Some("hook_started" | "hook_progress" | "hook_response")))
        {
            if full {
                claude_build.note_hook_context(&v, last_ts);
            }
            return;
        }
        if full && runtime == "grok" {
            grok_build.note(&v, last_ts);
        }
        let got = extract_msg(&v, runtime == "claude");
        if let Some(names) = got.tool_names.as_ref().filter(|names| !names.is_empty()) {
            if full {
                claude_build.touch(last_ts);
                for name in names {
                    logs.push(LogLine {
                        id: format!("{}:{}:{}", last_ts, hash(name), logs.len()),
                        at: last_ts,
                        stream: "tool".into(),
                        text: name.clone(),
                        role: "tool".into(),
                    });
                }
            }
        }
        let mut role = message_role(&v).or(got.role);
        if claude_parent.is_some() {
            if claude_error(&v, &got.text).is_some() {
                child_failed = true;
            } else if matches!(role, Some("user" | "assistant")) && !got.text.is_empty() {
                child_failed = false;
            }
        }
        if role.is_none() && !got.reasoning.is_empty() && got.text.is_empty() {
            role = Some("reasoning");
        }
        if got.text.is_empty() && got.reasoning.is_empty() && got.images.is_empty() {
            if full && runtime == "claude" {
                claude_build.note_error(&v, "", last_ts);
            }
            return;
        }
        let injected = runtime == "claude" && role == Some("user") && injected_user_turn(&got.text).is_some();
        let mut text = if injected {
            got.text.trim().to_owned()
        } else if role == Some("user") {
            strip_wrapper(&got.text)
        } else {
            human_text(&got.text)
        };
        let codex = runtime == "codex";
        if role == Some("user") && (!codex || text.trim().starts_with("/goal")) {
            match parse_goal_cmd(&text, codex) {
                Some(GoalCmd::Set(s)) => match thread_goal.as_ref() {
                    Some(current) if codex && current.objective == s => goal = goal_display_name(current),
                    _ => {
                        if codex {
                            thread_goal = Some(ThreadGoal::active(s.clone()));
                        }
                        goal = s;
                    }
                },
                Some(GoalCmd::Clear) => {
                    thread_goal = None;
                    goal.clear();
                }
                Some(GoalCmd::Status(status)) => {
                    if let Some(current) = thread_goal.as_mut() {
                        current.status = status;
                        goal = goal_display_name(current);
                    } else if !goal.is_empty() {
                        let mut current = ThreadGoal::active(goal.clone());
                        current.status = status;
                        goal = goal_display_name(&current);
                        thread_goal = Some(current);
                    }
                }
                None => {}
            }
        }
        if text.is_empty() && got.reasoning.is_empty() && got.images.is_empty() {
            if full && runtime == "claude" {
                claude_build.note_error(&v, &text, last_ts);
            }
            return;
        }
        if !injected && (looks_like_identity(&text) || looks_like_identity(&got.text)) {
            return;
        }
        if !injected && first_human.is_empty() && !text.is_empty() && role == Some("user") && (!from_tail.get() || terminal_list) && !looks_like_nudge(&text) {
            first_human = if terminal_list { clip_body(&text, 240) } else { text.clone() };
        }
        if !injected && !text.is_empty() && role != Some("tool") {
            last_text = if terminal_list { clip_body(&text, 240) } else { text.clone() };
        }
        let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        last_role = typ.to_string();
        waiting = role == Some("assistant") && !got.note && (text.trim_end().ends_with('?') || text.contains("確認して"));
        if terminal_detail {
            if matches!(role, Some("user" | "assistant")) && !text.is_empty() {
                push_terminal_message(&mut turns, role.unwrap(), text, last_ts);
            }
            return;
        }
        if !full {
            return;
        }
        if role == Some("reasoning")
            || (role == Some("assistant") && text.is_empty() && !got.reasoning.is_empty() && got.images.is_empty())
        {
            if runtime == "claude" {
                claude_build.touch(last_ts);
            }
            let chunk = if got.reasoning.is_empty() { &text } else { &got.reasoning };
            if !chunk.is_empty() {
                if let Some(prev) = turns.last_mut() {
                    if prev.role == "assistant" {
                        if !prev.reasoning.is_empty() {
                            prev.reasoning.push('\n');
                        }
                        prev.reasoning.push_str(&clip_reason(chunk, 8000));
                        logs.push(LogLine {
                            id: format!("{}:r:{}:{}", last_ts, hash(chunk), logs.len()),
                            at: last_ts,
                            stream: "system".into(),
                            text: clip_reason(chunk, 8000),
                            role: "reasoning".into(),
                        });
                        return;
                    }
                }
                if !pending_reason.is_empty() {
                    pending_reason.push('\n');
                }
                pending_reason.push_str(chunk);
                logs.push(LogLine {
                    id: format!("{}:r:{}:{}", last_ts, hash(chunk), logs.len()),
                    at: last_ts,
                    stream: "system".into(),
                    text: clip_reason(chunk, 8000),
                    role: "reasoning".into(),
                });
            }
            return;
        }
        let mut reason = got.reasoning;
        if !pending_reason.is_empty() {
            if reason.is_empty() {
                reason = std::mem::take(&mut pending_reason);
            } else {
                reason = format!("{}\n{reason}", std::mem::take(&mut pending_reason));
            }
        }
        if role == Some("user") {
            pending_reason.clear();
        }
        let role_s = role.unwrap_or("");
        if text.is_empty() && !got.images.is_empty() {
            text = "画像".to_string();
        }
        logs.push(LogLine {
            id: format!("{}:{}:{}", last_ts, hash(&text), logs.len()),
            at: last_ts,
            stream: if typ.contains("tool") || role_s == "tool" { "tool".into() } else { "stdout".into() },
            text: clip(&text, 800),
            role: role_s.into(),
        });
        if role_s != "user" && role_s != "assistant" {
            if runtime == "claude" {
                claude_build.touch(last_ts);
            }
            return;
        }
        // ツールのみ・空パーツのメッセージは空バブルになるので出さない。
        // reasoning だけの turn は「考え中」ブロックとして描画されるので残す
        if text.is_empty() && reason.is_empty() {
            if runtime == "claude" {
                claude_build.note_error(&v, &text, last_ts);
            }
            return;
        }
        if let Some(prev) = turns.last_mut() {
            if prev.role == role_s {
                let old = prev.text.clone();
                let new = clip_body(&text, 4000);
                if old == new {
                    if !reason.is_empty() && prev.reasoning.is_empty() {
                        prev.reasoning = clip_reason(&reason, 8000);
                    }
                    if runtime == "claude" {
                        claude_build.observe(role_s, &text, &v, last_ts, false);
                    }
                    return;
                }
                if role_s == "assistant" && (old.is_empty() || new.starts_with(&old) || old.starts_with(&new)) {
                    if new.len() >= old.len() {
                        prev.text = new;
                        prev.at = last_ts;
                    }
                    if !reason.is_empty() {
                        prev.reasoning = clip_reason(&reason, 8000);
                    }
                    if runtime == "claude" {
                        claude_build.observe(role_s, &text, &v, last_ts, false);
                    }
                    return;
                }
            }
        }
        if runtime == "claude" {
            claude_build.observe(role_s, &text, &v, last_ts, true);
        }
        turns.push(Turn {
            id: format!("t-{}:{}:{}", last_ts, hash(&text), turns.len()),
            at: last_ts,
            role: role_s.into(),
            text: clip_body(&text, 4000),
            reasoning: clip_reason(&reason, 8000),
            images: got.images,
        });
    };

    let mut has_gap = false;
    if full || terminal_detail {
        let file = fs::File::open(path).ok()?;
        let reader = BufReader::with_capacity(128 * 1024, file);
        for line in reader.lines() {
            if let Ok(line) = line {
                feed(&line);
                if terminal_excluded.get() {
                    return None;
                }
            }
        }
    } else {
        let (head, tail, gap) = if terminal_list {
            read_terminal_edges(path)?
        } else {
            read_prefix_and_tail(path, 48, 96 * 1024, LIST_TAIL)?
        };
        has_gap = gap;
        from_tail.set(false);
        for line in head.lines() {
            feed(line);
            if terminal_excluded.get() {
                return None;
            }
        }
        if !tail.is_empty() {
            from_tail.set(gap);
            for line in tail.lines() {
                feed(line);
                if terminal_excluded.get() {
                    return None;
                }
            }
        }
    }
    if terminal_list && first_human.is_empty() && (!has_gap || session_id.is_empty()) {
        return None;
    }
    if !terminal_list && runtime == "codex" && has_gap && title.is_none() && first_human.is_empty() {
        // 大きい開発者メッセージが続くと、先頭の読み取り範囲に依頼が入らない。
        let reader = BufReader::new(fs::File::open(path).ok()?);
        first_human = reader.lines().take(128).map_while(Result::ok).find_map(|line| {
            if !line.contains("\"user\"") && !line.contains("user_message") {
                return None;
            }
            let event = serde_json::from_str::<Value>(&line).ok()?;
            if message_role(&event) != Some("user") {
                return None;
            }
            let raw = extract_msg(&event, false).text;
            let text = strip_wrapper(&raw);
            (usable_name(&text) && !looks_like_identity(&raw) && !looks_like_nudge(&text)).then_some(text)
        }).unwrap_or_default();
    }
    codex_build.flush();
    if !saw {
        return None;
    }
    if !terminal_list && !terminal_detail && token_stats.weight() == 0 && runtime == "codex" {
        token_stats = harvest_codex_tokens(path);
    }
    token_stats.fill();
    if model.is_empty() && runtime == "codex" {
        model = codex_config_model(path);
    }
    if full {
        if logs.len() > 200 {
            logs.drain(0..logs.len() - 200);
        }
        if turns.len() > 500 {
            turns.drain(0..turns.len() - 500);
        }
    }
    if cwd.is_empty() {
        cwd = infer_cwd(path);
    }
    let mut finished = false;
    if runtime == "claude" {
        title = claude_title.title().map(str::to_owned).or(title);
    } else if runtime == "codex" {
        title = crate::providers::provider_titles::codex_index_dir(path)
            .and_then(|dir| crate::providers::provider_titles::codex_title(dir, &session_id))
            .or(title);
    }
    let name = if let Some(parent) = claude_parent {
        parent_id = parent.to_owned();
        // Claude writes the parent's sessionId into every sidechain row.
        session_id = path.file_stem()?.to_str()?.to_owned();
        agent_kind = "サブ".into();
        let meta = claude_subagent_meta(path);
        claude_build.trace.agent_type = meta.as_ref()
            .and_then(|value| value.get("agentType"))
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .map(str::to_owned);
        finished = meta.as_ref().and_then(|v| v.get("finished")).and_then(Value::as_bool) == Some(true);
        if let Some(m) = meta.as_ref().and_then(|v| v.get("model")).and_then(Value::as_str) {
            model = m.to_owned();
        }
        meta.as_ref()
            .and_then(|v| v.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| usable_name(s))
            .map(str::to_owned)
            .or_else(|| usable_name(&first_human).then(|| clip(&first_human, 45)))
            .unwrap_or_else(|| "サブ".into())
    } else {
        if spawned_sub(&agent_kind, &model, runtime) && agent_kind.is_empty() {
            agent_kind = "サブ".into();
        } else if !spawned_sub(&agent_kind, &model, runtime) {
            parent_id.clear();
            agent_kind.clear();
        }
        display_name(title.clone(), &goal, &first_human, &cwd, path)
    };
    let slug = basename(&cwd)
        .filter(|b| usable_name(b) && !looks_like_year(b))
        .unwrap_or_else(|| name.clone());
    let beat = last_ts.max(modified as u64);
    let age = now.saturating_sub(beat as u128);
    if finished {
        permit = None;
    }
    let pending = permit.as_ref().map(|p| !p.kind.is_empty()).unwrap_or(false);
    let codex_ended = codex_end_in_tail.is_some_and(|in_tail| in_tail || !has_gap);
    let status = if child_failed {
        "error"
    } else if finished {
        "idle"
    } else if pending {
        "waiting"
    } else if runtime == "codex" {
        if !codex_ended && age < RUNNING_MS { "running" } else { "idle" }
    } else if age < RUNNING_MS {
        if waiting { "waiting" } else { "running" }
    } else if (waiting || last_role == "user") && age < WAITING_MS {
        "waiting"
    } else {
        "idle"
    };
    let mut hb = heartbeat_from(&beats, now);
    pulse_heartbeat(&mut hb, beat, now);
    let task = if pending {
        format!("要対応 · {}", clip(&permit.as_ref().map(|p| p.title.as_str()).unwrap_or(""), 60))
    } else if last_text.trim().is_empty() {
        if status == "running" {
            "動作中".into()
        } else {
            "—".into()
        }
    } else {
        clip(&last_text, 80)
    };
    let last_event = if terminal_list {
        last_text
    } else if pending {
        permit
            .as_ref()
            .map(|p| {
                if p.detail.is_empty() {
                    p.title.clone()
                } else {
                    clip(&p.detail, 100)
                }
            })
            .unwrap_or_else(|| task.clone())
    } else if last_text.trim().is_empty() {
        task.clone()
    } else {
        clip(&last_text, 100)
    };
    let mut agent = Agent {
        id: format!("{runtime}:{}", hash(&path.to_string_lossy())),
        slug,
        name,
        title_from_provider: title.is_some(),
        status: status.into(),
        runtime: runtime.into(),
        model,
        provider: String::new(),
        task: task.clone(),
        last_event,
        started_at: if first_ts == u64::MAX { modified as u64 } else { first_ts },
        last_beat_at: beat,
        tokens_in: token_stats.input,
        tokens_out: token_stats.output + token_stats.reason,
        token_stats,
        files: vec![],
        logs,
        heartbeat: hb,
        waiting_notified: status == "waiting",
        session_id: if session_id.is_empty() {
            grok_session_id(path)
        } else {
            session_id
        },
        cwd,
        path: path.to_string_lossy().into(),
        turns,
        goal,
        thread_goal,
        permit: permit.unwrap_or_default(),
        parent_id,
        agent_kind,
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
        continues: String::new(),
        chain: vec![],
        head_uuid,
        tail_uuid,
        first_text: first_human,
        recorded_branch,
        codex: codex_build.trace,
        claude: claude_build.trace,
        grok: grok_build.trace,
        opencode: OpenCodeTrace::default(),
    };
    apply_grok_sidecars(path, &mut agent, full);
    if looks_like_identity(&agent.name) {
        agent.name = basename(&agent.cwd).filter(|b| usable_name(b)).unwrap_or_else(|| "無題".into());
    }
    Some(agent)
}

fn extract_msg(v: &Value, separate_tool_names: bool) -> Extracted {
    let mut out = Extracted {
        tool_names: separate_tool_names.then(Vec::new),
        ..Extracted::default()
    };
    if let Some(u) = v.pointer("/params/update").or(v.get("update")) {
        if let Some(s) = u
            .pointer("/content/text")
            .or(u.get("text"))
            .or(u.pointer("/content/content"))
            .and_then(|x| x.as_str())
        {
            push_text(&mut out.text, s);
        }
    }
    for c in [
        v.pointer("/message/content"),
        v.pointer("/payload/content"),
        v.get("content"),
        v.pointer("/payload/message"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(s) = c.as_str() {
            push_text(&mut out.text, s);
        }
        if let Some(arr) = c.as_array() {
            walk_blocks(arr, &mut out);
        }
        if let Some(obj) = c.as_object() {
            if let Some(s) = obj.get("text").and_then(|x| x.as_str()) {
                push_text(&mut out.text, s);
            }
            if let Some(arr) = obj.get("content").and_then(|x| x.as_array()) {
                walk_blocks(arr, &mut out);
            }
        }
    }
    for key in [
        "/payload/message",
        "/payload/text",
        "/payload/input_text",
        "/text",
        "/message/text",
    ] {
        if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
            push_text(&mut out.text, s);
        }
    }
    let ptyp = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
    let ityp = v
        .pointer("/item/type")
        .or(v.pointer("/payload/item/type"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    for key in [
        "/payload/reasoning",
        "/reasoning",
        "/thinking",
        "/message/reasoning",
        "/reasoning_content",
        "/payload/reasoning_content",
        "/payload/item/reasoning",
    ] {
        if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
            push_text(&mut out.reasoning, s);
        }
    }
    if ptyp.contains("reason") || ptyp == "thinking" || ityp.contains("reason") || ityp == "thinking" {
        for key in ["/payload/text", "/payload/message", "/payload/delta", "/delta", "/item/text", "/item/thinking"] {
            if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
                push_text(&mut out.reasoning, s);
            }
        }
    }
    for sum in [
        v.pointer("/payload/summary"),
        v.pointer("/item/summary"),
        v.pointer("/payload/item/summary"),
        v.get("summary"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(arr) = sum.as_array() {
            walk_blocks(arr, &mut out);
        }
        // turn_context の summary は「要約の設定」（"none" など）で、考えた内容ではない。
        if let Some(s) = sum.as_str().filter(|_| v.get("type").and_then(|x| x.as_str()) != Some("turn_context")) {
            push_text(&mut out.reasoning, s);
        }
    }
    if let Some(item) = v.get("item").or(v.pointer("/payload/item")) {
        let ityp = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if ityp.contains("reason") || ityp == "thinking" {
            out.role = Some("reasoning");
            if let Some(s) = item
                .get("text")
                .or(item.get("thinking"))
                .or(item.get("content"))
                .and_then(|x| x.as_str())
            {
                push_text(&mut out.reasoning, s);
            }
            if let Some(arr) = item.get("summary").or(item.get("content")).and_then(|x| x.as_array()) {
                walk_blocks(arr, &mut out);
            }
        } else {
            if let Some(s) = item
                .get("text")
                .or(item.get("message"))
                .or(item.get("content"))
                .and_then(|x| x.as_str())
            {
                push_text(&mut out.text, s);
            }
            if let Some(arr) = item.get("content").and_then(|x| x.as_array()) {
                walk_blocks(arr, &mut out);
            }
        }
    }
    if let Some(arr) = v.pointer("/payload/images").or(v.get("images")).and_then(|x| x.as_array()) {
        for b in arr {
            collect_image(b, &mut out.images);
        }
    }
    if let Some(arr) = v.pointer("/payload/input").and_then(|x| x.as_array()) {
        walk_blocks(arr, &mut out);
    }
    if let Some(arr) = v.pointer("/payload/local_images").and_then(|x| x.as_array()) {
        for b in arr {
            if let Some(s) = b.as_str() {
                out.images.push(s.to_string());
            } else {
                collect_image(b, &mut out.images);
            }
        }
    }
    out
}

pub(super) fn parse_hisyocode(raw: &str, path: &Path, now: u128) -> Option<Agent> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| basename(&path.to_string_lossy()))?;
    if v.get("status").and_then(|x| x.as_str()).is_none() && v.get("task").is_none() {
        return None;
    }
    let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("idle");
    let runtime = v.get("runtime").and_then(|x| x.as_str()).unwrap_or("agents");
    let updated = parse_time(v.get("updatedAt").or(v.get("updated_at"))).unwrap_or(now as u64);
    Some(Agent {
        id: v
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("hisyocode:{}", hash(&path.to_string_lossy()))),
        slug: v
            .get("slug")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .or_else(|| v.get("cwd").and_then(|x| x.as_str()).and_then(basename))
            .unwrap_or_else(|| name.clone()),
        title_from_provider: false,
        name,
        status: status.into(),
        runtime: runtime.into(),
        model: v.get("model").and_then(|x| x.as_str()).unwrap_or("").into(),
        provider: String::new(),
        task: v.get("task").and_then(|x| x.as_str()).unwrap_or("—").into(),
        last_event: v
            .get("lastEvent")
            .or(v.get("last_event"))
            .and_then(|x| x.as_str())
            .unwrap_or("—")
            .into(),
        started_at: parse_time(v.get("startedAt")).unwrap_or(updated),
        last_beat_at: updated,
        tokens_in: v.get("tokensIn").and_then(|x| x.as_u64()).unwrap_or(0),
        tokens_out: v.get("tokensOut").and_then(|x| x.as_u64()).unwrap_or(0),
        token_stats: serde_json::from_value(v.get("tokenStats").cloned().unwrap_or(Value::Null))
            .unwrap_or_default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[updated], now),
        waiting_notified: status == "waiting",
        session_id: v.get("sessionId").and_then(|x| x.as_str()).unwrap_or("").into(),
        cwd: v.get("cwd").and_then(|x| x.as_str()).unwrap_or("").into(),
        path: path.to_string_lossy().into(),
        turns: vec![],
        goal: v.get("goal").and_then(|x| x.as_str()).unwrap_or("").into(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}

pub(super) fn parse_loose_json(raw: &str, path: &Path, runtime: &str, modified: u128, now: u128) -> Option<Agent> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if v.is_array() {
        return None;
    }
    let updated = parse_time(
        v.get("updatedAt")
            .or(v.get("updated_at"))
            .or(v.pointer("/time/updated")),
    )
    .unwrap_or(modified as u64);
    if now.saturating_sub(updated as u128) > walk_ms() && now.saturating_sub(modified) > walk_ms() {
        return None;
    }
    let cwd = v
        .get("directory")
        .or(v.get("cwd"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let stored_title = v.get("title").or(v.get("name")).or(v.get("summary")).and_then(Value::as_str);
    let title_from_provider = if runtime == "opencode" {
        stored_title.and_then(crate::providers::provider_titles::opencode_title).is_some()
    } else {
        stored_title.and_then(crate::providers::provider_titles::usable).is_some()
    };
    let title = stored_title
        .and_then(crate::providers::provider_titles::usable)
        .map(str::to_owned)
        .or_else(|| basename(cwd))
        .or_else(|| basename(&path.to_string_lossy()))?;
    let last = v
        .get("preview")
        .or(v.get("summary"))
        .and_then(|x| x.as_str())
        .unwrap_or("—");
    Some(Agent {
        id: format!(
            "{runtime}:{}",
            v.get("id")
                .and_then(|x| x.as_str())
                .unwrap_or(&hash(&path.to_string_lossy()))
        ),
        slug: basename(cwd).unwrap_or_else(|| title.clone()),
        name: title,
        title_from_provider,
        status: if now.saturating_sub(modified) < RUNNING_MS {
            "running".into()
        } else {
            "idle".into()
        },
        runtime: runtime.into(),
        model: v.get("model").and_then(|x| x.as_str()).unwrap_or("").into(),
        provider: String::new(),
        task: clip(last, 80),
        last_event: clip(last, 100),
        started_at: parse_time(v.get("createdAt").or(v.pointer("/time/created"))).unwrap_or(updated),
        last_beat_at: updated.max(modified as u64),
        tokens_in: 0,
        tokens_out: 0,
        token_stats: TokenUse::default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[updated, modified as u64], now),
        waiting_notified: false,
        session_id: v.get("id").and_then(|x| x.as_str()).unwrap_or("").into(),
        cwd: cwd.to_string(),
        path: path.to_string_lossy().into(),
        turns: vec![],
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}
