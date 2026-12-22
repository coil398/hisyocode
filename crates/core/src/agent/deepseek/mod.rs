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
use crate::deepseek_config::{self, DeepSeekConfig};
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
mod tests {
    use super::*;
    use crate::agent::{ApprovalKind, ThreadEvent, ThreadId, location::Location};
    use crate::session::{CommandEnd, Session, ToolOperation, TurnItem};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    const TEST_KEY: &str = "test-only-bearer";
    const TIMEOUT: Duration = Duration::from_secs(10);

    struct Reply {
        status: &'static str,
        mime: &'static str,
        body: String,
        release: Option<Receiver<()>>,
    }

    impl Reply {
        fn json(body: Value) -> Self {
            Self {
                status: "200 OK",
                mime: "application/json",
                body: body.to_string(),
                release: None,
            }
        }

        fn text(text: &str) -> Self {
            Self::json(json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}]}))
        }

        fn tools(calls: Vec<Value>) -> Self {
            Self::json(json!({
                "choices":[{"message":{"content":null,"reasoning_content":"plan","tool_calls":calls},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":7,"completion_tokens":2,"prompt_cache_hit_tokens":3}
            }))
        }
    }

    fn call(id: &str, name: &str, args: Value) -> Value {
        json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
    }

    fn server(replies: Vec<Reply>) -> (String, Receiver<Value>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (received, requests) = mpsc::channel();
        let join = thread::spawn(move || {
            for reply in replies {
                let deadline = Instant::now() + TIMEOUT;
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock HTTP accept: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), "POST /v1/chat/completions HTTP/1.1");
                let mut length = None;
                let mut authorized = false;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
                        "authorization" => {
                            authorized = value.trim() == format!("Bearer {TEST_KEY}")
                        }
                        _ => {}
                    }
                }
                assert!(authorized);
                let mut body = vec![0; length.unwrap()];
                reader.read_exact(&mut body).unwrap();
                received
                    .send(serde_json::from_slice(&body).unwrap())
                    .unwrap();
                let body = reply.body;
                // ストリーム中断を試す応答だけ、本文を送り終える前に接続を保持する。
                let length = body.len() + usize::from(reply.release.is_some());
                write!(stream, "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}", reply.status, reply.mime).unwrap();
                if let Some(release) = reply.release {
                    release.recv_timeout(TIMEOUT).unwrap();
                    let _ = stream.write_all(b"\n");
                }
            }
        });
        (format!("http://{address}/v1/"), requests, join)
    }

    fn setup(
        home: &Path,
        base_url: String,
        mode: PermissionMode,
    ) -> (DeepSeekAdapter, StartParams) {
        let mut cfg = DeepSeekConfig::default();
        cfg.backends.get_mut("deepseek").unwrap().api_key = TEST_KEY.into();
        deepseek_config::save(home, &cfg).unwrap();
        let cwd = home.join("workspace");
        fs::create_dir(&cwd).unwrap();
        let params = StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd,
            additional_folders: Vec::new(),
            model: None,
            permission_mode: mode,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            service_tier: None,
            location: Location::Native,
        };
        (
            DeepSeekAdapter::with_endpoint(home.into(), base_url),
            params,
        )
    }

    fn start(
        adapter: &DeepSeekAdapter,
        params: StartParams,
    ) -> (Box<dyn Live>, Receiver<AgentEvent>) {
        let expected_model = params.model.clone().unwrap_or_else(|| "deepseek-chat".into());
        let (send, events) = mpsc::channel();
        let live = adapter.start(params, send).unwrap();
        assert!(
            matches!(events.recv_timeout(TIMEOUT).unwrap(), AgentEvent::Started { model, .. } if model == expected_model)
        );
        assert!(matches!(
            events.recv_timeout(TIMEOUT).unwrap(),
            AgentEvent::Status {
                status: RunStatus::Idle
            }
        ));
        (live, events)
    }

    fn through(
        events: &Receiver<AgentEvent>,
        done: impl Fn(&AgentEvent) -> bool,
    ) -> Vec<AgentEvent> {
        let deadline = Instant::now() + TIMEOUT;
        let mut seen = Vec::new();
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!("DeepSeek event timed out: {error}; received {seen:?}")
                });
            let complete = done(&event);
            seen.push(event);
            if complete {
                return seen;
            }
        }
    }

    fn turn_events(events: &Receiver<AgentEvent>) -> Vec<AgentEvent> {
        through(events, |event| {
            matches!(
                event,
                AgentEvent::Status {
                    status: RunStatus::Idle
                }
            )
        })
    }

    fn assert_completed(events: &[AgentEvent]) {
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed,
                    ..
                }
            )),
            "{events:?}"
        );
    }

    fn replay(events: &[AgentEvent]) -> Session {
        let thread_id = ThreadId("deepseek/replay-test".into());
        let events: Vec<_> = events
            .iter()
            .enumerate()
            .map(|(index, event)| ThreadEvent {
                thread_id: thread_id.clone(),
                seq: index as u64 + 1,
                at_ms: index as u64 + 1,
                event: event.clone(),
            })
            .collect();
        crate::event_replay::session_from_events(&thread_id.0, None, &events)
    }

    #[test]
    fn routes_in_price_order_and_replays_fallback_not_failed_stream_text() {
        use crate::deepseek_config::{ApiPrice, DeepSeekBackendConfig};

        let home = tempfile::tempdir().unwrap();
        let (first, first_requests, first_http) = server(vec![Reply {
            status: "429 Too Many Requests",
            ..Reply::json(json!({"error":{"message":"slow down"}}))
        }]);
        let (second, second_requests, second_http) = server(vec![Reply {
            status: "200 OK",
            mime: "text/event-stream",
            body: format!("data: {}\n\ndata: {}\n\n",
                json!({"choices":[{"delta":{"content":"partial"}}]}),
                json!({"error":{"code":"insufficient_quota"}}),
            ),
            release: None,
        }]);
        let unavailable = TcpListener::bind("127.0.0.1:0").unwrap();
        let offline_url = format!("http://{}/v1", unavailable.local_addr().unwrap());
        drop(unavailable);
        let (last, last_requests, last_http) = server(vec![
            Reply {
                status: "429 Too Many Requests",
                ..Reply::json(json!({"error":{"message":"single endpoint limit"}}))
            },
            Reply::text("finished"),
        ]);
        let (_, params) = setup(home.path(), last.clone(), PermissionMode::Supervised);
        let mut cfg = deepseek_config::load(home.path()).unwrap();
        cfg.backends.get_mut("deepseek").unwrap().base_url = last;
        for (name, url, price) in [("First", first, 1.0), ("Second", second, 2.0), ("Offline", offline_url, 3.0)] {
            cfg.backends.insert(name.into(), DeepSeekBackendConfig {
                name: name.into(),
                base_url: url,
                api_key: TEST_KEY.into(),
                price: Some(ApiPrice { input: price, output: price, cached_input: None }),
                ..Default::default()
            });
        }
        cfg.routing_enabled = false;
        deepseek_config::save(home.path(), &cfg).unwrap();
        let adapter = DeepSeekAdapter { home: home.path().to_owned(), base_url_override: None };
        let (live, events) = start(&adapter, params);
        live.send("single").unwrap();
        let single_events = turn_events(&events);
        assert!(single_events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { .. }, ..
        })));
        assert!(!single_events.iter().any(|event| matches!(event, AgentEvent::GuardianWarning { .. })));
        assert!(matches!(first_requests.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let request = last_requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(request["messages"].as_array().unwrap().last().unwrap()["content"], "single");

        cfg.routing_enabled = true;
        deepseek_config::save(home.path(), &cfg).unwrap();
        live.send("hello").unwrap();
        let events = turn_events(&events);
        assert_completed(&events);
        for requests in [first_requests, second_requests, last_requests] {
            let request = requests.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(request["model"], "deepseek-chat");
            assert_eq!(request["messages"].as_array().unwrap().last().unwrap()["content"], "hello");
        }
        let session = replay(&events);
        let notices: Vec<_> = session.turns.iter().flat_map(|turn| &turn.items)
            .filter_map(|item| if let TurnItem::Notice { text } = item { Some(text.as_str()) } else { None })
            .collect();
        for (actual, expected) in notices.iter().zip(["レート制限", "クォータ切れ", "接続エラー"]) {
            assert!(actual.contains(expected), "{notices:?}");
        }
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert!(!format!("{events:?}").contains("partial"));
        for server in [first_http, second_http, last_http] {
            server.join().unwrap();
        }
    }

    #[test]
    fn fireworks_nexus_routes_by_model_price_falls_back_on_error_and_surfaces_plan_errors() {
        use crate::deepseek_config::{ApiPrice, DeepSeekBackendConfig};
        use std::collections::BTreeMap;
        let home = tempfile::tempdir().unwrap();
        let (nexus, nexus_rx, nexus_http) = server(vec![
            Reply { status: "429 Too Many Requests", ..Reply::json(json!({"error":{"message":"slow down"}})) },
            Reply::text("standard fallback"),
            Reply { status: "403 Forbidden", ..Reply::json(json!({"error":{"message":"Direct model selection requires Enterprise plan"}})) },
            Reply::text("auto response"),
        ]);
        let (middle, middle_rx, middle_http) = server(vec![
            Reply::text("standard fallback"),
            Reply { status: "429 Too Many Requests", ..Reply::json(json!({"error":{"message":"slow down"}})) },
        ]);
        let (_, mut params) = setup(home.path(), nexus.clone(), PermissionMode::Supervised);
        let mut cfg = deepseek_config::load(home.path()).unwrap();
        cfg.backends.get_mut("deepseek").unwrap().api_key.clear();
        cfg.active_backend = "fireworks-nexus".into();
        let ultra = "accounts/fireworks/routers/deepseek-v4p1-flash-1017-ultrafast";
        cfg.backends.insert("fireworks-nexus".into(), DeepSeekBackendConfig {
            base_url: nexus, api_key: TEST_KEY.into(), api_key_env: "FIREWORKS_API_KEY".into(),
            default_model: "deepseek-flash-latest".into(), models: vec!["deepseek-flash-latest".into(), "auto".into(), ultra.into()],
            model_prices: BTreeMap::from([
                ("deepseek-flash-latest".into(), ApiPrice { input: 0.30, output: 1.20, cached_input: Some(0.006) }),
                (ultra.into(), ApiPrice { input: 1.20, output: 4.80, cached_input: None }),
            ]), ..Default::default()
        });
        cfg.backends.insert("middle".into(), DeepSeekBackendConfig {
            base_url: middle, api_key: TEST_KEY.into(), default_model: "deepseek-flash-latest".into(),
            models: vec!["deepseek-flash-latest".into(), ultra.into()],
            price: Some(ApiPrice { input: 0.80, output: 2.20, cached_input: None }), ..Default::default()
        });
        deepseek_config::save(home.path(), &cfg).unwrap();
        let adapter = DeepSeekAdapter { home: home.path().to_owned(), base_url_override: None };
        params.model = Some("deepseek-flash-latest".into());
        let (live, events) = start(&adapter, params.clone());
        live.send("standard").unwrap();
        let events1 = turn_events(&events); assert_completed(&events1);
        assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");
        assert_eq!(middle_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");
        assert!(replay(&events1).turns.last().unwrap().items.iter().any(|item| matches!(item, TurnItem::Notice { text } if text.contains("レート制限"))));

        live.stop().unwrap();
        params.model = Some(ultra.into());
        let (live, events) = start(&adapter, params.clone());
        live.send("ultra").unwrap();
        let events2 = turn_events(&events); assert_completed(&events2);
        assert_eq!(middle_rx.recv_timeout(TIMEOUT).unwrap()["model"], ultra);
        assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], ultra);

        live.stop().unwrap();
        params.model = Some("deepseek-v4.1-flash".into());
        let (live, events) = start(&adapter, params.clone());
        live.send("plan error").unwrap();
        let events3 = turn_events(&events);
        assert!(events3.iter().any(|event| matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. } if message.contains("Direct model selection requires Enterprise plan"))));
        assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");

        live.stop().unwrap();
        params.model = Some("auto".into());
        let (live, events) = start(&adapter, params.clone());
        live.send("auto").unwrap();
        let events4 = turn_events(&events); assert_completed(&events4);
        assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "auto");
        live.stop().unwrap();
        nexus_http.join().unwrap(); middle_http.join().unwrap();
    }

    #[test]
    fn fireworks_nexus_env_only_non_default_lists_and_routes() {
        struct EnvGuard(&'static str);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        const ENV_KEY: &str = "HISYOCODE_TEST_NEXUS_HTTP_KEY";
        std::env::set_var(ENV_KEY, TEST_KEY);
        let _guard = EnvGuard(ENV_KEY);

        let home = tempfile::tempdir().unwrap();
        let (nexus, nexus_rx, nexus_http) = server(vec![Reply::text("env-routed")]);
        let (_, mut params) = setup(home.path(), nexus.clone(), PermissionMode::Supervised);
        let mut cfg = deepseek_config::load(home.path()).unwrap();
        assert_eq!(cfg.active_backend, "deepseek");
        let entry = cfg.backends.get_mut("fireworks-nexus").unwrap();
        entry.base_url = nexus;
        entry.api_key.clear();
        entry.api_key_env = ENV_KEY.into();
        deepseek_config::save(home.path(), &cfg).unwrap();

        let loaded = deepseek_config::load(home.path()).unwrap();
        assert!(loaded.backends["fireworks-nexus"].api_key.is_empty());
        let models: Vec<_> = loaded.catalog_models_in(home.path(), &Location::Native)
            .into_iter().map(|model| model.id).collect();
        for expected in ["deepseek-flash-latest", "auto", "accounts/fireworks/routers/deepseek-v4p1-flash-1017-ultrafast"] {
            assert!(models.iter().any(|id| id == expected), "{models:?}");
        }

        let adapter = DeepSeekAdapter { home: home.path().to_owned(), base_url_override: None };
        params.model = Some("deepseek-flash-latest".into());
        let (live, events) = start(&adapter, params);
        live.send("hello from env").unwrap();
        let events = turn_events(&events);
        assert_completed(&events);
        assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");
        live.stop().unwrap();
        nexus_http.join().unwrap();
    }

    fn approval(events: &Receiver<AgentEvent>) -> ApprovalRequest {
        let mut seen = through(events, |event| {
            matches!(
                event,
                AgentEvent::Approval { .. } | AgentEvent::TurnCompleted { .. }
            )
        });
        assert!(
            matches!(
                seen.iter().rev().nth(1),
                Some(AgentEvent::Status {
                    status: RunStatus::WaitingApproval
                })
            ),
            "{seen:?}"
        );
        let Some(AgentEvent::Approval { request }) = seen.pop() else {
            panic!("approval expected: {seen:?}")
        };
        request
    }

    #[test]
    fn mock_http_tool_loop_replays_results_and_preserves_reasoning_on_next_turn() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![
            Reply::tools(vec![
                call("write", "write_file", json!({"path":"dir/notes.txt","content":"first\nold\n"})),
                call("edit", "edit_file", json!({"path":"dir/notes.txt","old_text":"old","new_text":"new"})),
                call("read", "read_file", json!({"path":"dir/notes.txt","offset":2,"limit":1})),
                call("search", "search_text", json!({"pattern":"NEW","path":"dir","glob":"*.txt","case_insensitive":true})),
                call("shell", "run_shell", json!({"command":"echo shell-result","cwd":"dir"})),
            ]),
            Reply {
                status: "200 OK", mime: "text/event-stream",
                body: concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"checked\",\"content\":\"all \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":3}}\n\n",
                    "data: [DONE]\n\n",
                ).into(),
                release: None,
            },
            Reply::text("next"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let path = params.cwd.join("dir/notes.txt");
        let (live, receive) = start(&adapter, params);
        live.send_prompt_with_options(
            &[PromptPart::Text("task".into())],
            &TurnOptions {
                model: Some("turn-model".into()),
                permission_mode: Some(PermissionMode::FullAccess),
                send_id: Some("send-1".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let first = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(first["model"], "turn-model");
        assert_eq!(first["tools"].as_array().unwrap().len(), 5);
        assert_eq!(first["stream_options"]["include_usage"], true);
        let second = requests.recv_timeout(TIMEOUT).unwrap();
        let history = second["messages"].as_array().unwrap();
        assert_eq!(history[1]["reasoning_content"], "plan");
        for (message, (id, expected)) in history[2..].iter().zip([
            ("write", "書き込みました"),
            ("edit", "更新しました"),
            ("read", "2: new"),
            ("search", "notes.txt:2:new"),
            ("shell", "shell-result"),
        ]) {
            assert_eq!(message["role"], "tool");
            assert_eq!(message["tool_call_id"], id);
            assert!(
                message["content"].as_str().unwrap().contains(expected),
                "{message}"
            );
        }
        assert_eq!(history.len(), 7);
        let events = turn_events(&receive);
        assert_completed(&events);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Approval { .. }))
        );
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Item { item_id, kind: ItemKind::UserMessage, .. } if item_id == "hisyocode-send:send-1")));
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { stream: DeltaStream::Message, text, .. } if text == "all ")));
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { stream: DeltaStream::CommandOutput, text, .. } if text.contains("shell-result"))));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Item {
                kind: ItemKind::Other { name },
                phase: ItemPhase::Completed,
                exit_code: Some(0),
                ..
            } if name == "tool_result"
        )));
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Item { kind: ItemKind::AgentMessage, phase: ItemPhase::Completed, text, .. } if text == "all done")));
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Usage { usage } if usage.input == 20 && usage.cached_input == 3)));
        let session = replay(&events);
        let turn = &session.turns[0];
        let file_path = path.canonicalize().unwrap();
        let mut checked = 0;
        for (slot, item) in turn.items.iter().enumerate() {
            let update = turn.tool_updates.get(&slot);
            let expected_output = match item {
                TurnItem::Command { command, output, exit_code, .. } => {
                    assert_eq!(command, "echo shell-result");
                    assert_eq!(*exit_code, Some(0));
                    assert_eq!(output.as_deref().map(str::trim), Some("shell-result"));
                    None
                }
                TurnItem::FileChange { path, .. } => {
                    assert_eq!(path, &file_path);
                    match update.and_then(|update| update.operation) {
                        Some(ToolOperation::Write) => Some("に書き込みました"),
                        Some(ToolOperation::Edit) => Some("の 1 箇所を更新しました"),
                        operation => panic!("unexpected file operation: {operation:?}"),
                    }
                }
                TurnItem::OtherTool { name } if name == "search_text NEW" => Some("notes.txt:2:new"),
                TurnItem::OtherTool { name } => {
                    assert_eq!(Path::new(name), file_path);
                    Some("2: new")
                }
                _ => continue,
            };
            let update = update.unwrap();
            assert!(update.finished);
            assert_eq!(update.outcome, None);
            match expected_output {
                Some(text) => assert!(update.output.as_deref().unwrap().contains(text)),
                None => assert_eq!(update.output, None),
            }
            checked += 1;
        }
        assert_eq!(checked, 5);
        assert_eq!(fs::read_to_string(path).unwrap(), "first\nnew\n");
        live.send("second turn").unwrap();
        let request = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(request["messages"][1]["reasoning_content"], "plan");
        assert_eq!(request["messages"][7]["reasoning_content"], "checked");
        assert_eq!(request["messages"][8]["content"], "second turn");
        assert_completed(&turn_events(&receive));
        live.stop().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn supervised_decisions_and_session_approval() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![
            Reply::tools(vec![
                call(
                    "once",
                    "write_file",
                    json!({"path":"file", "content":"initial"}),
                ),
                call(
                    "declined",
                    "edit_file",
                    json!({"path":"file", "old_text":"initial", "new_text":"denied"}),
                ),
                call(
                    "always",
                    "edit_file",
                    json!({"path":"file", "old_text":"initial", "new_text":"middle"}),
                ),
                call(
                    "later",
                    "edit_file",
                    json!({"path":"file", "old_text":"middle", "new_text":"final"}),
                ),
                call("read", "read_file", json!({"path":"file"})),
            ]),
            Reply::text("finished"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let path = params.cwd.join("file");
        let (live, events) = start(&adapter, params);
        live.send("task").unwrap();
        for decision in [
            ApprovalDecision::Accept,
            ApprovalDecision::Decline,
            ApprovalDecision::AcceptForSession,
        ] {
            let request = approval(&events);
            assert!(matches!(request.kind, ApprovalKind::FileChange { .. }));
            if decision == ApprovalDecision::AcceptForSession {
                let diff = request.diff.unwrap();
                assert!(diff.contains("-initial") && diff.contains("+middle"));
            }
            live.respond(&request.id, decision).unwrap();
        }
        let seen = turn_events(&events);
        assert_completed(&seen);
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, AgentEvent::Approval { .. }))
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "final");
        requests.recv_timeout(TIMEOUT).unwrap();
        let body = requests.recv_timeout(TIMEOUT).unwrap();
        assert!(
            body["messages"][3]["content"]
                .as_str()
                .unwrap()
                .contains("拒否")
        );
        assert_eq!(body["messages"][6]["content"], "1: final\n");
        server.join().unwrap();
    }

    #[test]
    fn replay_preserves_failed_and_rejected_command_labels() {
        let home = tempfile::tempdir().unwrap();
        let (url, _requests, server) = server(vec![
            Reply::tools(vec![
                call("failed", "run_shell", json!({"command": "exit 7"})),
                call("rejected", "run_shell", json!({"command": "echo denied"})),
            ]),
            Reply::text("done"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let (live, events) = start(&adapter, params);
        live.send("run").unwrap();
        let mut seen = Vec::new();
        for decision in [ApprovalDecision::Accept, ApprovalDecision::Decline] {
            let batch = through(&events, |event| matches!(event, AgentEvent::Approval { .. }));
            let Some(AgentEvent::Approval { request }) = batch.last() else { unreachable!() };
            live.respond(&request.id, decision).unwrap();
            seen.extend(batch);
        }
        seen.extend(turn_events(&events));
        assert_completed(&seen);
        let session = replay(&seen);
        let turn = &session.turns[0];
        let mut commands = turn.items.iter().enumerate().filter(|(_, item)| {
            matches!(item, TurnItem::Command { .. })
        });
        let (failed, item) = commands.next().unwrap();
        assert!(matches!(item, TurnItem::Command { command, exit_code: Some(7), end: CommandEnd::Failed, .. }
            if command == "exit 7"));
        let (rejected, item) = commands.next().unwrap();
        assert!(matches!(item, TurnItem::Command { command, output: Some(output), exit_code: None, end: CommandEnd::Rejected, .. }
            if command == "echo denied" && output == "ツールの実行が拒否されました"));
        assert!(commands.next().is_none());
        for (slot, outcome) in [(failed, ItemOutcome::Failed), (rejected, ItemOutcome::Rejected)] {
            let update = &turn.tool_updates[&slot];
            assert!(update.finished);
            assert_eq!(update.outcome, Some(outcome));
        }
        server.join().unwrap();
    }

    #[test]
    fn session_command_approval_applies_only_to_the_matching_prefix_and_cwd() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![
            Reply::tools(vec![
                call("approve", "run_shell", json!({"command": "git status"})),
                call("reuse", "run_shell", json!({"command": "git status --short"})),
                call("other-cwd", "run_shell", json!({"command": "git status", "cwd":"sub"})),
                call("config", "run_shell", json!({"command": "git -c core.sshCommand=example status"})),
                call("no-prefix", "run_shell", json!({"command": "echo once"})),
                call("no-prefix-again", "run_shell", json!({"command": "echo once"})),
            ]),
            Reply::text("done"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let cwd = params.cwd.canonicalize().unwrap();
        fs::create_dir(cwd.join("sub")).unwrap();
        let (live, events) = start(&adapter, params);
        live.send("run").unwrap();
        for (expected, expected_cwd, decision) in [
            ("git status", cwd.clone(), ApprovalDecision::AcceptForSession),
            ("git status", cwd.join("sub"), ApprovalDecision::Decline),
            ("git -c core.sshCommand=example status", cwd.clone(), ApprovalDecision::Decline),
            ("echo once", cwd.clone(), ApprovalDecision::AcceptForSession),
            ("echo once", cwd, ApprovalDecision::Decline),
        ] {
            let request = approval(&events);
            assert!(matches!(request.kind, ApprovalKind::Command { command, cwd }
                if command == expected && Path::new(&cwd) == expected_cwd));
            live.respond(&request.id, decision).unwrap();
        }
        assert_completed(&turn_events(&events));
        requests.recv_timeout(TIMEOUT).unwrap();
        let history = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(history["messages"][3]["tool_call_id"], "reuse");
        assert_ne!(history["messages"][3]["content"], "ツールの実行が拒否されました");
        server.join().unwrap();
    }

    #[test]
    fn auto_edits_runs_edits_and_auto_requests_shell_approval_only_when_needed() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![
            Reply::tools(vec![
                call(
                    "write",
                    "write_file",
                    json!({"path":"file","content":"hello"}),
                ),
                call("shell", "run_shell", json!({"command":"echo one"})),
            ]),
            Reply::text("one"),
            Reply::tools(vec![
                call("read_only", "run_shell", json!({"command":"pwd"})),
                call(
                    "write_shell",
                    "run_shell",
                    json!({"command":"echo danger > file"}),
                ),
            ]),
            Reply::text("two"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::AutoEdits);
        let path = params.cwd.join("file");
        let (live, events) = start(&adapter, params);
        live.send("first").unwrap();
        let request = approval(&events);
        assert!(
            matches!(request.kind, ApprovalKind::Command { command, .. } if command == "echo one")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
        live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        assert_completed(&turn_events(&events));

        live.set_permission_mode(&PermissionMode::Auto).unwrap();
        live.send("second").unwrap();
        let request = approval(&events);
        assert!(
            matches!(request.kind, ApprovalKind::Command { command, .. } if command == "echo danger > file")
        );
        live.respond(&request.id, ApprovalDecision::Decline)
            .unwrap();
        let seen = turn_events(&events);
        assert!(seen.iter().any(|event| matches!(
            event,
            AgentEvent::Item {
                outcome: Some(ItemOutcome::Rejected),
                ..
            }
        )));
        assert_completed(&seen);
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
        for _ in 0..3 {
            requests.recv_timeout(TIMEOUT).unwrap();
        }
        let body = requests.recv_timeout(TIMEOUT).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 2]["tool_call_id"], "read_only");
        assert!(
            messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("拒否")
        );
        server.join().unwrap();
    }

    #[test]
    fn steering_approval_interrupt_and_resume_keep_valid_history() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![
            Reply::tools(vec![call("read", "read_file", json!({"path":"file"}))]),
            Reply::tools(vec![call(
                "write",
                "write_file",
                json!({"path":"file","content":"changed"}),
            )]),
            Reply::text("resumed"),
        ]);
        let (adapter, mut params) = setup(home.path(), url, PermissionMode::Supervised);
        fs::write(params.cwd.join("file"), "original").unwrap();
        let (live, events) = start(&adapter, params.clone());
        let id = live.native_session_id().unwrap();
        live.send("first turn").unwrap();
        let seen = through(&events, |event| {
            matches!(
                event,
                AgentEvent::Delta {
                    stream: DeltaStream::Reasoning,
                    ..
                }
            )
        });
        assert!(!seen.is_empty());
        // 第一ステップ完了との競合を避け、第二ステップの承認中に steer を投入する。
        let request = approval(&events);
        live.steer("queued during approval").unwrap();
        live.interrupt().unwrap();
        let seen = turn_events(&events);
        assert!(seen.iter().any(|event| matches!(event, AgentEvent::ApprovalResolved { approval_id, decision: Some(ApprovalDecision::Cancel) } if approval_id == &request.id)));
        assert!(seen.iter().any(|event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "queued during approval")));
        assert!(seen.iter().any(|event| matches!(
            event,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Interrupted,
                ..
            }
        )));
        assert_eq!(
            fs::read_to_string(params.cwd.join("file")).unwrap(),
            "original"
        );
        live.stop().unwrap();
        live.stop().unwrap();
        assert!(matches!(
            events.recv_timeout(TIMEOUT).unwrap(),
            AgentEvent::Exited { code: Some(0) }
        ));
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));

        params.resume_native_id = Some(id.clone());
        params.initial_prompt = Some("second turn".into());
        let (live, events) = start(&adapter, params);
        assert_eq!(live.native_session_id().as_deref(), Some(id.as_str()));
        requests.recv_timeout(TIMEOUT).unwrap();
        requests.recv_timeout(TIMEOUT).unwrap();
        let body = requests.recv_timeout(TIMEOUT).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["content"], "first turn");
        assert_eq!(messages[1]["reasoning_content"], "plan");
        assert_eq!(messages[3]["reasoning_content"], "plan");
        assert_eq!(messages[4]["tool_call_id"], "write");
        assert_eq!(messages[5]["content"], "second turn");
        assert_completed(&turn_events(&events));
        server.join().unwrap();
    }

    #[test]
    fn steering_reaches_the_next_step_and_interrupt_unblocks_stalled_sse() {
        let home = tempfile::tempdir().unwrap();
        let (release_first, first_gate) = mpsc::channel();
        let (release_last, last_gate) = mpsc::channel();
        let (url, requests, server) = server(vec![
            Reply {
                status: "200 OK",
                mime: "text/event-stream",
                body: concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n",
                    "data: [DONE]"
                )
                .into(),
                release: Some(first_gate),
            },
            Reply {
                status: "200 OK",
                mime: "text/event-stream",
                body: "data: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\n".into(),
                release: Some(last_gate),
            },
            Reply::text("retried"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let (live, events) = start(&adapter, params);
        live.send("initial").unwrap();
        let first = through(
            &events,
            |event| matches!(event, AgentEvent::Delta { text, .. } if text == "first"),
        );
        assert!(
            first
                .iter()
                .any(|event| matches!(event, AgentEvent::TurnStarted { .. }))
        );
        live.steer("follow-up").unwrap();
        release_first.send(()).unwrap();
        requests.recv_timeout(TIMEOUT).unwrap();
        let second = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(second["messages"][2]["content"], "follow-up");
        through(
            &events,
            |event| matches!(event, AgentEvent::Delta { text, .. } if text == "second"),
        );
        live.interrupt().unwrap();
        let seen = turn_events(&events);
        assert!(seen.iter().any(|event| matches!(
            event,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Interrupted,
                ..
            }
        )));
        release_last.send(()).unwrap();
        live.send("next turn").unwrap();
        let retry = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(retry["messages"], json!([
            {"role":"user","content":"initial"},
            {"role":"assistant","content":"first"},
            {"role":"user","content":"follow-up\n\nnext turn"},
        ]));
        assert_completed(&turn_events(&events));
        server.join().unwrap();
    }

    #[test]
    fn steered_input_survives_http_failure_and_unanswered_user_is_rolled_back() {
        let home = tempfile::tempdir().unwrap();
        let (release, gate) = mpsc::channel();
        let (url, requests, server) = server(vec![
            Reply {
                status: "500 Internal Server Error",
                release: Some(gate),
                ..Reply::json(json!({"error":{"message":"temporary error"}}))
            },
            Reply::text("recovered"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let (live, events) = start(&adapter, params);
        live.send("failed prompt").unwrap();
        requests.recv_timeout(TIMEOUT).unwrap();
        live.steer("first addition").unwrap();
        live.steer("second addition").unwrap();
        release.send(()).unwrap();
        let failed = turn_events(&events);
        let visible: Vec<_> = failed.iter().filter_map(|event| match event {
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(visible, ["failed prompt", "first addition", "second addition"]);
        assert!(failed.iter().any(|event| matches!(
            event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
                if message.contains("HTTP 500") && message.contains("追加指示は次の送信に引き継ぎます")
        )));
        let native_id = live.native_session_id().unwrap();
        let history = fs::read(home.path().join(format!(".hisyocode/deepseek-sessions/{native_id}.json"))).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&history).unwrap(), json!([]));
        live.send("retry").unwrap();
        let retry = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(retry["messages"], json!([
            {"role":"user","content":"first addition\n\nsecond addition\n\nretry"},
        ]));
        assert_completed(&turn_events(&events));
        server.join().unwrap();
    }

    #[test]
    fn interrupt_before_first_completion_rolls_back_only_the_unanswered_input() {
        let home = tempfile::tempdir().unwrap();
        let (release, gate) = mpsc::channel();
        let (url, requests, server) = server(vec![
            Reply {
                status: "200 OK",
                mime: "text/event-stream",
                body: "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".into(),
                release: Some(gate),
            },
            Reply::text("done"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let (live, events) = start(&adapter, params);
        live.send("unanswered").unwrap();
        requests.recv_timeout(TIMEOUT).unwrap();
        through(&events, |event| matches!(event, AgentEvent::Delta { text, .. } if text == "partial"));
        live.steer("keep this").unwrap();
        live.interrupt().unwrap();
        let seen = turn_events(&events);
        assert!(seen.iter().any(|event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })));
        release.send(()).unwrap();
        live.send("next").unwrap();
        let next = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(next["messages"], json!([{"role":"user","content":"keep this\n\nnext"}]));
        assert_completed(&turn_events(&events));
        server.join().unwrap();
    }

    #[test]
    fn abnormal_finish_reasons_fail_the_turn_without_saving_partial_answers() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![
            Reply {
                status: "200 OK",
                mime: "text/event-stream",
                body: concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"length\"}]}\n\n",
                    "data: [DONE]\n\n",
                ).into(),
                release: None,
            },
            Reply::json(json!({"choices":[{"message":{"content":"partial"},"finish_reason":"content_filter"}]})),
            Reply::text("recovered"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let (live, events) = start(&adapter, params);
        for (prompt, error) in [("sse", "出力上限"), ("json", "コンテンツフィルター"), ("retry", "")] {
            live.send(prompt).unwrap();
            let request = requests.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(request["messages"], json!([{"role":"user","content":prompt}]));
            let seen = turn_events(&events);
            if error.is_empty() {
                assert_completed(&seen);
            } else {
                assert!(seen.iter().any(|event| matches!(
                    event,
                    AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
                        if message.contains(error)
                )));
            }
        }
        server.join().unwrap();
    }

    #[test]
    fn next_request_serializes_empty_assistant_content_as_a_string() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![
            Reply::json(json!({"choices":[{"message":{"content":null},"finish_reason":"stop"}]})),
            Reply::text("done"),
        ]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let (live, events) = start(&adapter, params);
        live.send("first").unwrap();
        requests.recv_timeout(TIMEOUT).unwrap();
        assert_completed(&turn_events(&events));
        live.send("next").unwrap();
        let next = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(next["messages"][1], json!({"role":"assistant","content":""}));
        assert_completed(&turn_events(&events));
        server.join().unwrap();
    }

    #[test]
    fn http_errors_redact_the_request_key() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![Reply {
            status: "401 Unauthorized",
            ..Reply::json(json!({"error": {"message": format!("invalid key {TEST_KEY}")}}))
        }]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
        let (live, events) = start(&adapter, params);
        live.send("task").unwrap();
        requests.recv_timeout(TIMEOUT).unwrap();
        let seen = turn_events(&events);
        assert!(seen.iter().any(|event| matches!(
            event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
                if message.contains("HTTP 401") && message.contains("invalid key ***") && !message.contains(TEST_KEY)
        )));
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn interrupt_terminates_running_shell() {
        let home = tempfile::tempdir().unwrap();
        let (url, requests, server) = server(vec![Reply::tools(vec![call(
            "shell",
            "run_shell",
            json!({"command": "echo ready; sleep 30; touch survived"}),
        )])]);
        let (adapter, params) = setup(home.path(), url, PermissionMode::FullAccess);
        let survived = params.cwd.join("survived");
        let (live, events) = start(&adapter, params);
        live.send("task").unwrap();
        through(
            &events,
            |event| matches!(event, AgentEvent::Delta { stream: DeltaStream::CommandOutput, text, .. } if text == "ready\n"),
        );
        live.interrupt().unwrap();
        assert!(turn_events(&events).iter().any(|event| matches!(
            event,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Interrupted,
                ..
            }
        )));
        assert!(!survived.exists());
        requests.recv_timeout(TIMEOUT).unwrap();
        server.join().unwrap();
    }
}
