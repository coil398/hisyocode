//! 外部 CLI を持たない DeepSeek のエージェントセッション。

mod client;
mod tools;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, Sender},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::{
    Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalRequest, Availability, Capabilities,
    DeltaStream, ITEM_TEXT_MAX_BYTES, ItemKind, ItemOutcome, ItemPhase, Live, PromptPart,
    ProviderId, RunStatus, SEND_ITEM_PREFIX, StartParams, TurnOptions, TurnOutcome, bound,
};
use crate::providers::deepseek_config::{self, DeepSeekConfig};
use crate::session::{PermissionMode, TokenUsage};

use client::{ChatMessage, Completion, ToolCall};
use tools::Workspace;

const MAX_STEPS: usize = 64;
const WAKE_INTERVAL: Duration = Duration::from_millis(25);

pub struct DeepSeekAdapter {
    home: PathBuf,
    base_url_override: Option<String>,
}

impl Default for DeepSeekAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl DeepSeekAdapter {
    pub fn new() -> Self {
        Self {
            home: crate::sys::home_dir(),
            base_url_override: None,
        }
    }

    #[cfg(test)]
    fn with_endpoint(home: PathBuf, base_url: String) -> Self {
        Self {
            home,
            base_url_override: Some(base_url),
        }
    }
}

impl Adapter for DeepSeekAdapter {
    fn native_instructions(&self) -> bool {
        true
    }

    fn id(&self) -> ProviderId {
        ProviderId("deepseek".into())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            steer: true,
            interrupt: true,
            approvals: true,
            models: true,
            mid_turn_prompt: true,
            ..Capabilities::none()
        }
    }

    fn probe(&self) -> Availability {
        Availability::Ready {
            version: concat!("harness/", env!("CARGO_PKG_VERSION")).into(),
        }
    }

    fn start(
        &self,
        mut params: StartParams,
        events: Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        let dir = self.home.join(".hisyocode/deepseek-sessions");
        let (id, mut history) = load_history(&dir, params.resume_native_id.as_deref())
            .map_err(|message| AgentError::Io { message })?;
        if let Some(instructions) = params.project_instructions() {
            match history.first_mut() {
                Some(ChatMessage::System { content }) => *content = instructions.into(),
                _ => history.insert(
                    0,
                    ChatMessage::System {
                        content: instructions.into(),
                    },
                ),
            }
        }
        let initial_model = model_for(
            params.model.as_deref(),
            deepseek_config::load(&self.home).ok().as_ref(),
        );
        let (send, commands) = mpsc::channel();
        let control = Arc::new(Mutex::new(Control {
            stopped: false,
            turns: usize::from(params.initial_prompt.is_some()),
            active: None,
            mode: params.permission_mode.clone(),
        }));
        if let Some(text) = params.initial_prompt.take() {
            send.send(Command::Turn(text, TurnOptions::default()))
                .map_err(|_| AgentError::NotRunning)?;
        }
        let worker = Worker {
            home: self.home.clone(),
            base_url_override: self.base_url_override.clone(),
            id: id.clone(),
            dir,
            workspace: Workspace::new(
                params.cwd,
                &params.additional_folders,
                params.location.clone(),
            ),
            location: params.location,
            default_model: params.model,
            history,
            pending_steering: Vec::new(),
            events,
            control: Arc::clone(&control),
            accepted: HashSet::new(),
        };
        let thread = thread::Builder::new()
            .name("deepseek-session".into())
            .spawn(move || worker.run(commands, initial_model))
            .map_err(|_| AgentError::Io {
                message: "DeepSeek を起動できませんでした".into(),
            })?;
        Ok(Box::new(DeepSeekLive {
            id,
            send,
            control,
            thread: Mutex::new(Some(thread)),
        }))
    }
}

