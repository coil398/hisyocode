use super::*;
use gpui::{AnyElement, Div, MouseButton, Stateful};
use hisyocode_core::agent::PromptPart;
use hisyocode_core::automation::schedule::{
    self, Job, JobDraft, RunOutcome, RunRecord, ScheduleSpec, TaskKind, Weekday,
};
use hisyocode_core::session::PermissionMode;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

mod dialog;
mod view;

use dialog::{Editor, ScheduleAction, ScheduleControl, Timing, date_time, schedule_row};
pub(crate) use dialog::ScheduleField;
pub(in crate::root) use dialog::{ScheduleDialog, ScheduleUi};

pub(in crate::root) struct ScheduleProject {
    pub project: ProjectDirectory,
    pub root: PathBuf,
    jobs: Vec<Job>,
    configured: bool,
    automatic_allowed: bool,
}

impl ScheduleProject {
    pub fn load(project: ProjectDirectory, home: &Path) -> Result<Self, String> {
        let root = project_actions::config_root(&project)?;
        let jobs = schedule::load_checked(home, &root)?.jobs;
        let configured = project_actions::path(&root).is_file() || !jobs.is_empty();
        Ok(Self {
            project,
            root,
            jobs,
            configured,
            automatic_allowed: false,
        })
    }

    pub fn load_automatic(
        project: ProjectDirectory,
        home: &Path,
        now: u64,
    ) -> Result<Self, String> {
        let mut loaded = Self::load(project, home)?;
        loaded.automatic_allowed =
            loaded.configured && project_actions::permission(home, &loaded.project)? == Some(true);
        if loaded.automatic_allowed {
            loaded.jobs = schedule::refresh_calendar(home, &loaded.root, now)?.jobs;
        }
        Ok(loaded)
    }
}

pub(in crate::root) struct ScheduleAttempt {
    project: ScheduleProject,
    home: PathBuf,
    client: Arc<dyn AgentClient>,
    run: Option<ScheduledRun>,
    manual: bool,
    ask_permission: bool,
}

struct ScheduledRun {
    job: Job,
    session: Option<Session>,
    target: Option<ThreadKey>,
    target_key: Option<ThreadKey>,
    target_busy: bool,
    target_starting: bool,
    target_unavailable: bool,
    pending_switch: Option<hisyocode_core::providers::provider_switch::PendingSwitch>,
    default_model: Option<String>,
    observed_on_time: bool,
}

#[derive(Default)]
pub(in crate::root) struct ScheduleResult {
    pub ask: bool,
    pub changed: bool,
    pub action: Option<project_actions::ActionOutput>,
    pub last: Option<RunRecord>,
    queue: Option<(
        RunRecord,
        ThreadKey,
        String,
        hisyocode_core::queue::ScheduledPrompt,
    )>,
}

impl ScheduleAttempt {
    pub fn has_work(&self) -> bool {
        self.run.is_some() || (self.ask_permission && self.project.configured)
    }

    pub fn run(self) -> Result<ScheduleResult, String> {
        self.run_with_clock(hisyocode_core::sys::now_ms)
    }

