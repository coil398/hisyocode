//! One `sakana exec` process per turn. The hisyocode thread ID lives across turns.

use std::sync::{
    mpsc::{self, Receiver, Sender},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use super::location::{self, CommandSpec, HostOs, LaunchSpec, Location};
use super::proc::{ChildProc, ProcLine};
use super::{
    bound, Adapter, AgentError, AgentEvent, ApprovalDecision, Availability, Capabilities, ItemKind,
    ItemOutcome, ItemPhase, Live, PromptPart, ProviderId, RunStatus, StartParams, TurnOptions,
    TurnOutcome, ITEM_TEXT_MAX_BYTES, SEND_ITEM_PREFIX,
};
use crate::providers::provider_login::{self, ProviderLogin};
use crate::session::{PermissionMode, TokenUsage};

const PROVIDER: &str = "sakana";
const LABEL: &str = "Sakana Code";

pub struct SakanaAdapter;

impl Adapter for SakanaAdapter {
    fn id(&self) -> ProviderId {
        ProviderId(PROVIDER.into())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            interrupt: true,
            ..Capabilities::none()
        }
    }

    fn probe(&self) -> Availability {
        if let Ok(Some(program)) = program_at(&Location::Native) {
            let probe = crate::providers::provider_probe::probe(PROVIDER, &program);
            Availability::Ready {
                version: probe.version.unwrap_or_else(|| PROVIDER.into()),
            }
        } else if let Some(found) = location::find_program_in_wsl(PROVIDER) {
            Availability::Ready {
                version: found.availability_version(),
            }
        } else {
            Availability::Missing
        }
    }

    fn start(
        &self,
        params: StartParams,
        events: Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        let program = start_program(&params.location, program_at(&params.location))?;
        start_session(params, program, events)
    }
}

fn start_program(
    location: &Location,
    resolved: Result<Option<String>, location::LocationError>,
) -> Result<String, AgentError> {
    match (location, resolved) {
        (_, Ok(Some(program))) => Ok(program),
        // Never block an explicit WSL launch on a background probe timeout or failure cache.
        (
            Location::Wsl { .. },
            Err(location::LocationError::Timeout | location::LocationError::Spawn(_)),
        ) => Ok(PROVIDER.into()),
        (_, Ok(None)) => Err(AgentError::NotFound { what: LABEL.into() }),
        (_, Err(error)) => Err(AgentError::Io {
            message: error.to_string(),
        }),
    }
}

pub(crate) fn program_at(location: &Location) -> Result<Option<String>, location::LocationError> {
    match location {
        Location::Native => Ok(provider_login::program_path(
            &provider_login::login_cmd(ProviderLogin::Sakana).program,
        )
        .map(|path| path.to_string_lossy().into_owned())),
        Location::Wsl { distro } => location::wsl_program_path(distro, PROVIDER),
    }
}

fn start_session(
    mut params: StartParams,
    program: String,
    events: Sender<AgentEvent>,
) -> Result<Box<dyn Live>, AgentError> {
    let id = Uuid::new_v4().to_string();
    let (send, commands) = mpsc::channel();
    let control = Arc::new(Mutex::new(Control {
        stopped: false,
        turns: usize::from(params.initial_prompt.is_some()),
        mode: params.permission_mode.clone(),
        active: None,
    }));
    if let Some(text) = params.initial_prompt.take() {
        let _ = send.send(Command::Turn(text, TurnOptions::default()));
    }
    let model = params
        .model
        .as_deref()
        .filter(|model| !model.is_empty())
        .unwrap_or(LABEL)
        .to_owned();
    let worker = Worker {
        program,
        control: Arc::clone(&control),
        params,
        events,
    };
    let native_session_id = id.clone();
    // プロセスは送信のたびに起動するので、呼び出し元のキーを持ち回る。
    let caller = crate::mcp_selection::mcp_caller();
    let thread = thread::Builder::new()
        .name("sakana-session".into())
        .spawn(move || {
            let _ = worker.events.send(AgentEvent::Started {
                native_session_id,
                model,
            });
            match caller {
                Some(key) => crate::mcp_selection::with_mcp_caller(&key, || worker.run(commands)),
                None => worker.run(commands),
            }
        })
        .map_err(|error| AgentError::Io {
            message: error.to_string(),
        })?;
    Ok(Box::new(SakanaLive {
        id,
        send,
        control,
        thread: Mutex::new(Some(thread)),
    }))
}

