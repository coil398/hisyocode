use super::*;

#[derive(Clone, Default)]
pub(super) struct Transcript {
    pub(super) number: usize,
    pub(super) timestamp: Option<String>,
    pub(super) context: Vec<InjectedPrompt>,
    pub(super) seen: HashSet<InjectedPrompt>,
    pub(super) turns: Vec<Arc<InjectedTurn>>,
    pub(super) instructions: Option<Arc<Vec<Instruction>>>,
    pub(super) assistant_seen: bool,
    pub(super) awaiting_user: bool,
    pub(super) codex_compacted: bool,
    pub(super) tally: ContextTally,
}

impl Transcript {
    pub(super) fn start(&mut self, at: Option<&str>) {
        if self.awaiting_user {
            self.awaiting_user = false;
        } else if self.number != 0 {
            self.finish_turn();
            self.number += 1;
        } else {
            self.number = 1;
        }
        if let Some(at) = at {
            self.timestamp = Some(at.to_owned());
        }
    }

    fn session_start(&mut self) {
        if self.assistant_seen {
            self.finish_turn();
            self.number += 1;
            self.awaiting_user = true;
        }
    }

    pub(super) fn add(&mut self, text: &str, at: Option<&str>) {
        let text = redact(&decode_message_entities(text.trim()));
        self.add_prompt(InjectedPrompt::Text(text), at);
    }

    fn add_prompt(&mut self, prompt: InjectedPrompt, at: Option<&str>) {
        if !prompt.text().is_empty() && self.seen.insert(prompt.clone()) {
            if self.timestamp.is_none() {
                self.timestamp = at.map(str::to_owned);
            }
            self.context.push(prompt);
        }
    }

    pub(super) fn finish_turn(&mut self) {
        if !self.context.is_empty() {
            self.turns.push(Arc::new(InjectedTurn {
                number: self.number.max(1),
                timestamp: self.timestamp.take(),
                context: std::mem::take(&mut self.context),
            }));
        }
        self.seen.clear();
        self.timestamp = None;
        self.assistant_seen = false;
    }

    pub(super) fn finish(mut self) -> RecordedPrompts {
        self.finish_turn();
        RecordedPrompts {
            instructions: self.instructions,
            turns: self.turns.into(),
            context: self.tally,
        }
    }

    pub(super) fn record(&mut self, line: &[u8], provider: Provider) {
        let Ok(record) = serde_json::from_slice::<Value>(line) else { return };
        if !record.is_object() {
            return;
        }
        self.tally.records += 1;
        let at = record["timestamp"]
            .as_str()
            .or_else(|| record["created_at"].as_str())
            .filter(|at| recorded_timestamp(at));
        match provider {
            Provider::Claude => claude_record(&record, at, self),
            Provider::Codex => codex_record(&record, at, self),
            Provider::Antigravity => match record["type"].as_str() {
                Some("USER_INPUT") => {
                    self.start(at);
                    self.tally.messages += text_tokens(&record["content"]);
                }
                Some("SYSTEM_MESSAGE") => {
                    if let Some(text) = record["content"].as_str() {
                        self.add(text, at);
                        self.tally.instructions += estimate_tokens(text);
                    }
                }
                Some("PLANNER_RESPONSE") => {
                    self.tally.messages += text_tokens(&record["content"]);
                    self.tally.reasoning += text_tokens(&record["thinking"]);
                    for call in record["tool_calls"].as_array().into_iter().flatten() {
                        self.tally.tool_calls += text_tokens(&call["name"])
                            + value_tokens(call.get("args").or_else(|| call.get("arguments")).unwrap_or(&Value::Null));
                    }
                }
                Some("GENERIC" | "TOOL_RESULT") => {
                    self.tally.tool_results += text_tokens(&record["content"]);
                }
                _ => {}
            },
            Provider::Cursor | Provider::OpenCode | Provider::Grok | Provider::Devin => {}
        }
    }
}

fn recorded_timestamp(at: &str) -> bool {
    at.len() <= 35
        && at
            .bytes()
            .all(|b| b.is_ascii_digit() || b"-T:.Z+ ".contains(&b))
        && scan::datetime_ms(at).is_some()
}

