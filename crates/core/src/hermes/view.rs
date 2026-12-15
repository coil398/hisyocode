use super::{string, values};
use crate::agent::{ApprovalKind, ApprovalRequest};
use crate::session::{
    AgentKind, CommandEnd, ModelSelection, Session, SessionId, ToolOperation,
    ToolUpdate, Turn, TurnItem, TurnStatus,
};
use serde_json::Value;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub source: String,
    pub activity: u64,
    pub running: bool,
    pub waiting: bool,
    pub tool_activity: Option<String>,
    pub model: Option<String>,
}

impl SessionRow {
    pub(super) fn read(wire: &Value) -> Option<Self> {
        let mut row = Self {
            id: string(&wire["session_id"]).or_else(|| string(&wire["id"]))?,
            title: string(&wire["title"])
                .or_else(|| string(&wire["preview"]))
                .unwrap_or_else(|| "無題".into()),
            source: string(&wire["source"]).unwrap_or_default(),
            activity: ["last_active_at", "last_active", "updated_at", "started_at"]
                .iter()
                .find_map(|key| wire[*key].as_f64())
                .map_or(0, |seconds| (seconds * 1_000.) as u64),
            running: false,
            waiting: false,
            tool_activity: None,
            model: string(&wire["model"]),
        };
        row.apply_liveness(wire);
        Some(row)
    }

    pub fn is_desktop(&self) -> bool {
        matches!(self.source.as_str(), "gui" | "desktop")
    }

    pub fn source_label(&self) -> &str {
        match self.source.as_str() {
            "telegram" => "Telegram",
            "discord" => "Discord",
            "gui" | "desktop" => "Desktop",
            "cli" => "CLI",
            "tui" => "TUI",
            "slack" => "Slack",
            "whatsapp" => "WhatsApp",
            "acp" => "ACP",
            "" => "その他",
            other => other,
        }
    }

    pub fn status_label(&self) -> &'static str {
        if self.waiting {
            "要対応"
        } else if self.running {
            "実行中"
        } else {
            "完了"
        }
    }

    pub(super) fn apply_liveness(&mut self, wire: &Value) {
        self.running = wire["running"] == true
            || wire["execution_state"] == "running"
            || matches!(wire["status"].as_str(), Some("working" | "waiting"))
            || wire["inflight"]["streaming"] == true
            || values(&wire["pending"]).any(|item| item["status"] == "started");
        self.waiting = wire["status"] == "waiting"
            || values(&wire["prompts"]).next().is_some()
            || values(&wire["open_requests"])
                .any(|request| request["method"] == "approval" || request["method"] == "clarify")
            || values(&wire["waiting_kinds"]).next().is_some();
        self.tool_activity = values(&wire["pending"])
            .filter(|item| item["status"] == "started" && item["name"].is_string())
            .last()
            .map(|item| {
                let (operation, target) = tool_operation(item);
                crate::tool_view::Activity::new(operation, target, true).text
            });
    }

    pub(super) fn event(&mut self, kind: &str, payload: &Value) -> bool {
        let old = (self.running, self.waiting, self.activity);
        let mut tool_changed = false;
        match kind {
            "message.start" | "message.delta" | "reasoning.delta" | "reasoning.available" | "tool.start" => self.running = true,
            "message.complete" => {
                self.running = false;
                self.waiting = false;
                tool_changed = self.tool_activity.take().is_some();
            }
            "approval.request" | "clarify.request" => {
                self.running = true;
                self.waiting = true;
            }
            "approval.settled" | "clarify.settled" => self.waiting = false,
            "session.info" if has_liveness(payload) => {
                let waiting = self.waiting;
                let previous_tool = self.tool_activity.take();
                self.apply_liveness(payload);
                self.waiting |= waiting && self.running;
                tool_changed = self.tool_activity != previous_tool;
            }
            _ => return false,
        }
        if (self.running, self.waiting) != (old.0, old.1) {
            self.activity = now_ms();
        }
        tool_changed || (self.running, self.waiting, self.activity) != old
    }
}

pub(super) fn has_liveness(wire: &Value) -> bool {
    wire["running"].is_boolean()
        || wire["pending"].is_array()
        || wire["execution_state"].is_string()
        || wire["inflight"].is_object()
}

/// Receives the activity-ordered listing, so the newest row stays visible even when idle.
pub fn sidebar_rows(rows: &[SessionRow]) -> (Vec<&SessionRow>, Vec<&SessionRow>) {
    let refs: Vec<&SessionRow> = rows.iter().collect();
    sidebar_rows_slice(&refs)
}

pub fn sidebar_rows_slice<'a>(
    rows: &[&'a SessionRow],
) -> (Vec<&'a SessionRow>, Vec<&'a SessionRow>) {
    let mut visible = Vec::new();
    let mut collapsed = Vec::new();
    for (index, &row) in rows.iter().enumerate() {
        if index == 0 || row.running || row.waiting {
            visible.push(row);
        } else {
            collapsed.push(row);
        }
    }
    (visible, collapsed)
}