    pub fn run_with_clock(self, clock: impl Fn() -> u64) -> Result<ScheduleResult, String> {
        let mut report = ScheduleResult::default();
        let folder_permission = if self.project.configured {
            project_actions::permission(&self.home, &self.project.project)?
        } else {
            None
        };
        report.ask = self.ask_permission && self.project.configured && folder_permission.is_none();
        if !self.manual && folder_permission != Some(true) {
            return Ok(report);
        }
        if let Some(run) = &self.run {
            let task = run.job.task();
            if self.manual
                && matches!(task, TaskKind::Action { .. })
                && folder_permission != Some(true)
            {
                return Err("フォルダの実行許可がありません".into());
            }
            let busy = run.is_busy(self.client.as_ref());
            let now = clock();
            if !self.manual && busy && (run.observed_on_time
                || schedule::evaluate_due(&run.job, now, schedule::GRACE_MS) == Some(schedule::Due::Run))
            {
                return Ok(report);
            }
            let record = if self.manual {
                schedule::start_manual(&self.home, &self.project.root, &run.job, now)?
            } else {
                let permission = project_actions::permission(&self.home, &self.project.project)?;
                if permission != Some(true) {
                    report.ask = self.ask_permission && permission.is_none();
                    return Ok(report);
                }
                let Some(record) = schedule::advance_due(
                    &self.home, &self.project.root, &run.job, now, run.observed_on_time,
                )? else {
                    return Ok(report);
                };
                record
            };
            let started = Instant::now();
            let mut thread_id = None;
            let mut thread_key = None;
            let mut exit_code = None;
            let record = if record.outcome == RunOutcome::Skipped {
                record
            } else {
                let result = match task {
                    TaskKind::Ai {
                        prompt,
                        provider,
                        model,
                        permission,
                        worktree: false,
                        ..
                    } if (busy || run.pending_switch.is_some()) && !run.target_unavailable && run.target_key.is_some() => {
                        let actual = run.pending_switch.as_ref().map(|pending| ProviderId(pending.provider.clone()))
                            .or_else(|| run.target_provider(self.client.as_ref()))
                            .ok_or("送り先の会話を開けませんでした");
                        match actual {
                            Ok(actual) => {
                                let (model, permission) =
                                    schedule_options(Some(&provider), &actual, model, permission);
                                report.queue = Some((
                                    record,
                                    run.target_key.clone().unwrap(),
                                    prompt,
                                    hisyocode_core::queue::ScheduledPrompt {
                                        model, permission, provider: Some(actual),
                                    },
                                ));
                                return Ok(report);
                            }
                            Err(error) => Err(error.into()),
                        }
                    }
                    TaskKind::Action { action_id } => {
                        project_actions::run(&self.project.project, &action_id).and_then(|output| {
                            let status = output.status;
                            report.action = Some(output);
                            if status == 0 {
                                Ok(())
                            } else {
                                exit_code = Some(status);
                                Err("アクションを実行できませんでした".into())
                            }
                        })
                    }
                    task @ TaskKind::Ai { .. } => {
                        self.send_ai(run, task, &mut thread_id, &mut thread_key)
                    }
                };
                let outcome = if result.is_ok() {
                    RunOutcome::Ran
                } else {
                    RunOutcome::Failed
                };
                schedule::finish_run(
                    &self.home,
                    &self.project.root,
                    record,
                    outcome,
                    result.err(),
                    thread_id,
                    thread_key,
                    exit_code,
                )?
            };
            hisyocode_core::dlog::kv(
                "schedule.run",
                &[
                    ("job", &record.job_id),
                    ("run", &record.id),
                    (
                        "outcome",
                        if record.outcome == RunOutcome::Ran {
                            "ran"
                        } else if record.outcome == RunOutcome::Skipped {
                            "skipped"
                        } else {
                            "failed"
                        },
                    ),
                    ("manual", if self.manual { "true" } else { "false" }),
                    ("late_ms", &now.saturating_sub(run.job.next_ms).to_string()),
                    ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                    (
                        "exit_code",
                        &record
                            .exit_code
                            .map(|code| code.to_string())
                            .unwrap_or_default(),
                    ),
                ],
            );
            report.last = Some(record);
            report.changed = true;
        }
        Ok(report)
    }

