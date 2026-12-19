use super::*;
use gpui::{AnyElement, Div, MouseButton, Stateful};
use hisyocode_core::agent::PromptPart;
use hisyocode_core::schedule::{
    self, Job, JobDraft, RunOutcome, RunRecord, ScheduleSpec, TaskKind, Weekday,
};
use hisyocode_core::session::PermissionMode;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub(super) struct ScheduleProject {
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

pub(super) struct ScheduleAttempt {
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
    pending_switch: Option<hisyocode_core::provider_switch::PendingSwitch>,
    default_model: Option<String>,
    observed_on_time: bool,
}

#[derive(Default)]
pub(super) struct ScheduleResult {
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
        self.run_with_clock(crate::sidebar::now_ms)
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
                    || hisyocode_core::mode_filter::declared_for(actual.as_str()).is_some()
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
                    hisyocode_core::account_profiles::last_claude(&self.home, &project.location)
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
    if hisyocode_core::mode_filter::allowed(
        hisyocode_core::mode_filter::declared_for(provider).as_deref(),
    ).contains(&permission) {
        permission
    } else {
        PermissionMode::Supervised
    }
}

pub(super) fn schedule_options(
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

pub(super) fn schedule_session_busy(session: &Session) -> bool {
    !session.pending_approvals.is_empty()
        || matches!(session_list::last_turn_status(session), TurnStatus::Running | TurnStatus::WaitingApproval)
}

pub(super) fn schedule_started_key(id: &ThreadId, provider: &ProviderId, params: &StartParams) -> ThreadKey {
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
    pub(super) fn schedule_home(&self) -> PathBuf {
        self.term_base
            .clone()
            .unwrap_or_else(|| self.refresh_home())
    }

    pub(super) fn observe_schedule(&mut self, project: &ScheduleProject, now: u64) {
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

    pub(super) fn schedule_attempt(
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

    pub(super) fn apply_schedule(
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

    pub(super) fn run_schedule_now(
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

    pub(super) fn apply_manual_schedule(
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

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum ScheduleField {
    Name,
    Time,
    Date,
    Model,
    Prompt,
    Conversation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Timing {
    Interval,
    Daily,
    Weekly,
    Once,
}

impl Timing {
    const ALL: [(Self, &'static str); 4] = [
        (Self::Interval, "分間隔"),
        (Self::Daily, "毎日"),
        (Self::Weekly, "曜日指定"),
        (Self::Once, "1 回限り"),
    ];
}

struct Editor {
    id: Option<String>,
    name: String,
    time: String,
    date: String,
    timing: Timing,
    weekdays: Vec<Weekday>,
    ai: bool,
    action_id: String,
    prompt: String,
    provider: ProviderId,
    model: String,
    permission: PermissionMode,
    target_thread: Option<ThreadKey>,
    conversation: String,
    choosing_thread: bool,
    worktree: bool,
    catch_up: bool,
}

impl Editor {
    fn new(job: Option<&Job>, provider: ProviderId, now: u64, permission: PermissionMode) -> Self {
        let mut editor = Self {
            id: job.map(|job| job.id.clone()),
            name: String::new(),
            time: "30".into(),
            date: hisyocode_core::sys::local_date(now),
            timing: Timing::Interval,
            weekdays: Vec::new(),
            ai: true,
            action_id: String::new(),
            prompt: String::new(),
            permission: schedule_permission(provider.as_str(), permission),
            provider,
            model: String::new(),
            target_thread: None,
            conversation: String::new(),
            choosing_thread: false,
            worktree: false,
            catch_up: false,
        };
        if let Some(job) = job {
            editor.name = job.name.clone().unwrap_or_default();
            editor.catch_up = job.catch_up;
            match job.spec() {
                ScheduleSpec::EveryMinutes { every_mins } => editor.time = every_mins.to_string(),
                ScheduleSpec::Daily { hour, minute } => {
                    editor.timing = Timing::Daily;
                    editor.time = format!("{hour:02}:{minute:02}");
                }
                ScheduleSpec::Weekly {
                    weekdays,
                    hour,
                    minute,
                } => {
                    editor.timing = Timing::Weekly;
                    editor.time = format!("{hour:02}:{minute:02}");
                    editor.weekdays = weekdays;
                }
                ScheduleSpec::Once { at_ms } => {
                    editor.timing = Timing::Once;
                    editor.date = hisyocode_core::sys::local_date(at_ms);
                    editor.time = hisyocode_core::sys::local_clock(at_ms)[..5].into();
                }
            }
            match job.task() {
                TaskKind::Action { action_id } => {
                    editor.ai = false;
                    editor.action_id = action_id;
                }
                TaskKind::Ai {
                    prompt,
                    provider,
                    model,
                    permission,
                    target_thread,
                    worktree,
                } => {
                    editor.prompt = prompt;
                    editor.provider = provider;
                    editor.model = model.unwrap_or_default();
                    editor.permission = schedule_permission(editor.provider.as_str(), permission);
                    editor.target_thread = target_thread;
                    editor.worktree = worktree;
                }
            }
        }
        editor
    }

    fn field(&self, field: ScheduleField) -> &String {
        match field {
            ScheduleField::Name => &self.name,
            ScheduleField::Time => &self.time,
            ScheduleField::Date => &self.date,
            ScheduleField::Model => &self.model,
            ScheduleField::Prompt => &self.prompt,
            ScheduleField::Conversation => &self.conversation,
        }
    }

    fn set_text(&mut self, field: ScheduleField, value: String) {
        *match field {
            ScheduleField::Name => &mut self.name,
            ScheduleField::Time => &mut self.time,
            ScheduleField::Date => &mut self.date,
            ScheduleField::Model => &mut self.model,
            ScheduleField::Prompt => &mut self.prompt,
            ScheduleField::Conversation => &mut self.conversation,
        } = value;
    }

    fn draft(&self, previous: Option<&Job>) -> Result<JobDraft, String> {
        let time_error = "実行日時を確認してください";
        let spec = if self.timing == Timing::Interval {
            ScheduleSpec::EveryMinutes {
                every_mins: self.time.trim().parse().map_err(|_| time_error)?,
            }
        } else {
            let (hour, minute) = self.time.trim().split_once(':').ok_or(time_error)?;
            let hour = hour.parse().map_err(|_| time_error)?;
            let minute = minute.parse().map_err(|_| time_error)?;
            match self.timing {
                Timing::Daily => ScheduleSpec::Daily { hour, minute },
                Timing::Weekly => ScheduleSpec::Weekly {
                    weekdays: Weekday::ALL
                        .into_iter()
                        .filter(|day| self.weekdays.contains(day))
                        .collect(),
                    hour,
                    minute,
                },
                Timing::Once => {
                    // Keep the stored instant when editing other fields, including after a time zone change.
                    let at_ms = match previous.map(Job::spec) {
                        Some(ScheduleSpec::Once { at_ms })
                            if self.date == hisyocode_core::sys::local_date(at_ms)
                                && self.time == hisyocode_core::sys::local_clock(at_ms)[..5] =>
                        {
                            at_ms
                        }
                        _ => schedule::parse_local_datetime(self.date.trim(), hour, minute)
                            .ok_or(time_error)?,
                    };
                    ScheduleSpec::Once { at_ms }
                }
                Timing::Interval => unreachable!(),
            }
        };
        let task = if self.ai {
            if self.prompt.trim().is_empty() {
                return Err("依頼文を入力してください".into());
            }
            if self.provider.0.is_empty() {
                return Err("プロバイダーを選んでください".into());
            }
            if self.choosing_thread {
                return Err("送り先の会話を選んでください".into());
            }
            TaskKind::Ai {
                prompt: self.prompt.trim().into(),
                provider: self.provider.clone(),
                model: optional_text(&self.model),
                permission: self.permission.clone(),
                target_thread: self.target_thread.clone(),
                worktree: self.worktree,
            }
        } else {
            if self.action_id.is_empty() {
                return Err("アクションを選んでください".into());
            }
            TaskKind::Action {
                action_id: self.action_id.clone(),
            }
        };
        Ok(JobDraft {
            name: optional_text(&self.name),
            spec,
            task,
            catch_up: self.catch_up,
        })
    }
}

fn optional_text(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

type ScheduleAction = Rc<dyn Fn(&mut RootView) -> Result<(), String>>;

enum ScheduleControl {
    Field(ScheduleField),
    Button(gpui::ElementId, ScheduleAction),
}

#[derive(Default)]
pub(super) struct ScheduleUi {
    pub dialog: Option<ScheduleDialog>,
    error: Option<String>,
    pub field: Option<ScheduleField>,
    focused_button: Option<gpui::ElementId>,
    controls: RefCell<Vec<ScheduleControl>>,
    observed_due: std::collections::BTreeMap<PathBuf, std::collections::BTreeMap<String, u64>>,
    pending_history: Option<(String, Option<ThreadKey>, Instant)>,
}

pub(super) struct ScheduleDialog {
    project: ProjectDirectory,
    root: PathBuf,
    jobs: Vec<Job>,
    history: Vec<RunRecord>,
    actions: Vec<project_actions::ProjectAction>,
    editor: Option<Editor>,
    return_focus: Focus,
}

impl RootView {
    pub(super) fn open_schedule_dialog(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        let root = project_actions::config_root(&project)?;
        let return_focus = if self.settings.open {
            Focus::Settings
        } else if self.palette.open {
            Focus::Composer
        } else {
            self.focus
        };
        let home = self.schedule_home();
        self.schedule_ui.dialog = Some(ScheduleDialog {
            jobs: schedule::load_checked(&home, &root)?.jobs,
            history: schedule::history(&home, &root)?.runs,
            actions: project_actions::load(&root).actions,
            project,
            root,
            editor: None,
            return_focus,
        });
        self.schedule_ui.error = None;
        self.schedule_ui.field = None;
        self.schedule_ui.focused_button = None;
        self.palette.close();
        self.focus = Focus::Settings;
        Ok(())
    }

    pub(super) fn close_schedule_dialog(&mut self) {
        self.schedule_ui.pending_history = None;
        self.schedule_ui.focused_button = None;
        if let Some(dialog) = self.schedule_ui.dialog.take() {
            self.focus = dialog.return_focus;
        }
        self.schedule_ui.field = None;
        self.schedule_ui.error = None;
    }

    fn reload_schedule_dialog(&mut self) -> Result<(), String> {
        let home = self.schedule_home();
        if let Some(dialog) = &mut self.schedule_ui.dialog {
            dialog.jobs = schedule::load_checked(&home, &dialog.root)?.jobs;
            dialog.history = schedule::history(&home, &dialog.root)?.runs;
        }
        Ok(())
    }

    pub(super) fn schedule_text(&self, field: ScheduleField) -> &str {
        self.schedule_ui
            .dialog
            .as_ref()
            .and_then(|dialog| dialog.editor.as_ref())
            .map_or("", |editor| editor.field(field))
    }

    pub(super) fn set_schedule_text(&mut self, field: ScheduleField, value: String) {
        if let Some(editor) = self.schedule_editor_mut() {
            editor.set_text(field, value);
        }
    }

    fn schedule_editor_mut(&mut self) -> Option<&mut Editor> {
        self.schedule_ui.dialog.as_mut()?.editor.as_mut()
    }

    fn edit_schedule(&mut self, id: Option<&str>) {
        let permission = self
            .frame_data()
            .default_permission
            .clone()
            .unwrap_or(PermissionMode::Supervised);
        let provider = self
            .list
            .selected_session()
            .map_or("codex", |session| {
                session_list::runtime_name(&self.active_switch_session(session).agent)
            })
            .to_owned();
        let job = self.schedule_ui.dialog.as_ref().and_then(|dialog| {
            id.and_then(|id| dialog.jobs.iter().find(|job| job.id == id)).cloned()
        });
        let mut editor = Editor::new(
            job.as_ref(),
            ProviderId(provider),
            crate::sidebar::now_ms(),
            permission,
        );
        if let Some(TaskKind::Ai { provider, model, permission, target_thread: Some(anchor), .. }) =
            job.as_ref().map(Job::task)
        {
            let anchor = self.provider_switch.store.resolve_anchor(&anchor);
            let active_key = self.active_switch_key(&anchor);
            let actual = self.pending_provider_switch_for(&anchor).map(|pending| ProviderId(pending.provider.clone()))
                .or_else(|| self.list.index_of(active_key).map(|index| {
                let session = &self.list.sessions[index];
                ProviderId(session_list::runtime_name(&self.active_switch_session(session).agent).to_owned())
            }));
            if let Some(actual) = actual {
                let (model, permission) = schedule_options(Some(&provider), &actual, model, permission);
                editor.provider = actual;
                editor.model = model.unwrap_or_default();
                editor.permission = permission;
            }
        }
        let Some(dialog) = &mut self.schedule_ui.dialog else {
            return;
        };
        dialog.editor = Some(editor);
        self.focus_schedule_field(ScheduleField::Name);
    }

    fn save_schedule(&mut self, now: u64) -> Result<(), String> {
        let dialog = self.schedule_ui.dialog.as_ref().ok_or("予定がありません")?;
        let editor = dialog.editor.as_ref().ok_or("予定がありません")?;
        let id = editor.id.as_deref();
        let previous = dialog.jobs.iter().find(|job| Some(job.id.as_str()) == id);
        let draft = editor.draft(previous)?;
        let project = dialog.project.clone();
        let home = self.schedule_home();
        schedule::register_project(
            &home,
            schedule::RegisteredProject {
                cwd: project.cwd.clone(),
                location: project.location.clone(),
            },
        )?;
        schedule::put(&home, &dialog.root, id, draft, now)?;
        self.cancel_schedule_editor();
        self.reload_schedule_dialog()?;
        if self.pending_confirm.is_none() && project_actions::permission(&home, &project)?.is_none()
        {
            self.ask_action_permission(project, None);
        }
        Ok(())
    }

    fn cancel_schedule_editor(&mut self) {
        if let Some(dialog) = &mut self.schedule_ui.dialog {
            dialog.editor = None;
        }
        self.schedule_ui.field = None;
        self.schedule_ui.focused_button = None;
        self.schedule_ui.controls.get_mut().clear();
    }

    fn schedule_thread_sendable(&self, key: &ThreadKey) -> bool {
        self.local_thread_accepts_send(key)
            && !threads::is_deleted(self.sidebar.store.threads.get(key))
    }

    fn choose_schedule_thread(&mut self, key: ThreadKey) -> Result<(), String> {
        let key = self.provider_switch.store.resolve_anchor(&key);
        let active_key = self.active_switch_key(&key);
        if !self.schedule_thread_sendable(&key) || !self.schedule_thread_sendable(active_key) {
            return Err("送り先の会話を開けませんでした".into());
        }
        let session = self
            .list
            .index_of(active_key)
            .map(|index| &self.list.sessions[index])
            .ok_or("送り先の会話を開けませんでした")?;
        let provider = self.pending_provider_switch_for(&key).map(|pending| pending.provider.clone())
            .unwrap_or_else(|| session_list::runtime_name(&self.active_switch_session(session).agent).to_owned());
        if let Some(editor) = self.schedule_editor_mut() {
            if editor.provider.0 != provider {
                let previous = editor.provider.clone();
                let (model, permission) = schedule_options(Some(&previous), &ProviderId(provider.clone()),
                    (!editor.model.is_empty()).then(|| editor.model.clone()), editor.permission.clone());
                editor.provider = ProviderId(provider);
                editor.model = model.unwrap_or_default();
                editor.permission = permission;
            }
            editor.permission = schedule_permission(editor.provider.as_str(), editor.permission.clone());
            editor.target_thread = Some(key);
            editor.choosing_thread = false;
            editor.worktree = false;
        }
        self.schedule_ui.field = None;
        Ok(())
    }

    pub(super) fn focus_schedule_field(&mut self, field: ScheduleField) {
        self.schedule_ui.field = Some(field);
        self.schedule_ui.focused_button = None;
    }

    pub(super) fn step_schedule_field(&mut self, backwards: bool) -> bool {
        let controls = self.schedule_ui.controls.get_mut();
        if controls.is_empty() {
            return false;
        }
        let selected = controls.iter().position(|control| match control {
            ScheduleControl::Field(field) => self.schedule_ui.field == Some(*field),
            ScheduleControl::Button(id, _) => self.schedule_ui.focused_button.as_ref() == Some(id),
        });
        let index = selected.map_or_else(
            || if backwards { controls.len() - 1 } else { 0 },
            |index| (index + if backwards { controls.len() - 1 } else { 1 }) % controls.len(),
        );
        match &controls[index] {
            ScheduleControl::Field(field) => {
                self.schedule_ui.field = Some(*field);
                self.schedule_ui.focused_button = None;
            }
            ScheduleControl::Button(id, _) => {
                self.schedule_ui.field = None;
                self.schedule_ui.focused_button = Some(id.clone());
            }
        }
        true
    }

    pub(super) fn activate_schedule_button(&mut self) -> bool {
        let Some(id) = &self.schedule_ui.focused_button else { return false };
        let action = self.schedule_ui.controls.get_mut().iter().find_map(|control| match control {
            ScheduleControl::Button(button, action) if button == id => Some(action.clone()),
            _ => None,
        });
        if let Some(action) = action {
            self.schedule_ui.error = action(self).err();
            true
        } else {
            false
        }
    }

    pub(super) fn open_schedule_history_thread(
        &mut self,
        id: &str,
        key: Option<&ThreadKey>,
    ) -> Result<(), String> {
        self.schedule_ui.pending_history = None;
        if !self.try_schedule_history_thread(id, key)? {
            self.schedule_ui.pending_history = Some((
                id.to_owned(),
                key.cloned(),
                Instant::now() + Duration::from_secs(15),
            ));
        }
        Ok(())
    }

    fn try_schedule_history_thread(
        &mut self,
        id: &str,
        key: Option<&ThreadKey>,
    ) -> Result<bool, String> {
        let key = key.cloned().or_else(|| {
            self.list
                .sessions
                .iter()
                .find(|session| session.id.0 == id)
                .map(ThreadKey::of)
        });
        let anchor = key
            .as_ref()
            .map(|key| self.provider_switch.store.resolve_anchor(key));
        for candidate in key.iter().chain(anchor.iter()) {
            if threads::is_deleted(self.sidebar.store.threads.get(candidate)) {
                return Err("会話を開けませんでした".into());
            }
        }
        let key = if let Some(anchor) = anchor
            .as_ref()
            .filter(|anchor| self.list.index_of(anchor).is_some())
        {
            anchor.clone()
        } else {
            let lookup_id = anchor.as_ref()
                .and_then(|key| key.0.split_once('/').map(|(_, id)| id))
                .unwrap_or(id).to_owned();
            let supervisor = self.live.supervisor_handle();
            let home = self.schedule_home();
            let waiting_for_list = self.initial_list_pending();
            if waiting_for_list && self.desktop_services {
                return Ok(false);
            }
            let load = move || {
                let saved = hisyocode_core::events::log_path(&home, &lookup_id).is_ok_and(|path| path.is_file())
                    || hisyocode_core::event_replay::load_meta(&home, &lookup_id).is_some();
                let session = saved.then(|| session_list::load_thread(&home, &lookup_id, supervisor.as_ref()))
                    .flatten()
                    .filter(|session| anchor.as_ref().is_none_or(|key| *key == ThreadKey::of(session)))
                    .or_else(|| {
                        let id = ThreadId(lookup_id);
                        let (provider, params, _) = supervisor.as_ref()?.start_meta(&id)?;
                        let meta = Self::fresh_thread_meta(&id, &provider, &params);
                        let events = supervisor.as_ref()?.events_since(&id, 0).ok();
                        let mut session = hisyocode_core::event_replay::session_from_events(
                            &id.0, Some(&meta), events.as_ref().map_or(&[], |window| window.events.as_slice()),
                        );
                        session.id.0 = id.0;
                        Some(session)
                    });
                (session, anchor)
            };
            let apply = |root: &mut Self, session: Session, anchor: Option<ThreadKey>| -> Result<ThreadKey, String> {
                let found = ThreadKey::of(&session);
                if threads::is_deleted(root.sidebar.store.threads.get(&found))
                    || anchor.as_ref().is_some_and(|anchor| *anchor != found)
                {
                    return Err("会話を開けませんでした".into());
                }
                root.list.upsert_provisional(&found, session);
                Ok(found)
            };
            if self.desktop_services {
                self.manual_command("schedule.history", move || {
                    let (session, anchor) = load();
                    Ok((session.ok_or("会話を開けませんでした")?, anchor))
                }, move |root, (session, anchor)| {
                    let key = apply(root, session, anchor)?;
                    root.try_schedule_history_thread("", Some(&key)).map(drop)
                })?;
                return Ok(true);
            }
            let (session, anchor) = load();
            match session {
                Some(session) => apply(self, session, anchor)?,
                None if waiting_for_list => return Ok(false),
                None => return Err("会話を開けませんでした".into()),
            }
        };
        if !self.apply_deep_link(&DeepLink::Thread(key))? {
            return Ok(false);
        }
        self.close_schedule_dialog();
        self.focus_composer();
        Ok(true)
    }

    pub(super) fn resolve_schedule_history_thread(&mut self, cx: &mut Context<Self>) {
        let Some((id, key, deadline)) = self.schedule_ui.pending_history.take() else {
            return;
        };
        match self.try_schedule_history_thread(&id, key.as_ref()) {
            Ok(true) => {}
            Ok(false) if Instant::now() < deadline => {
                self.schedule_ui.pending_history = Some((id, key, deadline));
                return;
            }
            Ok(false) => self.schedule_ui.error = Some("会話を開けませんでした".into()),
            Err(error) => self.schedule_ui.error = Some(error),
        }
        cx.notify();
    }
}

fn date_time(at: u64) -> String {
    format!(
        "{} {}",
        hisyocode_core::sys::local_date(at),
        &hisyocode_core::sys::local_clock(at)[..5]
    )
}

fn schedule_row() -> Div {
    div().flex().items_center().flex_wrap().gap_2()
}

impl RootView {
    pub(super) fn render_schedule_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.schedule_ui.dialog.as_ref()?;
        if self
            .pending_confirm
            .as_ref()
            .is_some_and(|pending| pending.command == "action.trust")
        {
            return None;
        }
        let theme = Theme::current();
        let button = |id,
                      label,
                      selected,
                      action: fn(&mut RootView) -> Result<(), String>,
                      cx: &mut Context<Self>| {
            self.schedule_button(id, label, selected, action, cx)
        };
        self.schedule_ui.controls.borrow_mut().clear();
        let content = if let Some(editor) = &dialog.editor {
            self.render_schedule_editor(dialog, editor, cx)
        } else {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    button(
                        "schedule-add",
                        self.label("追加"),
                        false,
                        |root| {
                            root.edit_schedule(None);
                            Ok(())
                        },
                        cx,
                    )
                    .debug_selector(|| "schedule-add".into()),
                )
                .when(dialog.jobs.is_empty(), |view| {
                    view.child(self.label("予定はありません"))
                })
                .children(
                    dialog
                        .jobs
                        .iter()
                        .map(|job| self.render_schedule_job(dialog, job, cx)),
                )
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(self.label("実行履歴")),
                )
                .when(dialog.history.is_empty(), |view| {
                    view.child(self.label("実行履歴はありません"))
                })
                .children(
                    dialog
                        .history
                        .iter()
                        .rev()
                        .map(|run| self.render_schedule_history(run, cx)),
                )
        };
        Some(
            div()
                .id("schedule-dialog")
                .debug_selector(|| "schedule-dialog".into())
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    crate::ui::scrim("schedule-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|root, _, _, cx| {
                                root.close_schedule_dialog();
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    crate::ui::modal_surface(theme)
                        .id("schedule-body")
                        .occlude()
                        .w(crate::theme::SHEET_W + crate::theme::SHEET_W / 3.)
                        .max_w(gpui::relative(0.94))
                        .max_h(gpui::relative(0.9))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(self.label("定期実行")),
                                )
                    .child(if dialog.editor.is_some() {
                        self.schedule_editor_button("schedule-close", self.label("閉じる"), false,
                            |root| { root.close_schedule_dialog(); Ok(()) }, cx)
                    } else {
                        button("schedule-close", self.label("閉じる"), false, |root| {
                            root.close_schedule_dialog(); Ok(())
                        }, cx)
                    }),
                        )
                        .child(dialog.project.cwd.display().to_string())
                        .when_some(self.schedule_ui.error.as_ref(), |view, error| {
                            view.child(
                                crate::ui::error_banner_shell(theme)
                                    .child(i18n::format_error(self.fill.prefs.language, error)),
                            )
                        })
                        .child(
                            div()
                                .id("schedule-content")
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(content),
                        ),
                )
                .into_any_element(),
        )
    }

    fn schedule_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
        action: impl Fn(&mut RootView) -> Result<(), String> + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        crate::ui::compact_button(
            id,
            label,
            ButtonVariant::Secondary,
            selected,
            true,
            Theme::current(),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.schedule_ui.error = action(root).err();
            cx.notify();
        }))
    }

    fn render_schedule_job(
        &self,
        dialog: &ScheduleDialog,
        job: &Job,
        cx: &mut Context<Self>,
    ) -> Div {
        let schedule = match job.spec() {
            ScheduleSpec::EveryMinutes { every_mins } => {
                format!("{every_mins} {}", self.label("分ごと"))
            }
            ScheduleSpec::Daily { hour, minute } => {
                format!("{} {hour:02}:{minute:02}", self.label("毎日"))
            }
            ScheduleSpec::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                let days = weekdays
                    .into_iter()
                    .map(|day| i18n::schedule_weekday(self.fill.prefs.language, day))
                    .collect::<Vec<_>>()
                    .join(" / ");
                format!("{days} {hour:02}:{minute:02}")
            }
            ScheduleSpec::Once { at_ms } => date_time(at_ms),
        };
        let completed = job.next_ms == 0 && job.spec.is_some();
        let (kind, detail) = match job.task() {
            TaskKind::Action { action_id } => {
                let label = dialog
                    .actions
                    .iter()
                    .find(|action| action.id == action_id)
                    .map_or(action_id.as_str(), |action| action.label.as_str());
                (self.label("アクション"), label.to_owned())
            }
            TaskKind::Ai {
                provider,
                model,
                permission,
                target_thread,
                worktree,
                ..
            } => {
                let target = target_thread
                    .as_ref()
                    .map(|key| self.schedule_thread_title(key))
                    .unwrap_or_else(|| self.label("新しい会話").to_owned());
                let model = model.as_deref().unwrap_or_else(|| self.label("既定"));
                let permission = self.label(crate::composer::permission_label(
                    Some(provider.as_str()),
                    &permission,
                ));
                let worktree = if worktree { " · worktree" } else { "" };
                (
                    self.label("AI に頼む"),
                    format!(
                        "{} · {model} · {permission} · {target}{worktree}",
                        crate::live::provider_label(provider.as_str())
                    ),
                )
            }
        };
        let now_id = job.id.clone();
        let pause_id = job.id.clone();
        let edit_id = job.id.clone();
        let delete_id = job.id.clone();
        let paused = job.paused;
        let project = dialog.project.clone();
        let folder = dialog.root.clone();
        let delete_folder = folder.clone();
        let status = if completed {
            "完了"
        } else if paused {
            "一時停止中"
        } else {
            "有効"
        };
        let next = if completed {
            "—".into()
        } else {
            date_time(job.next_ms)
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(job.label().chars().take(120).collect::<String>()),
            )
            .child(format!("{kind} · {schedule} · {}", self.label(status)))
            .child(detail)
            .child(format!("{} {next}", self.label("次回実行")))
            .child(
                schedule_row()
                    .child(
                        self.schedule_button(
                            SharedString::from(format!("schedule-run-{}", job.id)),
                            self.label("今すぐ実行"),
                            false,
                            move |root| {
                                root.run_schedule_now(
                                    project.clone(),
                                    &now_id,
                                    crate::sidebar::now_ms(),
                                )
                            },
                            cx,
                        )
                        .debug_selector({
                            let id = job.id.clone();
                            move || format!("schedule-run-{id}")
                        }),
                    )
                    .child(
                        self.schedule_button(
                            SharedString::from(format!("schedule-pause-{}", job.id)),
                            self.label(if paused { "再開" } else { "一時停止" }),
                            false,
                            move |root| {
                                schedule::set_paused(
                                    &root.schedule_home(),
                                    &folder,
                                    &pause_id,
                                    !paused,
                                    crate::sidebar::now_ms(),
                                )?;
                                root.reload_schedule_dialog()
                            },
                            cx,
                        )
                        .debug_selector({
                            let id = job.id.clone();
                            move || format!("schedule-pause-{id}")
                        }),
                    )
                    .child(self.schedule_button(
                        SharedString::from(format!("schedule-edit-{}", job.id)),
                        self.label("編集"),
                        false,
                        move |root| {
                            root.edit_schedule(Some(&edit_id));
                            Ok(())
                        },
                        cx,
                    ))
                    .child(self.schedule_button(
                        SharedString::from(format!("schedule-delete-{}", job.id)),
                        self.label("削除"),
                        false,
                        move |root| {
                            schedule::remove(&root.schedule_home(), &delete_folder, &delete_id)?;
                            root.reload_schedule_dialog()
                        },
                        cx,
                    )),
            )
    }

    fn render_schedule_history(&self, record: &RunRecord, cx: &mut Context<Self>) -> Div {
        let status = self.label(match record.outcome {
            RunOutcome::Running => "実行中",
            RunOutcome::Unknown => "結果不明",
            RunOutcome::Queued => "キューに追加しました",
            RunOutcome::Ran => "実行しました",
            RunOutcome::Skipped => "スキップしました",
            RunOutcome::Failed => "実行できませんでした",
        });
        let reason = record
            .exit_code
            .map(|code| i18n::schedule_action_exit(self.fill.prefs.language, code))
            .or_else(|| {
                record
                    .reason
                    .as_deref()
                    .map(|reason| i18n::format_error(self.fill.prefs.language, reason))
            });
        let history_key = record.thread_key.clone();
        let reason = reason
            .map(|reason| format!(" · {reason}"))
            .unwrap_or_default();
        schedule_row()
            .child(format!(
                "{} · {} · {status}{reason}",
                date_time(record.at_ms),
                record.job_name
            ))
            .when_some(record.thread_id.clone(), |view, id| {
                view.child(
                    self.schedule_button(
                        SharedString::from(format!("schedule-history-thread-{}", record.id)),
                        self.label("会話を開く"),
                        false,
                        move |root| root.open_schedule_history_thread(&id, history_key.as_ref()),
                        cx,
                    )
                    .debug_selector({
                        let id = record.id.clone();
                        move || format!("schedule-history-thread-{id}")
                    }),
                )
            })
    }

    fn schedule_thread_title(&self, key: &ThreadKey) -> String {
        self.list.index_of(key).map_or_else(
            || key.0.clone(),
            |index| session_list::display_title(&self.list.sessions[index]).to_owned(),
        )
    }

    fn schedule_editor_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
        action: impl Fn(&mut RootView) -> Result<(), String> + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = id.into();
        let action: ScheduleAction = Rc::new(action);
        self.schedule_ui.controls.borrow_mut().push(ScheduleControl::Button(id.clone(), action.clone()));
        let theme = Theme::current();
        crate::ui::compact_button(
            id.clone(), label, ButtonVariant::Secondary, selected, true, theme,
        )
        .when(self.schedule_ui.focused_button.as_ref() == Some(&id), |button| {
            button.border_color(rgb(theme.ring))
        })
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            root.schedule_ui.field = None;
            root.schedule_ui.focused_button = Some(id.clone());
            root.schedule_ui.error = action(root).err();
            root.ensure_focus(cx).focus(window);
            cx.notify();
        }))
    }

    fn schedule_field(
        &self,
        editor: &Editor,
        field: ScheduleField,
        label: &'static str,
        hint: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        self.schedule_ui.controls.borrow_mut().push(ScheduleControl::Field(field));
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.label(label))
            .child(
                crate::ui::input_shell(
                    ("schedule-input", field as usize),
                    self.schedule_ui.field == Some(field),
                    false,
                    Theme::current(),
                )
                .child(input_field(
                    &self.text_input,
                    InputField::Schedule(field),
                    editor.field(field),
                    self.label(hint),
                    cx,
                )),
            )
    }

    fn schedule_option(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
        edit: impl Fn(&mut Editor) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        self.schedule_editor_button(
            id,
            label,
            selected,
            move |root| {
                if let Some(editor) = root.schedule_editor_mut() {
                    edit(editor);
                }
                Ok(())
            },
            cx,
        )
    }

    fn render_schedule_editor(
        &self,
        dialog: &ScheduleDialog,
        editor: &Editor,
        cx: &mut Context<Self>,
    ) -> Div {
        let timing = editor.timing;
        let changed_timing = |editor: &mut Editor, next| {
            if (editor.timing == Timing::Interval) != (next == Timing::Interval) {
                editor.time = if next == Timing::Interval {
                    "30".into()
                } else {
                    "09:00".into()
                };
            }
            editor.timing = next;
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.schedule_field(editor, ScheduleField::Name, "予定の名前", "任意", cx))
            .child(
                schedule_row()
                    .child(self.schedule_option(
                        "schedule-task-ai",
                        self.label("AI に頼む"),
                        editor.ai,
                        |editor| editor.ai = true,
                        cx,
                    ))
                    .child(self.schedule_option(
                        "schedule-task-action",
                        self.label("アクション"),
                        !editor.ai,
                        |editor| editor.ai = false,
                        cx,
                    )),
            )
            .child(
                schedule_row().children(Timing::ALL.into_iter().enumerate().map(
                    |(index, (mode, label))| {
                        self.schedule_option(
                            ("schedule-timing", index),
                            self.label(label),
                            timing == mode,
                            move |editor| changed_timing(editor, mode),
                            cx,
                        )
                    },
                )),
            )
            .when(timing == Timing::Weekly, |view| {
                view.child(schedule_row().children(Weekday::ALL.into_iter().map(|day| {
                    self.schedule_option(
                        ("schedule-day", day as usize),
                        i18n::schedule_weekday(self.fill.prefs.language, day),
                        editor.weekdays.contains(&day),
                        move |editor| {
                            if editor.weekdays.contains(&day) {
                                editor.weekdays.retain(|value| *value != day);
                            } else {
                                editor.weekdays.push(day);
                            }
                        },
                        cx,
                    )
                })))
            })
            .when(timing == Timing::Once, |view| {
                view.child(self.schedule_field(
                    editor,
                    ScheduleField::Date,
                    "実行日",
                    "YYYY-MM-DD",
                    cx,
                ))
            })
            .child(if timing == Timing::Interval {
                self.schedule_field(editor, ScheduleField::Time, "間隔（分）", "30", cx)
            } else {
                self.schedule_field(editor, ScheduleField::Time, "時刻（ローカル）", "HH:MM", cx)
            })
            .child(div().child(self.label("予定時刻を過ぎたとき")))
            .child(
                schedule_row()
                    .child(self.schedule_option(
                        "schedule-catch-up",
                        self.label("埋め合わせ実行"),
                        editor.catch_up,
                        |editor| editor.catch_up = true,
                        cx,
                    ))
                    .child(self.schedule_option(
                        "schedule-skip",
                        self.label("スキップして記録"),
                        !editor.catch_up,
                        |editor| editor.catch_up = false,
                        cx,
                    )),
            )
            .child(if editor.ai {
                self.render_schedule_ai(dialog, editor, cx)
            } else {
                schedule_row()
                    .when(dialog.actions.is_empty(), |view| {
                        view.child(self.label("アクションはありません"))
                    })
                    .children(dialog.actions.iter().map(|action| {
                        let id = action.id.clone();
                        self.schedule_option(
                            SharedString::from(format!("schedule-action-{}", id)),
                            action.label.clone(),
                            editor.action_id == id,
                            move |editor| editor.action_id = id.clone(),
                            cx,
                        )
                    }))
            })
            .child(
                schedule_row()
                    .child(
                        self.schedule_editor_button(
                            "schedule-save",
                            self.label("保存"),
                            false,
                            |root| root.save_schedule(crate::sidebar::now_ms()),
                            cx,
                        )
                        .debug_selector(|| "schedule-save".into()),
                    )
                    .child(self.schedule_editor_button(
                        "schedule-cancel",
                        self.label("キャンセル"),
                        false,
                        |root| {
                            root.cancel_schedule_editor();
                            Ok(())
                        },
                        cx,
                    )),
            )
    }

    fn render_schedule_ai(
        &self,
        dialog: &ScheduleDialog,
        editor: &Editor,
        cx: &mut Context<Self>,
    ) -> Div {
        let at = fanout_ui::Destination {
            location: dialog.project.location.clone(),
            remote: None,
        };
        let provider = editor.provider.as_str();
        let mut providers = self.fanout_providers(&at);
        if !providers.iter().any(|id| id == provider) {
            providers.push(provider.to_owned());
        }
        let location = editor
            .target_thread
            .as_ref()
            .and_then(|key| self.list.index_of(self.active_switch_key(key)))
            .and_then(|index| self.list.sessions[index].location.as_ref())
            .unwrap_or(&at.location);
        let model_choices = self.models.get(provider, location);
        let permissions = hisyocode_core::mode_filter::allowed(
            hisyocode_core::mode_filter::declared_for(provider).as_deref(),
        );
        let available = |session: &Session| {
            let key = ThreadKey::of(session);
            self.schedule_thread_sendable(&key)
                && self.schedule_thread_sendable(self.active_switch_key(&key))
                && self.list.index_of(self.active_switch_key(&key)).is_some()
        };
        let current = self
            .list
            .selected_session()
            .filter(|session| self.remote_selected.is_none() && available(session));
        let target = editor
            .target_thread
            .as_ref()
            .map(|key| self.schedule_thread_title(key));
        let choosing = editor.choosing_thread;
        let query = editor.conversation.to_lowercase();
        let mut view = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.label("送り先の会話"))
            .child(
                schedule_row()
                    .child(self.schedule_option(
                        "schedule-new-thread",
                        self.label("新しい会話"),
                        target.is_none() && !choosing,
                        |editor| {
                            editor.target_thread = None;
                            editor.choosing_thread = false;
                        },
                        cx,
                    ))
                    .when_some(current, |view, session| {
                        let key = ThreadKey::of(session);
                        let selected = editor.target_thread.as_ref() == Some(&key) && !choosing;
                        view.child(self.schedule_editor_button(
                            "schedule-current-thread",
                            self.label("現在の会話"),
                            selected,
                            move |root| root.choose_schedule_thread(key.clone()),
                            cx,
                        ))
                    })
                    .child(self.schedule_editor_button(
                        "schedule-existing-thread",
                        self.label("既存の会話を選ぶ"),
                        choosing,
                        |root| {
                            if let Some(editor) = root.schedule_editor_mut() {
                                editor.choosing_thread = !editor.choosing_thread;
                            }
                            if root.schedule_editor_mut().is_some_and(|editor| editor.choosing_thread) {
                                root.focus_schedule_field(ScheduleField::Conversation);
                            }
                            Ok(())
                        },
                        cx,
                    )),
            )
            .when_some(target.clone(), |view, title| view.child(title));
        if choosing {
            view = view
                .child(self.schedule_field(
                    editor,
                    ScheduleField::Conversation,
                    "会話を検索",
                    "検索…",
                    cx,
                ))
                .child(
                    div()
                        .id("schedule-thread-options")
                        .max_h(px(160.))
                        .overflow_y_scroll()
                        .child(
                            div().flex().flex_col().gap_1().children(
                                self.list
                                    .sessions
                                    .iter()
                                    .filter(|session| session.cwd.is_some())
                                    .filter(|session| {
                                        query.is_empty()
                                            || session_list::display_title(session)
                                                .to_lowercase()
                                                .contains(&query)
                                    })
                                    .filter(|session| available(session))
                                    .filter(|session| {
                                        self.provider_switch
                                            .store
                                            .resolve_anchor(&ThreadKey::of(session))
                                            == ThreadKey::of(session)
                                    })
                                    .take(50)
                                    .map(|session| {
                                        let key = ThreadKey::of(session);
                                        self.schedule_editor_button(
                                            SharedString::from(format!(
                                                "schedule-thread-{}",
                                                key.0
                                            )),
                                            session_list::display_title(session).to_owned(),
                                            false,
                                            move |root| root.choose_schedule_thread(key.clone()),
                                            cx,
                                        )
                                    }),
                            ),
                        ),
                );
        }
        view = view.child(self.label("プロバイダー"));
        if target.is_none() && !choosing {
            view = view
                .child(schedule_row().children(providers.into_iter().map(|id| {
                    let selected = provider == id;
                    let label = crate::live::provider_label(&id).to_owned();
                    self.schedule_option(
                        SharedString::from(format!("schedule-provider-{}", id)),
                        label,
                        selected,
                        move |editor| {
                            if editor.provider.0 != id {
                                let previous = editor.provider.clone();
                                let (model, permission) = schedule_options(Some(&previous), &ProviderId(id.clone()), None, editor.permission.clone());
                                editor.provider.0 = id.clone();
                                editor.model = model.unwrap_or_default();
                                editor.permission = permission;
                            }
                        },
                        cx,
                    )
                })))
                .child(self.schedule_option(
                    "schedule-worktree",
                    self.label("worktree を作る"),
                    editor.worktree,
                    |editor| editor.worktree = !editor.worktree,
                    cx,
                ));
        } else {
            view = view.child(crate::live::provider_label(provider).to_owned());
        }
        view.child(self.schedule_field(editor, ScheduleField::Model, "モデル", "既定", cx))
            .when_some(model_choices, |view, choices| {
                view.child(
                    div()
                        .id("schedule-model-options")
                        .max_h(px(100.))
                        .overflow_y_scroll()
                        .child(schedule_row().children(choices.models.iter().map(|model| {
                            let id = model.id.clone();
                            self.schedule_option(
                                SharedString::from(format!("schedule-model-{}", id)),
                                model.display_name().to_owned(),
                                editor.model == id,
                                move |editor| editor.model = id.clone(),
                                cx,
                            )
                        }))),
                )
            })
            .child(self.label("承認方法"))
            .child(
                schedule_row().children(permissions.into_iter().enumerate().map(
                    |(index, permission)| {
                        self.schedule_option(
                            ("schedule-permission", index),
                            self.label(crate::composer::permission_label(
                                Some(provider),
                                &permission,
                            )),
                            editor.permission == permission,
                            move |editor| editor.permission = permission.clone(),
                            cx,
                        )
                    },
                )),
            )
            .child(self.schedule_field(
                editor,
                ScheduleField::Prompt,
                "依頼文",
                "依頼文を入力してください",
                cx,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};

    #[test]
    fn schedule_automatic_ai_requires_folder_permission() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("untrusted");
        std::fs::create_dir_all(cwd.join(".hisyocode")).unwrap();
        std::fs::write(schedule::path(&cwd), r#"{"jobs":[{
            "id":"unsafe","nextMs":1,"catchUp":true,
            "spec":{"type":"everyMinutes","everyMins":1},
            "task":{"type":"ai","prompt":"run","provider":"fake","permission":"FullAccess","worktree":false}
        }]}"#).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        root.live = LivePanel::fake(FakeScript::new("untrusted"));
        assert!(matches!(
            schedule::load_checked(home.path(), &cwd).unwrap().jobs[0].task(),
            TaskKind::Ai {
                permission: PermissionMode::FullAccess,
                ..
            }
        ));
        for (permission, at) in [
            (None, 60_001),
            (Some(false), 120_001),
            (Some(false), 180_001),
        ] {
            if let Some(allow) = permission {
                project_actions::set_permission(home.path(), &project, allow).unwrap();
            }
            let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), at).unwrap();
            let batch = root.schedule_attempt(loaded, at, true, None);
            let report = batch.run_with_clock(|| at).unwrap();
            assert_eq!(report.ask, permission.is_none());
            assert!(!report.changed);
        }
        assert!(root.live.supervisor_handle().unwrap().list().is_empty());
        assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, 1);
        assert!(schedule::history(home.path(), &cwd).unwrap().runs.is_empty());
    }

    #[test]
    fn schedule_busy_conversation_defers_automatic_and_queues_manual() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("busy");
        std::fs::create_dir(&cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        project_actions::set_permission(home.path(), &project, true).unwrap();
        let mut anchor =
            super::super::tests::session("original", "元の会話", TurnStatus::Completed);
        anchor.cwd = Some(cwd.clone());
        let key = ThreadKey::of(&anchor);
        let mut active =
            super::super::tests::session("active", "作業中", TurnStatus::WaitingApproval);
        active.agent = AgentKind::Claude;
        active.cwd = Some(cwd.clone());
        let active_key = ThreadKey::of(&active);
        let mut root = RootView::with_sessions(vec![anchor, active]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};
        root.provider_switch.store.chains.insert(
            key.clone(),
            SwitchChain {
                anchor: key.clone(),
                segments: vec![
                    SwitchSegment {
                        key: key.clone(),
                        provider: "codex".into(),
                        model: None,
                        started_at: None,
                    },
                    SwitchSegment {
                        key: active_key.clone(),
                        provider: "claude".into(),
                        model: None,
                        started_at: None,
                    },
                ],
                pending: None,
            },
        );
        root.refresh.frame.default_permission = Some(PermissionMode::AutoReview);
        root.open_schedule_dialog().unwrap();
        root.edit_schedule(None);
        assert_eq!(root.schedule_editor_mut().unwrap().permission, PermissionMode::Supervised);
        root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
        root.edit_schedule(None);
        assert_eq!(root.schedule_editor_mut().unwrap().permission, PermissionMode::AutoEdits);
        root.schedule_editor_mut().unwrap().provider = ProviderId("codex".into());
        root.choose_schedule_thread(key.clone()).unwrap();
        let editor = root
            .schedule_ui
            .dialog
            .as_ref()
            .unwrap()
            .editor
            .as_ref()
            .unwrap();
        assert_eq!(editor.provider.as_str(), "claude");
        assert_eq!(editor.permission, PermissionMode::AutoEdits);
        assert_eq!(editor.target_thread.as_ref(), Some(&key));
        let job = schedule::put(
            home.path(), &cwd,
            None,
            JobDraft {
                name: None,
                spec: ScheduleSpec::Once { at_ms: 1 },
                task: TaskKind::Ai {
                    prompt: "続き".into(),
                    provider: ProviderId("codex".into()),
                    model: Some("schedule-model".into()),
                    permission: PermissionMode::AutoReview,
                    target_thread: Some(key.clone()),
                    worktree: false,
                },
                catch_up: false,
            },
            0,
        )
        .unwrap();
        let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), 2).unwrap();
        root.observe_schedule(&loaded, 2);
        let batch = root.schedule_attempt(loaded, 2, false, None);
        assert!(batch.run.is_none());
        let result = batch.run_with_clock(|| 2).unwrap();
        assert!(!result.changed);
        assert!(schedule::history(home.path(), &cwd).unwrap().runs.is_empty());
        root.live = LivePanel::fake(FakeScript::new("busy-queue"));
        root.start_state_writer(home.path().to_owned());
        root.list.select(1);
        root.run_schedule_now(project.clone(), &job.id, 2).unwrap();
        let queued = &root.queue.threads[&key].items[0];
        assert_eq!(queued.text, "続き");
        assert_eq!(
            queued.scheduled.as_ref().unwrap().model.as_deref(),
            None
        );
        assert_eq!(
            queued.scheduled.as_ref().unwrap().permission,
            PermissionMode::Supervised
        );
        assert_eq!(
            schedule::history(home.path(), &cwd).unwrap().runs[0].outcome,
            RunOutcome::Queued
        );
        assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, 1);
        let disk = QueueStore::load(home.path()).unwrap();
        assert_eq!(disk.threads[&key].items[0], *queued);
        assert_ne!(root.queue_key().as_ref(), Some(&key));
        assert!(!root.try_start_queue_send(&key).unwrap());
        assert!(root.refresh.queue_sending.is_empty());
        assert_eq!(root.queue_skip_reason(&key), Some("history_busy"));

        let late = job.next_ms + schedule::GRACE_MS + 1;
        let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), late).unwrap();
        root.observe_schedule(&loaded, late);
        assert!(root.schedule_attempt(loaded, late, false, None).run.is_none());

        // Replace the active segment after the occurrence was first seen.
        let (replacement, client) = schedule_live_session(&cwd);
        let replacement_key = ThreadKey::of(&replacement);
        root.list.sessions.push(replacement);
        root.live = client;
        root.provider_switch.store.chains.get_mut(&key).unwrap().segments.push(SwitchSegment {
            key: replacement_key.clone(), provider: "fake".into(), model: None, started_at: None,
        });
        let loaded = ScheduleProject::load_automatic(project, home.path(), late).unwrap();
        let result = root.schedule_attempt(loaded, late, false, None).run_with_clock(|| late).unwrap();
        let record = result.last.unwrap();
        assert_eq!(record.outcome, RunOutcome::Ran);
        assert_eq!(record.thread_id.as_deref(), replacement_key.0.split_once('/').map(|(_, id)| id));

        // The queued prompt was saved for Claude before the second provider switch.
        let scheduled = root.queue.threads.get_mut(&key).unwrap().items[0].scheduled.as_mut().unwrap();
        assert_eq!(scheduled.provider.as_ref().map(ProviderId::as_str), Some("claude"));
        scheduled.model = Some("claude-only".into());
        scheduled.permission = PermissionMode::AutoEdits;
        assert!(root.try_start_queue_send(&key).unwrap());
        super::super::refresh::wait_agent_jobs(&mut root);
        assert!(root.queue.list(&key).is_empty());
    }

    #[test]
    fn schedule_busy_pending_switch_leaves_later_action_runnable() {
        use hisyocode_core::provider_switch::{PendingSwitch, SwitchChain, SwitchSegment};

        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        project_actions::set_permission(home.path(), &project, true).unwrap();
        let action = project_actions::add(&cwd, "確認", "echo", vec!["ok".into()]).unwrap();
        let mut session = super::super::tests::session("busy", "作業中", TurnStatus::Running);
        session.cwd = Some(cwd.clone());
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(home.path().to_owned());
        root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
            anchor: key.clone(),
            segments: vec![SwitchSegment { key: key.clone(), provider: "codex".into(), model: None, started_at: None }],
            pending: Some(PendingSwitch {
                provider: "claude".into(), model: None, effort: None,
                budget_bytes: 0, handoff_prompt: String::new(), handoff_bytes: 0,
                handoff_clips: 0, truncated: false,
            }),
        });
        let busy = schedule::put(home.path(), &cwd, None, JobDraft {
            name: None,
            spec: ScheduleSpec::Once { at_ms: 1 },
            task: TaskKind::Ai {
                prompt: "続き".into(), provider: ProviderId("codex".into()),
                model: None, permission: PermissionMode::Supervised,
                target_thread: Some(key), worktree: false,
            },
            catch_up: false,
        }, 0).unwrap();
        let later = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
        assert!(busy.next_ms < later.next_ms);
        let loaded = ScheduleProject::load_automatic(project, home.path(), later.next_ms).unwrap();
        root.observe_schedule(&loaded, later.next_ms);
        let result = root.schedule_attempt(loaded, later.next_ms, false, None)
            .run_with_clock(|| later.next_ms).unwrap();
        let runs = schedule::history(home.path(), &cwd).unwrap().runs;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].job_id, later.id);
        assert_eq!(runs[0].outcome, RunOutcome::Ran);
        assert_eq!(result.action.unwrap().status, 0);
        assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, busy.next_ms);
    }

    #[test]
    fn scheduled_idle_pending_switch_queues_for_pending_provider_automatically_and_manually() {
        use crate::live::LocalAgent;
        use hisyocode_core::agent::FakeAdapter;
        use hisyocode_core::provider_switch::{PendingSwitch, SwitchChain, SwitchSegment};
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("pending");
        std::fs::create_dir(&cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        project_actions::set_permission(home.path(), &project, true).unwrap();
        let codex = FakeScript { provider_id: Some("codex".into()), ..FakeScript::new("pending-switch-codex") };
        let claude = FakeScript { provider_id: Some("claude".into()), ..FakeScript::new("pending-switch-claude") };
        let live = LivePanel::new(Box::new(LocalAgent::new(vec![
            Arc::new(FakeAdapter::new(codex)), Arc::new(FakeAdapter::new(claude)),
        ])));
        let session = start_schedule_session(&cwd, &live, AgentKind::Codex);
        let supervisor = live.supervisor_handle().unwrap();
        let (sent, received) = mpsc::channel();
        let _subscription = supervisor.subscribe(Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                let _ = sent.send((event.thread_id.clone(), text.clone()));
            }
        }));
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.live = live;
        root.term_base = Some(home.path().to_owned());
        root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
            anchor: key.clone(),
            segments: vec![SwitchSegment { key: key.clone(), provider: "codex".into(), model: None, started_at: None }],
            pending: Some(PendingSwitch {
                provider: "claude".into(), model: Some("pending-model".into()), effort: None,
                budget_bytes: 0, handoff_prompt: "handoff".into(), handoff_bytes: 0,
                handoff_clips: 0, truncated: false,
            }),
        });
        root.start_state_writer(home.path().to_owned());
        let _job = schedule::put(home.path(), &cwd, None, JobDraft {
            name: None,
            spec: ScheduleSpec::Once { at_ms: 1 },
            task: TaskKind::Ai {
                prompt: "automatic".into(), provider: ProviderId("claude".into()),
                model: Some("scheduled-claude-model".into()), permission: PermissionMode::Supervised,
                target_thread: Some(key.clone()), worktree: false,
            },
            catch_up: false,
        }, 0).unwrap();
        let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), 2).unwrap();
        let automatic = root.schedule_attempt(loaded, 2, false, None).run_with_clock(|| 2).unwrap();
        assert!(automatic.queue.is_some(), "idle pending switch must queue for its target provider");
        root.apply_schedule(project.clone(), Ok(automatic));
        let queued = &root.queue.threads[&key].items[0];
        assert_eq!(queued.scheduled.as_ref().unwrap().provider.as_ref().map(ProviderId::as_str), Some("claude"));

        let manual = schedule::put(home.path(), &cwd, None, JobDraft {
            name: None,
            spec: ScheduleSpec::Once { at_ms: 3 },
            task: TaskKind::Ai {
                prompt: "manual".into(), provider: ProviderId("codex".into()),
                model: Some("codex-only".into()), permission: PermissionMode::Supervised,
                target_thread: Some(key.clone()), worktree: false,
            },
            catch_up: false,
        }, 2).unwrap();
        root.run_schedule_now(project, &manual.id, 3).unwrap();
        let queued = &root.queue.threads[&key].items[1];
        let options = queued.scheduled.as_ref().unwrap();
        assert_eq!(options.provider.as_ref().map(ProviderId::as_str), Some("claude"));
        assert_eq!(options.model, None);

        assert!(root.try_start_queue_send(&key).unwrap());
        super::super::refresh::wait_agent_jobs(&mut root);
        let (thread, text) = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(text, "automatic");
        let (provider, params, _) = supervisor.start_meta(&thread).unwrap();
        assert_eq!(provider.as_str(), "claude");
        assert_eq!(params.model.as_deref(), Some("scheduled-claude-model"));
        let chain = &root.provider_switch.store.chains[&key];
        assert!(chain.pending.is_none());
        assert_eq!(chain.segments.len(), 2);
        let segment = &chain.segments[1];
        assert_eq!(segment.key, ThreadKey(format!("claude/{}", thread.0)));
        assert_eq!(segment.provider, "claude");
        assert_eq!(segment.model, params.model);
        assert_eq!(root.queue.list(&key)[0].text, "manual");
    }

    fn schedule_live_session(cwd: &Path) -> (Session, LivePanel) {
        let live = LivePanel::fake(FakeScript::new("scheduled-conversation"));
        let session = start_schedule_session(cwd, &live, AgentKind::Other("fake".into()));
        (session, live)
    }

    fn start_schedule_session(cwd: &Path, live: &LivePanel, agent: AgentKind) -> Session {
        let id = live.client().start(&ProviderId(agent.runtime_name().into()), StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: cwd.to_owned(),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            service_tier: None,
            location: Location::Native,
        }).unwrap();
        let mut session = super::super::tests::session(&id.0, "作業完了", TurnStatus::Completed);
        session.agent = agent;
        session.cwd = Some(cwd.to_owned());
        session
    }

    #[test]
    fn schedule_sync_queue_resumes_saved_conversation_and_sends_slash_prompt() {
        use hisyocode_core::event_replay::{ThreadMeta, save_meta};
        use hisyocode_core::queue::ScheduledPrompt;

        let home = tempfile::tempdir().unwrap();
        let native_id = "scheduled-saved-native";
        let mut session = super::super::tests::session("scheduled-saved", "保存済み", TurnStatus::Completed);
        session.agent = AgentKind::Other("fake".into());
        session.cwd = Some(home.path().to_owned());
        save_meta(home.path(), &ThreadMeta {
            thread_id: session.id.0.clone(),
            agent: "fake".into(),
            cwd: Some(home.path().to_string_lossy().into_owned()),
            native_session_id: Some(native_id.into()),
            side_session: false, account_profile: None, location: None, title: None,
            model: None, parent: None,
        }).unwrap();
        let thread = ThreadId(session.id.0.clone());
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = LivePanel::fake(FakeScript::new(native_id));
        let supervisor = root.live.supervisor_handle().unwrap();
        assert!(supervisor.status(&thread).is_none());
        assert!(root.local_send_target("/compact", false).is_err());
        let (sent, received) = mpsc::channel();
        let _subscription = supervisor.subscribe(Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                let _ = sent.send((event.thread_id.clone(), text.clone()));
            }
        }));
        root.queue.enqueue_scheduled(key.clone(), "/compact", 1, ScheduledPrompt {
            provider: Some(ProviderId("fake".into())), model: None, permission: PermissionMode::Supervised,
        }).unwrap();

        root.flush_queue();

        assert!(root.queue.list(&key).is_empty());
        assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), (thread.clone(), "/compact".into()));
        let (_, params, _) = supervisor.start_meta(&thread).unwrap();
        assert_eq!(params.resume_native_id.as_deref(), Some(native_id));
    }

    #[test]
    fn schedule_revocation_after_preceding_action_leaves_later_occurrence_untouched() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        project_actions::set_permission(home.path(), &project, true).unwrap();
        let action = project_actions::add(&cwd, "確認", "echo", vec!["ok".into()]).unwrap();
        let first = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
        let second = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        let now = first.next_ms;
        let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), now).unwrap();
        root.observe_schedule(&loaded, now);
        let first_run = root.schedule_attempt(loaded, now, false, None).run_with_clock(|| now).unwrap();
        assert_eq!(first_run.last.unwrap().job_id, first.id);
        let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), now).unwrap();
        let batch = root.schedule_attempt(loaded, now, false, None);
        assert_eq!(batch.run.as_ref().unwrap().job.id, second.id);
        let denied = batch.run_with_clock(|| {
            project_actions::set_permission(home.path(), &project, false).unwrap();
            now
        }).unwrap();
        assert!(!denied.changed);
        assert_eq!(schedule::history(home.path(), &cwd).unwrap().runs.len(), 1);
        assert_eq!(schedule::load(home.path(), &cwd).jobs[1].next_ms, second.next_ms);
    }

    #[test]
    fn schedule_observed_behind_an_action_runs_after_grace() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        project_actions::set_permission(home.path(), &project, true).unwrap();
        let action = project_actions::add(&cwd, "確認", "echo", vec!["ok".into()]).unwrap();
        let first = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
        let second = schedule::put(home.path(), &cwd, None, JobDraft {
            name: None,
            spec: ScheduleSpec::Once { at_ms: first.next_ms },
            task: TaskKind::Action { action_id: action.id },
            catch_up: false,
        }, 0).unwrap();
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), first.next_ms).unwrap();
        root.observe_schedule(&loaded, first.next_ms);
        let first_run = root.schedule_attempt(loaded, first.next_ms, false, None)
            .run_with_clock(|| first.next_ms).unwrap();
        assert_eq!(first_run.last.unwrap().job_id, first.id);

        let late = second.next_ms + schedule::GRACE_MS + 1;
        let loaded = ScheduleProject::load_automatic(project, home.path(), late).unwrap();
        root.observe_schedule(&loaded, late);
        let result = root.schedule_attempt(loaded, late, false, None).run_with_clock(|| late).unwrap();
        let record = result.last.unwrap();
        assert_eq!(record.job_id, second.id);
        assert_eq!(record.outcome, RunOutcome::Ran);
    }

    #[test]
    fn schedule_queue_write_failure_records_failure_without_leaving_an_item() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        let mut target = super::super::tests::session("busy", "作業中", TurnStatus::Running);
        target.cwd = Some(cwd.clone());
        let key = ThreadKey::of(&target);
        let mut root = RootView::with_sessions(vec![target]);
        root.term_base = Some(home.path().to_owned());
        root.start_state_writer(home.path().to_owned());
        // The writer can load the empty queue, but its destination cannot be created.
        std::fs::create_dir_all(home.path().join(".hisyocode/queue.json")).unwrap();
        let job = schedule::put(home.path(), &cwd, None, JobDraft {
            name: None,
            spec: ScheduleSpec::Once { at_ms: 1 },
            task: TaskKind::Ai {
                prompt: "続き".into(), provider: ProviderId("codex".into()),
                model: None, permission: PermissionMode::Supervised,
                target_thread: Some(key.clone()), worktree: false,
            },
            catch_up: false,
        }, 0).unwrap();
        root.run_schedule_now(project, &job.id, 2).unwrap();
        let runs = schedule::history(home.path(), &cwd).unwrap().runs;
        assert_eq!(runs[0].outcome, RunOutcome::Failed);
        assert_eq!(runs[0].reason.as_deref(), Some("キューを保存できません"));
        assert!(root.schedule_ui.error.is_some());
        assert!(root.queue.list(&key).is_empty());
    }

    #[test]
    fn folder_permission_language_covers_scheduled_and_event_triggered_execution() {
        use hisyocode_core::ui_prefs::UiLanguage;
        let mut root = RootView::new();
        let home = tempfile::tempdir().unwrap();
        let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
        for (language, title, allow, deny) in [
            (UiLanguage::Ja, "このフォルダでアクションと AI の定期実行や、PR・Webhook・Slack などをきっかけにした自動実行を許可しますか？", "許可する", "動かさない"),
            (UiLanguage::En, "Allow automatic execution in this folder, including scheduled actions and AI tasks and automations triggered by PRs, webhooks, or Slack?", "Allow", "Don’t allow"),
        ] {
            root.fill.prefs.language = language;
            root.ask_action_permission(project.clone(), None);
            assert_eq!(root.pending_confirm.as_ref().unwrap().title, title);
            assert_eq!(i18n::ui_label(language, "許可する"), allow);
            assert_eq!(i18n::ui_label(language, "動かさない"), deny);
        }
    }

    #[gpui::test]
    fn schedule_dialog_runs_new_and_existing_conversations_and_opens_history(
        cx: &mut gpui::TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let prompt = "決めた日時の依頼";
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        root.live = LivePanel::fake(FakeScript::new("scheduled-conversation"));
        let supervisor = root.live.supervisor_handle().unwrap();
        let existing = root
            .live
            .client()
            .start(
                &ProviderId("fake".into()),
                StartParams {
                    project: None,
                    side_session: false,
                    account_profile: None,
                    cwd: cwd.clone(),
                    additional_folders: Vec::new(),
                    model: None,
                    permission_mode: PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    fork_from_native_id: None,
                    effort: None,
                    service_tier: None,
                    location: Location::Native,
                },
            )
            .unwrap();
        let mut session =
            super::super::tests::session(&existing.0, "続ける会話", TurnStatus::Completed);
        session.agent = AgentKind::Other("fake".into());
        session.cwd = Some(cwd.clone());
        let existing_key = ThreadKey::of(&session);
        root.list = SessionList::new(vec![session]);
        root.list.select(0);
        root.composer.set_draft("編集中の下書き");
        let (sent, received) = mpsc::channel();
        let _subscription = supervisor.subscribe(Arc::new(move |event| {
            if let AgentEvent::Item {
                kind: ItemKind::UserMessage,
                text,
                ..
            } = &event.event
            {
                let _ = sent.send((event.thread_id.clone(), text.clone()));
            }
        }));
        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.simulate_resize(gpui::size(px(1200.), px(1000.)));
        view.update(cx, |root, cx| {
            root.dispatch("schedule.open").unwrap();
            cx.notify();
        });
        let click = |cx: &mut gpui::VisualTestContext, selector: &str| {
            cx.run_until_parked();
            let bounds = cx
                .debug_bounds(Box::leak(selector.to_owned().into_boxed_str()))
                .unwrap_or_else(|| panic!("missing {selector}"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            cx.run_until_parked();
        };
        click(cx, "schedule-add");
        cx.simulate_keystrokes("tab");
        view.update(cx, |root, _| {
            assert!(root.schedule_ui.field.is_none());
            assert_eq!(root.schedule_ui.focused_button, Some("schedule-task-ai".into()));
        });
        cx.simulate_keystrokes("tab enter");
        view.update(cx, |root, _| assert!(!root.schedule_editor_mut().unwrap().ai));
        cx.simulate_keystrokes("shift-tab enter shift-tab");
        view.update(cx, |root, _| assert!(root.schedule_editor_mut().unwrap().ai));
        view.update(cx, |root, cx| {
            assert_eq!(root.schedule_ui.field, Some(ScheduleField::Name));
            root.set_schedule_text(ScheduleField::Name, "定期確認".into());
            root.set_schedule_text(ScheduleField::Prompt, prompt.into());
            root.set_schedule_text(ScheduleField::Model, "fake-model".into());
            cx.notify();
        });
        cx.simulate_keystrokes("shift-tab shift-tab");
        view.update(cx, |root, _| {
            assert_eq!(root.schedule_ui.focused_button, Some("schedule-cancel".into()));
        });
        cx.simulate_keystrokes("shift-tab enter");
        view.update(cx, |root, _| {
            assert_eq!(
                root.pending_confirm.as_ref().unwrap().command,
                "action.trust"
            );
        });
        click(cx, "confirm-yes");
        let job = schedule::load(home.path(), &cwd).jobs.remove(0);
        assert!(job.next_ms > crate::sidebar::now_ms());
        assert_eq!(
            schedule::registered_projects(home.path()).unwrap(),
            vec![schedule::RegisteredProject {
                cwd: cwd.clone(),
                location: Location::Native
            }]
        );
        click(cx, &format!("schedule-pause-{}", job.id));
        assert!(schedule::load(home.path(), &cwd).jobs[0].paused);
        click(cx, &format!("schedule-run-{}", job.id));
        let (created, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
        assert_eq!(text, prompt);
        assert_ne!(created, existing);
        let (_, params, _) = supervisor.start_meta(&created).unwrap();
        assert_eq!(params.model.as_deref(), Some("fake-model"));
        assert_eq!(params.permission_mode, PermissionMode::Supervised);
        assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, job.next_ms);
        let record = schedule::history(home.path(), &cwd).unwrap().runs.remove(0);
        assert_eq!(
            (record.outcome, record.thread_id.as_deref()),
            (RunOutcome::Ran, Some(created.0.as_str()))
        );
        view.update(cx, |root, _| {
            assert_eq!(root.composer.draft, "編集中の下書き")
        });
        click(cx, &format!("schedule-history-thread-{}", record.id));
        view.update(cx, |root, cx| {
            assert!(
                root.schedule_ui.dialog.is_none(),
                "{:?}",
                root.schedule_ui.error
            );
            assert_eq!(root.list.selected_session().unwrap().id.0, created.0);
            root.open_schedule_dialog().unwrap();
            cx.notify();
        });

        click(cx, &format!("schedule-pause-{}", job.id));
        assert!(!schedule::load(home.path(), &cwd).jobs[0].paused);
        view.update(cx, |root, cx| {
            root.edit_schedule(Some(&job.id));
            root.choose_schedule_thread(existing_key.clone()).unwrap();
            root.set_schedule_text(ScheduleField::Model, String::new());
            root.save_schedule(2000).unwrap();
            cx.notify();
        });
        click(cx, &format!("schedule-run-{}", job.id));
        assert_eq!(
            received.recv_timeout(Duration::from_secs(4)).unwrap(),
            (existing.clone(), prompt.into())
        );
        let record = schedule::history(home.path(), &cwd).unwrap().runs.pop().unwrap();
        assert_eq!(
            (record.outcome, record.thread_id.as_deref()),
            (RunOutcome::Ran, Some(existing.0.as_str()))
        );
        assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, job.next_ms);
        click(cx, &format!("schedule-history-thread-{}", record.id));
        view.update(cx, |root, _| {
            assert_eq!(root.selected_key(), Some(existing_key));
            assert!(root.schedule_ui.dialog.is_none());
        });

        view.update(cx, |root, _| {
            root.sidebar.now_ms = job.next_ms + schedule::GRACE_MS;
            root.poll_schedule();
        });
        let history = schedule::history(home.path(), &cwd).unwrap();
        let skipped = history.runs.last().unwrap();
        assert_eq!(skipped.outcome, RunOutcome::Skipped);
        assert!(skipped.reason.is_some());
        assert!(skipped.thread_id.is_none());
        assert_eq!(history.runs.len(), 3);
        assert!(received.try_recv().is_err());
        assert_eq!(
            schedule::load(home.path(), &cwd).jobs[0].next_ms,
            job.next_ms + schedule::GRACE_MS + 1_800_000
        );
    }
}