enum Command {
    Turn(String, TurnOptions),
    Stop,
}

struct Control {
    stopped: bool,
    turns: usize,
    mode: PermissionMode,
    active: Option<ActiveTurn>,
}

#[derive(Default)]
struct ActiveTurn {
    interrupted: bool,
    proc: Option<Arc<ChildProc>>,
}

impl ActiveTurn {
    fn interrupt(&mut self) -> Option<Arc<ChildProc>> {
        self.interrupted = true;
        self.proc.clone()
    }
}

struct SakanaLive {
    id: String,
    send: Sender<Command>,
    control: Arc<Mutex<Control>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl SakanaLive {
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

impl Live for SakanaLive {
    fn has_active_work(&self) -> bool {
        let control = self.control.lock().unwrap();
        !control.stopped && control.turns != 0
    }

    fn process_ids(&self) -> Option<(u32, Option<u32>)> {
        let control = self.control.lock().unwrap();
        Some(control.active.as_ref()?.proc.as_ref()?.process_ids())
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

    fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
        self.control.lock().unwrap().mode = mode.clone();
        Ok(())
    }

    fn steer(&self, _: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "steer".into() })
    }

    fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            op: "approval".into(),
        })
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        let proc = self
            .control
            .lock()
            .unwrap()
            .active
            .as_mut()
            .and_then(ActiveTurn::interrupt);
        if let Some(proc) = proc {
            proc.stop(Duration::ZERO)?;
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), AgentError> {
        let proc = {
            let mut control = self.control.lock().unwrap();
            control.stopped = true;
            let _ = self.send.send(Command::Stop);
            control.active.as_mut().and_then(ActiveTurn::interrupt)
        };
        if let Some(proc) = proc {
            proc.stop(Duration::ZERO)?;
        }
        if let Some(thread) = self.thread.lock().unwrap().take() {
            thread.join().map_err(|_| AgentError::Io {
                message: "Sakana Code を停止できませんでした".into(),
            })?;
        }
        Ok(())
    }
}

impl Drop for SakanaLive {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct Worker {
    program: String,
    params: StartParams,
    control: Arc<Mutex<Control>>,
    events: Sender<AgentEvent>,
}

impl Worker {
    fn run(self, commands: Receiver<Command>) {
        while let Ok(Command::Turn(text, options)) = commands.recv() {
            let mode = {
                let mut control = self.control.lock().unwrap();
                if control.stopped {
                    break;
                }
                control.active = Some(ActiveTurn::default());
                options
                    .permission_mode
                    .as_ref()
                    .unwrap_or(&control.mode)
                    .clone()
            };
            let id = Uuid::new_v4().to_string();
            let mut turn = Turn {
                id: &id,
                text: &text,
                send_id: options.send_id.as_deref(),
                events: &self.events,
                started: false,
            };
            let _ = self.events.send(AgentEvent::Status {
                status: RunStatus::Running,
            });
            let started = Instant::now();
            crate::dlog::kv(
                "sakana.turn.started",
                &[("turn_id", &id), ("prompt_bytes", &text.len().to_string())],
            );
            let result = self.run_turn(&mut turn, &options, &mode);
            let active = self.control.lock().unwrap().active.take().unwrap();
            let interrupted = active.interrupted;
            drop(active);
            let outcome = match result {
                _ if interrupted => TurnOutcome::Interrupted,
                Ok(outcome) => outcome,
                Err(error) => TurnOutcome::Failed {
                    message: error.to_string(),
                },
            };
            let status = match &outcome {
                TurnOutcome::Completed => "completed",
                TurnOutcome::Interrupted => "interrupted",
                TurnOutcome::Failed { .. } => "failed",
            };
            crate::dlog::kv(
                "sakana.turn.finished",
                &[
                    ("turn_id", &id),
                    ("status", status),
                    ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ],
            );
            turn.finish(outcome);
            self.control.lock().unwrap().turns -= 1;
        }
        let _ = self.events.send(AgentEvent::Exited { code: Some(0) });
    }