    fn send_ai(
        &self,
        run: &ScheduledRun,
        task: TaskKind,
        thread_id: &mut Option<String>,
        thread_key: &mut Option<ThreadKey>,
    ) -> Result<(), String> {
        let TaskKind::Ai {
            prompt,
            provider,
            model,
            permission,
            target_thread,
            worktree,
        } = task
        else {
            unreachable!();
        };
        let project = &self.project.project;
        let mut options = TurnOptions::default();
        let client = self.client.as_ref();
        if target_thread.is_some() {
            if run.target_unavailable || worktree {
                return Err("送り先の会話を開けませんでした".into());
            }
            let id = run.target_id().ok_or("送り先の会話を開けませんでした")?;
            let supervisor = client
                .supervisor_handle()
                .ok_or("送り先の会話を開けませんでした")?;
            let thread = if supervisor
                .status_current(&id).map_err(|error| error.to_string())?
                .is_some_and(|status| !status.is_exited())
            {
                let (actual, params, _) = supervisor
                    .start_meta_current(&id).map_err(|error| error.to_string())?
                    .ok_or("送り先の会話を開けませんでした")?;
                if run.target.as_ref() != Some(&schedule_started_key(&id, &actual, &params)) {
                    return Err("送り先の会話を開けませんでした".into());
                }
                let (model, permission) = schedule_options(Some(&provider), &actual, model, permission);
                options.model = model;
                if params.permission_mode != permission
                    || hisyocode_core::providers::mode_filter::declared_for(actual.as_str()).is_some()
                {
                    options.permission_mode = Some(permission);
                }
                id
            } else {
                let saved;
                let session = if let Some(session) = &run.session {
                    session
                } else {
                    saved = session_list::load_thread(&self.home, &id.0, None)
                        .ok_or("送り先の会話を開けませんでした")?;
                    if run.target.as_ref() != Some(&ThreadKey::of(&saved)) {
                        return Err("送り先の会話を開けませんでした".into());
                    }
                    &saved
                };
                let actual = ProviderId(session_list::runtime_name(&session.agent).to_owned());
                let (model, permission) = schedule_options(Some(&provider), &actual, model, permission);
                let resume = TurnOptions {
                    model,
                    ..TurnOptions::default()
                };
                LivePanel::resume_session_in(client, &self.home, session, &resume, permission)?
            };
            *thread_id = Some(thread.0.clone());
            *thread_key = run.target_key.clone();
            return client.send_prompt_with_options(&thread, &[PromptPart::Text(prompt)], &options);
        }

        let tree = if worktree {
            let prefix = hisyocode_core::generate::branch_prefix(&self.home);
            let branch = format!("{prefix}schedule-{}", uuid::Uuid::new_v4().simple());
            Some(delegate::prepare_transfer_worktree(
                &self.home,
                project,
                &prompt,
                Some(branch),
                None,
            )?)
        } else {
            None
        };
        let cleanup = |mut error: String| {
            if let Some(tree) = tree.as_ref().filter(|tree| tree.created) {
                let branch = tree.branch_created.then_some(tree.branch.as_str());
                if let Err(cleanup) = delegate::cleanup_transfer_worktree(
                    &self.home,
                    project,
                    &tree.worktree_root,
                    branch,
                ) {
                    error.push_str(&format!("（worktree の後始末にも失敗しました: {cleanup}）"));
                }
            }
            error
        };
        let params = StartParams {
            project: None,
            side_session: false,
            account_profile: (provider.as_str() == "claude")
                .then(|| {
                    hisyocode_core::providers::account_profiles::last_claude(&self.home, &project.location)
                })
                .flatten(),
            cwd: tree
                .as_ref()
                .map_or_else(|| project.cwd.clone(), |tree| tree.cwd.clone()),
            additional_folders: Vec::new(),
            model: model.or_else(|| run.default_model.clone()),
            permission_mode: schedule_permission(provider.as_str(), permission),
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            service_tier: None,
            location: project.location.clone(),
        };
        let thread = client.start(&provider, params.clone()).map_err(&cleanup)?;
        if let Err(error) =
            client.send_prompt_with_options(&thread, &[PromptPart::Text(prompt)], &options)
        {
            if tree.as_ref().is_some_and(|tree| tree.created) {
                return Err(match client.stop(&thread) {
                    Ok(()) => cleanup(error),
                    Err(stop) => format!("{error}（会話を停止できませんでした: {stop}）"),
                });
            }
            return Err(error);
        }
        *thread_key = Some(schedule_started_key(&thread, &provider, &params));
        *thread_id = Some(thread.0);
        Ok(())
    }
}

fn schedule_permission(provider: &str, permission: PermissionMode) -> PermissionMode {
    if hisyocode_core::providers::mode_filter::allowed(
        hisyocode_core::providers::mode_filter::declared_for(provider).as_deref(),
    ).contains(&permission) {
        permission
    } else {
        PermissionMode::Supervised
    }
}

pub(in crate::root) fn schedule_options(
    saved: Option<&ProviderId>,
    actual: &ProviderId,
    model: Option<String>,
    permission: PermissionMode,
) -> (Option<String>, PermissionMode) {
    (
        model.filter(|_| saved == Some(actual)),
        schedule_permission(actual.as_str(), permission),
    )
}

pub(in crate::root) fn schedule_session_busy(session: &Session) -> bool {
    !session.pending_approvals.is_empty()
        || matches!(session_list::last_turn_status(session), TurnStatus::Running | TurnStatus::WaitingApproval)
}

pub(in crate::root) fn schedule_started_key(id: &ThreadId, provider: &ProviderId, params: &StartParams) -> ThreadKey {
    let meta = RootView::fresh_thread_meta(id, provider, params);
    ThreadKey::of(&hisyocode_core::event_replay::session_from_events(
        &id.0,
        Some(&meta),
        &[],
    ))
}