pub fn filter_rows<'a>(rows: &'a [SessionRow], filter: &str) -> Vec<&'a SessionRow> {
    match filter {
        "" | "all" => rows.iter().collect(),
        "desktop" => rows.iter().filter(|row| row.is_desktop()).collect(),
        other => rows.iter().filter(|row| row.source == other).collect(),
    }
}

pub fn source_counts(rows: &[SessionRow]) -> Vec<(String, String, usize)> {
    let mut counts: std::collections::BTreeMap<String, (String, usize)> =
        std::collections::BTreeMap::new();
    for row in rows {
        let (key, label) = if row.is_desktop() {
            ("desktop".to_owned(), "Desktop".to_owned())
        } else if row.source.is_empty() {
            continue;
        } else {
            (row.source.clone(), row.source_label().to_owned())
        };
        counts
            .entry(key)
            .and_modify(|(_, count)| *count += 1)
            .or_insert((label, 1));
    }
    let mut items: Vec<(String, String, usize)> = counts
        .into_iter()
        .map(|(key, (label, count))| (key, label, count))
        .collect();
    items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    items
}

#[derive(Clone, Debug)]
pub struct Prompt {
    pub id: String,
    pub clarify: bool,
    pub title: String,
    pub detail: Option<String>,
    pub choices: Vec<String>,
    pub(super) generation: Option<u64>,
    pub(super) wire_id: Option<Value>,
    pub questions: Vec<Question>,
}

#[derive(Clone, Debug)]
pub struct Question {
    pub id: String,
    pub title: String,
    pub choices: Vec<String>,
}

impl Question {
    fn read(value: &Value) -> Option<Self> {
        Some(Self {
            id: string(&value["qid"])
                .or_else(|| string(&value["id"]))
                .unwrap_or_else(|| "answer".into()),
            title: string(&value["question"]).or_else(|| string(&value["text"]))?,
            choices: values(&value["choices"]).filter_map(string).collect(),
        })
    }
}

impl Prompt {
    pub(super) fn request_id(payload: &Value, wire_id: Option<&Value>) -> Option<String> {
        string(&payload["prompt_id"])
            .or_else(|| string(&payload["request_id"]))
            .or_else(|| wire_id.map(|id| string(id).unwrap_or_else(|| id.to_string())))
    }

