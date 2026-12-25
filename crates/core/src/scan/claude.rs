use super::*;

#[derive(Default)]
pub(super) struct ClaudeBuild {
    pub(super) trace: ClaudeTrace,
    pub(super) pending_hook_context: Vec<(u64, TurnItem)>,
    /// tool_use id → (marker index, items index)
    pub(super) bash: HashMap<String, (usize, usize)>,
    /// 同じ呼び出しの分割行は、最初の場所に項目ごとの最大値を積む。
    pub(super) requests: HashMap<(String, String), (usize, TokenUsage)>,
    pub(super) saw_per_turn_effort: bool,
}

impl ClaudeBuild {
    pub(super) fn observe(&mut self, role: &str, text: &str, v: &Value, at: u64, new_turn: bool) {
        if role == "user" && new_turn {
            // Claude は中断を直後の user 行で知らせるので、直前の発話を中断にする。
            let end = if text.contains("[Request interrupted by user") {
                if let Some(prev) = self.trace.markers.last_mut() {
                    if !matches!(prev.end, ClaudeEnd::Failed(_)) {
                        prev.end = ClaudeEnd::Interrupted;
                    }
                }
                ClaudeEnd::Interrupted
            } else {
                ClaudeEnd::Open
            };
            self.trace.markers.push(ClaudeMarker {
                started_at: at,
                completed_at: at,
                end,
                errors: Vec::new(),
                items: std::mem::take(&mut self.pending_hook_context),
                usage: None,
                reported_usage: Vec::new(),
            });
            return;
        }
        if let Some((class, message)) = claude_error(v, text) {
            self.fail(at, class, message);
            return;
        }
        self.touch(at);
        if role == "assistant" && !text.is_empty() {
            if let Some(marker) = self.trace.markers.last_mut() {
                marker.end = ClaudeEnd::Completed;
            }
        }
    }

    pub(super) fn note_hook_context(&mut self, record: &Value, at: u64) {
        for context in crate::session::session_prompts::claude_hook_contexts(record) {
            let target = self.trace.markers.last_mut()
                .filter(|marker| context.event != "SessionStart" || matches!(marker.end, ClaudeEnd::Open));
            let items = target.map_or(&mut self.pending_hook_context, |marker| &mut marker.items);
            if !items.iter().any(|(_, item)| matches!(item, TurnItem::HookContext(known) if *known == context)) {
                items.push((at, TurnItem::HookContext(context)));
            }
        }
    }

    pub(super) fn note_error(&mut self, v: &Value, text: &str, at: u64) {
        if let Some((class, message)) = claude_error(v, text) {
            self.fail(at, class, message);
        }
    }

    pub(super) fn fail(&mut self, at: u64, class: ErrorClass, message: String) {
        self.touch(at);
        let item = TurnItem::Error { class: class.clone(), message };
        let Some(marker) = self.trace.markers.last_mut() else {
            return;
        };
        marker.end = ClaudeEnd::Failed(class);
        marker.errors.push(item);
    }

    pub(super) fn touch(&mut self, at: u64) {
        if let Some(marker) = self.trace.markers.last_mut() {
            if at > marker.completed_at {
                marker.completed_at = at;
            }
        }
    }

    /// Bash、Edit 系、TodoWrite の tool_use / tool_result。本文が空で turn に残らない行もここで見る。
    pub(super) fn note_bash(&mut self, v: &Value, at: u64) {
        self.note_assistant_meta(v, at);
        let Some(blocks) = v.pointer("/message/content").and_then(|c| c.as_array()) else {
            return;
        };
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let role = v.pointer("/message/role").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "assistant" || role == "assistant" {
            for block in blocks {
                self.note_bash_use(block, at, v.get("cwd").and_then(Value::as_str));
                self.note_file_use(block, at);
                self.note_plan_use(block, at);
            }
            return;
        }
        if kind == "user" || role == "user" {
            let exit = claude_result_exit(v);
            for block in blocks {
                let open_images = self.note_bash_result(block, exit);
                if block["type"] == "tool_result" {
                    let previews = crate::session::conversation_preview::from_tool(&block["content"]);
                    if !previews.is_empty() {
                        self.push_item(block, at, TurnItem::OutputPreviews { previews });
                    }
                    let mut images = crate::session::conversation_image::content_images(&block["content"]);
                    images.extend(open_images);
                    if !images.is_empty() {
                        self.push_item(block, at, TurnItem::OutputImages { images, tool: true });
                    }
                }
            }
        }
    }