pub(super) fn read_devin_transcript(reader: impl io::Read) -> io::Result<RecordedPrompts> {
    #[derive(Deserialize)]
    struct DevinTranscript {
        pub(super) steps: Vec<DevinStep>,
    }

    #[derive(Deserialize)]
    struct DevinStep {
        source: String,
        timestamp: String,
        message: String,
    }

    let record: DevinTranscript = serde_json::from_reader(reader)?;
    let mut transcript = Transcript::default();
    for step in record.steps {
        transcript.tally.records += 1;
        let at = recorded_timestamp(&step.timestamp).then_some(step.timestamp.as_str());
        let tokens = estimate_tokens(&step.message);
        match step.source.as_str() {
            "user" => {
                transcript.start(at);
                transcript.tally.messages += tokens;
            }
            "agent" => {
                if transcript.number == 0 {
                    transcript.start(None);
                }
                transcript.tally.messages += tokens;
            }
            "system" => {
                transcript.add(&step.message, at);
                transcript.tally.instructions += tokens;
            }
            "tool" => transcript.tally.tool_results += tokens,
            _ => {}
        }
    }
    Ok(transcript.finish())
}

fn claude_record(record: &Value, at: Option<&str>, transcript: &mut Transcript) {
    let kind = record["type"].as_str();
    let content = record["message"].get("content").unwrap_or(&record["content"]);
    if kind == Some("system") && record["subtype"] == "compact_boundary" {
        transcript.tally.compact();
    }
    match kind.filter(|_| record["isVisibleInTranscriptOnly"] != true) {
        Some("user") => {
            let blocks = content.as_array().into_iter().flatten();
            let tool_result = record.get("toolUseResult").is_some()
                || blocks.clone().any(|block| block["type"] == "tool_result");
            let meta = record["isMeta"] == true
                || record["turnCompanion"] == true
                || record["isCompactSummary"] == true;
            let strings = text_blocks(content);
            if blocks.clone().any(|block| matches!(block["type"].as_str(), Some("image" | "document" | "tool_result")))
                || tool_result
            {
                transcript.tally.reported = None;
            }
            let starts_turn = !tool_result
                && !meta
                && (strings.iter().any(|text| {
                    let text = text.trim();
                    text.starts_with("<command-name>")
                        || (injected_user_turn(text).is_none()
                            && !REMINDER.replace_all(text, "").trim().is_empty())
                }) || blocks
                    .clone()
                    .any(|block| matches!(block["type"].as_str(), Some("image" | "document"))));
            if starts_turn {
                transcript.start(at);
            }
            for text in strings {
                let text = text.trim();
                let label = injected_user_turn(text);
                if !text.contains("local-command-stdout") && !text.contains("local-command-stderr")
                    && !text.starts_with("<command-name>") && !text.starts_with("<local-command-caveat>")
                {
                    let instruction = record["isCompactSummary"] != true
                        && (meta || label.is_some() || text.starts_with("<task-notification>"));
                    transcript.tally.claude_text(text, tool_result, instruction);
                }
                if label == Some("システムからの通知") || text.starts_with("<task-notification>")
                {
                    transcript.add(text, at);
                } else if text.starts_with("<command-name>") {
                    if let Some((name, _)) = text.split_once("</command-name>") {
                        transcript.add(&format!("{name}</command-name>"), at);
                    }
                } else if label.is_none() && meta && !tool_result {
                    transcript.add(text, at);
                } else {
                    reminders(text, at, transcript);
                }
            }
            for block in blocks.filter(|block| block["type"] == "tool_result") {
                for text in text_blocks(&block["content"]) {
                    transcript.tally.claude_text(text, true, false);
                    reminders(text, at, transcript);
                }
            }
        }
        Some("assistant") => {
            transcript.assistant_seen = true;
            for text in text_blocks(content) {
                transcript.tally.claude_text(text, false, false);
            }
            for block in content.as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("thinking") => {
                        transcript.tally.reported = None;
                        transcript.tally.reasoning += text_tokens(&block["thinking"]);
                    }
                    Some("tool_use" | "server_tool_use") => {
                        transcript.tally.reported = None;
                        transcript.tally.tool_calls += text_tokens(&block["name"]) + value_tokens(&block["input"]);
                    }
                    _ => {}
                }
            }
        }
        Some("attachment") if record["attachment"]["type"] != "hook_additional_context" => {
            let before = transcript.context.len();
            claude_attachment(record, at, transcript);
            let tokens: u64 = transcript.context[before..].iter().map(|part| estimate_tokens(part.text())).sum();
            if record["attachment"]["type"] == "prompt_snapshot" {
                transcript.tally.prompt_snapshot = text_tokens(&record["attachment"]["systemPrompt"]);
            } else {
                transcript.tally.turn_instructions += tokens;
            }
        }
        Some("attachment" | "system") => {
            for (context, additional_context) in claude_recorded_hook_contexts(record) {
                if context.event == "SessionStart" {
                    transcript.session_start();
                }
                if additional_context {
                    transcript.tally.turn_instructions += estimate_tokens(&context.text);
                }
                transcript.add_prompt(InjectedPrompt::Hook(context), at);
            }
        }
        _ => {}
    }
    let local_command = kind == Some("system") && record["subtype"] == "local_command";
    if kind == Some("user") || local_command {
        let reported = structured_context(&record["contextUsage"])
            .or_else(|| structured_context(&record["data"]["contextUsage"]))
            .or_else(|| text_blocks(content).into_iter()
                .filter(|text| local_command || text.contains("local-command-stdout"))
                .filter_map(reported_context).last());
        if let Some(reported) = reported {
            transcript.tally.reported = Some(reported);
        }
    }
}