impl ScheduledRun {
    fn target_id(&self) -> Option<ThreadId> {
        self.session
            .as_ref()
            .map(|session| ThreadId(session.id.0.clone()))
            .or_else(|| {
                let (_, id) = self.target.as_ref()?.0.split_once('/')?;
                Some(ThreadId(id.to_owned()))
            })
    }

    fn target_provider(&self, client: &dyn AgentClient) -> Option<ProviderId> {
        self.target_id()
            .and_then(|id| client.supervisor_handle()?.start_meta(&id))
            .map(|(provider, _, _)| provider)
            .or_else(|| self.session.as_ref().map(|session| {
                ProviderId(session_list::runtime_name(&session.agent).to_owned())
            }))
            .or_else(|| {
                let (provider, _) = self.target.as_ref()?.0.split_once('/')?;
                Some(ProviderId(provider.to_owned()))
            })
    }

    fn is_busy(&self, client: &dyn AgentClient) -> bool {
        if self.target_unavailable {
            return false;
        }
        let live = self
            .target_id()
            .and_then(|id| client.supervisor_handle()?.status(&id));
        self.target_starting || live.filter(|status| !status.is_exited()).map_or(self.target_busy, queue_thread_busy)
    }
}

impl RootView {
    pub(in crate::root) fn schedule_home(&self) -> PathBuf {
        self.term_base
            .clone()
            .unwrap_or_else(|| self.refresh_home())
    }

    pub(in crate::root) fn observe_schedule(&mut self, project: &ScheduleProject, now: u64) {
        let observed = self.schedule_ui.observed_due.entry(project.root.clone()).or_default();
        observed.retain(|id, next_ms| project.automatic_allowed && project.jobs.iter().any(|job| {
            job.id == *id && job.next_ms == *next_ms
                && schedule::evaluate_due(job, now, schedule::GRACE_MS).is_some()
        }));
        if project.automatic_allowed {
            for job in &project.jobs {
                if now.saturating_sub(job.next_ms) < schedule::GRACE_MS
                    && schedule::evaluate_due(job, now, schedule::GRACE_MS) == Some(schedule::Due::Run)
                {
                    observed.insert(job.id.clone(), job.next_ms);
                }
            }
        }
    }

    pub(in crate::root) fn schedule_attempt(
        &self,
        project: ScheduleProject,
        now: u64,
        ask_permission: bool,
        manual: Option<&str>,
    ) -> ScheduleAttempt {
        let mut jobs = project.jobs.iter().filter(|job| match manual {
            Some(id) => job.id == id,
            None => schedule::evaluate_due(job, now, schedule::GRACE_MS).is_some(),
        }).collect::<Vec<_>>();
        // Older occurrences get a turn even if a recurring action became due again.
        jobs.sort_by_key(|job| job.next_ms);
        // Resolve just one target from the current UI state before reserving it.
        let run = jobs.into_iter().find_map(|job| {
            let mut run = ScheduledRun {
                job: job.clone(),
                session: None,
                target: None,
                target_key: None,
                target_busy: false,
                target_starting: false,
                target_unavailable: false,
                pending_switch: None,
                default_model: None,
                observed_on_time: self.schedule_ui.observed_due.get(&project.root)
                    .and_then(|jobs| jobs.get(&job.id)) == Some(&job.next_ms),
            };
            match job.task() {
                TaskKind::Ai {
                    target_thread: Some(key),
                    ..
                } => {
                    let key = self.provider_switch.store.resolve_anchor(&key);
                    run.pending_switch = self.pending_provider_switch_for(&key).cloned();
                    let anchor = self
                        .list
                        .index_of(&key)
                        .map(|index| &self.list.sessions[index]);
                    let active_key = self.active_switch_key(&key);
                    let session = anchor
                        .map(|session| self.active_switch_session(session))
                        .filter(|session| ThreadKey::of(session) == *active_key)
                        .or_else(|| {
                            self.list
                                .index_of(active_key)
                                .map(|index| &self.list.sessions[index])
                        });
                    run.target_starting = [&key, active_key].into_iter().any(|key| {
                        self.thread_send_pending(key) || self.fresh_launch_waiting(key)
                            || self.refresh.reconnecting.contains_key(key)
                    });
                    run.target_busy = session.is_some_and(schedule_session_busy);
                    run.target_unavailable = !self.schedule_thread_sendable(&key)
                        || !self.schedule_thread_sendable(active_key);
                    run.target = Some(active_key.clone());
                    run.target_key = Some(key);
                    run.session = session.map(session_list::session_metadata);
                }
                TaskKind::Ai {
                    provider,
                    model: None,
                    ..
                } => {
                    run.default_model = self
                        .frame_data()
                        .defaults
                        .provider(provider.as_str(), &self.models)
                        .model
                        .filter(|id| !id.is_empty());
                }
                _ => {}
            }
            let waits_for_idle = run.observed_on_time
                || schedule::evaluate_due(job, now, schedule::GRACE_MS) == Some(schedule::Due::Run);
            if manual.is_none() && waits_for_idle && run.is_busy(self.live.client().as_ref()) {
                return None;
            }
            Some(run)
        });
        ScheduleAttempt {
            project,
            run,
            ask_permission,
            manual: manual.is_some(),
            client: self.live.client(),
            home: self.schedule_home(),
        }
    }

