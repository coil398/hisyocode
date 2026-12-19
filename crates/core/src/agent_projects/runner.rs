//! 仕事のイベントを報告にまとめ、調整役の会話へ届ける。

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use super::tasks::{self, Report, ReportOutcome, Sending, Task, TaskState};
use crate::agent::delegate::{FirstReply, FirstReplyResult};
use crate::agent::{
    AgentError, AgentEvent, DeltaStream, ITEM_TEXT_MAX_BYTES, ItemKind, PromptPart, SessionStatus, TurnOptions,
    SubscriptionId, Supervisor, ThreadEvent, ThreadId, TurnOutcome, WeakSupervisor, bound,
};
use crate::session::{ErrorClass, PermissionMode};
use crate::threads::{self, MetaStore, ThreadKey};
use crate::work_split::UuidString;

enum Signal {
    Wake,
    Stop,
}

pub struct Runner {
    signals: mpsc::Sender<Signal>,
    worker: Option<JoinHandle<()>>,
    supervisor: WeakSupervisor,
    subscription: SubscriptionId,
}

impl Runner {
    pub fn start(
        home: PathBuf,
        supervisor: &Supervisor,
        failed_resume_sends: HashSet<ThreadId>,
    ) -> std::io::Result<Self> {
        let (signals, receiver) = mpsc::channel();
        let weak = supervisor.downgrade();
        let worker = thread::Builder::new()
            .name("agent-projects".into())
            .spawn(move || {
                let lease_path = home.join(".hisyocode/agent-projects-worker.lease");
                let mut lease = None;
                let mut startup = Some(failed_resume_sends);
                let mut uncertain_resumes = HashSet::new();
                while let Ok(Signal::Wake) = receiver.recv() {
                    let Some(supervisor) = weak.upgrade() else {
                        break;
                    };
                    if supervisor.is_closed() {
                        break;
                    }
                    if lease.is_none() {
                        match crate::schedule::try_store_lease(&lease_path) {
                            Ok(Some(file)) => lease = Some(file),
                            Ok(None) => continue,
                            Err(error) => {
                                crate::dlog::err("agent_projects.worker_lease", &error);
                                continue;
                            }
                        }
                    }
                    if let Err(error) = drive_projects(&home, &supervisor, startup.as_ref(), &mut uncertain_resumes) {
                        crate::dlog::err("agent_projects.drive_projects", &error);
                    }
                    startup = None;
                }
            })?;
        let sender = signals.clone();
        let on_gap = signals.clone();
        let resident = supervisor.is_resident();
        let subscription = supervisor.subscribe_with_gap(Arc::new(move |event| {
            if matches!(
                event.event,
                AgentEvent::TurnCompleted { .. } | AgentEvent::Exited { .. }
            ) || (resident && matches!(event.event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })) {
                let _ = sender.send(Signal::Wake);
            }
        }), Arc::new(move |_| { let _ = on_gap.send(Signal::Wake); }));
        let runner = Self {
            signals,
            worker: Some(worker),
            supervisor: supervisor.downgrade(),
            subscription,
        };
        runner.wake();
        Ok(runner)
    }

    pub fn wake(&self) {
        let _ = self.signals.send(Signal::Wake);
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        if let Some(supervisor) = self.supervisor.upgrade() {
            supervisor.unsubscribe(self.subscription);
        }
        let _ = self.signals.send(Signal::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn drive_projects(
    home: &Path,
    supervisor: &Supervisor,
    startup: Option<&HashSet<ThreadId>>,
    uncertain_resumes: &mut HashSet<ThreadId>,
) -> Result<(), String> {
    for project in super::list(home)? {
        if supervisor.is_closed() {
            break;
        }
        let result = collect_reports(home, supervisor, &project.id, startup);
        match result {
            Ok(created) => {
                for (task, seq, outcome) in created {
                    crate::dlog::kv(
                        "agent_projects.report_created",
                        &[
                            ("project", &project.id.to_string()),
                            ("task", &task.to_string()),
                            ("seq", &seq.to_string()),
                            ("outcome", &format!("{outcome:?}")),
                        ],
                    );
                }
                let result = (|| {
                    recover_sending(home, supervisor, &project.id, startup.is_some())?;
                    deliver_reports(home, supervisor, &project.id, uncertain_resumes)
                })();
                if let Err(error) = result {
                    crate::dlog::err(
                        "agent_projects.deliver_reports",
                        &format!("project={} {error}", project.id),
                    );
                }
            }
            Err(error) => crate::dlog::err(
                "agent_projects.collect_project",
                &format!("project={} {error}", project.id),
            ),
        }
    }
    Ok(())
}

fn collect_reports(
    home: &Path,
    supervisor: &Supervisor,
    project: &UuidString,
    startup: Option<&HashSet<ThreadId>>,
) -> Result<Vec<(UuidString, u64, ReportOutcome)>, String> {
    let mut updates = Vec::new();
    for mut task in tasks::load(home, project)?.tasks {
        if supervisor.is_closed() {
            return Ok(Vec::new());
        }
        if task.state != TaskState::Open {
            continue;
        }
        let seen = task.seen;
        let reported_before_start = task.reported_before_start;
        task.reports.clear();
        match collect_task(home, supervisor, &mut task, startup) {
            Ok(()) if task.seen != seen || !task.reports.is_empty() => {
                updates.push((seen, reported_before_start, task));
            }
            Ok(()) => {}
            Err(error) => crate::dlog::err(
                "agent_projects.collect_task",
                &format!("project={project} task={} {error}", task.id),
            ),
        }
    }
    if updates.is_empty() {
        return Ok(Vec::new());
    }
    tasks::edit_if_changed(home, project, |board| {
        let mut created = Vec::new();
        let mut changed = false;
        if supervisor.is_closed() {
            return Ok((created, changed));
        }
        for (seen, reported_before_start, update) in updates {
            let Some(task) = board.tasks.iter_mut().find(|task| task.id == update.id) else {
                continue;
            };
            if task.state != TaskState::Open
                || task.seen != seen
                || task.thread != update.thread
                || task.reported_before_start != reported_before_start
            {
                continue;
            }
            task.seen = update.seen;
            task.reported_before_start = update.reported_before_start;
            created.extend(
                update
                    .reports
                    .iter()
                    .map(|report| (task.id.clone(), report.seq, report.outcome)),
            );
            task.reports.extend(update.reports);
            changed = true;
        }
        Ok((created, changed))
    })
}

fn collect_task(
    home: &Path,
    supervisor: &Supervisor,
    task: &mut Task,
    startup: Option<&HashSet<ThreadId>>,
) -> Result<(), String> {
    let Some(thread) = &task.thread else {
        return Ok(());
    };
    let failed_resume = startup.is_some_and(|failed_sends| failed_sends.contains(thread));
    let status = || supervisor.status_current(thread).map_err(|error| error.to_string());
    let inactive = || status().map(|status| failed_resume || status.is_none_or(|status| status.is_exited()));
    let inactive_at_startup = startup.is_some() && inactive()?;
    let events = events_after(home, supervisor, thread, task.seen)?;
    if startup.is_some()
        && task.seen == 0
        && events.is_empty()
        && !task.reported_before_start
        && task.updated_at < supervisor.created_at_ms().map_err(|error| error.to_string())?
        && status()?.is_none()
    {
        task.reported_before_start = true;
        task.reports.push(Report {
            seq: 0,
            at_ms: task.updated_at,
            outcome: ReportOutcome::Interrupted,
            body: "始める前に止まりました。もう一度始めてください。".into(),
        });
        return Ok(());
    }
    let mut reply = FirstReply::after(task.seen);
    let mut has_turn = false;
    let mut skipped_interruption = false;
    let mut gap = None;
    let last_turn_started = events.iter().rev().find_map(|event| {
        matches!(event.event, AgentEvent::TurnStarted { .. }).then_some(event.seq)
    });
    let mut at_ms = task.updated_at;
    for event in events {
        at_ms = event.at_ms;
        if matches!(event.event, AgentEvent::TurnStarted { .. }) {
            skipped_interruption = false;
        }
        has_turn |= matches!(
            event.event,
            AgentEvent::Item {
                kind: ItemKind::UserMessage | ItemKind::AgentMessage,
                ..
            } | AgentEvent::Delta {
                stream: DeltaStream::UserMessage | DeltaStream::Message,
                ..
            }
        );
        let exited = matches!(event.event, AgentEvent::Exited { .. });
        let interrupted = matches!(
            event.event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }
        );
        let continued = (interrupted || (exited && (has_turn || skipped_interruption)))
            && last_turn_started.is_some_and(|seq| seq > event.seq);
        let exit_body = (exited && has_turn && !continued).then(|| reply.body().to_owned());
        match reply.read([event]) {
            Ok(Some(result)) => {
                if continued {
                    reply = FirstReply::after(reply.cursor);
                    has_turn = false;
                    skipped_interruption = interrupted;
                    continue;
                }
                let interrupted_before_start =
                    interrupted && at_ms < supervisor.created_at_ms().map_err(|error| error.to_string())?;
                if (interrupted_before_start || (exited && has_turn)) && !inactive()? {
                    return Ok(());
                }
                task.seen = reply.cursor;
                if !exited || has_turn {
                    let (outcome, body) = match result {
                        _ if exited && inactive_at_startup => {
                            (ReportOutcome::Interrupted, exit_body.unwrap_or_default())
                        }
                        FirstReplyResult::Completed(body) => (ReportOutcome::Completed, body),
                        FirstReplyResult::Failed(error)
                            if crate::scan::classify_error(&error) == ErrorClass::UsageLimit =>
                        {
                            (ReportOutcome::UsageLimit, error)
                        }
                        FirstReplyResult::Failed(error) => (ReportOutcome::Failed, error),
                        FirstReplyResult::Interrupted => {
                            (ReportOutcome::Interrupted, reply.body().to_owned())
                        }
                        FirstReplyResult::Exited(code) => (
                            ReportOutcome::Failed,
                            exit_body.filter(|body| !body.is_empty()).unwrap_or_else(
                                || match code {
                                    Some(code) => format!("終了コード {code}"),
                                    None => "会話が終了しました。".into(),
                                },
                            ),
                        ),
                    };
                    task.reports.push(Report {
                        seq: task.seen,
                        at_ms,
                        outcome,
                        body,
                    });
                }
                reply = FirstReply::after(task.seen);
                has_turn = false;
            }
            Ok(None) => {}
            Err(seq) => {
                gap = Some(seq);
                break;
            }
        }
    }
    if let Some(seq) = gap {
        crate::dlog::kv(
            "agent_projects.report_gap",
            &[
                ("task", &task.id.to_string()),
                ("thread", thread.as_str()),
                ("after_seq", &reply.cursor.to_string()),
                ("next_seq", &seq.to_string()),
            ],
        );
    } else if inactive_at_startup && has_turn && inactive()? {
        task.seen = reply.cursor;
        task.reports.push(Report {
            seq: task.seen,
            at_ms,
            outcome: ReportOutcome::Interrupted,
            body: reply.body().to_owned(),
        });
    }
    Ok(())
}

fn events_after(
    home: &Path,
    supervisor: &Supervisor,
    thread: &ThreadId,
    after_seq: u64,
) -> Result<Vec<ThreadEvent>, String> {
    let tail = match supervisor.events_since(thread, after_seq) {
        Ok(tail) => {
            let starts_after_cursor = match tail.events.first() {
                Some(event) => event.seq == after_seq.saturating_add(1),
                None => supervisor.last_event_seq(thread).map_err(|error| error.to_string())?
                    .is_some_and(|seq| seq <= after_seq),
            };
            if !tail.truncated && starts_after_cursor {
                return Ok(tail.events);
            }
            tail.events
        }
        Err(AgentError::NotFound { .. }) => Vec::new(),
        Err(error) => return Err(error.to_string()),
    };
    let mut events = crate::events::load_after(home, thread.as_str(), after_seq)?
        .into_iter()
        .map(|event| (event.seq, event))
        .collect::<BTreeMap<_, _>>();
    for event in tail {
        events.entry(event.seq).or_insert(event);
    }
    Ok(events.into_values().collect())
}

fn recover_sending(
    home: &Path,
    supervisor: &Supervisor,
    project: &UuidString,
    startup: bool,
) -> Result<(), String> {
    if supervisor.is_closed() || (!startup && !supervisor.is_resident()) {
        return Ok(());
    }
    let Some(sending) = tasks::load(home, project)?.sending else {
        return Ok(());
    };
    if sending.send_id.is_none() && !startup {
        return Ok(());
    }
    let capped = bound(&sending.text, ITEM_TEXT_MAX_BYTES);
    let delivered = events_after(home, supervisor, &sending.coordinator, sending.after_seq)?
        .into_iter()
        .any(|event| {
            if let Some(send_id) = &sending.send_id {
                return crate::agent::launch::observed_send(&event, send_id, &sending.text);
            }
            matches!(event.event,
                AgentEvent::Item { kind: ItemKind::UserMessage, text, .. }
                    if text == sending.text || text == capped
            )
        });
    if supervisor.is_closed() || (!delivered && sending.send_id.is_some()) {
        return Ok(());
    }
    finish_delivery(home, project, &sending, delivered, None)
}

fn deliver_reports(
    home: &Path,
    supervisor: &Supervisor,
    project: &UuidString,
    uncertain_resumes: &mut HashSet<ThreadId>,
) -> Result<(), String> {
    if supervisor.is_closed() {
        return Ok(());
    }
    let board = tasks::load(home, project)?;
    if board.sending.is_some()
        || !board
            .tasks
            .iter()
            .any(|task| task.state == TaskState::Open && !task.reports.is_empty())
    {
        return Ok(());
    }
    let Some(key) = board.coordinator else {
        return Ok(());
    };
    let Some((provider, id)) = key.0.split_once('/') else {
        return Ok(());
    };
    let thread = ThreadId(id.to_owned());
    let status = supervisor.status_current(&thread).map_err(|error| error.to_string())?;
    if status.is_some_and(|status| !status.is_exited()) {
        uncertain_resumes.remove(&thread);
    } else if uncertain_resumes.contains(&thread) {
        return Ok(());
    }
    if matches!(
        status,
        Some(SessionStatus::Running | SessionStatus::WaitingApproval)
    ) {
        return Ok(());
    }
    let store = MetaStore::load(home)?;
    let start_meta = supervisor.start_meta_current(&thread).map_err(|error| error.to_string())?;
    let native = if status.is_none_or(|status| status.is_exited()) {
        crate::event_replay::native_session_id(home, id)
    } else {
        start_meta.as_ref().and_then(|(_, _, native)| native.clone())
    };
    let native_key = native.map(|native| ThreadKey(format!("{provider}/{native}")));
    let meta = store.threads.get(&key);
    let native_meta = native_key.as_ref().and_then(|key| store.threads.get(key));
    if [meta, native_meta]
        .into_iter()
        .any(|meta| threads::is_deleted(meta) || threads::is_archived(meta))
    {
        return Ok(());
    }

    if status.is_none_or(|status| status.is_exited()) {
        if status.is_none()
            && crate::event_replay::load_meta(home, id).is_none()
            && events_after(home, supervisor, &thread, 0)?.is_empty()
        {
            return Ok(());
        }
        let resumed = crate::event_replay::replay(home, id)
            .map_err(|message| AgentError::Io { message })
            .and_then(|session| {
                let permission = [meta, native_meta]
                    .into_iter()
                    .flatten()
                    .find_map(|meta| meta.permission_mode.clone())
                    .or_else(|| {
                        start_meta.map(|(_, params, _)| params.permission_mode)
                    })
                    .unwrap_or(PermissionMode::Supervised);
                if supervisor.is_closed() {
                    return Ok(());
                }
                supervisor
                    .resume_saved(
                        home,
                        thread.clone(),
                        &session,
                        permission,
                        &Default::default(),
                    )
                    .map(|_| ())
            });
        if let Err(error) = resumed {
            if supervisor.is_closed() {
                return Ok(());
            }
            if matches!(error, AgentError::SupervisorOutcomeUnknown { .. }) {
                uncertain_resumes.insert(thread.clone());
            }
            log_delivery_failure(project, &thread, "resume");
            return tasks::edit_if_changed(home, project, |board| {
                if supervisor.is_closed() || board.coordinator.as_ref() != Some(&key) {
                    return Ok(((), false));
                }
                board.delivery_error = Some(error.to_string());
                Ok(((), true))
            });
        }
    }
    if !coordinator_ready(supervisor, &thread) {
        return Ok(());
    }

    let Some(sending) = stage_delivery(home, supervisor, project, &key, thread)? else {
        return Ok(());
    };
    if !coordinator_ready(supervisor, &sending.coordinator) {
        return finish_delivery(home, project, &sending, false, None);
    }
    let sent = match &sending.send_id {
        Some(send_id) => supervisor.send_prompt_with_options(
            &sending.coordinator, &[PromptPart::Text(sending.text.clone())],
            &TurnOptions { send_id: Some(send_id.clone()), ..Default::default() },
        ),
        None => supervisor.send(&sending.coordinator, &sending.text),
    };
    match sent {
        Ok(()) => finish_delivery(home, project, &sending, true, None),
        Err(AgentError::SupervisorOutcomeUnknown { .. }) => {
            log_delivery_failure(project, &sending.coordinator, "outcome_unknown");
            recover_sending(home, supervisor, project, false)
        }
        Err(error) => {
            if supervisor.is_closed() {
                return finish_delivery(home, project, &sending, false, None);
            }
            let busy = matches!(&error, AgentError::Rejected { message }
                if message == "a prompt is already active");
            log_delivery_failure(
                project,
                &sending.coordinator,
                if busy { "busy" } else { "send" },
            );
            finish_delivery(
                home,
                project,
                &sending,
                false,
                (!busy).then(|| error.to_string()),
            )
        }
    }
}

fn coordinator_ready(supervisor: &Supervisor, thread: &ThreadId) -> bool {
    !supervisor.is_closed()
        && supervisor.status_current(thread).is_ok_and(|status| status == Some(SessionStatus::Idle))
        && supervisor
            .pending_ids_current(thread)
            .is_ok_and(|pending| pending.is_some_and(|pending| pending.is_empty()))
}

fn stage_delivery(
    home: &Path,
    supervisor: &Supervisor,
    project: &UuidString,
    key: &ThreadKey,
    coordinator: ThreadId,
) -> Result<Option<Sending>, String> {
    tasks::edit_if_changed(home, project, |board| {
        if !coordinator_ready(supervisor, &coordinator)
            || board.coordinator.as_ref() != Some(key)
            || board.sending.is_some()
        {
            return Ok((None, false));
        }
        let mut ordered = Vec::new();
        for task in board
            .tasks
            .iter()
            .filter(|task| task.state == TaskState::Open && !task.reports.is_empty())
        {
            let Some(thread) = &task.thread else { continue };
            ordered.extend(task.reports.iter().map(|report| (task, thread, report)));
        }
        if ordered.is_empty() {
            return Ok((None, false));
        }
        ordered.sort_by_key(|(_, _, report)| report.at_ms);
        let mut text = String::from("仕事の報告が届きました。");
        let mut reports = Vec::new();
        for (task, thread, report) in ordered {
            let outcome = match report.outcome {
                ReportOutcome::Completed => "完了しました",
                ReportOutcome::Failed => "失敗しました",
                ReportOutcome::UsageLimit => "利用上限で止まりました",
                ReportOutcome::Interrupted => "途中で止まりました",
            };
            let body = if report.body.trim().is_empty() {
                "（返答の本文はありません）"
            } else {
                &report.body
            };
            let _ = write!(
                text,
                "\n\n## {}\n仕事: {} / スレッド: {} / {outcome}\n\n{}",
                task.title,
                task.id,
                thread.as_str(),
                body
            );
            if report.outcome == ReportOutcome::UsageLimit {
                text.push_str("\n\n続きはアカウントの切り替えかリセットの後に自動で始まります。");
            }
            reports.push((task.id.clone(), report.seq));
        }
        let Some(after_seq) = supervisor.last_event_seq(&coordinator).map_err(|error| error.to_string())? else {
            return Ok((None, false));
        };
        let sending = Sending {
            coordinator,
            after_seq,
            text,
            reports,
            send_id: supervisor.is_resident().then(|| UuidString::new_v4().to_string()),
        };
        board.sending = Some(sending.clone());
        Ok((Some(sending), true))
    })
}

fn finish_delivery(
    home: &Path,
    project: &UuidString,
    sending: &Sending,
    delivered: bool,
    error: Option<String>,
) -> Result<(), String> {
    let changed = tasks::edit_if_changed(home, project, |board| {
        if board.sending.as_ref() != Some(sending) {
            return Ok((false, false));
        }
        if delivered {
            for task in &mut board.tasks {
                task.reports.retain(|report| {
                    !sending
                        .reports
                        .iter()
                        .any(|(id, seq)| *id == task.id && *seq == report.seq)
                });
            }
            board.delivery_error = None;
        } else if let Some(error) = error {
            board.delivery_error = Some(error);
        }
        board.sending = None;
        Ok((true, true))
    })?;
    if changed && delivered {
        crate::dlog::kv(
            "agent_projects.report_delivered",
            &[
                ("project", &project.to_string()),
                ("thread", sending.coordinator.as_str()),
                ("reports", &sending.reports.len().to_string()),
            ],
        );
    }
    Ok(())
}

fn log_delivery_failure(project: &UuidString, thread: &ThreadId, reason: &str) {
    crate::dlog::kv(
        "agent_projects.report_delivery_failed",
        &[
            ("project", &project.to_string()),
            ("thread", thread.as_str()),
            ("reason", reason),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        Adapter, ApprovalDecision, Availability, Capabilities, FakeAdapter, FakeRule, FakeScript,
        ItemPhase, Live, ProviderId, StartParams, location::Location,
    };
    use crate::session::PermissionMode;
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    fn project(home: &Path) -> UuidString {
        super::super::create(home, "報告".into(), String::new(), String::new(), vec![])
            .unwrap()
            .id
    }

    fn request(home: &Path, title: &str, prompt: &str) -> tasks::TaskRequest {
        tasks::TaskRequest {
            title: title.into(),
            prompt: prompt.into(),
            launch: tasks::TaskLaunch {
                provider: ProviderId("fake".into()),
                account: None,
                auto_account: false,
                model: None,
                effort: None,
                permission: PermissionMode::Supervised,
                location: Location::Native,
                folder: home.to_owned(),
                additional_folders: Vec::new(),
                worktree: false,
            },
        }
    }

    fn fake(rules: Vec<FakeRule>) -> Supervisor {
        let mut script = FakeScript::new("native-job");
        script.rules = rules;
        Supervisor::new(vec![Arc::new(FakeAdapter::new(script))])
    }

    fn rule(prompt: &str, body: &str, outcome: Option<TurnOutcome>) -> FakeRule {
        let mut events = vec![
            AgentEvent::TurnStarted {
                turn_id: prompt.into(),
            },
            AgentEvent::Item {
                turn_id: prompt.into(),
                item_id: "answer".into(),
                kind: ItemKind::AgentMessage,
                phase: ItemPhase::Completed,
                text: body.into(),
                exit_code: None,
                outcome: None,
            },
        ];
        if let Some(outcome) = outcome {
            events.push(AgentEvent::TurnCompleted {
                turn_id: prompt.into(),
                outcome,
            });
        }
        FakeRule {
            text: prompt.into(),
            events,
        }
    }

    fn wait_for_board(
        home: &Path,
        project: &UuidString,
        ready: impl Fn(&tasks::Board) -> bool,
    ) -> tasks::Board {
        let deadline = Instant::now() + WAIT;
        loop {
            let board = tasks::load(home, project).unwrap();
            if ready(&board) {
                return board;
            }
            assert!(Instant::now() < deadline, "board did not settle");
            thread::yield_now();
        }
    }

    #[test]
    fn concurrent_jobs_and_multiple_turns_are_recorded_once_across_runner_restart() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = project(home);
        let supervisor = fake(vec![
            rule("/finish", "最初の返答", Some(TurnOutcome::Completed)),
            rule("/next", "次の返答", Some(TurnOutcome::Completed)),
        ]);
        crate::event_replay::persist_supervised(home.to_owned(), &supervisor);
        let start_together = Barrier::new(3);
        let jobs = thread::scope(|scope| {
            let mut jobs = Vec::new();
            for title in ["一件目", "二件目", "三件目"] {
                let (supervisor, project, start_together) =
                    (&supervisor, &project, &start_together);
                jobs.push(scope.spawn(move || {
                    start_together.wait();
                    tasks::start(
                        supervisor,
                        home,
                        project,
                        tasks::StartTask::New(request(home, title, "/finish")),
                    )
                    .unwrap()
                }));
            }
            jobs.into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Vec<_>>()
        });
        let runner = Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap();
        thread::scope(|scope| {
            for task in &jobs {
                let (supervisor, start_together) = (&supervisor, &start_together);
                scope.spawn(move || {
                    start_together.wait();
                    supervisor
                        .send(task.thread.as_ref().unwrap(), "/next")
                        .unwrap();
                });
            }
        });

        let board = wait_for_board(home, &project, |board| {
            board.tasks.len() == 3 && board.tasks.iter().all(|task| task.reports.len() == 2)
        });
        drop(runner);
        let runner = Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap();
        runner.wake();
        drop(runner);

        assert_eq!(tasks::load(home, &project).unwrap(), board);
        for task in board.tasks {
            assert_eq!(task.reports[0].body, "最初の返答");
            assert_eq!(task.reports[1].body, "次の返答");
            assert!(
                task.reports
                    .iter()
                    .all(|report| report.outcome == ReportOutcome::Completed)
            );
            assert_eq!(task.seen, task.reports[1].seq);
        }
    }

    #[test]
    fn claude_weekly_limit_report_says_the_task_will_continue() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = project(home);
        let error = "You've hit your weekly limit · resets Dec 18 at 3pm (Asia/Tokyo)";
        let supervisor = fake(vec![rule(
            "/work",
            "",
            Some(TurnOutcome::Failed { message: error.into() }),
        )]);
        let coordinator = supervisor.start(&ProviderId("fake".into()), params(home)).unwrap();
        let key = ThreadKey::for_runtime("fake", coordinator.as_str());
        tasks::set_coordinator(home, &project, key.clone()).unwrap();
        let task = tasks::start(
            &supervisor, home, &project, tasks::StartTask::New(request(home, "仕事", "/work")),
        ).unwrap();
        let thread = task.thread.as_ref().unwrap();
        wait_for(|| supervisor.events_since(thread, 0).unwrap().events.iter().any(|event| {
            matches!(event.event, AgentEvent::TurnCompleted { .. })
        }));
        wait_for(|| coordinator_ready(&supervisor, &coordinator));

        let reports = collect_reports(home, &supervisor, &project, None).unwrap();
        assert!(matches!(&reports[..], [(_, _, ReportOutcome::UsageLimit)]));
        let sending = stage_delivery(home, &supervisor, &project, &key, coordinator)
            .unwrap().unwrap();
        assert!(sending.text.ends_with(&format!(
            " / 利用上限で止まりました\n\n{error}\n\n続きはアカウントの切り替えかリセットの後に自動で始まります。"
        )), "{}", sending.text);
    }

    #[test]
    fn startup_records_a_torn_turn_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = project(home);
        {
            let supervisor = fake(vec![rule("/partial", "途中の返答", None)]);
            let (signal, events) = mpsc::channel();
            supervisor.subscribe(Arc::new(move |event| {
                let _ = signal.send(event.clone());
            }));
            let task = tasks::start(
                &supervisor,
                home,
                &project,
                tasks::StartTask::New(request(home, "途中の仕事", "/partial")),
            )
            .unwrap();
            loop {
                let event = events.recv_timeout(WAIT).unwrap();
                assert_eq!(Some(&event.thread_id), task.thread.as_ref());
                crate::events::append(home, &event).unwrap();
                if matches!(
                    event.event,
                    AgentEvent::Item {
                        kind: ItemKind::AgentMessage,
                        ..
                    }
                ) {
                    break;
                }
            }
        }
        let supervisor = fake(vec![]);
        let runner = Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap();
        let board = wait_for_board(home, &project, |board| {
            board.tasks.iter().all(|task| task.reports.len() == 1)
        });
        drop(runner);
        drop(Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap());
        assert_eq!(tasks::load(home, &project).unwrap(), board);

        let report = &board.tasks[0].reports[0];
        assert_eq!(report.outcome, ReportOutcome::Interrupted);
        assert_eq!(report.body, "途中の返答");
    }

    #[test]
    fn reports_use_live_events_without_opening_an_unreadable_log() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = project(home);
        let supervisor = fake(vec![rule("/finish", "返答", Some(TurnOutcome::Completed))]);
        let task = tasks::start(
            &supervisor,
            home,
            &project,
            tasks::StartTask::New(request(home, "仕事", "/finish")),
        )
        .unwrap();
        let id = task.thread.unwrap();
        wait_for(|| {
            supervisor
                .events_since(&id, 0)
                .unwrap()
                .events
                .iter()
                .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. }))
        });
        let path = crate::events::log_path(home, id.as_str()).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        let runner = Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap();
        let board = wait_for_board(home, &project, |board| board.tasks[0].reports.len() == 1);
        let report = &board.tasks[0].reports[0];
        assert_eq!(report.body, "返答");
        let last = supervisor.last_event_seq(&id).unwrap().unwrap();
        assert!(
            events_after(home, &supervisor, &id, last)
                .unwrap()
                .is_empty()
        );
        drop(runner);
        assert_eq!(tasks::load(home, &project).unwrap(), board);
    }

    #[test]
    fn shutdown_reports_once_after_restart_with_or_without_resuming() {
        for (resume, failed_send) in [(true, false), (false, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path();
            let project = project(home);
            let original = fake(vec![rule("/partial", "途中の返答", None)]);
            crate::event_replay::persist_supervised(home.to_owned(), &original);
            let coordinator = original
                .start(&ProviderId("fake".into()), params(home))
                .unwrap();
            original.send(&coordinator, "/ready").unwrap();
            tasks::set_coordinator(
                home,
                &project,
                ThreadKey::for_runtime("fake", coordinator.as_str()),
            )
            .unwrap();
            let runner = Runner::start(home.to_owned(), &original, HashSet::new()).unwrap();
            let task = tasks::start(
                &original,
                home,
                &project,
                tasks::StartTask::New(request(home, "仕事", "/partial")),
            )
            .unwrap();
            let id = task.thread.unwrap();
            wait_for(|| {
                original
                    .events_since(&id, 0)
                    .unwrap()
                    .events
                    .iter()
                    .any(|event| {
                        matches!(
                            event.event,
                            AgentEvent::Item {
                                kind: ItemKind::AgentMessage,
                                ..
                            }
                        )
                    })
            });
            original.shutdown();
            drop(runner);
            let closed = tasks::load(home, &project).unwrap();
            assert_eq!(closed.tasks[0].seen, 0);
            assert!(closed.tasks[0].reports.is_empty());
            assert_eq!(closed.sending, None);
            assert_eq!(closed.delivery_error, None);
            assert!(
                crate::events::load_after(home, id.as_str(), 0)
                    .unwrap()
                    .iter()
                    .any(|event| { matches!(event.event, AgentEvent::Exited { .. }) })
            );

            let mut continuation = rule("/continue", "続きの返答", Some(TurnOutcome::Completed));
            continuation.events.insert(
                1,
                AgentEvent::Approval {
                    request: crate::agent::ApprovalRequest {
                        id: "continue".into(),
                        turn_id: "/continue".into(),
                        item_id: None,
                        kind: crate::agent::ApprovalKind::Command {
                            command: "ls".into(),
                            cwd: ".".into(),
                        },
                        detail: None,
                        reason: None,
                        diff: None,
                    },
                },
            );
            let supervisor = fake(vec![continuation]);
            crate::event_replay::persist_supervised(home.to_owned(), &supervisor);
            let coordinator_seq = original.last_event_seq(&coordinator).unwrap().unwrap();
            supervisor
                .resume_owned(
                    &ProviderId("fake".into()),
                    params(home),
                    coordinator.clone(),
                    coordinator_seq,
                )
                .unwrap();
            let seq = original.last_event_seq(&id).unwrap().unwrap();
            let mut failed_sends = HashSet::new();
            if resume {
                supervisor
                    .resume_owned(&ProviderId("fake".into()), params(home), id.clone(), seq)
                    .unwrap();
                if failed_send {
                    failed_sends.insert(id.clone());
                } else {
                    supervisor.send(&id, "/continue").unwrap();
                    wait_for(|| !supervisor.pending_requests(&id).is_empty());
                    drop(Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap());
                    let waiting = tasks::load(home, &project).unwrap();
                    assert_eq!(waiting.tasks[0].seen, 0);
                    assert!(waiting.tasks[0].reports.is_empty());
                }
            }
            let messages = || {
                supervisor
                    .events_since(&coordinator, coordinator_seq)
                    .unwrap()
                    .events
                    .into_iter()
                    .filter_map(|event| match event.event {
                        AgentEvent::Item {
                            kind: ItemKind::UserMessage,
                            text,
                            ..
                        } if text.starts_with("仕事の報告が届きました。") => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let runner = Runner::start(home.to_owned(), &supervisor, failed_sends).unwrap();
            if resume && !failed_send {
                supervisor
                    .approve(&id, "continue", ApprovalDecision::Accept)
                    .unwrap();
            }
            wait_for(|| !messages().is_empty());
            drop(runner);
            drop(Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap());
            let messages = messages();
            assert_eq!(messages.len(), 1);
            let expected = if resume && !failed_send {
                " / 完了しました\n\n続きの返答"
            } else {
                " / 途中で止まりました\n\n途中の返答"
            };
            assert_eq!(messages[0].matches("\n\n## ").count(), 1);
            assert!(messages[0].ends_with(expected), "{}", messages[0]);
            let board = tasks::load(home, &project).unwrap();
            assert_eq!(board.sending, None);
            assert_eq!(board.delivery_error, None);
            assert!(board.tasks[0].reports.is_empty());
        }
    }

    #[test]
    fn grok_shutdown_interruption_waits_for_the_resumed_turn() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let supervisor = fake(vec![rule("/continue", "続きの返答", Some(TurnOutcome::Completed))]);
        let mut task = grok_shutdown_task(home, &supervisor);
        let id = task.thread.clone().unwrap();
        supervisor.resume_owned(&ProviderId("fake".into()), params(home), id.clone(), 5).unwrap();

        let failed_sends = HashSet::new();
        for startup in [Some(&failed_sends), None] {
            collect_task(home, &supervisor, &mut task, startup).unwrap();
            assert_eq!(task.seen, 0);
            assert!(task.reports.is_empty());
        }

        supervisor.send(&id, "/continue").unwrap();
        wait_for(|| supervisor.events_since(&id, 5).unwrap().events.iter().any(|event| {
            matches!(event.event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. })
        }));
        collect_task(home, &supervisor, &mut task, None).unwrap();
        collect_task(home, &supervisor, &mut task, None).unwrap();
        assert!(matches!(&task.reports[..], [Report { outcome: ReportOutcome::Completed, body, .. }]
            if body == "続きの返答"), "{:?}", task.reports);
    }

    #[test]
    fn grok_shutdown_without_a_continuation_reports_one_interruption() {
        for failed_send in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path();
            let supervisor = fake(vec![]);
            let mut task = grok_shutdown_task(home, &supervisor);
            let mut failed_sends = HashSet::new();
            if failed_send {
                let id = task.thread.clone().unwrap();
                supervisor.resume_owned(&ProviderId("fake".into()), params(home), id.clone(), 5).unwrap();
                failed_sends.insert(id);
            }
            collect_task(home, &supervisor, &mut task, Some(&failed_sends)).unwrap();
            collect_task(home, &supervisor, &mut task, None).unwrap();
            assert_eq!(task.seen, 5);
            assert!(matches!(&task.reports[..], [Report { outcome: ReportOutcome::Interrupted, body, .. }]
                if body == "途中の返答"), "{:?}", task.reports);
        }
    }

    #[test]
    fn grok_user_interruption_in_the_current_run_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = project(home);
        let mut cancelled = rule("/cancel", "途中の返答", Some(TurnOutcome::Interrupted));
        cancelled.events.push(AgentEvent::Status { status: crate::agent::RunStatus::Idle });
        let supervisor = fake(vec![cancelled]);
        let mut task = tasks::start(
            &supervisor, home, &project, tasks::StartTask::New(request(home, "仕事", "/cancel")),
        ).unwrap();
        wait_for(|| supervisor.events_since(task.thread.as_ref().unwrap(), 0).unwrap().events.iter().any(|event| {
            matches!(event.event, AgentEvent::Status { status: crate::agent::RunStatus::Idle })
        }));
        collect_task(home, &supervisor, &mut task, None).unwrap();
        collect_task(home, &supervisor, &mut task, None).unwrap();
        assert!(matches!(&task.reports[..], [Report { outcome: ReportOutcome::Interrupted, body, .. }]
            if body == "途中の返答"), "{:?}", task.reports);
    }

    fn grok_shutdown_task(home: &Path, supervisor: &Supervisor) -> Task {
        let project = project(home);
        let mut task = tasks::propose(home, &project, request(home, "仕事", "/partial")).unwrap();
        let id = ThreadId("grok-shutdown".into());
        task.thread = Some(id.clone());
        task.state = TaskState::Open;
        let mut history = rule("/partial", "途中の返答", Some(TurnOutcome::Interrupted)).events;
        history.extend([
            AgentEvent::Status { status: crate::agent::RunStatus::Idle },
            AgentEvent::Exited { code: Some(0) },
        ]);
        for (index, event) in history.into_iter().enumerate() {
            crate::events::append(home, &ThreadEvent {
                thread_id: id.clone(),
                seq: index as u64 + 1,
                at_ms: supervisor.created_at_ms().unwrap() - 1,
                event,
            }).unwrap();
        }
        task
    }

    #[test]
    fn idle_exit_advances_seen_and_closed_task_stays_unreported() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = project(home);
        let supervisor = fake(vec![rule("/finish", "返答", Some(TurnOutcome::Completed))]);
        crate::event_replay::persist_supervised(home.to_owned(), &supervisor);
        let runner = Runner::start(home.to_owned(), &supervisor, HashSet::new()).unwrap();
        let task = tasks::start(
            &supervisor,
            home,
            &project,
            tasks::StartTask::New(request(home, "仕事", "/finish")),
        )
        .unwrap();
        let thread = task.thread.as_ref().unwrap();
        let board = wait_for_board(home, &project, |board| board.tasks[0].reports.len() == 1);
        supervisor.stop(thread).unwrap();
        let stopped = wait_for_board(home, &project, |next| {
            next.tasks[0].seen > board.tasks[0].seen
        });
        assert_eq!(stopped.tasks[0].reports, board.tasks[0].reports);

        let closed =
            tasks::propose(home, &project, request(home, "終わりにした仕事", "/finish")).unwrap();
        tasks::edit_if_changed(home, &project, |board| {
            let saved = board
                .tasks
                .iter_mut()
                .find(|task| task.id == closed.id)
                .unwrap();
            saved.thread = Some(thread.clone());
            saved.state = TaskState::Closed;
            Ok(((), true))
        })
        .unwrap();
        runner.wake();
        drop(runner);
        assert!(
            tasks::load(home, &project).unwrap().tasks[1]
                .reports
                .is_empty()
        );
    }

    struct CoordinatorAdapter {
        fake: FakeAdapter,
        rejection: Arc<std::sync::Mutex<Option<mpsc::Receiver<AgentError>>>>,
        attempt: mpsc::Sender<()>,
        launches: mpsc::Sender<StartParams>,
    }

    impl Adapter for CoordinatorAdapter {
        fn id(&self) -> ProviderId {
            self.fake.id()
        }
        fn capabilities(&self) -> Capabilities {
            self.fake.capabilities()
        }
        fn probe(&self) -> Availability {
            self.fake.probe()
        }
        fn start(
            &self,
            params: StartParams,
            events: mpsc::Sender<AgentEvent>,
        ) -> Result<Box<dyn Live>, AgentError> {
            let _ = self.launches.send(params.clone());
            Ok(Box::new(CoordinatorLive {
                fake: self.fake.start(params, events)?,
                rejection: self.rejection.clone(),
                attempt: self.attempt.clone(),
            }))
        }
    }

    struct CoordinatorLive {
        fake: Box<dyn Live>,
        rejection: Arc<std::sync::Mutex<Option<mpsc::Receiver<AgentError>>>>,
        attempt: mpsc::Sender<()>,
    }

    impl Live for CoordinatorLive {
        fn native_session_id(&self) -> Option<String> {
            self.fake.native_session_id()
        }
        fn send(&self, text: &str) -> Result<(), AgentError> {
            if text.starts_with("仕事の報告が届きました。") {
                let rejection = self.rejection.lock().unwrap().take();
                if let Some(rejection) = rejection {
                    let _ = self.attempt.send(());
                    return Err(rejection.recv_timeout(WAIT).unwrap());
                }
            }
            self.fake.send(text)
        }
        fn steer(&self, text: &str) -> Result<(), AgentError> {
            self.fake.steer(text)
        }
        fn interrupt(&self) -> Result<(), AgentError> {
            self.fake.interrupt()
        }
        fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> {
            self.fake.respond(id, decision)
        }
        fn stop(&self) -> Result<(), AgentError> {
            self.fake.stop()
        }
    }

    struct DeliveryFixture {
        supervisor: Supervisor,
        project: UuidString,
        home: tempfile::TempDir,
        rejection: Arc<std::sync::Mutex<Option<mpsc::Receiver<AgentError>>>>,
        attempt: mpsc::Receiver<()>,
        launches: mpsc::Receiver<StartParams>,
    }

    impl DeliveryFixture {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let project = project(home.path());
            let rejection = Arc::new(std::sync::Mutex::new(None));
            let (attempt, attempts) = mpsc::channel();
            let (launches, started) = mpsc::channel();
            let mut coordinator = FakeScript::new("native-coordinator");
            coordinator.provider_id = Some("coordinator".into());
            coordinator.rules.push(rule("/hold", "調整中", None));
            let mut task = FakeScript::new("native-work");
            task.rules
                .push(rule("/finish", "仕事の結果", Some(TurnOutcome::Completed)));
            let supervisor = Supervisor::new(vec![
                Arc::new(FakeAdapter::new(task)),
                Arc::new(CoordinatorAdapter {
                    fake: FakeAdapter::new(coordinator),
                    rejection: rejection.clone(),
                    attempt,
                    launches,
                }),
            ]);
            crate::event_replay::persist_supervised(home.path().to_owned(), &supervisor);
            Self {
                supervisor,
                project,
                home,
                rejection,
                attempt: attempts,
                launches: started,
            }
        }

        fn start_coordinator(&self) -> (ThreadKey, ThreadId) {
            let thread = self
                .supervisor
                .start(&ProviderId("coordinator".into()), params(self.home.path()))
                .unwrap();
            let key = ThreadKey::for_runtime("coordinator", thread.as_str());
            tasks::set_coordinator(self.home.path(), &self.project, key.clone()).unwrap();
            (key, thread)
        }

        fn task(&self, title: &str) -> Task {
            let home = self.home.path();
            let task = tasks::start(
                &self.supervisor,
                home,
                &self.project,
                tasks::StartTask::New(request(home, title, "/finish")),
            )
            .unwrap();
            let thread = task.thread.as_ref().unwrap();
            wait_for(|| {
                crate::events::load(home, thread.as_str())
                    .unwrap()
                    .iter()
                    .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. }))
            });
            task
        }

        fn runner(&self) -> Runner {
            Runner::start(
                self.home.path().to_owned(),
                &self.supervisor,
                HashSet::new(),
            )
            .unwrap()
        }

        fn board(&self, ready: impl Fn(&tasks::Board) -> bool) -> tasks::Board {
            wait_for_board(self.home.path(), &self.project, ready)
        }

        fn prompts(&self, thread: &ThreadId) -> Vec<String> {
            self.read_prompts(thread).unwrap()
        }

        fn read_prompts(&self, thread: &ThreadId) -> Result<Vec<String>, &'static str> {
            Ok(crate::events::load(self.home.path(), thread.as_str())?
                .into_iter()
                .filter_map(|event| match event.event {
                    AgentEvent::Item {
                        kind: ItemKind::UserMessage,
                        text,
                        ..
                    } if text.starts_with("仕事の報告が届きました。") => Some(text),
                    _ => None,
                })
                .collect())
        }

        fn pending(&self) -> tasks::Board {
            self.board(|board| board.tasks.iter().all(|task| !task.reports.is_empty()))
        }

        fn delivered(&self) {
            self.board(|board| {
                board.sending.is_none() && board.tasks.iter().all(|task| task.reports.is_empty())
            });
        }

        fn reject_next(&self) -> mpsc::Sender<AgentError> {
            let (tx, rx) = mpsc::channel();
            *self.rejection.lock().unwrap() = Some(rx);
            tx
        }
    }

    fn params(home: &Path) -> StartParams {
        StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: home.to_owned(),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            service_tier: None,
            location: Location::Native,
        }
    }

    fn wait_for(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !condition() {
            assert!(Instant::now() < deadline, "condition was not reached");
            thread::yield_now();
        }
    }

    #[test]
    fn three_parallel_jobs_wait_for_a_new_coordinator_and_arrive_once() {
        let fixture = DeliveryFixture::new();
        let barrier = Barrier::new(3);
        let jobs = thread::scope(|scope| {
            ["一件目", "二件目", "三件目"]
                .map(|title| {
                    let supervisor = &fixture.supervisor;
                    let project = &fixture.project;
                    let home = fixture.home.path();
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        tasks::start(
                            supervisor,
                            home,
                            project,
                            tasks::StartTask::New(request(home, title, "/finish")),
                        )
                        .unwrap()
                    })
                })
                .map(|job| job.join().unwrap())
        });
        let runner = fixture.runner();
        let pending = fixture.pending();
        assert!(pending.coordinator.is_none());
        drop(runner);
        let (key, archived) = fixture.start_coordinator();
        MetaStore::edit_saved(fixture.home.path(), |store| {
            store.archive(key, crate::storage::now_ms());
            ((), true)
        })
        .unwrap();
        drop(fixture.runner());
        assert_eq!(fixture.pending().tasks, pending.tasks);
        assert!(fixture.prompts(&archived).is_empty());

        let runner = fixture.runner();
        let (_, thread) = fixture.start_coordinator();
        runner.wake();
        fixture.delivered();
        wait_for(|| fixture.prompts(&thread).len() == 1);
        drop(runner);
        drop(fixture.runner());
        let messages = fixture.prompts(&thread);
        assert_eq!(messages.len(), 1);
        for task in jobs {
            let section = format!(
                "## {}\n仕事: {} / スレッド: {} / 完了しました\n\n仕事の結果",
                task.title,
                task.id,
                task.thread.unwrap().as_str()
            );
            assert_eq!(messages[0].matches(&section).count(), 1);
        }
    }

    #[test]
    fn reports_wait_for_the_coordinators_running_turn() {
        let fixture = DeliveryFixture::new();
        let (_, thread) = fixture.start_coordinator();
        fixture.supervisor.send(&thread, "/hold").unwrap();
        wait_for(|| fixture.supervisor.status(&thread) == Some(SessionStatus::Running));
        fixture.task("仕事");
        let runner = fixture.runner();
        fixture.pending();
        assert!(fixture.prompts(&thread).is_empty());

        fixture.supervisor.interrupt(&thread).unwrap();
        fixture.delivered();
        wait_for(|| fixture.prompts(&thread).len() == 1);
        drop(runner);
        assert_eq!(fixture.prompts(&thread).len(), 1);
    }

    #[test]
    fn startup_recovers_sending_before_and_after_the_user_message_is_recorded() {
        for previously_sent in [false, true] {
            let fixture = DeliveryFixture::new();
            fixture.task("仕事");
            let runner = fixture.runner();
            fixture.pending();
            drop(runner);
            let (key, thread) = fixture.start_coordinator();
            let home = fixture.home.path();
            tasks::edit_if_changed(home, &fixture.project, |board| {
                board.tasks[0].reports[0].body = "長い報告".repeat(ITEM_TEXT_MAX_BYTES);
                Ok(((), true))
            })
            .unwrap();
            let sending = stage_delivery(
                home,
                &fixture.supervisor,
                &fixture.project,
                &key,
                thread.clone(),
            )
            .unwrap()
            .unwrap();
            assert!(sending.text.len() > ITEM_TEXT_MAX_BYTES);

            if previously_sent {
                fixture.supervisor.send(&thread, &sending.text).unwrap();
                wait_for(|| {
                    fixture.read_prompts(&thread).is_ok_and(|messages| {
                        messages == [bound(&sending.text, ITEM_TEXT_MAX_BYTES)]
                    })
                });
            }

            let runner = fixture.runner();
            fixture.delivered();
            wait_for(|| fixture.read_prompts(&thread).is_ok_and(|messages| messages.len() == 1));
            drop(runner);
            drop(fixture.runner());
            assert_eq!(
                fixture.prompts(&thread),
                [bound(&sending.text, ITEM_TEXT_MAX_BYTES)]
            );
        }
    }

    #[test]
    fn busy_rejection_leaves_reports_until_the_user_turn_finishes() {
        let fixture = DeliveryFixture::new();
        let (_, thread) = fixture.start_coordinator();
        let reject = fixture.reject_next();
        fixture.task("仕事");
        let runner = fixture.runner();
        fixture.attempt.recv_timeout(WAIT).unwrap();
        fixture.supervisor.send(&thread, "/hold").unwrap();
        wait_for(|| fixture.supervisor.status(&thread) == Some(SessionStatus::Running));
        reject
            .send(AgentError::Rejected {
                message: "a prompt is already active".into(),
            })
            .unwrap();

        let pending =
            fixture.board(|board| board.sending.is_none() && !board.tasks[0].reports.is_empty());
        assert_eq!(pending.delivery_error, None);
        assert!(fixture.prompts(&thread).is_empty());
        fixture.supervisor.interrupt(&thread).unwrap();
        fixture.delivered();
        wait_for(|| fixture.prompts(&thread).len() == 1);
        drop(runner);
        assert_eq!(fixture.prompts(&thread).len(), 1);
    }

    #[test]
    fn rejected_report_retains_error_until_wake_sends_it() {
        let fixture = DeliveryFixture::new();
        let (_, thread) = fixture.start_coordinator();
        let reject = fixture.reject_next();
        fixture.task("仕事");
        let runner = fixture.runner();
        fixture.attempt.recv_timeout(WAIT).unwrap();
        reject
            .send(AgentError::Rejected {
                message: "送信を断りました".into(),
            })
            .unwrap();
        let failed = fixture.board(|board| board.delivery_error.is_some());
        assert_eq!(failed.delivery_error.as_deref(), Some("送信を断りました"));
        assert_eq!(failed.tasks[0].reports.len(), 1);
        assert!(failed.sending.is_none());
        runner.wake();
        fixture.delivered();
        wait_for(|| fixture.prompts(&thread).len() == 1);
        assert_eq!(fixture.board(|_| true).delivery_error, None);
    }

    #[test]
    fn closing_during_a_report_send_clears_sending_without_recording_an_error() {
        let fixture = DeliveryFixture::new();
        let (_, coordinator) = fixture.start_coordinator();
        let reject = fixture.reject_next();
        fixture.task("仕事");
        let runner = fixture.runner();
        fixture.attempt.recv_timeout(WAIT).unwrap();
        assert!(fixture.board(|_| true).sending.is_some());

        fixture.supervisor.shutdown();
        reject.send(AgentError::NotRunning).unwrap();
        drop(runner);

        let board = fixture.board(|_| true);
        assert_eq!(board.sending, None);
        assert_eq!(board.delivery_error, None);
        assert_eq!(board.tasks[0].reports.len(), 1);
        assert!(fixture.prompts(&coordinator).is_empty());
    }

    #[test]
    fn exited_coordinator_resumes_the_same_conversation_with_saved_permission() {
        let fixture = DeliveryFixture::new();
        let (_, thread) = fixture.start_coordinator();
        assert_eq!(
            fixture.launches.recv_timeout(WAIT).unwrap().permission_mode,
            PermissionMode::Supervised
        );
        fixture.supervisor.send(&thread, "/hold").unwrap();
        wait_for(|| fixture.supervisor.status(&thread) == Some(SessionStatus::Running));
        fixture.supervisor.interrupt(&thread).unwrap();
        wait_for(|| fixture.supervisor.status(&thread) == Some(SessionStatus::Idle));
        threads::remember_launch_permission(
            fixture.home.path(),
            &thread,
            "coordinator",
            PermissionMode::FullAccess,
            crate::storage::now_ms(),
        )
        .unwrap();
        fixture.supervisor.stop(&thread).unwrap();
        wait_for(|| {
            fixture
                .supervisor
                .status(&thread)
                .is_some_and(|status| status.is_exited())
        });
        fixture.task("仕事");
        let _runner = fixture.runner();
        let resumed = fixture.launches.recv_timeout(WAIT).unwrap();
        assert_eq!(resumed.permission_mode, PermissionMode::FullAccess);
        assert_eq!(
            resumed.resume_native_id.as_deref(),
            Some("native-coordinator")
        );
        fixture.delivered();
        wait_for(|| fixture.prompts(&thread).len() == 1);
    }

    #[test]
    fn startup_reports_only_preexisting_jobs_without_events_and_does_not_repeat() {
        let fixture = DeliveryFixture::new();
        let home = fixture.home.path();
        let old =
            tasks::propose(home, &fixture.project, request(home, "古い仕事", "/finish")).unwrap();
        let new = tasks::propose(
            home,
            &fixture.project,
            request(home, "今回の仕事", "/finish"),
        )
        .unwrap();
        let started = fixture.supervisor.created_at_ms().unwrap();
        tasks::edit_if_changed(home, &fixture.project, |board| {
            for task in &mut board.tasks {
                task.state = TaskState::Open;
                task.thread = Some(fixture.supervisor.reserve_thread_id().unwrap());
                task.updated_at = if task.id == old.id {
                    started - 1
                } else {
                    started
                };
            }
            Ok(((), true))
        })
        .unwrap();
        let runner = fixture.runner();
        let board = fixture.board(|board| board.tasks[0].reports.len() == 1);
        assert_eq!(
            board.tasks[0].reports[0].outcome,
            ReportOutcome::Interrupted
        );
        assert_eq!(
            board.tasks[0].reports[0].body,
            "始める前に止まりました。もう一度始めてください。"
        );
        assert_eq!(board.tasks[1].id, new.id);
        assert!(board.tasks[1].reports.is_empty());
        let (_, thread) = fixture.start_coordinator();
        runner.wake();
        fixture.delivered();
        wait_for(|| fixture.prompts(&thread).len() == 1);
        drop(runner);
        drop(fixture.runner());
        assert!(
            fixture
                .board(|_| true)
                .tasks
                .iter()
                .all(|task| task.reports.is_empty())
        );
        assert_eq!(fixture.prompts(&thread).len(), 1);
    }

    #[test]
    fn startup_reports_the_partial_turn_when_the_resumed_threads_send_failed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = project(home);
        let supervisor = fake(vec![]);
        crate::event_replay::persist_supervised(home.to_owned(), &supervisor);
        let id = ThreadId("resume-failed".into());
        let prior = rule("/partial", "途中の返答", None);
        let mut events = vec![AgentEvent::Item {
            turn_id: "prior".into(),
            item_id: "user".into(),
            kind: ItemKind::UserMessage,
            phase: ItemPhase::Completed,
            text: "仕事の依頼".into(),
            exit_code: None,
            outcome: None,
        }];
        events.extend(prior.events);
        for (i, event) in events.into_iter().enumerate() {
            crate::events::append(
                home,
                &ThreadEvent {
                    thread_id: id.clone(),
                    seq: i as u64 + 1,
                    at_ms: crate::storage::now_ms(),
                    event,
                },
            )
            .unwrap();
        }
        let task = tasks::propose(home, &project, request(home, "途中の仕事", "/partial")).unwrap();
        tasks::edit_if_changed(home, &project, |board| {
            assert_eq!(board.tasks[0].id, task.id);
            board.tasks[0].state = TaskState::Open;
            board.tasks[0].thread = Some(id.clone());
            Ok(((), true))
        })
        .unwrap();
        supervisor
            .resume_owned(&ProviderId("fake".into()), params(home), id.clone(), 3)
            .unwrap();
        assert_eq!(supervisor.status(&id), Some(SessionStatus::Idle));
        let _runner = Runner::start(home.to_owned(), &supervisor, HashSet::from([id])).unwrap();
        let board = wait_for_board(home, &project, |board| board.tasks[0].reports.len() == 1);
        assert_eq!(
            board.tasks[0].reports[0].outcome,
            ReportOutcome::Interrupted
        );
        assert_eq!(board.tasks[0].reports[0].body, "途中の返答");
    }
}