    fn run_turn(
        &self,
        turn: &mut Turn<'_>,
        options: &TurnOptions,
        mode: &PermissionMode,
    ) -> Result<TurnOutcome, AgentError> {
        let spec = launch(
            &self.program,
            &self.params,
            options,
            mode,
            HostOs::current(),
        )
        .map_err(|error| AgentError::Io {
            message: error.to_string(),
        })?;
        let proc = Arc::new(ChildProc::spawn_with_stdin_eof(&spec)?);
        let interrupted = {
            let mut control = self.control.lock().unwrap();
            let active = control.active.as_mut().unwrap();
            active.proc = Some(Arc::clone(&proc));
            active.interrupted
        };
        if interrupted {
            proc.stop(Duration::ZERO)?;
            return Ok(TurnOutcome::Interrupted);
        }

        let lines = proc.take_lines().unwrap();
        let write = proc.write_prompt_and_close(turn.text);
        let mut outcome = None;
        let mut exit_code = None;
        for line in lines {
            match line {
                ProcLine::Line(line) => {
                    if let Some(terminal) = turn.line(&line) {
                        outcome = Some(terminal);
                    }
                }
                ProcLine::Closed { code } => {
                    exit_code = code;
                    break;
                }
                ProcLine::Oversize { bytes } => crate::dlog::kv(
                    "sakana.line.oversize",
                    &[("turn_id", turn.id), ("bytes", &bytes.to_string())],
                ),
            }
        }
        if let Some(outcome) = outcome {
            return Ok(outcome);
        }
        if exit_code == Some(130) {
            return Ok(TurnOutcome::Interrupted);
        }
        let stderr = proc.finished_stderr_tail();
        let detail = if !stderr.trim().is_empty() {
            bound(stderr.trim(), 1024)
        } else if let Err(error) = write {
            error.to_string()
        } else {
            exit_code.map_or_else(String::new, |code| format!("exit code {code}"))
        };
        let message = if detail.is_empty() {
            "Sakana Code の実行に失敗しました".into()
        } else {
            format!("Sakana Code の実行に失敗しました ({detail})")
        };
        Ok(TurnOutcome::Failed { message })
    }
}

fn launch(
    program: &str,
    params: &StartParams,
    options: &TurnOptions,
    mode: &PermissionMode,
    host: HostOs,
) -> Result<LaunchSpec, location::LocationError> {
    let cwd = location::location_cwd(&params.cwd.to_string_lossy(), &params.location, host)?;
    let permission = match mode {
        PermissionMode::AutoEdits => "workspace-write",
        PermissionMode::FullAccess => "full-access",
        PermissionMode::Supervised | PermissionMode::Auto | PermissionMode::AutoReview => {
            "read-only"
        }
    };
    let mut args = vec![
        "exec".into(),
        "-".into(),
        "--json".into(),
        "--cwd".into(),
        cwd.clone(),
        "--permission-mode".into(),
        permission.into(),
    ];
    if let Some(model) = options
        .model
        .as_ref()
        .or(params.model.as_ref())
        .filter(|model| !model.is_empty())
    {
        args.extend(["--model".into(), model.clone()]);
    }
    if let Some(effort @ ("high" | "xhigh")) =
        options.effort.as_deref().or(params.effort.as_deref())
    {
        args.extend(["--effort".into(), effort.into()]);
    }
    let env = location::agent_env(&params.location)?;
    location::build_launch(
        &params.location,
        &CommandSpec {
            program: program.into(),
            args,
            cwd: Some(cwd),
            env,
        },
        host,
    )
}

struct Turn<'a> {
    id: &'a str,
    text: &'a str,
    send_id: Option<&'a str>,
    events: &'a Sender<AgentEvent>,
    started: bool,
}

