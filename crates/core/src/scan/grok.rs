use super::*;

#[derive(Default)]
pub(super) struct GrokBuild {
    pub(super) trace: GrokTrace,
    /// toolCallId → (marker index, item index)
    pub(super) tools: HashMap<String, (usize, usize)>,
}

impl GrokBuild {
    /// `turn_completed` は本文が無く後段で捨てられる。ここで印だけ残す。
    pub(super) fn note(&mut self, v: &Value, at: u64) {
        let Some(update) = v.pointer("/params/update").or(v.get("update")) else {
            return;
        };
        let su = update.get("sessionUpdate").and_then(|x| x.as_str()).unwrap_or("");
        if su == "user_message_chunk" {
            self.trace.markers.push(GrokMarker {
                started_at: at,
                completed_at: 0,
                end: GrokEnd::Open,
                usage: None,
                items: Vec::new(),
            });
            return;
        }
        if su == "plan" {
            self.note_plan(update, at);
            return;
        }
        if su == "tool_call" || su == "tool_call_update" {
            if !self.note_plan_tool(update, at) && !self.note_file(update, at) {
                self.note_command(update, at);
            }
            return;
        }
        if su == "retry_state" {
            self.note_retry(update, at);
            return;
        }
        if su != "turn_completed" {
            return;
        }
        let usage = update.get("usage").filter(|u| u.is_object()).map(grok_turn_usage);
        let context_used = usage.as_ref().map(|u| {
            u.input.saturating_add(u.cached_input).saturating_add(u.cache_write)
        });
        {
            let Some(marker) = self
                .trace
                .markers
                .iter_mut()
                .rev()
                .find(|marker| matches!(marker.end, GrokEnd::Open))
            else {
                return;
            };
            marker.completed_at = at;
            let reason = update
                .get("stop_reason")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let end = match reason.as_str() {
                "cancelled" | "interrupted" | "aborted" => GrokEnd::Interrupted,
                "error" | "failed" | "fail" => {
                    let message = grok_stop_message(update);
                    let class = classify_error(&message);
                    marker.items.push((
                        at,
                        TurnItem::Error {
                            class: class.clone(),
                            message,
                        },
                    ));
                    GrokEnd::Failed(class)
                }
                _ => GrokEnd::Completed,
            };
            marker.end = end;
            if let Some(usage) = usage {
                marker.usage = Some(usage);
            }
        }
        if let Some(used) = context_used {
            self.trace.context_used = used;
        }
    }

    /// 途中の再試行。終端は変えない。後の `end_turn` は Completed のまま。
    fn note_retry(&mut self, update: &Value, at: u64) {
        let Some(marker) = self.trace.markers.last_mut() else {
            return;
        };
        let kind = update
            .get("error_type")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let detail = grok_field_text(update.get("message"));
        let reason = grok_field_text(update.get("reason"));
        let message = if !detail.is_empty() {
            detail
        } else if !reason.is_empty() {
            reason.clone()
        } else {
            "error".into()
        };
        let class = grok_retry_class(&kind, &message, &reason);
        marker.items.push((at, TurnItem::Error { class, message }));
    }

    /// `plan` の entries。空なら積まない。呼び出しごとに別の Plan。
    pub(super) fn note_plan(&mut self, update: &Value, at: u64) {
        let steps = plan_steps(update);
        if steps.is_empty() {
            return;
        }
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        self.trace.markers[marker_idx]
            .items
            .push((at, TurnItem::Plan { steps }));
    }