fn claude_attachment(record: &Value, at: Option<&str>, transcript: &mut Transcript) {
    let attachment = &record["attachment"];
    let kind = attachment["type"].as_str();
    if kind == Some("instructions") {
        if let Some(files) = attachment["files"].as_array() {
            let instructions: Vec<_> = files
                .iter()
                .filter_map(|file| {
                    let path = file["path"]
                        .as_str()
                        .filter(|path| !path.is_empty() && !credential_path(path))?;
                    let text = file["content"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())?;
                    Some(Instruction {
                        source: redact(path),
                        text: redact(text).into(),
                    })
                })
                .collect();
            if transcript.instructions.is_none() {
                // The first snapshot records which startup files Claude actually loaded.
                transcript.instructions = Some(instructions.into());
            } else if transcript.instructions.as_deref() != Some(&instructions) {
                for file in instructions {
                    transcript.add(&format!("{}\n\n{}", file.source, file.text), at);
                }
            }
            return;
        }
    }
    // Rendered queued prompts can contain the entire text typed by the user.
    if kind == Some("queued_command")
        || record["renderedInHumanTurn"] == true
        || kind == Some("credential_org")
        || attachment_has_credentials(attachment)
    {
        return;
    }
    if let Some(parts) = record["rendered"]
        .as_array()
        .filter(|parts| !parts.is_empty())
    {
        for text in parts.iter().filter_map(|part| part["content"].as_str()) {
            transcript.add(text, at);
        }
        return;
    }
    let content = match kind {
        Some("prompt_snapshot") => &attachment["systemPrompt"],
        Some("silent_turn_reminder") => &attachment["text"],
        Some("file") => {
            let content = &attachment["content"];
            if content["type"] == "text" {
                if let Some(text) = content["file"]["content"].as_str() {
                    transcript.add(text, at);
                }
            }
            return;
        }
        Some("invoked_skills") => {
            for text in attachment["skills"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|skill| skill["content"].as_str())
            {
                transcript.add(text, at);
            }
            return;
        }
        _ => return,
    };
    for text in text_blocks(content) {
        transcript.add(text, at);
    }
}

fn attachment_has_credentials(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(attachment_has_credentials),
        Value::Object(fields) => fields.iter().any(|(key, field)| {
            (matches!(
                key.as_str(),
                "path" | "filePath" | "displayPath" | "filename" | "file_path"
            ) && field.as_str().is_some_and(credential_path))
                || (field.is_object() || field.is_array()) && attachment_has_credentials(field)
        }),
        _ => false,
    }
}