    pub fn read(kind: &str, payload: &Value, wire_id: Option<Value>) -> Option<Self> {
        let clarify = match kind {
            "clarify" => true,
            "approval" => false,
            _ => return None,
        };
        let id = Self::request_id(payload, wire_id.as_ref())?;
        let mut questions = Vec::new();
        let title = if clarify {
            questions.extend(values(&payload["questions"]).filter_map(Question::read));
            if questions.is_empty() {
                questions.extend(Question::read(payload));
            }
            questions.first()?.title.clone()
        } else {
            string(&payload["command"])
                .or_else(|| string(&payload["description"]))
                .unwrap_or_else(|| "Hermes の操作".into())
        };
        let choices = if let Some(choices) = payload["choices"].as_array() {
            choices.iter().filter_map(string).collect()
        } else if clarify {
            Vec::new()
        } else {
            ["once", "deny", "session", "always"]
                .into_iter()
                .filter(|choice| match *choice {
                    "session" => {
                        payload["allow_session"] != false && payload["smart_denied"] != true
                    }
                    "always" => {
                        payload["allow_permanent"] != false && payload["smart_denied"] != true
                    }
                    _ => true,
                })
                .map(str::to_owned)
                .collect()
        };
        Some(Self {
            id,
            clarify,
            title,
            detail: string(&payload["description"]),
            choices,
            generation: payload["execution_generation"].as_u64(),
            wire_id,
            questions,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryRow {
    key: Option<String>,
    item: TurnItem,
    reasoning: Option<String>,
}

#[derive(Clone, Debug)]
struct LiveTurn {
    turn: Turn,
    tools: HashMap<String, usize>,
    tool_order: usize,
    segment: Option<(u64, usize)>,
    reasoning_streamed: bool,
    admission_id: Option<String>,
}

#[derive(Clone, Debug)]
struct SlashEntry {
    after_rows: Option<usize>,
    output: SlashOutput,
}

#[derive(Clone, Debug)]
pub(super) struct SlashOutput {
    pub(super) user: Option<String>,
    pub(super) text: String,
}

impl SlashEntry {
    fn append_turn(&self, turns: &mut Vec<Turn>) {
        let mut local = turn(turns.len() as u32, TurnStatus::Completed);
        if let Some(text) = &self.output.user {
            local.items.push(TurnItem::UserMessage { text: text.clone() });
        }
        local.items.push(TurnItem::AssistantMessage { text: self.output.text.clone() });
        turns.push(local);
    }
}

pub(super) fn strip_ansi(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            output.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some('(' | ')' | '*' | '+') => { let _ = chars.next(); }
            Some(_) | None => {}
        }
    }
    output
}

#[derive(Clone, Debug)]
pub struct Detail {
    pub id: String,
    pub older: Option<String>,
    pub prompts: Vec<Prompt>,
    pub(super) attached: bool,
    pub(super) subscription: Option<String>,
    pub(super) generation: Option<u64>,
    pub(super) refresh_history: bool,
    rows: Vec<HistoryRow>,
    slash_entries: Vec<SlashEntry>,
    live: Option<LiveTurn>,
    admissions: HashMap<String, String>,
    last_event: Option<(String, u64)>,
}

pub struct DetailDisplay {
    pub generation: u64,
    pub session: Session,
    pub has_older: bool,
    pub prompt_count: usize,
    pub prompt: Option<PromptDisplay>,
}

pub struct PromptDisplay {
    pub choices: Vec<String>,
    steps: Vec<ApprovalRequest>,
    summary: ApprovalRequest,
}

impl PromptDisplay {
    pub fn request(&self, step: usize) -> &ApprovalRequest {
        self.steps.get(step).unwrap_or(&self.summary)
    }

    pub fn question_count(&self) -> usize {
        self.steps.len()
    }
}

impl From<&Prompt> for PromptDisplay {
    fn from(prompt: &Prompt) -> Self {
        let request = |text| ApprovalRequest {
            id: prompt.id.clone(),
            turn_id: String::new(),
            item_id: None,
            kind: if prompt.clarify {
                ApprovalKind::UserInput {
                    prompt: text,
                    questions: Vec::new(),
                }
            } else {
                ApprovalKind::Command {
                    command: text,
                    cwd: String::new(),
                }
            },
            detail: prompt.detail.clone(),
            reason: None,
            diff: None,
        };
        let steps = prompt
            .questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let mut text = question.title.clone();
                if prompt.questions.len() > 1 {
                    text = format!("{} / {} {text}", index + 1, prompt.questions.len());
                }
                if !question.choices.is_empty() {
                    text.push('\n');
                    text.push_str(&question.choices.join(" / "));
                }
                request(text)
            })
            .collect();
        Self {
            choices: prompt.choices.clone(),
            steps,
            summary: request(prompt.title.clone()),
        }
    }
}

impl Detail {
    pub(super) fn new(id: String) -> Self {
        Self {
            id,
            older: None,
            prompts: Vec::new(),
            attached: false,
            subscription: None,
            generation: None,
            refresh_history: false,
            rows: Vec::new(),
            slash_entries: Vec::new(),
            live: None,
            admissions: HashMap::new(),
            last_event: None,
        }
    }

    pub fn session(&self, row: Option<&SessionRow>) -> Session {
        let mut turns = Vec::new();
        let mut entries = self.slash_entries.iter().filter(|entry| entry.after_rows.is_some()).peekable();
        let mut history_turn = None;
        for (index, row) in self.rows.iter().enumerate() {
            while entries.peek().is_some_and(|entry| entry.after_rows.unwrap() <= index) {
                entries.next().unwrap().append_turn(&mut turns);
                history_turn = None;
            }
            if history_turn.is_none() || matches!(row.item, TurnItem::UserMessage { .. }) {
                history_turn = Some(turns.len());
                turns.push(turn(turns.len() as u32, TurnStatus::Completed));
            }
            if let Some(turn) = history_turn.and_then(|index| turns.get_mut(index)) {
                if let Some(text) = &row.reasoning {
                    turn.items.push(TurnItem::Reasoning { text: text.clone() });
                }
                turn.items.push(row.item.clone());
            }
        }
        for entry in entries {
            entry.append_turn(&mut turns);
        }
        if let Some(live) = &self.live {
            let mut turn = live.turn.clone();
            turn.index = turns.len() as u32;
            turns.push(turn);
        }
        for entry in self.slash_entries.iter().filter(|entry| entry.after_rows.is_none()) {
            entry.append_turn(&mut turns);
        }
        Session {
            id: SessionId(self.id.clone()),
            agent: AgentKind::Other("Hermes".into()),
            title: row.map(|row| row.title.clone()),
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: row.and_then(|row| row.model.clone()),
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns,
            pending_approvals: Vec::new(),
            usage: Default::default(),
            context: None,
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: row.map(|row| row.activity),
        }
    }

    pub(super) fn display(&self, generation: u64) -> DetailDisplay {
        let _span = crate::dlog::slow("hermes.history");
        DetailDisplay {
            generation,
            session: self.session(None),
            has_older: self.older.is_some(),
            prompt_count: self.prompts.len(),
            prompt: self.prompts.first().map(PromptDisplay::from),
        }
    }

