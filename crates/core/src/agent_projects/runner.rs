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
use crate::project::work_split::UuidString;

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
                        match crate::automation::schedule::try_store_lease(&lease_path) {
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
mod tests;
