//! テストとドライラン用の台本アダプタ。時刻待ちはしない。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::{
    bound, location::Location, Adapter, AgentError, AgentEvent, ApprovalDecision, Availability,
    Capabilities, DETAIL_MAX_BYTES, ITEM_TEXT_MAX_BYTES, Live, ProviderId, StartParams,
};

/// `send` の本文が `text` と一致したときに、この順でイベントを出す。
/// `Approval` の直後で `respond` まで止まる。
#[derive(Debug, Clone, PartialEq)]
pub struct FakeRule {
    pub text: String,
    pub events: Vec<AgentEvent>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FakeScript {
    pub capabilities: Capabilities,
    pub native_session_id: String,
    pub model: String,
    /// `Started` のあとに出すイベント。`RateLimits` を置く場所。
    pub after_start: Vec<AgentEvent>,
    pub rules: Vec<FakeRule>,
    /// 名乗るプロバイダー ID。既定は `fake`。試験で実プロバイダーの名前を借りるときに使う。
    pub provider_id: Option<String>,
}

impl FakeScript {
    pub fn new(native_session_id: impl Into<String>) -> Self {
        Self {
            capabilities: Capabilities { images: false, mid_turn_prompt: false, ..Capabilities::all() },
            native_session_id: native_session_id.into(),
            model: "fake-model".into(),
            after_start: Vec::new(),
            rules: Vec::new(),
            provider_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FakeOp {
    Start(Location),
    StartPrompt(String),
    Send(String),
    Steer(String),
    Interrupt,
    Respond {
        approval_id: String,
        decision: ApprovalDecision,
    },
    Stop,
    Goal(String),
    PauseGoal,
    ResumeGoal,
    ClearGoal,
    Compact,
    Revert(String),
    SetName(String),
    SendPrompt(Vec<crate::agent::prompt::PromptPart>),
    AnswerInput {
        approval_id: String,
        answers: std::collections::BTreeMap<String, Vec<String>>,
    },
}

/// 台本どおりにイベントを出すアダプタ。
///
/// `send` は、承認で止まるところまで台本をキューに入れたあとで戻る。
/// `initial_prompt` はここでは送らない。実アダプタが起動時に渡す。
pub struct FakeAdapter {
    script: FakeScript,
    calls: Arc<Mutex<Vec<FakeOp>>>,
}

impl FakeAdapter {
    pub fn new(script: FakeScript) -> Self {
        Self {
            script,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[cfg(test)]
    pub(crate) fn calls(&self) -> Vec<FakeOp> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn record(&self, op: FakeOp) {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(op);
    }
}

impl Adapter for FakeAdapter {
    fn id(&self) -> ProviderId {
        ProviderId(self.script.provider_id.clone().unwrap_or_else(|| "fake".to_string()))
    }

    fn capabilities(&self) -> Capabilities {
        self.script.capabilities
    }

    fn probe(&self) -> Availability {
        Availability::Ready {
            version: "fake".to_string(),
        }
    }

    fn start(
        &self,
        params: StartParams,
        events: Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        let location = params.location.clone();
        let initial_prompt = params.initial_prompt.clone();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let mut script = self.script.clone();
        if let Some(text) = initial_prompt.as_ref() {
            script.after_start.insert(0, AgentEvent::Item { turn_id: "initial".into(), item_id: "initial-user".into(), phase: super::ItemPhase::Completed, kind: super::ItemKind::UserMessage, text: text.clone(), exit_code: None, outcome: None });
        }
        let live_events = events.clone();
        let goal = script.after_start.iter().rev().find_map(|event| match event {
            AgentEvent::GoalUpdated { goal } => Some(Some(goal.clone())),
            AgentEvent::GoalCleared => Some(None),
            _ => None,
        }).flatten();
        let handle = std::thread::spawn(move || worker(script, events, cmd_rx, ready_tx));
        ready_rx.recv().map_err(|_| AgentError::Io {
            message: "fake worker exited before ready".to_string(),
        })?;
        self.record(FakeOp::Start(location));
        if let Some(prompt) = initial_prompt { self.record(FakeOp::StartPrompt(prompt)); }
        Ok(Box::new(FakeLive {
            native_session_id: self.script.native_session_id.clone(),
            caps: self.script.capabilities,
            cmd_tx,
            events: live_events,
            goal: Mutex::new(goal),
            join: Mutex::new(Some(handle)),
            stopped: AtomicBool::new(false),
            calls: Arc::clone(&self.calls),
        }))
    }
}

struct FakeLive {
    native_session_id: String,
    caps: Capabilities,
    cmd_tx: Sender<Cmd>,
    events: Sender<AgentEvent>,
    goal: Mutex<Option<crate::session::ThreadGoal>>,
    join: Mutex<Option<JoinHandle<()>>>,
    stopped: AtomicBool,
    calls: Arc<Mutex<Vec<FakeOp>>>,
}

impl FakeLive {
    fn change_goal_status(&self, status: crate::session::GoalStatus, op: FakeOp) -> Result<(), AgentError> {
        self.running()?;
        if !self.caps.goal_pause {
            return Err(AgentError::Unsupported { op: "change goal status".into() });
        }
        let mut current = self.goal.lock().unwrap_or_else(|e| e.into_inner());
        let goal = current.as_mut().ok_or_else(|| AgentError::Rejected { message: "目標がありません".into() })?;
        goal.status = status;
        self.record(op);
        let _ = self.events.send(AgentEvent::GoalUpdated { goal: goal.clone() });
        Ok(())
    }

    fn record(&self, op: FakeOp) {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(op);
    }

    fn running(&self) -> Result<(), AgentError> {
        if self.stopped.load(Ordering::SeqCst) {
            Err(AgentError::NotRunning)
        } else {
            Ok(())
        }
    }

    fn dispatch(&self, kind: CmdKind) -> Result<(), AgentError> {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.cmd_tx
            .send(Cmd { kind, ack: ack_tx })
            .map_err(|_| AgentError::NotRunning)?;
        ack_rx.recv().map_err(|_| AgentError::NotRunning)?;
        Ok(())
    }
}

impl Live for FakeLive {
    fn native_session_id(&self) -> Option<String> {
        Some(self.native_session_id.clone())
    }

    fn send(&self, text: &str) -> Result<(), AgentError> {
        self.running()?;
        self.record(FakeOp::Send(text.to_string()));
        self.dispatch(CmdKind::Send { text: text.into(), send_id: None })
    }

    fn send_prompt(&self, parts: &[crate::agent::prompt::PromptPart]) -> Result<(), AgentError> {
        self.send_prompt_with_options(parts, &super::TurnOptions::default())
    }

    fn send_prompt_with_options(&self, parts: &[super::PromptPart], options: &super::TurnOptions) -> Result<(), AgentError> {
        if options.model.is_some() || options.effort.is_some() || options.permission_mode.is_some() {
            return Err(AgentError::Unsupported { op: "turn options".into() });
        }
        self.running()?;
        self.record(FakeOp::SendPrompt(parts.to_vec()));
        let text = parts
            .iter()
            .filter_map(|part| match part {
                crate::agent::prompt::PromptPart::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        if text.is_empty() {
            return Ok(());
        }
        self.dispatch(CmdKind::Send { text, send_id: options.send_id.clone() })
    }

    fn set_goal(&self, objective: &str) -> Result<(), AgentError> {
        self.running()?;
        let objective = objective.trim();
        if objective.is_empty() {
            return Err(AgentError::Rejected {
                message: "目標を入力してください".into(),
            });
        }
        let goal = crate::session::ThreadGoal::active(objective.to_string());
        let mut current = self.goal.lock().unwrap_or_else(|e| e.into_inner());
        self.record(FakeOp::Goal(objective.to_string()));
        *current = Some(goal.clone());
        let _ = self.events.send(AgentEvent::GoalUpdated { goal });
        Ok(())
    }

    fn pause_goal(&self) -> Result<(), AgentError> {
        self.change_goal_status(crate::session::GoalStatus::Paused, FakeOp::PauseGoal)
    }

    fn resume_goal(&self) -> Result<(), AgentError> {
        self.change_goal_status(crate::session::GoalStatus::Active, FakeOp::ResumeGoal)
    }

    fn clear_goal(&self) -> Result<(), AgentError> {
        self.running()?;
        if !self.caps.goal_pause {
            return Err(AgentError::Unsupported { op: "clear goal".into() });
        }
        let mut current = self.goal.lock().unwrap_or_else(|e| e.into_inner());
        self.record(FakeOp::ClearGoal);
        *current = None;
        let _ = self.events.send(AgentEvent::GoalCleared);
        Ok(())
    }

    fn compact(&self) -> Result<(), AgentError> {
        self.running()?;
        self.record(FakeOp::Compact);
        self.dispatch(CmdKind::Compact)
    }

    fn revert(&self, before_turn_id: &str) -> Result<(), AgentError> {
        self.running()?;
        if !self.caps.rollback {
            return Err(AgentError::Unsupported { op: "revert".into() });
        }
        self.record(FakeOp::Revert(before_turn_id.to_string()));
        Ok(())
    }

    fn set_name(&self, name: &str) -> Result<(), AgentError> {
        self.running()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(AgentError::Rejected {
                message: "タイトルを入力してください".into(),
            });
        }
        self.record(FakeOp::SetName(name.to_string()));
        Ok(())
    }

    fn answer_input(
        &self,
        approval_id: &str,
        answers: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<(), AgentError> {
        self.running()?;
        self.record(FakeOp::AnswerInput {
            approval_id: approval_id.to_string(),
            answers: answers.clone(),
        });
        Ok(())
    }

    fn steer(&self, text: &str) -> Result<(), AgentError> {
        if !self.caps.steer {
            return Err(AgentError::Unsupported {
                op: "steer".to_string(),
            });
        }
        self.running()?;
        self.record(FakeOp::Steer(text.to_string()));
        self.dispatch(CmdKind::Steer(text.to_string()))
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        if !self.caps.interrupt {
            return Err(AgentError::Unsupported {
                op: "interrupt".to_string(),
            });
        }
        self.running()?;
        self.record(FakeOp::Interrupt);
        self.dispatch(CmdKind::Interrupt)
    }

    fn respond(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), AgentError> {
        if !self.caps.approvals {
            return Err(AgentError::Unsupported {
                op: "approve".to_string(),
            });
        }
        self.running()?;
        self.record(FakeOp::Respond {
            approval_id: approval_id.to_string(),
            decision,
        });
        self.dispatch(CmdKind::Respond {
            approval_id: approval_id.to_string(),
        })
    }

    fn stop(&self) -> Result<(), AgentError> {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.record(FakeOp::Stop);
        let dispatched = self.dispatch(CmdKind::Stop);
        if let Some(handle) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        dispatched
    }
}

impl Drop for FakeLive {
    fn drop(&mut self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            let _ = self.dispatch(CmdKind::Stop);
        }
        if let Some(handle) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

enum CmdKind {
    Send { text: String, send_id: Option<String> },
    Compact,
    Steer(String),
    Interrupt,
    Respond { approval_id: String },
    Stop,
}

struct Cmd {
    kind: CmdKind,
    ack: Sender<()>,
}

struct Ack(Option<Sender<()>>);

impl Drop for Ack {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

fn worker(script: FakeScript, events: Sender<AgentEvent>, cmds: Receiver<Cmd>, ready: Sender<()>) {
    let mut turn_id: Option<String> = None;
    let mut waiting: Option<(String, Vec<AgentEvent>)> = None;
    let started = AgentEvent::Started {
        native_session_id: script.native_session_id.clone(),
        model: script.model.clone(),
    };
    if events.send(prepare(started)).is_err() {
        let _ = ready.send(());
        return;
    }
    for event in script.after_start {
        if events.send(prepare(event)).is_err() {
            let _ = ready.send(());
            return;
        }
    }
    let _ = ready.send(());

    while let Ok(cmd) = cmds.recv() {
        let _ack = Ack(Some(cmd.ack));
        match cmd.kind {
            CmdKind::Stop => {
                let _ = events.send(AgentEvent::Exited { code: Some(0) });
                break;
            }
            CmdKind::Interrupt => {
                waiting = None;
                let turn_id = turn_id.clone().unwrap_or_else(|| "none".to_string());
                let _ = events.send(AgentEvent::TurnCompleted {
                    turn_id,
                    outcome: super::TurnOutcome::Interrupted,
                });
            }
            CmdKind::Steer(text) => {
                let _ = events.send(AgentEvent::Warning {
                    message: bound(&text, ITEM_TEXT_MAX_BYTES),
                });
            }
            CmdKind::Respond { approval_id } => {
                match waiting.take() {
                    Some((want, rest)) if want == approval_id => {
                        let (now, next) = split_on_approval(rest);
                        emit_all(&events, now, &mut turn_id);
                        waiting = next;
                    }
                    other => waiting = other,
                }
            }
            CmdKind::Compact => {
                if let Some(rule) = script.rules.iter().find(|rule| rule.text == "/compact") {
                    let (now, next) = split_on_approval(rule.events.clone());
                    emit_all(&events, now, &mut turn_id);
                    waiting = next;
                }
            }
            CmdKind::Send { text, send_id } => {
                let item_id = send_id.map_or_else(|| format!("user-{}", text.len()), |id| format!("{}{id}", super::SEND_ITEM_PREFIX));
                let _ = events.send(AgentEvent::Item { turn_id: turn_id.clone().unwrap_or_else(|| "send".into()), item_id, phase: super::ItemPhase::Completed, kind: super::ItemKind::UserMessage, text: text.clone(), exit_code: None, outcome: None });
                if waiting.is_some() {
                    let _ = events.send(AgentEvent::Error {
                        message: "approval pending".to_string(),
                        fatal: false,
                    });
                    continue;
                }
                let Some(rule) = script.rules.iter().find(|rule| rule.text == text) else {
                    let _ = events.send(AgentEvent::Error {
                        message: "no script for send".to_string(),
                        fatal: false,
                    });
                    let _ = events.send(AgentEvent::TurnCompleted {
                        turn_id: turn_id.clone().unwrap_or_else(|| "none".to_string()),
                        outcome: super::TurnOutcome::Failed {
                            message: "no script for send".to_string(),
                        },
                    });
                    continue;
                };
                let (now, next) = split_on_approval(rule.events.clone());
                emit_all(&events, now, &mut turn_id);
                waiting = next;
            }
        }
    }
}

fn emit_all(events: &Sender<AgentEvent>, batch: Vec<AgentEvent>, turn_id: &mut Option<String>) {
    for event in batch {
        if let AgentEvent::TurnStarted { turn_id: id } = &event {
            *turn_id = Some(id.clone());
        }
        if events.send(prepare(event)).is_err() {
            break;
        }
    }
}

fn split_on_approval(
    events: Vec<AgentEvent>,
) -> (Vec<AgentEvent>, Option<(String, Vec<AgentEvent>)>) {
    let mut before = Vec::new();
    let mut rest = events.into_iter();
    while let Some(event) = rest.next() {
        if let AgentEvent::Approval { request } = &event {
            let id = request.id.clone();
            before.push(event);
            return (before, Some((id, rest.collect())));
        }
        before.push(event);
    }
    (before, None)
}

fn prepare(event: AgentEvent) -> AgentEvent {
    match event {
        AgentEvent::Item {
            turn_id,
            item_id,
            phase,
            kind,
            text,
            exit_code,
            outcome,
        } => AgentEvent::Item {
            turn_id,
            item_id,
            phase,
            kind,
            text: bound(&text, ITEM_TEXT_MAX_BYTES),
            exit_code,
            outcome,
        },
        AgentEvent::Delta {
            turn_id,
            item_id,
            stream,
            text,
        } => AgentEvent::Delta {
            turn_id,
            item_id,
            stream,
            text: bound(&text, ITEM_TEXT_MAX_BYTES),
        },
        AgentEvent::Approval { mut request } => {
            if let Some(detail) = request.detail.take() {
                request.detail = Some(bound(&detail, DETAIL_MAX_BYTES));
            }
            AgentEvent::Approval { request }
        }
        AgentEvent::Warning { message } => AgentEvent::Warning {
            message: bound(&message, ITEM_TEXT_MAX_BYTES),
        },
        AgentEvent::Error { message, fatal } => AgentEvent::Error {
            message: bound(&message, ITEM_TEXT_MAX_BYTES),
            fatal,
        },
        AgentEvent::Title { title } => AgentEvent::Title {
            title: bound(&title, ITEM_TEXT_MAX_BYTES),
        },
        other => other,
    }
}