    pub(super) fn history(&mut self, reply: &Value, older: bool) {
        let mut page: Vec<_> = values(&reply["rows"]).filter_map(history_row).collect();
        let reset = reply["reset"] == true;
        if older && !reset {
            for entry in &mut self.slash_entries {
                if let Some(after) = &mut entry.after_rows { *after += page.len(); }
            }
            page.append(&mut self.rows);
            self.rows = page;
            self.older = string(&reply["next_cursor"]);
            return;
        }
        let overlap = page
            .first()
            .and_then(|first| first.key.as_ref())
            .and_then(|key| {
                self.rows
                    .iter()
                    .position(|row| row.key.as_ref() == Some(key))
            });
        let changed = self.rows.last() != page.last();
        if let Some(overlap) = overlap.filter(|_| !reset) {
            self.rows.truncate(overlap);
            self.rows.append(&mut page);
        } else {
            for entry in &mut self.slash_entries {
                if let Some(after) = &mut entry.after_rows { *after = (*after).min(page.len()); }
            }
            self.rows = page;
            self.older = string(&reply["next_cursor"]);
        }
        if let Some(live) = &self.live {
            if live.turn.status != TurnStatus::Running {
                let final_reply = live.turn.items.iter().rev().find_map(|item| match item {
                    TurnItem::AssistantMessage { text } => Some(text),
                    _ => None,
                });
                let persisted = self.rows.last().is_some_and(|row| match &row.item {
                    TurnItem::AssistantMessage { text } => Some(text) == final_reply,
                    _ => false,
                });
                if persisted || (changed && final_reply.is_none()) {
                    self.live = None;
                    for entry in &mut self.slash_entries {
                        if entry.after_rows.is_none() { entry.after_rows = Some(self.rows.len()); }
                    }
                }
            }
        }
    }

    pub(super) fn sync_slash_outputs(&mut self, outputs: &[SlashOutput]) {
        let after_rows = self.live.is_none().then_some(self.rows.len());
        // The client only appends to this list, so identical replies still represent distinct commands.
        let unseen = &outputs[self.slash_entries.len()..];
        self.slash_entries.extend(unseen.iter().map(|output| {
            SlashEntry { after_rows, output: output.clone() }
        }));
    }

    pub(super) fn snapshot(&mut self, reply: &Value) {
        self.attached = true;
        self.subscription = string(&reply["subscription_id"]);
        self.update_generation(reply);
        self.prompts = values(&reply["prompts"])
            .filter_map(|prompt| {
                Prompt::read(prompt["kind"].as_str().unwrap_or_default(), prompt, None)
            })
            .collect();
        for wire in values(&reply["open_requests"]) {
            self.add_request(
                wire["id"].clone(),
                wire["method"].as_str().unwrap_or_default(),
                &wire["params"],
            );
        }
        let inflight = &reply["inflight"];
        if self.live.is_none() && inflight.is_object() && inflight["streaming"] != false {
            self.live();
            if inflight["display_kind"] != "hidden" {
                if let Some(text) = string(&inflight["user"]) {
                    self.user_text(&text);
                }
            }
            if let Some(text) = string(&inflight["assistant"]) {
                self.delta(&text, 0, None);
            }
        }
        if reply["running"] == true {
            self.live();
        }
    }

    pub(super) fn recover(&mut self, resume: &Value, replay: &Value) {
        if replay["snapshot_required"] == true || self.live.is_some() {
            return;
        }
        let generation = resume["execution_generation"].as_u64();
        for event in values(&replay["events"]) {
            if event["execution_generation"].as_u64() == generation
                && matches!(
                    event["type"].as_str(),
                    Some(
                        "message.start"
                            | "message.delta"
                            | "message.interim"
                            | "reasoning.delta"
                            | "reasoning.available"
                            | "tool.start"
                            | "tool.complete"
                    )
                )
            {
                self.event_frame(event);
            }
        }
    }

    pub(super) fn admitted(&mut self, receipt: &Value, text: &str, replace_display: bool) {
        if receipt["status"] == "started" {
            self.update_generation(receipt);
            // A start/complete notification can precede the admission reply.
            let id = receipt["admission_id"].as_str();
            if self
                .live
                .as_ref()
                .is_none_or(|live| live.admission_id.as_deref() == id)
            {
                self.live().admission_id = id.map(str::to_owned);
                self.admitted_user_text(text, replace_display);
            }
        } else if receipt["status"] == "queued" {
            if let Some(id) = string(&receipt["admission_id"]) {
                if self
                    .live
                    .as_ref()
                    .and_then(|live| live.admission_id.as_ref())
                    == Some(&id)
                {
                    self.admitted_user_text(text, replace_display);
                } else {
                    self.admissions.insert(id, text.into());
                }
            }
        }
    }