pub(crate) fn recorded_hook_context(event: &str, text: &str) -> Option<HookContext> {
    let text = redact(&decode_message_entities(text.trim()));
    (!event.is_empty() && !text.is_empty()).then(|| HookContext { event: event.to_owned(), text })
}

pub(crate) fn codex_hook_contexts(item: &Value) -> impl Iterator<Item = HookContext> + '_ {
    item["fragments"].as_array().into_iter().flatten().filter_map(|fragment| {
        // Codex stores the hook event as the prefix of the run ID.
        let (kind, _) = fragment["hookRunId"].as_str()?.split_once(':')?;
        let event = match kind {
            "session_start" => "SessionStart",
            "session_end" => "SessionEnd",
            "user_prompt_submit" => "UserPromptSubmit",
            "pre_model_request" => "PreModelRequest",
            "post_model_request" => "PostModelRequest",
            "pre_tool_use" => "PreToolUse",
            "permission_request" => "PermissionRequest",
            "post_tool_use" => "PostToolUse",
            "pre_compact" => "PreCompact",
            "post_compact" => "PostCompact",
            "subagent_start" => "SubagentStart",
            "subagent_stop" => "SubagentStop",
            "stop" => "Stop",
            "interrupt" => "Interrupt",
            _ => return None,
        };
        recorded_hook_context(event, fragment["text"].as_str()?)
    })
}

pub(crate) fn claude_hook_contexts(record: &Value) -> Vec<HookContext> {
    claude_recorded_hook_contexts(record).into_iter().map(|(context, _)| context).collect()
}

fn claude_recorded_hook_contexts(record: &Value) -> Vec<(HookContext, bool)> {
    match record["type"].as_str() {
        Some("attachment")
            if record["attachment"]["type"] == "hook_additional_context"
                && record["isVisibleInTranscriptOnly"] != true
                && record["renderedInHumanTurn"] != true
                && !attachment_has_credentials(&record["attachment"]) =>
        {
            let attachment = &record["attachment"];
            let Some(event) = attachment["hookEvent"].as_str() else { return Vec::new() };
            text_blocks(&attachment["content"]).into_iter()
                .filter_map(|text| recorded_hook_context(event, text))
                .map(|context| (context, true))
                .collect()
        }
        Some("system") if record["subtype"] == "hook_response"
            && (record["outcome"] == "success"
                || (record["outcome"].is_null() && record["exit_code"] == 0)) =>
        {
            let Some(event) = record["hook_event"].as_str() else { return Vec::new() };
            let allows_stdout = matches!(
                event, "SessionStart" | "UserPromptSubmit" | "UserPromptExpansion" | "PostModelSwitch"
            );
            record["stdout"].as_str()
                .and_then(|stdout| hook_context(stdout, allows_stdout))
                .and_then(|(text, additional_context)| {
                    recorded_hook_context(event, &text).map(|context| (context, additional_context))
                })
                .into_iter().collect()
        }
        _ => Vec::new(),
    }
}

fn hook_context(output: &str, allows_stdout: bool) -> Option<(String, bool)> {
    let output = output.trim();
    if let Ok(value) = serde_json::from_str::<Value>(output) {
        return value
            .pointer("/hookSpecificOutput/additionalContext")
            .or_else(|| value.get("additionalContext"))
            .and_then(Value::as_str)
            .map(|text| (text.to_owned(), true));
    }
    (allows_stdout && !output.is_empty() && !output.starts_with('{')).then(|| (output.to_owned(), false))
}

pub(super) static REMINDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<system-reminder>.*?</system-reminder>|<system_reminder>.*?</system_reminder>")
        .unwrap()
});

fn reminders(text: &str, at: Option<&str>, transcript: &mut Transcript) {
    for matched in REMINDER.find_iter(text) {
        transcript.add(matched.as_str(), at);
    }
}

pub(super) fn text_blocks(value: &Value) -> Vec<&str> {
    if let Some(text) = value.as_str() {
        return vec![text];
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            part.as_str().or_else(|| {
                matches!(part["type"].as_str(), Some("text" | "input_text" | "output_text" | "summary_text" | "reasoning_text"))
                    .then(|| part["text"].as_str())
                    .flatten()
            })
        })
        .collect()
}