fn model_for(requested: Option<&str>, cfg: Option<&DeepSeekConfig>) -> String {
    if let Some(model) = requested.map(str::trim).filter(|model| !model.is_empty()) {
        return model.into();
    }
    cfg.and_then(DeepSeekConfig::active_backend_config)
        .map(|backend| {
            std::iter::once(backend.default_model.as_str())
                .chain(backend.models.iter().map(String::as_str))
                .map(str::trim)
                .find(|model| !model.is_empty())
                .unwrap_or_default()
                .into()
        })
        .unwrap_or_default()
}

fn load_history(dir: &Path, resume: Option<&str>) -> Result<(String, Vec<ChatMessage>), String> {
    if let Some(id) = resume {
        Uuid::parse_str(id).map_err(|_| "DeepSeek のセッション ID が正しくありません")?;
        match fs::read(dir.join(format!("{id}.json"))) {
            Ok(bytes) => {
                let mut history: Vec<ChatMessage> = serde_json::from_slice(&bytes)
                    .map_err(|_| "DeepSeek の会話履歴の形式が正しくありません")?;
                while matches!(history.last(), Some(ChatMessage::User { .. })) {
                    history.pop();
                }
                for message in &mut history {
                    if let ChatMessage::Assistant { content, tool_calls, .. } = message {
                        if tool_calls.is_empty() && content.is_none() {
                            *content = Some(String::new());
                        }
                    }
                }
                return Ok((id.into(), history));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("DeepSeek の会話履歴を読み込めませんでした".into()),
        }
    }
    Ok((Uuid::new_v4().to_string(), Vec::new()))
}

enum Command {
    Turn(String, TurnOptions),
    Stop,
}

struct PendingApproval {
    id: String,
    reply: Sender<ApprovalDecision>,
}

struct ActiveTurn {
    interrupted: Arc<AtomicBool>,
    approval: Option<PendingApproval>,
    steering: Vec<String>,
    accepting_steer: bool,
}

impl ActiveTurn {
    fn interrupt(&mut self) {
        self.accepting_steer = false;
        self.interrupted.store(true, Ordering::Release);
        if let Some(approval) = self.approval.take() {
            let _ = approval.reply.send(ApprovalDecision::Cancel);
        }
    }
}

struct Control {
    stopped: bool,
    turns: usize,
    active: Option<ActiveTurn>,
    mode: PermissionMode,
}

struct DeepSeekLive {
    id: String,
    send: Sender<Command>,
    control: Arc<Mutex<Control>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl DeepSeekLive {
    fn queue(&self, text: String, options: TurnOptions) -> Result<(), AgentError> {
        let mut control = self.control.lock().unwrap();
        if control.stopped {
            return Err(AgentError::NotRunning);
        }
        self.send
            .send(Command::Turn(text, options))
            .map_err(|_| AgentError::NotRunning)?;
        control.turns += 1;
        Ok(())
    }
}

impl Live for DeepSeekLive {
    fn has_active_work(&self) -> bool {
        let control = self.control.lock().unwrap();
        !control.stopped && control.turns != 0
    }

    fn native_session_id(&self) -> Option<String> {
        Some(self.id.clone())
    }

    fn send(&self, text: &str) -> Result<(), AgentError> {
        self.queue(text.into(), TurnOptions::default())
    }

    fn send_prompt_with_options(
        &self,
        parts: &[PromptPart],
        options: &TurnOptions,
    ) -> Result<(), AgentError> {
        let mut text = String::new();
        for part in parts {
            match part {
                PromptPart::Text(part) => text.push_str(part),
                PromptPart::LocalImage { .. } => {
                    return Err(AgentError::Unsupported { op: "image".into() });
                }
            }
        }
        self.queue(text, options.clone())
    }

    fn steer(&self, text: &str) -> Result<(), AgentError> {
        let mut control = self.control.lock().unwrap();
        if control.stopped {
            return Err(AgentError::NotRunning);
        }
        if let Some(turn) = control.active.as_mut().filter(|turn| turn.accepting_steer) {
            turn.steering.push(text.into());
            return Ok(());
        }
        self.send
            .send(Command::Turn(text.into(), TurnOptions::default()))
            .map_err(|_| AgentError::NotRunning)?;
        control.turns += 1;
        Ok(())
    }

    fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
        self.control.lock().unwrap().mode = mode.clone();
        Ok(())
    }

    fn respond(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), AgentError> {
        let mut control = self.control.lock().unwrap();
        let approval = control
            .active
            .as_mut()
            .and_then(|turn| {
                if turn
                    .approval
                    .as_ref()
                    .is_some_and(|approval| approval.id == approval_id)
                {
                    turn.approval.take()
                } else {
                    None
                }
            })
            .ok_or_else(|| AgentError::NotFound {
                what: "承認リクエスト".into(),
            })?;
        approval
            .reply
            .send(decision)
            .map_err(|_| AgentError::NotRunning)
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        if let Some(turn) = &mut self.control.lock().unwrap().active {
            turn.interrupt();
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), AgentError> {
        {
            let mut control = self.control.lock().unwrap();
            control.stopped = true;
            if let Some(turn) = &mut control.active {
                turn.interrupt();
            }
            let _ = self.send.send(Command::Stop);
        }
        if let Some(thread) = self.thread.lock().unwrap().take() {
            thread.join().map_err(|_| AgentError::Io {
                message: "DeepSeek を停止できませんでした".into(),
            })?;
        }
        Ok(())
    }
}

impl Drop for DeepSeekLive {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct Worker {
    home: PathBuf,
    base_url_override: Option<String>,
    id: String,
    dir: PathBuf,
    workspace: Workspace,
    location: super::location::Location,
    default_model: Option<String>,
    history: Vec<ChatMessage>,
    pending_steering: Vec<String>,
    events: Sender<AgentEvent>,
    control: Arc<Mutex<Control>>,
    accepted: HashSet<String>,
}

struct Turn {
    id: String,
    interrupted: Arc<AtomicBool>,
    events: Sender<AgentEvent>,
}

impl Turn {
    fn item(
        &self,
        id: &str,
        kind: ItemKind,
        phase: ItemPhase,
        text: &str,
        exit_code: Option<i32>,
        outcome: Option<ItemOutcome>,
    ) {
        let text = if matches!(kind, ItemKind::UserMessage) { super::prompt::side_input(text) } else { text };
        let _ = self.events.send(AgentEvent::Item {
            turn_id: self.id.clone(),
            item_id: id.into(),
            kind,
            phase,
            text: bound(text, ITEM_TEXT_MAX_BYTES),
            exit_code,
            outcome,
        });
    }

    fn delta(&self, id: &str, stream: DeltaStream, text: &str) {
        let _ = self.events.send(AgentEvent::Delta {
            turn_id: self.id.clone(),
            item_id: id.into(),
            stream,
            text: text.into(),
        });
    }

    fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }
}

impl Worker {
    fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event);
    }

    fn status(&self, status: RunStatus) {
        self.emit(AgentEvent::Status { status });
    }

    fn run(mut self, commands: Receiver<Command>, initial_model: String) {
        self.emit(AgentEvent::Started {
            native_session_id: self.id.clone(),
            model: initial_model,
        });
        self.status(RunStatus::Idle);
        while let Ok(Command::Turn(text, options)) = commands.recv() {
            let interrupted = Arc::new(AtomicBool::new(false));
            {
                let mut control = self.control.lock().unwrap();
                if control.stopped {
                    break;
                }
                control.active = Some(ActiveTurn {
                    interrupted: Arc::clone(&interrupted),
                    approval: None,
                    steering: Vec::new(),
                    accepting_steer: true,
                });
            }
            let turn = Turn {
                id: Uuid::new_v4().to_string(),
                interrupted,
                events: self.events.clone(),
            };
            self.run_turn(&turn, text, options);
            self.control.lock().unwrap().turns -= 1;
        }
        self.emit(AgentEvent::Exited { code: Some(0) });
    }

    fn run_turn(&mut self, turn: &Turn, text: String, options: TurnOptions) {
        let start = Instant::now();
        let history_len_before = self.history.len();
        let mut produced_assistant = false;
        self.status(RunStatus::Running);
        self.emit(AgentEvent::TurnStarted {
            turn_id: turn.id.clone(),
        });
        let item_id = options.send_id.as_ref().map_or_else(
            || format!("{}-user", turn.id),
            |id| format!("{SEND_ITEM_PREFIX}{id}"),
        );
        turn.item(&item_id, ItemKind::UserMessage, ItemPhase::Completed, &text, None, None);
        let content = if self.pending_steering.is_empty() {
            text
        } else {
            format!("{}\n\n{text}", self.pending_steering.join("\n\n"))
        };
        self.history.push(ChatMessage::User { content });

        let result = self.complete(turn, &options, &mut produced_assistant);
        let active = self.control.lock().unwrap().active.take().expect("worker owns the turn");
        if result.is_err() || turn.is_interrupted() {
            if !produced_assistant {
                self.history.truncate(history_len_before);
            } else if matches!(self.history.last(), Some(ChatMessage::User { .. })) {
                self.history.pop();
            }
        }
        self.keep_steering(turn, "pending", active.steering);
        let saved = serde_json::to_vec(&self.history)
            .map_err(|_| "会話履歴を変換できませんでした")
            .and_then(|bytes| {
                crate::events::ensure_dir(&self.dir)?;
                crate::events::save_atomic(
                    &self.dir,
                    &self.dir.join(format!("{}.json", self.id)),
                    &bytes,
                )
            });
        if saved.is_err() {
            crate::dlog::err("deepseek-history-save", "保存に失敗しました");
            self.emit(AgentEvent::GuardianWarning {
                message: "DeepSeek の会話履歴を保存できませんでした".into(),
            });
        }
        let outcome = match result {
            _ if turn.is_interrupted() => TurnOutcome::Interrupted,
            Err(mut message) => {
                if !self.pending_steering.is_empty() {
                    message.push_str("。追加指示は次の送信に引き継ぎます");
                }
                TurnOutcome::Failed { message }
            }
            Ok(()) if saved.is_err() => TurnOutcome::Failed {
                message: "DeepSeek の会話履歴を保存できませんでした".into(),
            },
            Ok(()) => TurnOutcome::Completed,
        };
        crate::dlog::kv(
            "deepseek-turn",
            &[
                (
                    "result",
                    match outcome {
                        TurnOutcome::Completed => "completed",
                        TurnOutcome::Interrupted => "interrupted",
                        TurnOutcome::Failed { .. } => "failed",
                    },
                ),
                ("messages", &self.history.len().to_string()),
                ("pending_steering", &self.pending_steering.len().to_string()),
                ("elapsed_ms", &start.elapsed().as_millis().to_string()),
            ],
        );
        self.emit(AgentEvent::TurnCompleted {
            turn_id: turn.id.clone(),
            outcome,
        });
        self.status(RunStatus::Idle);
    }

    fn keep_steering(&mut self, turn: &Turn, batch: &str, steering: Vec<String>) {
        for (index, text) in steering.iter().enumerate() {
            turn.item(
                &format!("{}-{batch}-steer-{index}", turn.id),
                ItemKind::UserMessage,
                ItemPhase::Completed,
                text,
                None,
                None,
            );
        }
        self.pending_steering.extend(steering);
    }

    fn complete(
        &mut self,
        turn: &Turn,
        options: &TurnOptions,
        produced_assistant: &mut bool,
    ) -> Result<(), String> {
        let cfg = deepseek_config::load(&self.home)?;
        let model = model_for(
            options.model.as_deref().or(self.default_model.as_deref()),
            Some(&cfg),
        );
        if model.is_empty() {
            return Err("DeepSeek のモデルが指定されていません".into());
        }
        let mut routes = Vec::new();
        let mut config_error = "DeepSeek の API キーが設定されていません。設定の「DeepSeek ハーネス」または環境変数で設定してください".to_string();
        let mut legacy_route = None;
        let nexus_enabled = cfg.backends.contains_key("fireworks-nexus") && cfg.routes_through_with_key("fireworks-nexus", cfg.backend_key_and_source("fireworks-nexus", &self.home, &self.location).is_some());
        for id in cfg.ordered_backends_with_keys(Some(&model), |id| cfg.backend_key_and_source(id, &self.home, &self.location).is_some()) {
            let active = id == cfg.active_backend;
            if !active && (!cfg.routing_enabled || self.base_url_override.is_some()) {
                continue;
            }
            let Some((key, _)) = cfg.backend_key_and_source(id, &self.home, &self.location) else { continue };
            let url = match deepseek_config::chat_completions_url(
                self.base_url_override.as_deref().unwrap_or(&cfg.backends[id].base_url),
            ) {
                Ok(url) => url,
                Err(error) => {
                    if active {
                        config_error = error;
                    }
                    continue;
                }
            };
            if let Some(route_model) = cfg.model_on_with_nexus(id, &model, nexus_enabled) {
                if active || cfg.routes_through_with_key(id, true) {
                    routes.push((id, route_model, url, key));
                }
            } else if active {
                // 単一接続先では、一覧にないモデル ID を直接指定する既存の使い方も通す。
                legacy_route = Some((id, model.as_str(), url, key));
            }
        }
        let priority_rank = |id: &str| cfg.priority.iter().position(|candidate| candidate == id).unwrap_or(usize::MAX);
        routes.sort_by(|a, b| priority_rank(a.0).cmp(&priority_rank(b.0)).then_with(|| {
            let price = |id: &str, model: &str| cfg.price_for(id, Some(model)).and_then(deepseek_config::ApiPrice::effective).unwrap_or(f64::INFINITY);
            price(a.0, a.1).total_cmp(&price(b.0, b.1))
        }));
        if routes.is_empty() {
            routes.extend(legacy_route);
        }
        if routes.is_empty() {
            return Err(config_error);
        }
        crate::dlog::kv("deepseek-routing", &[
            ("turn", &turn.id),
            ("mode", if cfg.routing_enabled { "routing" } else { "single" }),
            ("candidates", &routes.len().to_string()),
        ]);
        let mut route_index = 0;
        let client = client::http_client()?;
        let tools = tools::definitions();
        let mut usage = TokenUsage::default();

        for step in 0..MAX_STEPS {
            if turn.is_interrupted() {
                return Ok(());
            }
            let message_id = format!("{}-{step}-message", turn.id);
            let reasoning_id = format!("{}-{step}-reasoning", turn.id);
            let result = loop {
                if turn.is_interrupted() {
                    return Ok(());
                }
                let (id, model, url, key) = &routes[route_index];
                let body = client::build_chat_request(model, &self.history, &tools);
                let has_fallback = route_index + 1 < routes.len();
                crate::dlog::kv("deepseek-attempt", &[
                    ("turn", &turn.id), ("backend", id), ("step", &step.to_string()),
                    ("attempt", &(route_index + 1).to_string()),
                ]);
                let result = self.request_completion(turn, &client, url.clone(), key.clone(), body,
                    |stream, text| {
                        // 別 API で再試行できる間は、失敗した応答の断片を会話に流さない。
                        if !has_fallback {
                            let id = if stream == DeltaStream::Reasoning { &reasoning_id } else { &message_id };
                            turn.delta(id, stream, &text);
                        }
                    });
                match result {
                    Ok(Some(completion)) => break completion,
                    Ok(None) => return Ok(()),
                    Err(error) => {
                        let Some(reason) = error.reason().filter(|_| has_fallback) else {
                            return Err(error.into_message());
                        };
                        route_index += 1;
                        let next = routes[route_index].0;
                        crate::dlog::kv("deepseek-fallback", &[
                            ("turn", &turn.id), ("from", id), ("to", next), ("reason", reason),
                            ("attempt", &(route_index + 1).to_string()),
                        ]);
                        self.emit(AgentEvent::GuardianWarning {
                            message: bound(&format!("DeepSeek の接続先を {} から {} に切り替えました（{reason}）",
                                cfg.backend_name(id), cfg.backend_name(next)), ITEM_TEXT_MAX_BYTES),
                        });
                    }
                }
            };
            if turn.is_interrupted() {
                return Ok(());
            }
            let Completion {
                content,
                reasoning,
                calls,
                usage: tokens,
            } = result;
            if !reasoning.is_empty() {
                turn.item(
                    &reasoning_id,
                    ItemKind::Reasoning,
                    ItemPhase::Completed,
                    &reasoning,
                    None,
                    None,
                );
            }
            if !content.is_empty() {
                turn.item(
                    &message_id,
                    ItemKind::AgentMessage,
                    ItemPhase::Completed,
                    &content,
                    None,
                    None,
                );
            }
            if let Some(tokens) = tokens {
                usage.add(&tokens);
                self.emit(AgentEvent::Usage {
                    usage: usage.clone(),
                });
            }
            let mut call_ids = HashSet::new();
            if calls
                .iter()
                .any(|call| call.id.is_empty() || !call_ids.insert(&call.id))
            {
                return Err("DeepSeek のツール呼び出し ID が正しくありません".into());
            }
            let used_tools = !calls.is_empty();
            self.history.push(ChatMessage::Assistant {
                content: (!used_tools || !content.is_empty()).then_some(content),
                reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
                tool_calls: calls.clone(),
            });
            *produced_assistant = true;
            self.pending_steering.clear();
            for (index, call) in calls.into_iter().enumerate() {
                let output = if turn.is_interrupted() {
                    "ツールを中断しました".into()
                } else {
                    self.tool(
                        turn,
                        &format!("{}-{step}-tool-{index}", turn.id),
                        call.clone(),
                        options.permission_mode.as_ref(),
                    )
                };
                self.history.push(ChatMessage::Tool {
                    tool_call_id: call.id,
                    content: output,
                });
            }
            if turn.is_interrupted() {
                return Ok(());
            }
            let steering = {
                let mut control = self.control.lock().unwrap();
                let active = control.active.as_mut().expect("worker owns the turn");
                let messages = std::mem::take(&mut active.steering);
                if !used_tools && messages.is_empty() {
                    active.accepting_steer = false;
                }
                messages
            };
            if !used_tools && steering.is_empty() {
                return Ok(());
            }
            if !steering.is_empty() {
                self.history.push(ChatMessage::User { content: steering.join("\n\n") });
                self.keep_steering(turn, &step.to_string(), steering);
            }
        }
        Err(format!(
            "DeepSeek の応答が {MAX_STEPS} ステップの上限に達しました"
        ))
    }

    fn request_completion(
        &self, turn: &Turn, client: &reqwest::blocking::Client, url: reqwest::Url, key: String,
        body: serde_json::Value, mut delta: impl FnMut(DeltaStream, String),
    ) -> Result<Option<Completion>, client::ChatError> {
        // blocking の受信中も、ワーカーはターンを中断できる。
        let (send, receive) = mpsc::sync_channel(32);
        let client = client.clone();
        let interrupted = Arc::clone(&turn.interrupted);
        thread::Builder::new()
            .name("deepseek-http".into())
            .spawn(move || {
                let result = client::stream_chat_completion(&client, url, &key, body, &interrupted,
                    |stream, text| {
                        let _ = send.send(HttpEvent::Delta(stream, text.into()));
                    });
                let _ = send.send(HttpEvent::Done(result));
            })
            .map_err(|_| client::ChatError::Response("DeepSeek のリクエストを開始できませんでした".into()))?;
        loop {
            if turn.is_interrupted() {
                return Ok(None);
            }
            match receive.recv_timeout(WAKE_INTERVAL) {
                Ok(HttpEvent::Delta(stream, text)) => delta(stream, text),
                Ok(HttpEvent::Done(result)) => return result.map(Some),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(client::ChatError::Response("DeepSeek の応答が途中で終了しました".into()));
                }
            }
        }
    }

    fn tool(
        &mut self,
        turn: &Turn,
        id: &str,
        call: ToolCall,
        override_mode: Option<&PermissionMode>,
    ) -> String {
        let args = &call.function.arguments;
        let result_kind = ItemKind::Other { name: "tool_result".into() };
        let tool = match self.workspace.prepare(&call.function.name, args) {
            Ok(tool) => tool,
            Err(message) => {
                turn.item(id, ItemKind::ToolCall, ItemPhase::Started, &call.function.name, None, None);
                turn.item(
                    id,
                    result_kind,
                    ItemPhase::Completed,
                    &message,
                    None,
                    Some(ItemOutcome::Failed),
                );
                return message;
            }
        };
        let (item, label) = tool.item(args);
        let is_command = matches!(item, ItemKind::CommandIn { .. });
        turn.item(id, item, ItemPhase::Started, &label, None, None);
        let mode = override_mode
            .cloned()
            .unwrap_or_else(|| self.control.lock().unwrap().mode.clone());
        if tool.requires_approval(&mode) {
            let (kind, diff, key) = tool.approval();
            if !key.as_ref().is_some_and(|key| self.accepted.contains(key)) {
                let decision = self.await_approval(
                    turn,
                    ApprovalRequest {
                        id: Uuid::new_v4().to_string(),
                        turn_id: turn.id.clone(),
                        item_id: Some(id.into()),
                        kind,
                        diff,
                        reason: None,
                        detail: None,
                    },
                );
                match decision {
                    ApprovalDecision::Accept => {}
                    ApprovalDecision::AcceptForSession => {
                        if let Some(key) = key {
                            self.accepted.insert(key);
                        }
                    }
                    ApprovalDecision::Decline | ApprovalDecision::Cancel => {
                        let message = if decision == ApprovalDecision::Cancel {
                            turn.interrupted.store(true, Ordering::Release);
                            "ツールを中断しました"
                        } else {
                            "ツールの実行が拒否されました"
                        };
                        turn.item(
                            id,
                            result_kind,
                            ItemPhase::Completed,
                            message,
                            None,
                            Some(ItemOutcome::Rejected),
                        );
                        return message.into();
                    }
                }
            }
        }
        let result = self
            .workspace
            .execute(&tool, &mode, &turn.interrupted, |text| {
                turn.delta(id, DeltaStream::CommandOutput, text);
            });
        let (text, exit_code, failed) = match result {
            Ok(output) => (output.text, output.exit_code, output.failed),
            Err(message) => {
                if is_command {
                    turn.delta(id, DeltaStream::CommandOutput, &message);
                }
                (message, None, true)
            }
        };
        turn.item(
            id,
            result_kind,
            ItemPhase::Completed,
            if is_command { "" } else { &text },
            exit_code,
            failed.then_some(ItemOutcome::Failed),
        );
        text
    }

    fn await_approval(&self, turn: &Turn, request: ApprovalRequest) -> ApprovalDecision {
        let (reply, receive) = mpsc::channel();
        let id = request.id.clone();
        {
            let mut control = self.control.lock().unwrap();
            if turn.is_interrupted() {
                return ApprovalDecision::Cancel;
            }
            control
                .active
                .as_mut()
                .expect("worker owns the turn")
                .approval = Some(PendingApproval {
                id: id.clone(),
                reply,
            });
        }
        self.status(RunStatus::WaitingApproval);
        self.emit(AgentEvent::Approval { request });
        let decision = receive.recv().unwrap_or(ApprovalDecision::Cancel);
        self.emit(AgentEvent::ApprovalResolved {
            approval_id: id,
            decision: Some(decision),
        });
        self.status(RunStatus::Running);
        decision
    }
}

enum HttpEvent {
    Delta(DeltaStream, String),
    Done(Result<Completion, client::ChatError>),
}

#[cfg(test)]
mod tests;