    pub(in crate::root) fn apply_schedule(
        &mut self,
        project: ProjectDirectory,
        result: Result<ScheduleResult, String>,
    ) -> bool {
        let mut result = match result {
            Ok(result) => result,
            Err(error) => {
                if self.last_error.as_ref() == Some(&error) {
                    return false;
                }
                self.last_error = Some(error);
                return true;
            }
        };
        if let Some((record, key, prompt, options)) = result.queue.take() {
            let queued = self.enqueue_scheduled_queue(key.clone(), prompt, record.at_ms, options);
            let outcome = if queued.is_ok() {
                RunOutcome::Queued
            } else {
                RunOutcome::Failed
            };
            let reason = queued.err();
            if let Some(error) = &reason {
                self.schedule_ui.error = Some(error.clone());
                self.last_error = Some(error.clone());
            }
            let thread_id = key.0.split_once('/').map(|(_, id)| id.to_owned());
            match project_actions::config_root(&project).and_then(|folder| {
                schedule::finish_run(&self.schedule_home(), &folder, record, outcome, reason, thread_id, Some(key), None)
            }) {
                Ok(record) => {
                    hisyocode_core::dlog::kv(
                        "schedule.run",
                        &[
                            ("job", &record.job_id),
                            ("run", &record.id),
                            ("manual", "true"),
                            (
                                "outcome",
                                if record.outcome == RunOutcome::Queued {
                                    "queued"
                                } else {
                                    "failed"
                                },
                            ),
                        ],
                    );
                    result.last = Some(record);
                }
                Err(error) => self.schedule_ui.error = Some(error),
            }
            result.changed = true;
        }
        if let Some(action) = result.action {
            self.last_action = Some(action);
        }
        if let Some(record) = result.last {
            self.last_schedule = Some(record.job_name);
        }
        let ask = result.ask
            && self.pending_confirm.is_none()
            && !self.palette.open
            && self.provider_config.is_none()
            && self.schedule_ui.dialog.is_none()
            && self.action_project().as_ref() == Ok(&project);
        if ask {
            self.ask_action_permission(project.clone(), None);
        }
        if result.changed
            && self
                .schedule_ui
                .dialog
                .as_ref()
                .is_some_and(|dialog| dialog.project == project)
        {
            if let Err(error) = self.reload_schedule_dialog() {
                self.schedule_ui.error = Some(error);
            }
        }
        result.changed || ask
    }

    pub(in crate::root) fn run_schedule_now(
        &mut self,
        project: ProjectDirectory,
        id: &str,
        now: u64,
    ) -> Result<(), String> {
        let loaded = ScheduleProject::load(project.clone(), &self.schedule_home())?;
        if !loaded.jobs.iter().any(|job| job.id == id) {
            return Err("予定がありません".into());
        }
        let batch = self.schedule_attempt(loaded, now, false, Some(id));
        if self.desktop_services {
            self.launch_schedule_job(project, batch, true)
        } else {
            self.apply_manual_schedule(project, batch.run());
            Ok(())
        }
    }

    pub(in crate::root) fn apply_manual_schedule(
        &mut self,
        project: ProjectDirectory,
        result: Result<ScheduleResult, String>,
    ) {
        if !self.desktop_services {
            self.live.refresh();
        }
        if let Err(error) = &result {
            self.schedule_ui.error = Some(error.clone());
        }
        self.apply_schedule(project, result);
    }
}

#[cfg(test)]
mod tests;