    fn admitted_user_text(&mut self, text: &str, replace_display: bool) {
        if replace_display {
            if let Some(TurnItem::UserMessage { text: current }) = self.live().turn.items.iter_mut()
                .find(|item| matches!(item, TurnItem::UserMessage { .. }))
            {
                *current = text.into();
                return;
            }
        }
        self.user_text(text);
    }

    pub(super) fn event_frame(&mut self, event: &Value) -> bool {
        if let (Some(epoch), Some(sequence)) =
            (event["replay_epoch"].as_str(), event["seq"].as_u64())
        {
            if self
                .last_event
                .as_ref()
                .is_some_and(|(old_epoch, old_seq)| epoch == old_epoch && sequence <= *old_seq)
            {
                return false;
            }
            self.last_event = Some((epoch.into(), sequence));
        }
        self.update_generation(event);
        let kind = event["type"].as_str().unwrap_or_default();
        if kind == "message.start" {
            let id = string(&event["admission_id"]);
            if self.live.as_ref().is_some_and(|live| {
                live.turn.status != TurnStatus::Running
                    || (live.admission_id.is_some() && live.admission_id != id)
            }) {
                self.live = None;
            }
            self.live().admission_id = id.clone();
            if let Some(text) = id.and_then(|id| self.admissions.remove(&id)) {
                self.user_text(&text);
            }
        }
        self.event(kind, &event["payload"])
    }

    fn update_generation(&mut self, payload: &Value) {
        if let Some(generation) = payload["execution_generation"]
            .as_u64()
            .or_else(|| payload["handle"]["execution_generation"].as_u64())
        {
            self.generation = Some(
                self.generation
                    .map_or(generation, |last| last.max(generation)),
            );
        }
    }

    pub(super) fn add_request(&mut self, id: Value, method: &str, params: &Value) -> bool {
        let Some(prompt) = Prompt::read(method, params, Some(id)) else {
            return false;
        };
        self.insert_prompt(prompt);
        true
    }

    fn insert_prompt(&mut self, prompt: Prompt) {
        if !self.prompts.iter().any(|existing| existing.id == prompt.id) {
            self.prompts.push(prompt);
        }
    }

    fn live(&mut self) -> &mut LiveTurn {
        self.live.get_or_insert_with(|| {
            let mut turn = turn(0, TurnStatus::Running);
            turn.started_at = Some(now_ms());
            LiveTurn {
                turn,
                tools: HashMap::new(),
                tool_order: 0,
                segment: None,
                reasoning_streamed: false,
                admission_id: None,
            }
        })
    }

    pub(super) fn user_text(&mut self, text: &str) {
        let live = self.live();
        if !live
            .turn
            .items
            .iter()
            .any(|item| matches!(item, TurnItem::UserMessage { .. }))
        {
            live.turn.prepend_user_message(text.into());
            live.turn.record_item_time(0, now_ms());
            for index in live.tools.values_mut() {
                *index += 1;
            }
            if let Some((_, index)) = &mut live.segment {
                *index += 1;
            }
        }
    }

    fn delta(&mut self, text: &str, segment: u64, offset: Option<u64>) {
        let live = self.live();
        let at = now_ms();
        if let Some((current, index)) = live.segment {
            if current == segment {
                if let TurnItem::AssistantMessage { text: previous } = &mut live.turn.items[index] {
                    let skip = offset.map_or(0, |offset| {
                        previous
                            .encode_utf16()
                            .count()
                            .saturating_sub(offset as usize)
                    });
                    previous.extend(
                        text.chars()
                            .scan(skip, |left, ch| {
                                let keep = *left == 0;
                                *left = left.saturating_sub(ch.len_utf16());
                                Some(keep.then_some(ch))
                            })
                            .flatten(),
                    );
                    live.turn.record_item_time(index, at);
                    return;
                }
            }
        }
        live.segment = Some((segment, live.turn.items.len()));
        live.turn
            .items
            .push(TurnItem::AssistantMessage { text: text.into() });
        live.turn.record_item_time(live.turn.items.len() - 1, at);
    }