fn codex_record(record: &Value, at: Option<&str>, transcript: &mut Transcript) {
    let payload = &record["payload"];
    match (record["type"].as_str(), payload["type"].as_str()) {
        (Some("session_meta"), _) => {
            if let Some(text) = payload["base_instructions"].as_str() {
                transcript.add(text, at);
                transcript.tally.base_instructions = estimate_tokens(text);
            }
        }
        (Some("compacted"), _) => {
            transcript.tally.compact();
            transcript.codex_compacted = true;
            if let Some(history) = payload["replacement_history"].as_array() {
                let startup = std::mem::take(&mut transcript.tally.instructions);
                for item in history {
                    codex_response_item(item, at, transcript, false);
                }
                if transcript.tally.instructions == 0 {
                    transcript.tally.instructions = startup;
                }
            }
            if let Some(summary) = payload["message"].as_str() {
                transcript.tally.messages += estimate_tokens(summary);
            }
        }
        (Some("event_msg"), Some("context_compacted")) => {
            // A notification can follow the rollout item containing the replacement history.
            if !std::mem::take(&mut transcript.codex_compacted) {
                transcript.tally.compact();
            }
        }
        (Some("event_msg"), Some("task_started" | "turn_started")) => {
            transcript.codex_compacted = false;
            transcript.start(at);
        }
        (Some("event_msg"), Some("item_completed"))
            if payload["item"]["type"] == "HookPrompt" =>
        {
            for context in codex_hook_contexts(&payload["item"]) {
                transcript.tally.turn_instructions += estimate_tokens(&context.text);
                transcript.add_prompt(InjectedPrompt::Hook(context), at);
            }
        }
        (Some("response_item"), _) => codex_response_item(payload, at, transcript, true),
        _ => {}
    }
}

fn codex_response_item(payload: &Value, at: Option<&str>, transcript: &mut Transcript, record_prompt: bool) {
    match payload["type"].as_str() {
        Some("message") => match payload["role"].as_str() {
            Some("developer" | "system") => {
                for text in text_blocks(&payload["content"]) {
                    if record_prompt {
                        transcript.add(text, at);
                    }
                    transcript.tally.turn_instructions += estimate_tokens(text);
                }
            }
            Some("user") => {
                let kinds = payload
                    .pointer("/internal_chat_message_metadata_passthrough/content_item_kinds")
                    .and_then(Value::as_array);
                for (index, block) in payload["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let Some(text) = block["text"].as_str() else {
                        continue;
                    };
                    let kind = kinds
                        .and_then(|kinds| kinds.get(index))
                        .and_then(Value::as_str);
                    let instructions = kind == Some("agents_md.instructions");
                    let environment = matches!(kind, Some("environments.environment_context" | "environment_context"))
                        || kind.is_none()
                        && text.trim_start().starts_with("<environment_context>")
                        && text.trim_end().ends_with("</environment_context>");
                    if record_prompt && (instructions || environment) {
                        transcript.add(text, at);
                    }
                    let tokens = estimate_tokens(text);
                    if instructions {
                        transcript.tally.instructions += tokens;
                    } else if environment {
                        transcript.tally.turn_instructions += tokens;
                    } else {
                        transcript.tally.messages += tokens;
                    }
                }
                if let Some(text) = payload["content"].as_str() {
                    transcript.tally.messages += estimate_tokens(text);
                }
            }
            Some("assistant") => transcript.tally.messages += text_tokens(&payload["content"]),
            _ => {}
        },
        Some("reasoning") => {
            transcript.tally.reasoning += text_tokens(&payload["summary"]) + text_tokens(&payload["content"]);
        }
        Some("function_call" | "custom_tool_call") => {
            transcript.tally.tool_calls += text_tokens(&payload["name"])
                + value_tokens(payload.get("arguments").or_else(|| payload.get("input")).unwrap_or(&Value::Null));
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            transcript.tally.tool_results += text_tokens(&payload["output"]);
        }
        _ => {}
    }
}
