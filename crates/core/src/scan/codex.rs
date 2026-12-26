use super::*;

pub(super) fn parse_toml_model(raw: &str) -> String {
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if !(lower.starts_with("model=") || lower.starts_with("model =")) {
            continue;
        }
        let rest = t.split_once('=').map(|(_, r)| r.trim()).unwrap_or("");
        let m = rest.trim_matches('"').trim_matches('\'').trim();
        if usable_model(m) {
            return m.into();
        }
    }
    String::new()
}

pub(super) fn codex_config_model(session_path: &Path) -> String {
    use crate::agent::location::{self, Location};
    let location = location::unc_linux(&session_path.to_string_lossy())
        .map_or(Location::Native, |(distro, _)| Location::Wsl { distro });
    let home = crate::sys::home_dir();
    crate::providers::provider_paths::ProviderPaths::resolve(&home, &location)
        .ok()
        .and_then(|paths| fs::read_to_string(paths.codex().join("config.toml")).ok())
        .map_or_else(String::new, |raw| parse_toml_model(&raw))
}

pub(super) fn harvest_codex_tokens(path: &Path) -> TokenUse {
    let Some((_, tail, _)) = read_prefix_and_tail(path, 0, 0, 768 * 1024) else {
        return TokenUse::default();
    };
    let mut stats = TokenUse::default();
    let mut have_total = false;
    for line in tail.lines() {
        if !(line.contains("token_count") || line.contains("total_token_usage") || line.contains("\"usage\"")) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match pull_tokens(&v) {
            Some(Tok::Total(t)) => {
                have_total = true;
                if t.weight() >= stats.weight() {
                    stats = t;
                }
            }
            Some(Tok::Delta(t)) if !have_total => stats.add(&t),
            _ => {}
        }
    }
    stats.fill();
    stats
}

pub(super) const COMMAND_OUTPUT_MAX: usize = 2048;

#[derive(Default)]
pub(super) struct CodexBuild {
    pub(super) trace: CodexTrace,
    pub(super) current: Option<usize>,
    pub(super) commands: HashMap<String, usize>,
    pub(super) pending: Vec<PendingPatch>,
    pub(super) image_calls: std::collections::HashSet<String>,
    pub(super) exec_image_views: Option<(String, Vec<usize>)>,
    pub(super) preview_calls: std::collections::HashSet<String>,
}

// The desktop event log contains ImageView IDs and paths. Read only the image
// records from the matching Codex rollout, including results appended after a view.
#[derive(Default)]
pub(crate) struct CodexImages {
    pub(super) path: PathBuf,
    pub(super) offset: u64,
    pub(super) scan: Option<Box<CodexBuild>>,
    pub(super) views: HashMap<String, usize>,
}

impl CodexImages {
    pub(crate) fn matches(&self, path: &Path) -> bool { self.path == path }

    pub(crate) fn scan_cancellable(
        path: &Path,
        cancelled: impl FnMut() -> bool,
    ) -> std::io::Result<Option<Self>> {
        let _timer = crate::dlog::slow("events.codex_images.scan");
        let mut index = Self::default();
        if index.refresh_cancellable(path, cancelled)? { Ok(Some(index)) } else { Ok(None) }
    }

    pub(crate) fn refresh(&mut self, path: &Path) -> std::io::Result<()> {
        self.refresh_cancellable(path, || false).map(|_| ())
    }