    pub(super) fn event(&mut self, kind: &str, payload: &Value) -> bool {
        self.update_generation(payload);
        match kind {
            "message.start" => {
                self.live();
                if payload["display_kind"] != "hidden" {
                    if let Some(text) =
                        string(&payload["display_text"]).or_else(|| string(&payload["text"]))
                    {
                        self.user_text(&text);
                    }
                }
            }
            "message.delta" => {
                if let Some(text) = payload["text"].as_str() {
                    self.delta(
                        text,
                        payload["segment"].as_u64().unwrap_or(0),
                        payload["offset"].as_u64(),
                    );
                } else if let Some(live) = &mut self.live {
                    live.segment = None;
                }
            }
            "message.interim" => {
                let live = self.live();
                if payload["already_streamed"] != true {
                    if let Some(text) = string(&payload["text"]) {
                        live.turn.items.push(TurnItem::AssistantMessage { text });
                        live.turn.record_item_time(live.turn.items.len() - 1, now_ms());
                    }
                }
                live.segment = None;
            }
            "reasoning.delta" | "reasoning.available" => {
                let Some(text) = payload["text"].as_str().filter(|text| !text.is_empty()) else {
                    return false;
                };
                let live = self.live();
                let streamed = kind == "reasoning.delta";
                if !streamed && live.reasoning_streamed {
                    return false;
                }
                live.reasoning_streamed |= streamed;
                live.segment = None;
                let at = now_ms();
                if let Some(TurnItem::Reasoning { text: previous }) = live.turn.items.last_mut() {
                    if !streamed {
                        previous.clear();
                    }
                    previous.push_str(text);
                    live.turn.record_item_time(live.turn.items.len() - 1, at);
                } else {
                    live.turn.items.push(TurnItem::Reasoning { text: text.into() });
                    live.turn.record_item_time(live.turn.items.len() - 1, at);
                }
            }
            "message.complete" => {
                let live = self.live();
                let at = now_ms();
                if payload["response_reused"] != true {
                    if let Some(text) = string(&payload["text"]) {
                        let slot = live.segment.and_then(|(_, index)| live.turn.items.get_mut(index)
                            .filter(|item| matches!(item, TurnItem::AssistantMessage { .. }))
                            .map(|item| (index, item)));
                        if let Some((index, TurnItem::AssistantMessage { text: previous })) = slot {
                            *previous = text;
                            live.turn.record_item_time(index, at);
                        } else {
                            live.turn.items.push(TurnItem::AssistantMessage { text });
                            live.turn.record_item_time(live.turn.items.len() - 1, at);
                        }
                    }
                }
                live.turn.status = match payload["status"].as_str() {
                    Some("interrupted" | "cancelled") => TurnStatus::Interrupted,
                    Some("failed" | "error") => {
                        let message = payload["error"]["message"].as_str()
                            .or_else(|| payload["error"].as_str())
                            .or_else(|| payload["message"].as_str())
                            .unwrap_or_default();
                        let class = crate::scan::classify_error(message);
                        if !message.is_empty() {
                            live.turn.items.push(TurnItem::Error {
                                class: class.clone(),
                                message: crate::agent::bound(message, crate::agent::ITEM_TEXT_MAX_BYTES),
                            });
                            live.turn.record_item_time(live.turn.items.len() - 1, at);
                        }
                        TurnStatus::Failed(class)
                    }
                    _ => TurnStatus::Completed,
                };
                live.turn.completed_at = Some(at);
                self.prompts.clear();
                self.refresh_history = true;
            }
            "tool.start" | "tool.complete" => {
                let tool_id = string(&payload["tool_id"]).unwrap_or_default();
                let finished = kind == "tool.complete";
                let output = string(&payload["result_text"])
                    .or_else(|| string(&payload["summary"]))
                    .or_else(|| string(&payload["result"]));
                let live = self.live();
                let at = now_ms();
                live.segment = None;
                let end = if !finished { CommandEnd::Unspecified }
                    else if payload["error"] == true { CommandEnd::Failed }
                    else { CommandEnd::Finished };
                let index = if let Some(&index) = live.tools.get(&tool_id) {
                    if let TurnItem::Command { output: previous, end: previous_end, .. } = &mut live.turn.items[index] {
                        if output.is_some() {
                            *previous = output;
                        }
                        *previous_end = end;
                    }
                    live.turn.record_item_time(index, at);
                    index
                } else {
                    let (operation, target) = tool_operation(payload);
                    let index = live.turn.items.len();
                    live.tools.insert(tool_id, index);
                    live.turn.items.push(TurnItem::Command { command: target.into(), output, end, exit_code: None, context: Default::default() });
                    live.turn.record_item_time(index, at);
                    let arguments = (operation != ToolOperation::Command)
                        .then(|| payload.get("args"))
                        .flatten()
                        .map(|value| crate::agent::bound(&value.to_string(), crate::agent::ITEM_TEXT_MAX_BYTES));
                    live.turn.tool_updates.insert(index, ToolUpdate {
                        order: live.tool_order, finished, operation: Some(operation), arguments, outcome: None, output: None,
                    });
                    live.reasoning_streamed = false;
                    index
                };
                let update = live.turn.tool_updates.get_mut(&index).unwrap();
                update.order = live.tool_order;
                update.finished = finished;
                live.tool_order += 1;
            }
            "approval.request" | "clarify.request" => {
                if let Some(prompt) =
                    Prompt::read(kind.split('.').next().unwrap_or_default(), payload, None)
                {
                    self.insert_prompt(prompt);
                }
            }
            "approval.settled" | "clarify.settled" | "request.cancel" => {
                self.prompts.retain(|prompt| {
                    payload["prompt_id"] != prompt.id
                        && payload["id"] != prompt.id
                        && !prompt
                            .wire_id
                            .as_ref()
                            .is_some_and(|wire| Some(wire) == payload.get("id"))
                });
            }
            _ => return false,
        }
        true
    }
}