    /// todo_write / think。同じ toolCallId の再更新は置き換える。
    fn note_plan_tool(&mut self, update: &Value, at: u64) -> bool {
        let id = update.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("");
        if !id.is_empty() {
            if let Some((marker_idx, item_idx)) = self.tools.get(id).copied() {
                let is_plan = self
                    .trace
                    .markers
                    .get(marker_idx)
                    .and_then(|marker| marker.items.get(item_idx))
                    .is_some_and(|(_, item)| matches!(item, TurnItem::Plan { .. }));
                if !is_plan {
                    return false;
                }
                if grok_is_plan_tool(update) {
                    if let Some(raw) = update.get("rawInput") {
                        let steps = plan_steps(raw);
                        if !steps.is_empty() {
                            if let Some((_, item)) = self
                                .trace
                                .markers
                                .get_mut(marker_idx)
                                .and_then(|marker| marker.items.get_mut(item_idx))
                            {
                                *item = TurnItem::Plan { steps };
                            }
                        }
                    }
                }
                return true;
            }
        }
        if !grok_is_plan_tool(update) {
            return false;
        }
        let steps = update.get("rawInput").map(plan_steps).unwrap_or_default();
        if steps.is_empty() {
            return true;
        }
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return true;
        };
        let item_idx = self.trace.markers[marker_idx].items.len();
        self.trace.markers[marker_idx]
            .items
            .push((at, TurnItem::Plan { steps }));
        if !id.is_empty() {
            self.tools.insert(id.to_string(), (marker_idx, item_idx));
        }
        true
    }

    /// execute / run_terminal_command。開始と更新は toolCallId で対にする。
    fn note_command(&mut self, update: &Value, at: u64) {
        let id = update.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("");
        if !id.is_empty() {
            if let Some(&(marker_idx, item_idx)) = self.tools.get(id) {
                self.fill_command(marker_idx, item_idx, update);
                return;
            }
        }
        if !grok_is_exec(update) {
            return;
        }
        let Some(command) = grok_command_line(update) else {
            return;
        };
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        let item_idx = self.trace.markers[marker_idx].items.len();
        self.trace.markers[marker_idx].items.push((
            at,
            TurnItem::Command {
                command,
                context: command_context(at, update.get("rawInput")),
                exit_code: None,
                output: None,
                end: crate::session::CommandEnd::Unspecified,
            },
        ));
        self.fill_command(marker_idx, item_idx, update);
        if !id.is_empty() {
            self.tools.insert(id.to_string(), (marker_idx, item_idx));
        }
    }

    /// edit / search_replace / write。失敗した更新はファイルを変えていないので外す。
    fn note_file(&mut self, update: &Value, at: u64) -> bool {
        let id = update.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("");
        let found = if id.is_empty() {
            None
        } else {
            self.tools.get(id).copied()
        };
        if let Some((marker_idx, item_idx)) = found {
            let is_file = self
                .trace
                .markers
                .get(marker_idx)
                .and_then(|marker| marker.items.get(item_idx))
                .is_some_and(|(_, item)| matches!(item, TurnItem::FileChange { .. }));
            if !is_file {
                return false;
            }
            if grok_tool_failed(update) {
                self.remove_tool_item(marker_idx, item_idx, id);
            }
            return true;
        }
        let Some(change) = grok_file_change(update) else {
            return false;
        };
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return true;
        };
        let item_idx = self.trace.markers[marker_idx].items.len();
        self.trace.markers[marker_idx].items.push((at, change));
        if !id.is_empty() {
            self.tools.insert(id.to_string(), (marker_idx, item_idx));
        }
        if grok_tool_failed(update) {
            self.remove_tool_item(marker_idx, item_idx, id);
        }
        true
    }

    fn remove_tool_item(&mut self, marker_idx: usize, item_idx: usize, id: &str) {
        let Some(marker) = self.trace.markers.get_mut(marker_idx) else {
            return;
        };
        if item_idx >= marker.items.len() {
            return;
        }
        marker.items.remove(item_idx);
        for (marker, index) in self.tools.values_mut() {
            if *marker == marker_idx && *index > item_idx {
                *index -= 1;
            }
        }
        if !id.is_empty() {
            self.tools.remove(id);
        }
    }

    pub(super) fn fill_command(&mut self, marker_idx: usize, item_idx: usize, update: &Value) {
        let Some(marker) = self.trace.markers.get_mut(marker_idx) else {
            return;
        };
        let Some((_, item)) = marker.items.get_mut(item_idx) else {
            return;
        };
        let TurnItem::Command { exit_code, output, end, .. } = item else {
            return;
        };
        match update.get("status").and_then(Value::as_str) {
            Some("failed") => {
                *exit_code = Some(1);
                *end = crate::session::CommandEnd::Failed;
            }
            Some("completed") => *end = crate::session::CommandEnd::Succeeded,
            _ => {}
        }
        if output.is_none() {
            if let Some(text) = grok_command_output(update) {
                *output = Some(text);
            }
        }
    }
}

/// `costUsdTicks` と `totalTokens` は読まない。
fn grok_turn_usage(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: json_num(usage.get("inputTokens")),
        cached_input: json_num(usage.get("cachedReadTokens")),
        cache_write: json_num(usage.get("cacheCreationTokens")),
        output: json_num(usage.get("outputTokens")),
        reasoning: json_num(usage.get("reasoningTokens")),
    }
}