    /// assistant の usage と effort。本文が無いツール行も `note_bash` の入口で見る。
    fn note_assistant_meta(&mut self, v: &Value, at: u64) {
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "system" && v.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            if self.trace.context_at.is_none_or(|sample_at| sample_at < at) {
                self.trace.context_used = crate::usage::claude_post_compact_tokens(v);
                self.trace.context_at = Some(at);
            }
            return;
        }
        let role = v.pointer("/message/role").and_then(|x| x.as_str()).unwrap_or("");
        if kind != "assistant" && role != "assistant" {
            return;
        }
        self.note_effort(v);
        let Some(raw) = v.pointer("/message/usage").filter(|usage| usage.is_object()) else {
            return;
        };
        let usage = claude_usage(raw);
        let request = crate::usage::claude_usage_key(v);
        let duplicate = request.as_ref().and_then(|key| self.requests.get_mut(key));
        let input = usage.input
            .saturating_add(usage.cached_input)
            .saturating_add(usage.cache_write);
        if duplicate.is_none() && input > 0
            && v.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>")
        {
            self.trace.context_at = Some(at);
            self.trace.context_used = Some(input);
        }
        let Some(last) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        let (turn, additional) = match duplicate {
            Some((turn, held)) => {
                let previous = held.clone();
                held.keep_max(&usage);
                (*turn, held.saturating_sub(&previous))
            }
            None => {
                if let Some(key) = request {
                    self.requests.insert(key, (last, usage.clone()));
                }
                (last, usage.clone())
            }
        };
        let marker = &mut self.trace.markers[turn];
        marker.usage.get_or_insert_with(TokenUsage::default).add(&additional);
        if let Some(mut record) = crate::usage::claude_reported_usage(v, &usage) {
            if let Some((_, held)) = record.request.as_ref().and_then(|key| self.requests.get(key)) {
                record.usage = held.clone();
            }
            crate::usage::merge_reported_usage(&mut marker.reported_usage, record);
        } else if let Some(held) = marker.reported_usage.iter_mut().find(|held| {
            held.request.is_some() && held.request == crate::usage::claude_usage_key(v)
        }) {
            held.usage.keep_max(&usage);
        }
    }

    fn note_effort(&mut self, v: &Value) {
        let per_turn = v
            .get("perTurnEffort")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|raw| !raw.is_empty());
        if let Some(raw) = per_turn {
            self.trace.effort = Some(parse_effort(raw));
            self.saw_per_turn_effort = true;
            return;
        }
        if self.saw_per_turn_effort {
            return;
        }
        let Some(raw) = v.get("effort").and_then(|x| x.as_str()).map(str::trim).filter(|raw| !raw.is_empty()) else {
            return;
        };
        self.trace.effort = Some(parse_effort(raw));
    }

    fn note_bash_use(&mut self, block: &Value, at: u64, cwd: Option<&str>) {
        if block.get("type").and_then(|x| x.as_str()) != Some("tool_use") {
            return;
        }
        if block.get("name").and_then(|x| x.as_str()) != Some("Bash") {
            return;
        }
        let command = block.get("input").map(command_text).unwrap_or_default();
        if command.is_empty() {
            return;
        }
        self.push_item(
            block,
            at,
            TurnItem::Command {
                command,
                context: CommandContext { started_at: Some(at), cwd: cwd.map(PathBuf::from) },
                exit_code: None,
                output: None,
                end: crate::session::CommandEnd::Unspecified,
            },
        );
    }

    fn note_file_use(&mut self, block: &Value, at: u64) {
        let Some(item) = claude_file_change(block) else {
            return;
        };
        self.push_item(block, at, item);
    }

    fn note_plan_use(&mut self, block: &Value, at: u64) {
        if block.get("type").and_then(|x| x.as_str()) != Some("tool_use") {
            return;
        }
        if block.get("name").and_then(|x| x.as_str()) != Some("TodoWrite") {
            return;
        }
        let Some(input) = block.get("input") else {
            return;
        };
        let steps = plan_steps(input);
        if steps.is_empty() {
            return;
        }
        // 呼び出しごとに Plan を積む。まとめない。
        self.push_item(block, at, TurnItem::Plan { steps });
    }

    fn push_item(&mut self, block: &Value, at: u64, item: TurnItem) {
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        let item_idx = {
            let items = &mut self.trace.markers[marker_idx].items;
            let item_idx = items.len();
            items.push((at, item));
            item_idx
        };
        let Some(id) = block.get("id").and_then(|x| x.as_str()).filter(|id| !id.is_empty()) else {
            return;
        };
        self.bash.entry(id.to_string()).or_insert((marker_idx, item_idx));
    }

    fn note_bash_result(
        &mut self,
        block: &Value,
        record_exit: Option<i32>,
    ) -> Vec<crate::session::conversation_image::ConversationImage> {
        if block.get("type").and_then(|x| x.as_str()) != Some("tool_result") {
            return Vec::new();
        }
        let Some(id) = block.get("tool_use_id").and_then(|x| x.as_str()) else {
            return Vec::new();
        };
        let Some(&(marker_idx, item_idx)) = self.bash.get(id) else {
            return Vec::new();
        };
        let error_flag = block.get("is_error").and_then(Value::as_bool);
        let is_error = error_flag == Some(true);
        let images = if error_flag == Some(false) && record_exit.is_none_or(|code| code == 0) {
            self.trace.markers.get(marker_idx)
                .and_then(|marker| marker.items.get(item_idx))
                .and_then(|(_, item)| match item {
                    TurnItem::Command { command, context, .. } => Some(
                        crate::subagents::external::output_images(
                            command,
                            context.cwd.as_deref(),
                            &crate::sys::home_dir(),
                        ),
                    ),
                    _ => None,
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if is_error {
            let file = self
                .trace
                .markers
                .get(marker_idx)
                .and_then(|marker| marker.items.get(item_idx))
                .is_some_and(|(_, item)| matches!(item, TurnItem::FileChange { .. }));
            if file {
                // 失敗した編集はファイルを変えていない。
                self.trace.markers[marker_idx].items.remove(item_idx);
                for (marker, index) in self.bash.values_mut() {
                    if *marker == marker_idx && *index > item_idx {
                        *index -= 1;
                    }
                }
                self.bash.remove(id);
                return Vec::new();
            }
        }
        let Some(marker) = self.trace.markers.get_mut(marker_idx) else {
            return Vec::new();
        };
        let Some((_, item)) = marker.items.get_mut(item_idx) else {
            return Vec::new();
        };
        let TurnItem::Command { exit_code, output, end, .. } = item else {
            return Vec::new();
        };
        *end = match error_flag {
            Some(true) => crate::session::CommandEnd::Failed,
            Some(false) => crate::session::CommandEnd::Succeeded,
            None => crate::session::CommandEnd::Finished,
        };
        if exit_code.is_none() {
            *exit_code = record_exit;
        }
        if output.is_none() {
            if let Some(text) = claude_result_text(block.get("content")) {
                *output = Some(trunc_output(&text));
            }
        }
        images
    }
}

/// Edit / MultiEdit / Write / NotebookEdit。行数は `line_count`。
fn claude_file_change(block: &Value) -> Option<TurnItem> {
    if block.get("type").and_then(|x| x.as_str()) != Some("tool_use") {
        return None;
    }
    let name = block.get("name").and_then(|x| x.as_str())?;
    let input = block.get("input")?;
    let (path, additions, deletions) = match name {
        "Edit" => {
            let path = input.get("file_path").and_then(|x| x.as_str()).unwrap_or("");
            let additions = line_count(input.get("new_string").and_then(|x| x.as_str()).unwrap_or(""));
            let deletions = line_count(input.get("old_string").and_then(|x| x.as_str()).unwrap_or(""));
            (path, Some(additions), Some(deletions))
        }
        "MultiEdit" => {
            let path = input.get("file_path").and_then(|x| x.as_str()).unwrap_or("");
            let mut additions = 0u32;
            let mut deletions = 0u32;
            if let Some(edits) = input.get("edits").and_then(|x| x.as_array()) {
                for edit in edits {
                    additions = additions.saturating_add(line_count(
                        edit.get("new_string").and_then(|x| x.as_str()).unwrap_or(""),
                    ));
                    deletions = deletions.saturating_add(line_count(
                        edit.get("old_string").and_then(|x| x.as_str()).unwrap_or(""),
                    ));
                }
            }
            (path, Some(additions), Some(deletions))
        }
        "Write" => {
            let path = input.get("file_path").and_then(|x| x.as_str()).unwrap_or("");
            let additions = line_count(input.get("content").and_then(|x| x.as_str()).unwrap_or(""));
            (path, Some(additions), None)
        }
        "NotebookEdit" => {
            let path = input.get("notebook_path").and_then(|x| x.as_str()).unwrap_or("");
            (path, None, None)
        }
        _ => return None,
    };
    if path.is_empty() {
        return None;
    }
    Some(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    })
}

/// Bash の `toolUseResult` に終了コードは無い。あれば `exit_code` / `exitCode` を使う。
fn claude_result_exit(v: &Value) -> Option<i32> {
    v.get("toolUseResult")
        .or(v.get("tool_use_result"))
        .and_then(exit_code_of)
}

fn claude_result_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    if let Some(text) = content.get("text").and_then(|x| x.as_str()) {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let mut out = String::new();
    for part in parts {
        let text = part
            .as_str()
            .or_else(|| part.get("text").and_then(|x| x.as_str()));
        let Some(text) = text else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(text);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// API エラー行の分類と本文。`error` が短いコードならそれで分け、無ければ本文の文言で分ける。
pub(super) fn claude_error(v: &Value, text: &str) -> Option<(ErrorClass, String)> {
    let assistant = v.get("type").and_then(|x| x.as_str()) == Some("assistant")
        || v.pointer("/message/role").and_then(|x| x.as_str()) == Some("assistant");
    if !assistant {
        return None;
    }
    let flagged = v.get("isApiErrorMessage").and_then(|x| x.as_bool()) == Some(true);
    let field = v.get("error").filter(|err| !err.is_null());
    if !flagged && field.is_none() {
        return None;
    }
    let detail = field.and_then(error_field_text);
    let body = text.trim();
    let message = if body.is_empty() { detail.clone().unwrap_or_default() } else { body.to_string() };
    let class = detail
        .as_deref()
        .and_then(claude_error_code)
        .unwrap_or_else(|| claude_error_text(&message));
    Some((class, message))
}

fn claude_error_code(code: &str) -> Option<ErrorClass> {
    match code {
        "rate_limit" | "rate_limit_error" | "billing_error" => Some(ErrorClass::UsageLimit),
        "authentication_failed" | "authentication_error" | "permission_error" => Some(ErrorClass::Permission),
        "server_error" | "api_error" | "overloaded_error" | "invalid_request" | "invalid_request_error"
        | "max_output_tokens" => Some(ErrorClass::Provider),
        _ => None,
    }
}

fn claude_error_text(message: &str) -> ErrorClass {
    let lower = message.to_ascii_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if any(&["limit reached", "credit balance"]) {
        ErrorClass::UsageLimit
    } else if any(&["authentication", "invalid api key", "oauth", "/login", "401", "403"]) {
        ErrorClass::Permission
    } else if any(&["connection error", "econnreset", "econnrefused", "timed out", "timeout", "fetch failed", "network"]) {
        ErrorClass::Transport
    } else {
        classify_error(message)
    }
}

pub(super) fn error_field_text(err: &Value) -> Option<String> {
    if let Some(message) = err.as_str() {
        let message = message.trim();
        if !message.is_empty() {
            return Some(message.to_string());
        }
    }
    if let Some(message) = err.get("message").and_then(|x| x.as_str()) {
        let message = message.trim();
        if !message.is_empty() {
            return Some(message.to_string());
        }
    }
    None
}

fn claude_usage(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: json_num(usage.get("input_tokens")),
        cached_input: json_num(usage.get("cache_read_input_tokens")),
        cache_write: json_num(usage.get("cache_creation_input_tokens")),
        output: json_num(usage.get("output_tokens")),
        reasoning: json_num(usage.pointer("/output_tokens_details/thinking_tokens")),
    }
}

pub(super) fn claude_subagent_parent<'a>(path: &'a Path, runtime: &str) -> Option<&'a str> {
    if runtime != "claude" || !path.file_stem()?.to_str()?.starts_with("agent-") {
        return None;
    }
    let dir = path.parent().filter(|p| p.ends_with("subagents"))?;
    dir.parent()?.file_name()?.to_str()
}

pub(crate) fn claude_subagent_meta(path: &Path) -> Option<Value> {
    let bytes = fs::read(path.with_extension("meta.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}