fn tool_operation(payload: &Value) -> (ToolOperation, &str) {
    let name = payload["name"].as_str().unwrap_or("ツール");
    let args = &payload["args"];
    match name {
        "terminal" => (ToolOperation::Command, args["command"].as_str().unwrap_or(name)),
        "read_file" => (ToolOperation::Read, args["path"].as_str().unwrap_or(name)),
        "write_file" if args["path"].is_string() => (ToolOperation::Write, args["path"].as_str().unwrap_or_default()),
        "patch" if args["path"].is_string() => (ToolOperation::Edit, args["path"].as_str().unwrap_or_default()),
        _ => (ToolOperation::Tool, name),
    }
}

fn history_row(row: &Value) -> Option<HistoryRow> {
    if row["display_kind"] == "hidden" {
        return None;
    }
    let key = row
        .get("row_id")
        .or_else(|| row.get("_row_id"))
        .filter(|value| !value.is_null())
        .map(|id| format!("{}:{id}", row["row_kind"].as_str().unwrap_or("message")));
    let text = string(&row["display_metadata"]["display_text"])
        .or_else(|| string(&row["text"]))
        .or_else(|| string(&row["content"]))
        .unwrap_or_default();
    let mut reasoning = None;
    let item = match row["role"].as_str()? {
        "user" if !text.is_empty() => TurnItem::UserMessage { text },
        "assistant" => {
            reasoning = string(&row["reasoning_content"]).or_else(|| string(&row["reasoning"]));
            if text.is_empty() {
                TurnItem::Reasoning { text: reasoning.take()? }
            } else {
                TurnItem::AssistantMessage { text }
            }
        }
        "system" if row["row_kind"] == "compaction" && !text.is_empty() => {
            TurnItem::Reasoning { text }
        }
        "tool" => TurnItem::Command {
            context: Default::default(),
            command: string(&row["name"])
                .or_else(|| string(&row["tool_name"]))
                .unwrap_or_else(|| "ツール".into()),
            exit_code: None,
            output: (!text.is_empty()).then_some(text),
            end: CommandEnd::Finished,
        },
        _ => return None,
    };
    Some(HistoryRow { key, item, reasoning })
}