fn grok_is_plan_tool(update: &Value) -> bool {
    if grok_meta_tool(update) == "todo_write" {
        return true;
    }
    if update.get("kind").and_then(|x| x.as_str()) == Some("think") {
        return true;
    }
    update
        .get("rawInput")
        .and_then(|raw| raw.get("todos"))
        .and_then(|todos| todos.as_array())
        .is_some()
}

fn grok_is_exec(update: &Value) -> bool {
    update.get("kind").and_then(|x| x.as_str()) == Some("execute")
        || grok_command_line(update).is_some()
        || update
            .get("_meta")
            .and_then(|meta| meta.get("x.ai/tool"))
            .and_then(|tool| tool.get("name"))
            .and_then(|name| name.as_str())
            == Some("run_terminal_command")
}

fn grok_tool_failed(update: &Value) -> bool {
    update.get("status").and_then(|x| x.as_str()) == Some("failed")
}

fn grok_meta_tool(update: &Value) -> &str {
    update
        .get("_meta")
        .and_then(|meta| meta.get("x.ai/tool"))
        .and_then(|tool| tool.get("name"))
        .and_then(|name| name.as_str())
        .unwrap_or("")
}

/// kind `edit`、または search_replace / write。行数は `line_count`。
fn grok_file_change(update: &Value) -> Option<TurnItem> {
    let name = grok_meta_tool(update);
    let kind = update.get("kind").and_then(|x| x.as_str()).unwrap_or("");
    let raw = update.get("rawInput");
    let file_path = raw
        .and_then(|raw| raw.get("file_path"))
        .and_then(|path| path.as_str())
        .unwrap_or("");
    let old = raw.and_then(|raw| raw.get("old_string")).and_then(|text| text.as_str());
    let new = raw.and_then(|raw| raw.get("new_string")).and_then(|text| text.as_str());
    let content = raw.and_then(|raw| raw.get("content")).and_then(|text| text.as_str());
    let has_edit = old.is_some() || new.is_some();
    let has_content = content.is_some();
    let named = matches!(name, "search_replace" | "write" | "edit");
    let shaped = !file_path.is_empty() && (has_edit || has_content);
    if !named && kind != "edit" && !shaped {
        return None;
    }
    let path = if !file_path.is_empty() {
        file_path
    } else {
        update
            .get("locations")
            .and_then(|locs| locs.as_array())
            .and_then(|locs| locs.first())
            .and_then(|loc| loc.get("path"))
            .and_then(|path| path.as_str())
            .unwrap_or("")
    };
    if path.is_empty() {
        return None;
    }
    let as_write = name == "write" || (has_content && !has_edit && name != "search_replace" && name != "edit");
    let (additions, deletions) = if as_write {
        (Some(line_count(content.unwrap_or(""))), None)
    } else {
        (Some(line_count(new.unwrap_or(""))), Some(line_count(old.unwrap_or(""))))
    };
    Some(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    })
}

fn grok_command_line(update: &Value) -> Option<String> {
    let command = update
        .get("rawInput")
        .and_then(|raw| raw.get("command"))
        .and_then(|command| command.as_str())
        .unwrap_or("")
        .trim();
    if command.is_empty() {
        None
    } else {
        Some(command.to_string())
    }
}

fn grok_command_output(update: &Value) -> Option<String> {
    let text = grok_output_text(update.get("content")?);
    if text.is_empty() {
        None
    } else {
        Some(trunc_output(&text))
    }
}

fn grok_output_text(content: &Value) -> String {
    let mut out = String::new();
    grok_collect_text(content, &mut out);
    out
}

fn grok_collect_text(value: &Value, out: &mut String) {
    if let Some(text) = value.as_str() {
        grok_push_piece(out, text);
        return;
    }
    if let Some(blocks) = value.as_array() {
        for block in blocks {
            grok_collect_text(block, out);
        }
        return;
    }
    if let Some(inner) = value.get("content") {
        grok_collect_text(inner, out);
        return;
    }
    if let Some(text) = value.get("text").and_then(|text| text.as_str()) {
        grok_push_piece(out, text);
    }
}

fn grok_push_piece(out: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(text);
}