    fn refresh_cancellable(
        &mut self,
        path: &Path,
        mut cancelled: impl FnMut() -> bool,
    ) -> std::io::Result<bool> {
        let mut file = fs::File::open(path)?;
        let len = file.metadata()?.len();
        if self.path != path || len < self.offset {
            *self = Self { path: path.to_owned(), ..Self::default() };
        }
        if len == self.offset {
            return Ok(true);
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let scan = self.scan.get_or_insert_default();
        let mut reader = BufReader::with_capacity(128 * 1024, file);
        let mut line = Vec::new();
        loop {
            if cancelled() { return Ok(false); }
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if !line.ends_with(b"\n") {
                return Ok(true);
            }
            self.offset += n as u64;
            let Ok(text) = std::str::from_utf8(&line) else { continue };
            if !text.contains("custom_tool_call") && !text.contains("ImageView") && !text.contains("imageView") {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else { continue };
            let payload = &record["payload"];
            match (record["type"].as_str(), payload["type"].as_str()) {
                (Some("response_item"), Some("custom_tool_call")) if payload["name"] == "exec" =>
                    scan.note_item(payload, 0),
                (Some("response_item"), Some("custom_tool_call_output")) if scan.exec_image_views.as_ref().is_some_and(|(_, slots)| !slots.is_empty()) =>
                    scan.note_images(payload, 0),
                (Some("event_msg"), Some("item_completed")) if matches!(payload["item"]["type"].as_str(), Some("ImageView" | "imageView")) =>
                {
                    let item = &payload["item"];
                    let slot = scan.trace.extras.len();
                    scan.note_images(item, 0);
                    if let Some(id) = item["id"].as_str().filter(|_| scan.trace.extras.len() > slot) {
                        self.views.insert(id.to_owned(), slot);
                    }
                }
                _ => {}
            }
        }
    }

    pub(crate) fn embedded(&self, id: &str) -> Option<&crate::session::conversation_image::ImageSource> {
        let slot = *self.views.get(id)?;
        let TurnItem::OutputImages { images, .. } = &self.scan.as_ref()?.trace.extras.get(slot)?.1 else { return None };
        let source = &images.first()?.source;
        matches!(source, crate::session::conversation_image::ImageSource::Base64(_)).then_some(source)
    }
}

pub(super) struct PendingPatch {
    pub(super) call_id: String,
    pub(super) at: u64,
    pub(super) items: Vec<TurnItem>,
}

impl CodexBuild {
    pub(super) fn note(&mut self, v: &Value, at: u64) {
        let top = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if top == "turn_context" {
            if let Some(payload) = v.get("payload") {
                if let Some(raw) = effort_raw(payload) {
                    self.trace.effort = Some(parse_effort(raw));
                }
            }
            return;
        }
        if top == "response_item" {
            if let Some(payload) = v.get("payload") {
                self.note_item(payload, at);
            }
            return;
        }
        if top == "event_msg" {
            if let Some(payload) = v.get("payload") {
                self.note_event(payload, at);
            }
        }
    }

    pub(super) fn note_event(&mut self, payload: &Value, at: u64) {
        let kind = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match kind {
            "view_image_tool_call" | "image_generation_end" => self.note_images(payload, at),
            "mcp_tool_call_end" => {
                self.note_images(payload, at);
                self.note_previews(payload, at);
            },
            "task_started" => {
                self.trace.markers.push(CodexMarker {
                    at,
                    started_at: parse_time(payload.get("started_at")).or(Some(at)),
                    completed_at: None,
                    end: CodexEnd::Open,
                });
                self.current = Some(self.trace.markers.len() - 1);
            }
            "task_complete" => {
                let started = parse_time(payload.get("started_at"));
                let completed = parse_time(payload.get("completed_at")).or(Some(at));
                if let Some(message) = task_error_message(payload) {
                    let class = classify_error(&message);
                    self.push_error(at, class.clone(), message);
                    self.close(at, started, completed, CodexEnd::Failed(class));
                } else {
                    self.close(at, started, completed, CodexEnd::Completed);
                }
            }
            "turn_aborted" | "interrupted" => {
                let completed = parse_time(payload.get("completed_at")).or(Some(at));
                self.close(at, parse_time(payload.get("started_at")), completed, CodexEnd::Interrupted);
            }
            "error" | "stream_error" => {
                let message = error_text(payload);
                let class = classify_error(&message);
                self.push_error(at, class.clone(), message);
                self.fail_open(class);
            }
            "token_count" => {
                if let Some(info) = payload.get("info") {
                    self.note_tokens(info, at);
                }
            }
            "context_compacted" => {
                if self.trace.context_at.is_none_or(|sample_at| sample_at < at) {
                    self.trace.context_at = Some(at);
                    self.trace.context_used = None;
                }
            }
            "exec_command_end" => self.note_exec_end(payload, at),
            // 新しい書式では、コマンドの終わりは item_completed の CommandExecution に載る。
            "item_completed" => {
                if let Some(item) = payload.get("item") {
                    match item["type"].as_str() {
                        Some("CommandExecution") => self.note_exec_end(item, at),
                        Some("HookPrompt") => self.trace.extras.extend(
                            crate::session::session_prompts::codex_hook_contexts(item)
                                .map(|context| (at, TurnItem::HookContext(context)))
                        ),
                        _ => self.note_images(item, at),
                    }
                }
            }
            "patch_apply_begin" | "patch_apply_end" => self.note_patch(payload, at),
            _ => {}
        }
    }

    pub(super) fn note_item(&mut self, payload: &Value, at: u64) {
        let kind = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let name = payload.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let name = name.to_ascii_lowercase();
        match kind {
            "custom_tool_call" if name == "exec" => {
                self.exec_image_views = payload["call_id"].as_str().map(|id| (id.to_owned(), Vec::new()));
            }
            "function_call" if name == "shell" || name == "exec_command" => self.note_shell(payload, at),
            "function_call" if name == "update_plan" => self.note_plan(payload, at),
            "function_call" | "custom_tool_call" if name == "apply_patch" => self.note_apply_patch(payload, at),
            _ => {
                self.note_images(payload, at);
                if matches!(kind, "function_call_output" | "custom_tool_call_output")
                    && self.command_index(&call_id_of(payload)).is_none()
                {
                    self.note_previews(payload, at);
                }
            },
        }
    }

    fn note_previews(&mut self, item: &Value, at: u64) {
        let previews = crate::session::conversation_preview::from_tool(item);
        let call_id = item["call_id"].as_str().or(item["id"].as_str());
        if !previews.is_empty()
            && call_id.is_none_or(|id| id.is_empty() || self.preview_calls.insert(id.into()))
        {
            self.trace.extras.push((at, TurnItem::OutputPreviews { previews }));
        }
    }

    fn note_images(&mut self, item: &Value, at: u64) {
        let mut images = crate::session::conversation_image::codex_images(item);
        if images.is_empty() && matches!(item["type"].as_str(), Some("function_call_output" | "custom_tool_call_output")) {
            images = crate::session::conversation_image::content_images(&item["output"]);
        }
        let kind = item["type"].as_str();
        let views = if kind == Some("custom_tool_call_output") {
            self.exec_image_views.take_if(|(id, _)| Some(id.as_str()) == item["call_id"].as_str())
        } else {
            None
        };
        if images.is_empty() {
            return;
        }
        let call_id = item["call_id"].as_str().or(item["id"].as_str());
        if call_id.is_some_and(|id| !id.is_empty() && !self.image_calls.insert(id.into())) {
            return;
        }
        // Codex records paths as ImageView events, then returns the pixels in order
        // in the enclosing exec result. Keep the original positions and filenames.
        if let Some((_, slots)) = views {
            if slots.len() == images.len() && images.iter().all(|image|
                matches!(image.source, crate::session::conversation_image::ImageSource::Base64(_)))
            {
                for (slot, image) in slots.into_iter().zip(images) {
                    if let TurnItem::OutputImages { images, .. } = &mut self.trace.extras[slot].1 {
                        images[0].label = images[0].filename();
                        images[0].source = image.source;
                    }
                }
                return;
            }
        }
        if matches!(kind, Some("ImageView" | "imageView")) {
            if let Some((_, slots)) = &mut self.exec_image_views {
                slots.push(self.trace.extras.len());
            }
        }
        self.trace.extras.push((at, TurnItem::OutputImages { images, tool: true }));
    }

    fn note_tokens(&mut self, info: &Value, at: u64) {
        let max = json_num(info.get("model_context_window"));
        if max > 0 {
            self.trace.context_max = max;
            self.trace.saw_window = true;
        }
        let Some(last) = info.get("last_token_usage") else {
            return;
        };
        if !last.is_object() {
            return;
        }
        let used = if last.get("total_tokens").is_some() {
            json_num(last.get("total_tokens"))
        } else {
            json_num(last.get("input_tokens"))
        };
        self.trace.context_used = Some(used);
        self.trace.context_at = Some(at);
        self.trace.usages.push((at, token_usage_from(last)));
    }

    fn note_shell(&mut self, payload: &Value, at: u64) {
        let call_id = call_id_of(payload);
        let args = arg_value(payload);
        let command = command_text(&args);
        let context = command_context(at, Some(&args));
        if let Some(idx) = self.command_index(&call_id) {
            self.fill_command(idx, context.cwd, command, None, None, crate::session::CommandEnd::Unspecified);
            return;
        }
        self.push_command(call_id, (at, context), command, None, None, crate::session::CommandEnd::Unspecified);
    }

    fn note_exec_end(&mut self, payload: &Value, at: u64) {
        let call_id = call_id_of(payload);
        let command = command_text(payload);
        let exit_code = exit_code_of(payload);
        let output = payload.get("aggregated_output").and_then(|x| x.as_str()).map(trunc_output);
        let end = match payload.get("status").and_then(Value::as_str) {
            Some("completed") if exit_code.is_none() => crate::session::CommandEnd::Succeeded,
            Some("failed") => crate::session::CommandEnd::Failed,
            Some("declined" | "rejected") => crate::session::CommandEnd::Rejected,
            _ => crate::session::CommandEnd::Finished,
        };
        let mut context = command_context(at, Some(payload));
        context.started_at = parse_time(payload.get("started_at"));
        if let Some(idx) = self.command_index(&call_id) {
            self.fill_command(idx, context.cwd, command, exit_code, output, end);
            return;
        }
        self.push_command(call_id, (at, context), command, exit_code, output, end);
    }

    pub(super) fn note_plan(&mut self, payload: &Value, at: u64) {
        let steps = plan_steps(&arg_value(payload));
        if steps.is_empty() {
            return;
        }
        self.trace.extras.push((at, TurnItem::Plan { steps }));
    }

    fn note_apply_patch(&mut self, payload: &Value, at: u64) {
        let items = patch_items(payload);
        self.store_patch(call_id_of(payload), at, items);
    }

    fn note_patch(&mut self, payload: &Value, at: u64) {
        self.store_patch(call_id_of(payload), at, patch_items(payload));
    }

    fn push_command(&mut self, call_id: String, (at, context): (u64, CommandContext), command: String, exit_code: Option<i32>, output: Option<String>, end: crate::session::CommandEnd) {
        let idx = self.trace.extras.len();
        self.trace.extras.push((
            at,
            TurnItem::Command {
                command,
                context,
                exit_code,
                output,
                end,
            },
        ));
        if !call_id.is_empty() {
            self.commands.insert(call_id, idx);
        }
    }

    pub(super) fn fill_command(&mut self, idx: usize, cwd: Option<PathBuf>, command: String, exit_code: Option<i32>, output: Option<String>, end: crate::session::CommandEnd) {
        let Some((_, item)) = self.trace.extras.get_mut(idx) else {
            return;
        };
        let TurnItem::Command {
            command: slot,
            context,
            exit_code: exit_slot,
            output: out_slot,
            end: end_slot,
        } = item
        else {
            return;
        };
        if slot.is_empty() && !command.is_empty() {
            *slot = command;
        }
        if context.cwd.is_none() {
            context.cwd = cwd;
        }
        if exit_slot.is_none() {
            *exit_slot = exit_code;
        }
        if out_slot.is_none() {
            *out_slot = output;
        }
        if !end.is_unspecified() {
            *end_slot = end;
        }
    }

    fn command_index(&self, call_id: &str) -> Option<usize> {
        if call_id.is_empty() {
            None
        } else {
            self.commands.get(call_id).copied()
        }
    }

    fn store_patch(&mut self, call_id: String, at: u64, items: Vec<TurnItem>) {
        if items.is_empty() {
            return;
        }
        if call_id.is_empty() {
            for item in items {
                self.trace.extras.push((at, item));
            }
            return;
        }
        if let Some(slot) = self.pending.iter_mut().find(|slot| slot.call_id == call_id) {
            slot.items = items;
            return;
        }
        self.pending.push(PendingPatch { call_id, at, items });
    }

    fn push_error(&mut self, at: u64, class: ErrorClass, message: String) {
        self.trace.extras.push((at, TurnItem::Error { class, message }));
    }

    fn fail_open(&mut self, class: ErrorClass) {
        let Some(i) = self.current else {
            return;
        };
        let marker = &mut self.trace.markers[i];
        if end_rank(&CodexEnd::Failed(class.clone())) >= end_rank(&marker.end) {
            marker.end = CodexEnd::Failed(class);
        }
    }

    pub(super) fn close(&mut self, at: u64, started: Option<u64>, completed: Option<u64>, end: CodexEnd) {
        if let Some(i) = self.current {
            let marker = &mut self.trace.markers[i];
            if marker.started_at.is_none() {
                marker.started_at = started;
            }
            if marker.completed_at.is_none() {
                marker.completed_at = completed;
            }
            if end_rank(&end) >= end_rank(&marker.end) {
                marker.end = end;
            }
            return;
        }
        self.trace.markers.push(CodexMarker {
            at,
            started_at: started,
            completed_at: completed,
            end,
        });
        self.current = Some(self.trace.markers.len() - 1);
    }

    pub(super) fn flush(&mut self) {
        for pending in self.pending.drain(..) {
            for item in pending.items {
                self.trace.extras.push((pending.at, item));
            }
        }
    }
}

fn end_rank(end: &CodexEnd) -> u8 {
    match end {
        CodexEnd::Open => 0,
        CodexEnd::Completed => 1,
        CodexEnd::Interrupted => 2,
        CodexEnd::Failed(_) => 3,
    }
}