fn turn(index: u32, status: TurnStatus) -> Turn {
    Turn {
        index,
        status,
        started_at: None,
        completed_at: None,
        items: Vec::new(),
        usage: None,
        user_message_sends: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    }
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn display_prepares_each_clarification_question_in_order() {
        let mut detail = Detail::new("session".into());
        detail.snapshot(&json!({"prompts": [
            {"kind": "clarify", "prompt_id": "first", "questions": [
                {"question": "色", "choices": ["赤", "青"]},
                {"question": "形", "choices": ["丸", "四角"]}
            ]},
            {"kind": "approval", "prompt_id": "second", "command": "test"}
        ]}));
        let display = detail.display(2);
        assert_eq!(display.prompt_count, 2);
        let prompt = display.prompt.unwrap();
        assert_eq!(prompt.question_count(), 2);
        assert_eq!(prompt.request(0).id, "first");
        assert!(matches!(&prompt.request(0).kind,
            ApprovalKind::UserInput { prompt, .. } if prompt == "1 / 2 色\n赤 / 青"));
        assert!(matches!(&prompt.request(1).kind,
            ApprovalKind::UserInput { prompt, .. } if prompt == "2 / 2 形\n丸 / 四角"));
    }

    #[test]
    fn reasoning_and_tool_activity_survive_live_replay_and_history() {
        use crate::tool_view::{activity_counts, current_activity};
        let mut detail = Detail::new("session".into());
        let replay = json!({"events":[
            {"type":"message.start","execution_generation":2,"payload":{"text":"調べて"}},
            {"type":"reasoning.delta","execution_generation":2,"payload":{"text":"まず確認する。"}},
            {"type":"reasoning.available","execution_generation":2,"payload":{"text":"まず"}},
            {"type":"tool.start","execution_generation":2,"payload":{
                "tool_id":"tool-1","name":"terminal","args":{"command":"git status"}
            }},
            {"type":"reasoning.delta","execution_generation":2,"payload":{"text":"次の操作を考える。"}},
        ]});
        detail.recover(&json!({"execution_generation":2}), &replay);
        detail.snapshot(&json!({"running":true,"inflight":{"user":"調べて","streaming":true}}));
        let session = detail.session(None);
        let turn = &session.turns[0];
        assert!(turn.started_at.is_some());
        assert!(matches!(turn.items.as_slice(), [
            TurnItem::UserMessage { .. },
            TurnItem::Reasoning { text: first },
            TurnItem::Command { command, .. },
            TurnItem::Reasoning { text: last },
        ] if first == "まず確認する。" && command == "git status" && last == "次の操作を考える。"));
        assert_eq!(activity_counts(turn), (0, 1));
        assert_eq!(current_activity(turn, 0..4).unwrap().text, "git status を実行中");

        detail.event("tool.complete", &json!({"tool_id":"tool-1","name":"terminal"}));
        let done = detail.session(None);
        assert_eq!(current_activity(&done.turns[0], 0..4).unwrap().text, "git status");
        detail.event("message.complete", &json!({"text":"終わり"}));
        detail.history(&json!({"rows":[
            {"role":"user","content":"調べて"},
            {"role":"assistant","content":"","reasoning_content":"まず確認する。"},
            {"role":"tool","tool_name":"terminal"},
            {"role":"assistant","content":"終わり","reasoning":"次の操作を考える。"},
        ]}), false);
        let persisted = detail.session(None);
        assert_eq!(persisted.turns.len(), 1);
        assert_eq!(persisted.turns[0].status, TurnStatus::Completed);
        assert!(matches!(&persisted.turns[0].items[3], TurnItem::Reasoning { text } if text == "次の操作を考える。"));
    }

    #[test]
    fn live_work_blocks_keep_individual_timing() {
        let mut detail = Detail::new("session".into());
        detail.event("reasoning.delta", &json!({"text":"最初の作業"}));
        detail.event("message.interim", &json!({"text":"途中の返答"}));
        detail.event("reasoning.delta", &json!({"text":"次の作業"}));
        let session = detail.session(None);
        let turn = &session.turns[0];
        assert!(matches!(crate::tool_view::work_log_timing(turn, 0..1), crate::tool_view::WorkLogTiming::Elapsed(_)));
        assert!(matches!(crate::tool_view::work_log_timing(turn, 2..3), crate::tool_view::WorkLogTiming::RunningSince(_)));
    }

    #[test]
    fn slash_output_stays_after_live_turn_when_history_persists_it() {
        let mut detail = Detail::new("session".into());
        detail.event("message.start", &json!({"text":"作業中"}));
        detail.event("message.delta", &json!({"text":"返答"}));
        detail.sync_slash_outputs(&[SlashOutput { user: Some("/help".into()), text: "ヘルプ".into() }]);
        let live = detail.session(None);
        assert!(matches!(live.turns.as_slice(), [turn, slash]
            if turn.status == TurnStatus::Running
                && matches!(slash.items.as_slice(), [TurnItem::UserMessage { text }, TurnItem::AssistantMessage { text: output }]
                    if text == "/help" && output == "ヘルプ")));

        detail.event("message.complete", &json!({"text":"返答","status":"completed"}));
        detail.history(&json!({"rows":[
            {"row_id":1,"role":"user","text":"作業中"},
            {"row_id":2,"role":"assistant","text":"返答"},
        ]}), false);
        assert!(detail.live.is_none());
        let persisted = detail.session(None);
        assert!(matches!(persisted.turns.as_slice(), [turn, slash]
            if turn.status == TurnStatus::Completed
                && matches!(turn.items.as_slice(), [TurnItem::UserMessage { text }, TurnItem::AssistantMessage { text: output }]
                    if text == "作業中" && output == "返答")
                && matches!(slash.items.as_slice(), [TurnItem::UserMessage { text }, TurnItem::AssistantMessage { text: output }]
                    if text == "/help" && output == "ヘルプ")));
    }

    #[test]
    fn strip_ansi_removes_charset_designation_and_sgr_sequences() {
        assert_eq!(strip_ansi("\x1b(Bhello\x1b[31mworld\x1b[0m"), "helloworld");
    }

    #[test]
    fn sidebar_keeps_latest_and_running_or_waiting_visible() {
        let read = |id: &str, pending: Value, waiting: Value| {
            SessionRow::read(&json!({
                "session_id":id, "pending":pending, "waiting_kinds":waiting, "is_active":true,
            }))
            .unwrap()
        };
        let rows = [
            read("latest", json!([]), json!([])),
            read("recent-but-idle", json!([]), json!([])),
            read("running", json!([{"status":"started"}]), json!([])),
            read("waiting", json!([]), json!(["approval"])),
            read("queued-only", json!([{"status":"queued"}]), json!([])),
        ];
        let (visible, collapsed) = sidebar_rows(&rows);
        let ids = |rows: Vec<&SessionRow>| {
            rows.into_iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(visible), ["latest", "running", "waiting"]);
        assert_eq!(ids(collapsed), ["recent-but-idle", "queued-only"]);
    }
}