fn grok_field_text(v: Option<&Value>) -> String {
    v.and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

/// `agent_result` が空でない文字列ならそれ。無ければ `error.message`、`error` 文字列、最後は "error"。
fn grok_stop_message(update: &Value) -> String {
    if let Some(text) = update.get("agent_result").and_then(|x| x.as_str()) {
        let text = text.trim();
        if !text.is_empty() {
            return text.to_string();
        }
    }
    if let Some(err) = update.get("error") {
        if let Some(message) = err.get("message").and_then(|x| x.as_str()) {
            let message = message.trim();
            if !message.is_empty() {
                return message.to_string();
            }
        }
        if let Some(message) = err.as_str() {
            let message = message.trim();
            if !message.is_empty() {
                return message.to_string();
            }
        }
    }
    "error".to_string()
}

/// 本文の usage / rate limit を先に取る。それ以外は `http` が Transport、`api` が Provider。
fn grok_retry_class(error_type: &str, message: &str, reason: &str) -> ErrorClass {
    if classify_error(message) == ErrorClass::UsageLimit || classify_error(reason) == ErrorClass::UsageLimit {
        return ErrorClass::UsageLimit;
    }
    match error_type {
        "http" => ErrorClass::Transport,
        "api" => ErrorClass::Provider,
        _ => classify_error(message),
    }
}

pub(super) fn grok_session_id(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if stem == "updates" || stem == "chat_history" {
        path.parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into())
            .unwrap_or(stem)
    } else {
        stem
    }
}

fn grok_chat_text(v: &Value) -> String {
    if let Some(s) = v.get("content").and_then(|x| x.as_str()) {
        return s.trim().into();
    }
    if let Some(s) = v.pointer("/message/content").and_then(|x| x.as_str()) {
        return s.trim().into();
    }
    if let Some(s) = v.get("text").and_then(|x| x.as_str()) {
        return s.trim().into();
    }
    let mut out = String::new();
    if let Some(arr) = v
        .get("content")
        .or(v.pointer("/message/content"))
        .and_then(|x| x.as_array())
    {
        for b in arr {
            if let Some(s) = b.get("text").or(b.get("thinking")).and_then(|x| x.as_str()) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(s.trim());
            }
        }
    }
    out
}

pub(super) fn apply_grok_sidecars(path: &Path, agent: &mut Agent, full: bool) {
    let Some(dir) = path.parent() else {
        return;
    };
    if let Ok(raw) = fs::read_to_string(dir.join("summary.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(title) = crate::providers::provider_titles::grok_summary_title(&v) {
                agent.name = clip(title, 48);
                agent.title_from_provider = true;
            }
            if let Some(id) = v.pointer("/info/id").or(v.get("id")).and_then(|x| x.as_str()) {
                if !id.is_empty() && id != "updates" {
                    agent.session_id = id.into();
                }
            }
        }
    }
    let hist = dir.join("chat_history.jsonl");
    if !hist.exists() {
        return;
    }
    let Ok(file) = fs::File::open(&hist) else {
        return;
    };
    let mut turns: Vec<Turn> = Vec::new();
    let mut first_user = String::new();
    let mut last = String::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let typ = v.get("type").or(v.get("role")).and_then(|x| x.as_str()).unwrap_or("");
        let role = match typ {
            "user" | "human" => "user",
            "assistant" | "ai" | "model" | "agent" => "assistant",
            _ => continue,
        };
        let text = grok_chat_text(&v);
        if text.is_empty() || looks_like_identity(&text) {
            continue;
        }
        let shown = if role == "user" { strip_wrapper(&text) } else { human_text(&text) };
        if shown.is_empty() {
            continue;
        }
        if role == "user" && first_user.is_empty() && !looks_like_nudge(&shown) {
            first_user = shown.clone();
        }
        last = shown.clone();
        if full {
            turns.push(Turn {
                id: format!("g-{}:{}", turns.len(), hash(&shown)),
                at: parse_time(v.get("timestamp")).unwrap_or(agent.last_beat_at),
                role: role.into(),
                text: clip(&shown, 4000),
                reasoning: String::new(),
                images: vec![],
            });
        }
    }
    if !last.is_empty() {
        agent.task = clip(&last, 80);
        agent.last_event = clip(&last, 100);
    }
    if !turns.is_empty() {
        agent.turns = turns;
    }
    if looks_like_identity(&agent.name) || agent.name == "updates" || agent.name == "無題" {
        if usable_name(&first_user) {
            agent.name = clip(&first_user, 48);
        }
    }
}