impl Turn<'_> {
    fn begin(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        let _ = self.events.send(AgentEvent::TurnStarted {
            turn_id: self.id.into(),
        });
        let _ = self.events.send(AgentEvent::Item {
            turn_id: self.id.into(),
            item_id: self.send_id.map_or_else(
                || format!("{}-user", self.id),
                |id| format!("{SEND_ITEM_PREFIX}{id}"),
            ),
            phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: bound(super::prompt::side_input(self.text), ITEM_TEXT_MAX_BYTES),
            exit_code: None,
            outcome: None,
        });
    }

    fn line(&mut self, line: &str) -> Option<TurnOutcome> {
        let event: Value = serde_json::from_str(line).ok()?;
        match event["type"].as_str()? {
            "turn.started" => self.begin(),
            "item.started" | "item.completed" => self.item(&event),
            "turn.completed" => {
                self.begin();
                let usage = &event["usage"];
                let _ = self.events.send(AgentEvent::Usage {
                    usage: TokenUsage {
                        input: usage["input_tokens"].as_u64().unwrap_or_default(),
                        cached_input: usage["cached_input_tokens"].as_u64().unwrap_or_default(),
                        output: usage["output_tokens"].as_u64().unwrap_or_default(),
                        ..Default::default()
                    },
                });
                return Some(TurnOutcome::Completed);
            }
            "turn.failed" => {
                let message = event["error"]["message"]
                    .as_str()
                    .unwrap_or("Sakana Code の実行に失敗しました");
                return Some(if message == "interrupted" {
                    TurnOutcome::Interrupted
                } else {
                    TurnOutcome::Failed {
                        message: bound(message, ITEM_TEXT_MAX_BYTES),
                    }
                });
            }
            // The CLI's thread.started belongs to this invocation only.
            _ => {}
        }
        None
    }

    fn item(&mut self, event: &Value) {
        let item = &event["item"];
        let Some(id) = item["id"].as_str() else {
            return;
        };
        let phase = if event["type"] == "item.started" {
            ItemPhase::Started
        } else {
            ItemPhase::Completed
        };
        let (kind, text) = match item["type"].as_str() {
            Some("agent_message") if phase == ItemPhase::Completed => {
                (ItemKind::AgentMessage, item["text"].as_str())
            }
            Some("command_execution") => (ItemKind::Command, item["command"].as_str()),
            Some("web_search") if phase == ItemPhase::Completed => {
                (ItemKind::Command, item["query"].as_str())
            }
            _ => return,
        };
        let Some(text) = text else { return };
        self.begin();
        let item_id = format!("{}/{id}", self.id);
        let exit_code = item["exit_code"]
            .as_i64()
            .and_then(|code| i32::try_from(code).ok());
        let outcome = (item["status"] == "failed" || exit_code.is_some_and(|code| code != 0))
            .then_some(ItemOutcome::Failed);
        let _ = self.events.send(AgentEvent::Item {
            turn_id: self.id.into(),
            item_id: item_id.clone(),
            phase,
            kind,
            text: bound(text, ITEM_TEXT_MAX_BYTES),
            exit_code,
            outcome,
        });
        if let Some(output) = item["aggregated_output"]
            .as_str()
            .filter(|text| phase == ItemPhase::Completed && !text.is_empty())
        {
            let _ = self.events.send(AgentEvent::Item {
                turn_id: self.id.into(),
                item_id,
                phase,
                kind: ItemKind::Other {
                    name: "tool_result".into(),
                },
                text: bound(output, ITEM_TEXT_MAX_BYTES),
                exit_code,
                outcome,
            });
        }
    }

    fn finish(&mut self, outcome: TurnOutcome) {
        self.begin();
        let _ = self.events.send(AgentEvent::TurnCompleted {
            turn_id: self.id.into(),
            outcome,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREAD_STARTED: &str = r#"{"type":"thread.started","thread_id":"upstream","transcript":"history.jsonl","events":null}"#;
    const TURN_STARTED: &str = r#"{"type":"turn.started"}"#;
    const COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":20,"cached_input_tokens":5,"output_tokens":7,"reasoning_output_tokens":0,"context_tokens":27}}"#;

    fn params(cwd: &std::path::Path) -> StartParams {
        StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: cwd.into(),
            additional_folders: Vec::new(),
            model: Some("chosen".into()),
            permission_mode: PermissionMode::AutoEdits,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: Some("xhigh".into()),
            service_tier: None,
            location: Location::Native,
        }
    }

    #[test]
    fn maps_json_lines_to_items_usage_and_one_completed_turn() {
        let (events, rx) = mpsc::channel();
        let mut turn = Turn {
            id: "turn",
            text: "prompt",
            send_id: Some("send"),
            events: &events,
            started: false,
        };
        for line in [
            THREAD_STARTED,
            TURN_STARTED,
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"shell(ls)","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"shell(ls)","aggregated_output":"missing","exit_code":1,"status":"failed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Reply"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_3","type":"web_search","query":"Rust","action":null,"status":"completed"}}"#,
            r#"{"type":"turn.retrying","attempt":1,"max_attempts":2,"message":"Temporary error"}"#,
        ] {
            assert_eq!(turn.line(line), None);
        }
        let outcome = turn.line(COMPLETED).unwrap();
        turn.finish(outcome);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.len(), 9);
        assert!(matches!(&events[0], AgentEvent::TurnStarted { turn_id } if turn_id == "turn"));
        assert!(
            matches!(&events[1], AgentEvent::Item { item_id, kind: ItemKind::UserMessage, text, .. }
            if item_id == &format!("{SEND_ITEM_PREFIX}send") && text == "prompt")
        );
        assert!(
            matches!(&events[2], AgentEvent::Item { item_id, kind: ItemKind::Command, phase: ItemPhase::Started, exit_code: None, .. }
            if item_id == "turn/item_1")
        );
        assert!(
            matches!(&events[3], AgentEvent::Item { item_id, kind: ItemKind::Command, phase: ItemPhase::Completed, exit_code: Some(1), outcome: Some(ItemOutcome::Failed), .. }
            if item_id == "turn/item_1")
        );
        assert!(
            matches!(&events[4], AgentEvent::Item { item_id, kind: ItemKind::Other { name }, text, .. }
            if item_id == "turn/item_1" && name == "tool_result" && text == "missing")
        );
        assert!(
            matches!(&events[5], AgentEvent::Item { kind: ItemKind::AgentMessage, phase: ItemPhase::Completed, text, .. } if text == "Reply")
        );
        assert!(
            matches!(&events[6], AgentEvent::Item { kind: ItemKind::Command, phase: ItemPhase::Completed, text, .. } if text == "Rust")
        );
        assert!(
            matches!(&events[7], AgentEvent::Usage { usage } if usage.input == 20 && usage.cached_input == 5 && usage.output == 7)
        );
        assert!(matches!(
            &events[8],
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            }
        ));
    }

    #[test]
    fn maps_startup_failure_and_interrupt() {
        for (line, expected) in [
            (
                r#"{"type":"turn.failed","error":{"message":"no API key configured"}}"#,
                TurnOutcome::Failed {
                    message: "no API key configured".into(),
                },
            ),
            (
                r#"{"type":"turn.failed","error":{"message":"interrupted"}}"#,
                TurnOutcome::Interrupted,
            ),
        ] {
            let (events, rx) = mpsc::channel();
            let mut turn = Turn {
                id: "turn",
                text: "prompt",
                send_id: None,
                events: &events,
                started: false,
            };
            let outcome = turn.line(line).unwrap();
            turn.finish(outcome);
            let events: Vec<_> = rx.try_iter().collect();
            assert!(matches!(events.as_slice(), [
                AgentEvent::TurnStarted { .. }, AgentEvent::Item { kind: ItemKind::UserMessage, .. },
                AgentEvent::TurnCompleted { outcome, .. }
            ] if outcome == &expected));
        }
    }

    #[test]
    fn uses_guest_cwd_and_turn_options_in_wsl() {
        let mut params = params(std::path::Path::new("C:/work space"));
        params.location = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let options = TurnOptions {
            model: Some("next model".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        let spec = launch(
            PROVIDER,
            &params,
            &options,
            &PermissionMode::FullAccess,
            HostOs::Windows,
        )
        .unwrap();
        assert_eq!(spec.program, "wsl.exe");
        assert_eq!(
            &spec.args[..4],
            ["-d", "Ubuntu", "--cd", "/mnt/c/work space"]
        );
        assert_eq!(
            &spec.args[spec.args.len() - 12..],
            [
                "sakana",
                "exec",
                "-",
                "--json",
                "--cwd",
                "/mnt/c/work space",
                "--permission-mode",
                "full-access",
                "--model",
                "next model",
                "--effort",
                "high",
            ]
        );
    }

    #[test]
    fn start_program_falls_back_on_wsl_probe_timeout_or_failure() {
        let wsl = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        assert_eq!(
            start_program(&wsl, Ok(Some("/home/me/.local/bin/sakana".into()))).unwrap(),
            "/home/me/.local/bin/sakana",
        );
        assert_eq!(
            start_program(&wsl, Err(location::LocationError::Timeout)).unwrap(),
            PROVIDER,
        );
        assert_eq!(
            start_program(&wsl, Err(location::LocationError::Spawn("cached".into()))).unwrap(),
            PROVIDER,
        );
        assert!(matches!(
            start_program(&wsl, Ok(None)),
            Err(AgentError::NotFound { .. })
        ));
        assert!(matches!(
            start_program(&wsl, Err(location::LocationError::InvalidDistro)),
            Err(AgentError::Io { .. })
        ));
        assert!(matches!(
            start_program(&Location::Native, Err(location::LocationError::Timeout)),
            Err(AgentError::Io { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn live_sends_stdin_turns_with_one_stable_id_and_interrupts() {
        use std::os::unix::fs::PermissionsExt;

        let cwd = tempfile::tempdir().unwrap();
        let cli = cwd.path().join("sakana");
        std::fs::write(&cli, format!(r#"#!/bin/sh
[ "$1" = exec ] && [ "$2" = - ] && [ "$3" = --json ] && [ "$4" = --cwd ] &&
[ "$5" = "$PWD" ] && [ "$6" = --permission-mode ] && [ "$7" = workspace-write ] &&
[ "$8" = --model ] && [ "$9" = chosen ] && [ "${{10}}" = --effort ] && [ "${{11}}" = xhigh ] || exit 2
cat > prompt
case "$(cat prompt)" in
  'first
second')
    sleep 1.2
    ;;
  fail)
    printf 'fake CLI error\n' >&2
    exit 5
    ;;
esac
printf '{{"type":"thread.started","thread_id":"cli-%s"}}\n' "$$"
printf '%s\n' '{TURN_STARTED}'
if [ "$(cat prompt)" = interrupt ]; then exec sleep 30; fi
printf '%s\n' '{COMPLETED}'
"#)).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Use the adapter's native program override without mutating the test process's PATH.
        let (events, rx) = mpsc::channel();
        let live = start_session(
            params(cwd.path()),
            cli.to_string_lossy().into_owned(),
            events,
        )
        .unwrap();
        let receive = || rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            matches!(receive(), AgentEvent::Started { native_session_id, model }
            if Some(native_session_id.as_str()) == live.native_session_id().as_deref() && model == "chosen")
        );
        let stable_id = live.native_session_id();

        for (prompt, expected) in [
            ("first\nsecond", TurnOutcome::Completed),
            (
                "fail",
                TurnOutcome::Failed {
                    message: "Sakana Code の実行に失敗しました (fake CLI error)".into(),
                },
            ),
            ("interrupt", TurnOutcome::Interrupted),
            ("after interrupt", TurnOutcome::Completed),
        ] {
            live.send(prompt).unwrap();
            loop {
                match receive() {
                    AgentEvent::Started { .. } => panic!("CLI ID must not replace the live ID"),
                    AgentEvent::TurnStarted { .. } if prompt == "interrupt" => {
                        live.interrupt().unwrap()
                    }
                    AgentEvent::TurnCompleted { outcome, .. } => {
                        assert_eq!(outcome, expected);
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(
                std::fs::read_to_string(cwd.path().join("prompt")).unwrap(),
                prompt
            );
            assert_eq!(live.native_session_id(), stable_id);
        }
        live.stop().unwrap();
        assert!(matches!(receive(), AgentEvent::Exited { .. }));
    }
}
