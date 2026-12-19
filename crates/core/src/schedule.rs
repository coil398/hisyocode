//! フォルダでの定期実行と実行履歴。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::{agent::ProviderId, session::PermissionMode, threads::ThreadKey};

const MINUTE_MS: u64 = 60_000;
pub const GRACE_MS: u64 = 5 * MINUTE_MS;
const HISTORY_LIMIT: usize = 200;
const LOCK_WAIT: Duration = Duration::from_secs(2);
const FINISH_WAIT: Duration = Duration::from_secs(3);

fn open_lease(lease_path: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(lease_path.parent().unwrap()).map_err(|error| error.to_string())?;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lease_path)
        .map_err(|error| error.to_string())
}

pub(crate) fn try_store_lease(path: &Path) -> Result<Option<fs::File>, String> {
    let file = open_lease(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn lock_store(lease_path: &Path, wait: Duration) -> Result<fs::File, String> {
    let lease = open_lease(lease_path)?;
    let deadline = Instant::now() + wait;
    loop {
        match lease.try_lock() {
            Ok(()) => return Ok(lease),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredProject {
    pub cwd: PathBuf,
    pub location: crate::agent::location::Location,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ProjectEntry {
    Project(RegisteredProject),
    Legacy(PathBuf),
}

pub fn registered_projects(home: &Path) -> Result<Vec<RegisteredProject>, String> {
    let path = home.join(".hisyocode/schedule-projects.json");
    let _lease = lock_store(&path.with_extension("lease"), LOCK_WAIT)?;
    read_projects(&path)
}

fn read_projects(path: &Path) -> Result<Vec<RegisteredProject>, String> {
    let entries: Vec<ProjectEntry> = read_json(path)?;
    Ok(entries
        .into_iter()
        .map(|entry| match entry {
            ProjectEntry::Project(project) => project,
            ProjectEntry::Legacy(cwd) => RegisteredProject {
                cwd,
                location: crate::agent::location::Location::Native,
            },
        })
        .collect())
}

pub fn register_project(home: &Path, project: RegisteredProject) -> Result<(), String> {
    let path = home.join(".hisyocode/schedule-projects.json");
    let _lease = lock_store(&path.with_extension("lease"), LOCK_WAIT)?;
    let mut projects = read_projects(&path)?;
    if projects.contains(&project) {
        return Ok(());
    }
    projects.push(project);
    write_json(&path, &projects)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    pub const ALL: [Self; 7] = [
        Self::Mon,
        Self::Tue,
        Self::Wed,
        Self::Thu,
        Self::Fri,
        Self::Sat,
        Self::Sun,
    ];
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ScheduleSpec {
    EveryMinutes {
        every_mins: u32,
    },
    Daily {
        hour: u8,
        minute: u8,
    },
    Weekly {
        weekdays: Vec<Weekday>,
        hour: u8,
        minute: u8,
    },
    Once {
        at_ms: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TaskKind {
    Action {
        action_id: String,
    },
    Ai {
        prompt: String,
        provider: ProviderId,
        model: Option<String>,
        permission: PermissionMode,
        target_thread: Option<ThreadKey>,
        worktree: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    Run,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RunOutcome {
    Running,
    Unknown,
    Queued,
    Ran,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub id: String,
    pub job_id: String,
    pub job_name: String,
    pub at_ms: u64,
    pub outcome: RunOutcome,
    pub reason: Option<String>,
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_key: Option<ThreadKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_started: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryList {
    #[serde(default)]
    pub runs: Vec<RunRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<PendingAdvance>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PendingAdvance {
    job_id: String,
    previous_ms: u64,
    next_ms: u64,
    last_run_ms: Option<u64>,
    utc_offset: Option<i32>,
    paused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    #[serde(default)]
    pub action_id: String,
    #[serde(default)]
    pub every_mins: u32,
    pub next_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<ScheduleSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskKind>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default = "catch_up_default")]
    pub catch_up: bool,
    #[serde(default)]
    pub last_run_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset: Option<i32>,
}

fn catch_up_default() -> bool {
    true
}

impl Job {
    pub fn spec(&self) -> ScheduleSpec {
        self.spec.clone().unwrap_or(ScheduleSpec::EveryMinutes {
            every_mins: self.every_mins,
        })
    }

    pub fn task(&self) -> TaskKind {
        self.task.clone().unwrap_or_else(|| TaskKind::Action {
            action_id: self.action_id.clone(),
        })
    }

    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or_else(|| match &self.task {
            Some(TaskKind::Ai { prompt, .. }) => prompt.lines().next().unwrap_or(&self.id),
            Some(TaskKind::Action { action_id }) => action_id,
            None => &self.action_id,
        })
    }
}

#[derive(Clone, Debug)]
pub struct JobDraft {
    pub name: Option<String>,
    pub spec: ScheduleSpec,
    pub task: TaskKind,
    pub catch_up: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobList {
    #[serde(default)]
    pub jobs: Vec<Job>,
}

pub fn path(project: &Path) -> PathBuf {
    project.join(".hisyocode/schedule.json")
}

pub fn load(home: &Path, project: &Path) -> JobList {
    load_checked(home, project).unwrap_or_default()
}

pub fn load_checked(home: &Path, project: &Path) -> Result<JobList, String> {
    let _lease = lock_for_read(home, project)?;
    read_json(&path(project))
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.to_string()),
    }
}

pub fn save(home: &Path, project: &Path, list: &JobList) -> Result<(), String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    save_locked(project, list)
}

fn save_locked(project: &Path, list: &JobList) -> Result<(), String> {
    write_json(&path(project), list)
}

pub(crate) fn write_json(dest: &Path, value: &impl Serialize) -> Result<(), String> {
    let dir = dest.parent().unwrap();
    let write = || -> Result<(), Box<dyn std::error::Error>> {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut file, value)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(dest)?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    };
    write().map_err(|error| error.to_string())
}

fn history_path(project: &Path) -> PathBuf {
    project.join(".hisyocode/schedule-history.json")
}

pub(crate) fn visit_thread_references(
    home: &Path,
    mut replacement: impl FnMut(&ThreadKey) -> Option<Option<ThreadKey>>,
) -> Result<(), String> {
    // Startup only. The registry is replaced atomically, so discovery does
    // not need to create a lease just to read a missing or unchanged store.
    for RegisteredProject { cwd, location } in read_projects(&home.join(".hisyocode/schedule-projects.json"))? {
        let project = crate::terminal::ProjectDirectory::new(&cwd, location)?;
        let root = crate::project_actions::config_root(&project)?;
        let job_path = path(&root);
        let history_path = history_path(&root);
        let mut visit = |jobs: &mut JobList, history: &mut HistoryList| {
            let mut jobs_changed = false;
            let mut history_changed = false;
            jobs.jobs.retain_mut(|job| {
                if let Some(TaskKind::Ai { target_thread, .. }) = job.task.as_mut() {
                    if let Some(next) = target_thread.as_ref().and_then(&mut replacement) {
                        jobs_changed = true;
                        if let Some(next) = next {
                            *target_thread = Some(next);
                        } else {
                            // An absent AI target means launching a new thread.
                            return false;
                        }
                    }
                }
                true
            });
            for run in &mut history.runs {
                if let Some(next) = run.thread_key.as_ref().and_then(&mut replacement) {
                    run.thread_key = next;
                    history_changed = true;
                }
            }
            (jobs_changed, history_changed)
        };
        let mut jobs = read_json(&job_path)?;
        let mut history = read_json(&history_path)?;
        if visit(&mut jobs, &mut history) != (false, false) {
            let _lease = project_lease(home, &root, LOCK_WAIT)?;
            let mut jobs = read_json(&job_path)?;
            let mut history = read_json(&history_path)?;
            let (jobs_changed, history_changed) = visit(&mut jobs, &mut history);
            if jobs_changed {
                save_locked(&root, &jobs)?;
            }
            if history_changed {
                write_json(&history_path, &history)?;
            }
        }
    }
    Ok(())
}

fn owner_alive(run: &RunRecord) -> bool {
    run.pid.is_some_and(|pid| {
        if let Some(started) = &run.process_started {
            match crate::agent::process_start(pid) {
                Ok(current) => current.as_ref() == Some(started),
                Err(_) => crate::sys::pid_alive(pid),
            }
        } else {
            crate::sys::pid_alive(pid)
        }
    })
}

pub fn history(home: &Path, project: &Path) -> Result<HistoryList, String> {
    let _lease = lock_for_read(home, project)?;
    let mut history: HistoryList = read_json(&history_path(project))?;
    trim_history(&mut history);
    Ok(history)
}

// The history is written first. If the process stops between writes, replay the
// advancement before a writer can reserve this occurrence again.
fn recover_advance(project: &Path) -> Result<(), String> {
    let mut history: HistoryList = read_json(&history_path(project))?;
    let Some(pending) = history.pending.take() else {
        return Ok(());
    };
    let mut list: JobList = read_json(&path(project))?;
    if let Some(job) = list
        .jobs
        .iter_mut()
        .find(|job| job.id == pending.job_id && job.next_ms == pending.previous_ms)
    {
        job.next_ms = pending.next_ms;
        job.last_run_ms = pending.last_run_ms;
        job.utc_offset = pending.utc_offset;
        job.paused = pending.paused;
        save_locked(project, &list)?;
    }
    write_json(&history_path(project), &history)
}

fn project_lease(home: &Path, project: &Path, wait: Duration) -> Result<fs::File, String> {
    let project = project.canonicalize().map_err(|error| error.to_string())?;
    let key = Sha256::digest(project.as_os_str().as_encoded_bytes());
    lock_store(
        &home.join(".hisyocode/schedule-leases").join(format!("{key:x}.lease")),
        wait,
    )
}

fn lock_for_read(home: &Path, project: &Path) -> Result<Option<fs::File>, String> {
    if project.is_dir() {
        project_lease(home, project, LOCK_WAIT).map(Some)
    } else {
        Ok(None)
    }
}

fn lock_for_update(home: &Path, project: &Path, wait: Duration) -> Result<fs::File, String> {
    let lease = project_lease(home, project, wait)?;
    fs::create_dir_all(path(project).parent().unwrap()).map_err(|error| error.to_string())?;
    recover_advance(project)?;
    Ok(lease)
}

fn trim_history(history: &mut HistoryList) {
    // Retire abandoned runs before applying the completed history limit.
    for run in &mut history.runs {
        if run.outcome == RunOutcome::Running && !owner_alive(run) {
            run.outcome = RunOutcome::Unknown;
        }
    }
    let mut completed = 0;
    history.runs.reverse();
    history.runs.retain(|run| {
        if run.outcome == RunOutcome::Running {
            return true;
        }
        completed += 1;
        completed <= HISTORY_LIMIT
    });
    history.runs.reverse();
}

fn new_record(job: &Job, at_ms: u64, outcome: RunOutcome, reason: Option<String>) -> RunRecord {
    let pid = (outcome == RunOutcome::Running).then(std::process::id);
    RunRecord {
        id: uuid::Uuid::new_v4().to_string(),
        job_id: job.id.clone(),
        job_name: job.label().chars().take(120).collect(),
        at_ms,
        outcome,
        reason,
        thread_id: None,
        thread_key: None,
        exit_code: None,
        pid,
        process_started: pid.and_then(|pid| crate::agent::process_start(pid).ok().flatten()),
    }
}

fn append_record(
    project: &Path,
    record: &RunRecord,
    advance: Option<(&Job, &Job)>,
) -> Result<(), String> {
    let mut history: HistoryList = read_json(&history_path(project))?;
    history.runs.push(record.clone());
    trim_history(&mut history);
    history.pending = advance.map(|(before, after)| PendingAdvance {
        job_id: after.id.clone(),
        previous_ms: before.next_ms,
        next_ms: after.next_ms,
        last_run_ms: after.last_run_ms,
        utc_offset: after.utc_offset,
        paused: after.paused,
    });
    write_json(&history_path(project), &history)?;
    recover_advance(project)
}

/// Reserve the occurrence and persist its history before any external operation.
pub fn advance_due(home: &Path, project: &Path, job: &Job, now_ms: u64, observed_on_time: bool) -> Result<Option<RunRecord>, String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let list: JobList = read_json(&path(project))?;
    let Some(current) = list.jobs.iter().find(|current| *current == job) else {
        return Ok(None);
    };
    if matches!(
        current.spec,
        Some(ScheduleSpec::Daily { .. } | ScheduleSpec::Weekly { .. })
    ) && (current.utc_offset.is_none()
        || current.utc_offset != crate::sys::local_utc_offset(now_ms))
    {
        return Ok(None);
    }
    let Some(due) = evaluate_due(current, now_ms, GRACE_MS) else {
        return Ok(None);
    };
    let due = if observed_on_time { Due::Run } else { due };
    let record = match due {
        Due::Run => new_record(current, now_ms, RunOutcome::Running, None),
        Due::Skip => new_record(
            current,
            now_ms,
            RunOutcome::Skipped,
            Some("予定時刻を過ぎたためスキップしました".into()),
        ),
    };
    let mut next = current.clone();
    advance_job(&mut next, now_ms);
    if due == Due::Run {
        next.last_run_ms = Some(now_ms);
    }
    append_record(project, &record, Some((current, &next)))?;
    Ok(Some(record))
}

pub fn start_manual(home: &Path, project: &Path, job: &Job, now_ms: u64) -> Result<RunRecord, String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let list: JobList = read_json(&path(project))?;
    let current = list
        .jobs
        .iter()
        .find(|current| current.id == job.id && current.task() == job.task())
        .ok_or("予定が変更されました")?;
    let record = new_record(current, now_ms, RunOutcome::Running, None);
    let mut next = current.clone();
    next.last_run_ms = Some(now_ms);
    append_record(project, &record, Some((current, &next)))?;
    Ok(record)
}

pub fn finish_run(
    home: &Path, project: &Path,
    mut record: RunRecord,
    outcome: RunOutcome,
    reason: Option<String>,
    thread_id: Option<String>,
    thread_key: Option<ThreadKey>,
    exit_code: Option<i32>,
) -> Result<RunRecord, String> {
    let _lease = lock_for_update(home, project, FINISH_WAIT)?;
    let mut history: HistoryList = read_json(&history_path(project))?;
    let stored = history
        .runs
        .iter_mut()
        .find(|run| run.id == record.id && run.outcome == RunOutcome::Running)
        .ok_or("実行履歴が見つかりませんでした")?;
    record.outcome = outcome;
    record.reason = reason;
    record.thread_id = thread_id;
    record.thread_key = thread_key;
    record.exit_code = exit_code;
    record.pid = None;
    record.process_started = None;
    *stored = record.clone();
    trim_history(&mut history);
    write_json(&history_path(project), &history)?;
    Ok(record)
}

pub fn put(home: &Path, project: &Path, id: Option<&str>, draft: JobDraft, now_ms: u64) -> Result<Job, String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let mut list: JobList = read_json(&path(project))?;
    let previous = id
        .map(|id| {
            list.jobs
                .iter()
                .find(|job| job.id == id)
                .ok_or("予定がありません")
        })
        .transpose()?;
    let utc_offset = calendar_offset(&draft.spec, now_ms);
    let next_ms = if let Some(job) = previous.filter(|job| job.spec() == draft.spec) {
        job.next_ms
    } else {
        compute_next_ms(&draft.spec, now_ms).ok_or("実行日時を確認してください")?
    };
    let utc_offset = previous
        .filter(|job| job.spec() == draft.spec)
        .map_or(utc_offset, |job| job.utc_offset);
    let job = Job {
        id: id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned),
        action_id: match &draft.task {
            TaskKind::Action { action_id } => action_id.clone(),
            _ => String::new(),
        },
        every_mins: match draft.spec {
            ScheduleSpec::EveryMinutes { every_mins } => every_mins,
            _ => 0,
        },
        next_ms,
        spec: Some(draft.spec),
        task: Some(draft.task),
        name: draft.name,
        paused: previous.is_some_and(|job| job.paused),
        catch_up: draft.catch_up,
        last_run_ms: previous.and_then(|job| job.last_run_ms),
        utc_offset,
    };
    if let Some(index) = list.jobs.iter().position(|item| item.id == job.id) {
        list.jobs[index] = job.clone();
    } else {
        list.jobs.push(job.clone());
    }
    save_locked(project, &list)?;
    Ok(job)
}

fn next_id(list: &JobList) -> String {
    let max = list
        .jobs
        .iter()
        .filter_map(|item| {
            item.id
                .strip_prefix('s')
                .and_then(|s| s.parse::<u32>().ok())
        })
        .max()
        .unwrap_or(0);
    format!("s{}", max + 1)
}

pub fn add(home: &Path, project: &Path, action_id: &str, every_mins: u32, now_ms: u64) -> Result<Job, String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let action_id = action_id.trim();
    if action_id.is_empty() {
        return Err("アクションを入力してください".into());
    }
    if every_mins == 0 {
        return Err("間隔が不正".into());
    }
    let mut list: JobList = read_json(&path(project))?;
    let job = Job {
        id: next_id(&list),
        action_id: action_id.to_string(),
        every_mins,
        next_ms: now_ms.saturating_add(u64::from(every_mins) * MINUTE_MS),
        spec: None,
        task: None,
        name: None,
        paused: false,
        catch_up: true,
        last_run_ms: None,
        utc_offset: None,
    };
    list.jobs.push(job.clone());
    save_locked(project, &list)?;
    Ok(job)
}

/// 試験や手動実行のため、次回時刻を直接書く。
pub fn set_next(home: &Path, project: &Path, id: &str, next_ms: u64) -> Result<Job, String> {
    update_job(home, project, id, |job| job.next_ms = next_ms)
}

pub fn set_paused(home: &Path, project: &Path, id: &str, paused: bool, now_ms: u64) -> Result<Job, String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let mut list: JobList = read_json(&path(project))?;
    let job = list
        .jobs
        .iter_mut()
        .find(|job| job.id == id)
        .ok_or("予定がありません")?;
    let before = job.clone();
    job.paused = paused;
    if before.paused
        && !paused
        && (before.next_ms != 0 || before.spec.is_none())
        && before.next_ms <= now_ms
    {
        advance_job(job, now_ms);
        if matches!(job.spec(), ScheduleSpec::Once { .. }) {
            let record = new_record(
                job,
                now_ms,
                RunOutcome::Skipped,
                Some("予定時刻を過ぎたためスキップしました".into()),
            );
            append_record(project, &record, Some((&before, job)))?;
            return Ok(job.clone());
        }
    }
    let result = job.clone();
    save_locked(project, &list)?;
    Ok(result)
}

fn update_job(home: &Path, project: &Path, id: &str, update: impl FnOnce(&mut Job)) -> Result<Job, String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let mut list: JobList = read_json(&path(project))?;
    let job = list
        .jobs
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or("予定がありません")?;
    update(job);
    let out = job.clone();
    save_locked(project, &list)?;
    Ok(out)
}

pub fn remove(home: &Path, project: &Path, id: &str) -> Result<(), String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let mut list: JobList = read_json(&path(project))?;
    let before = list.jobs.len();
    list.jobs.retain(|item| item.id != id);
    if list.jobs.len() == before {
        return Err("予定がありません".into());
    }
    save_locked(project, &list)
}

pub(crate) fn remove_for_action(
    home: &Path, project: &Path,
    actions: &crate::project_actions::ActionList,
    id: &str,
) -> Result<(), String> {
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    let raw = match fs::read(path(project)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let mut list: JobList = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let count = list.jobs.len();
    list.jobs.retain(|job| match job.task() {
        TaskKind::Action { action_id } => {
            crate::project_actions::find(actions, &action_id).is_none_or(|action| action.id != id)
        }
        TaskKind::Ai { .. } => true,
    });
    if list.jobs.len() != count {
        save_locked(project, &list)?;
    }
    Ok(())
}

pub fn evaluate_due(job: &Job, now_ms: u64, grace_ms: u64) -> Option<Due> {
    if job.paused || job.next_ms > now_ms || (job.next_ms == 0 && job.spec.is_some()) {
        return None;
    }
    Some(if !job.catch_up && now_ms - job.next_ms >= grace_ms {
        Due::Skip
    } else {
        Due::Run
    })
}

pub fn due(list: &JobList, now_ms: u64) -> Vec<&Job> {
    list.jobs
        .iter()
        .filter(|job| evaluate_due(job, now_ms, GRACE_MS).is_some())
        .collect()
}

pub fn advance(home: &Path, project: &Path, id: &str, now_ms: u64) -> Result<Job, String> {
    update_job(home, project, id, |job| advance_job(job, now_ms))
}

fn calendar_offset(spec: &ScheduleSpec, now_ms: u64) -> Option<i32> {
    match spec {
        ScheduleSpec::Daily { .. } | ScheduleSpec::Weekly { .. } => {
            crate::sys::local_utc_offset(now_ms)
        }
        _ => None,
    }
}

pub fn refresh_calendar(home: &Path, project: &Path, now_ms: u64) -> Result<JobList, String> {
    let mut list = load_checked(home, project)?;
    let Some(offset) = crate::sys::local_utc_offset(now_ms) else {
        return Ok(list);
    };
    if !list
        .jobs
        .iter()
        .any(|job| needs_calendar_refresh(job, offset))
    {
        return Ok(list);
    }
    let _lease = lock_for_update(home, project, LOCK_WAIT)?;
    list = read_json(&path(project))?;
    let mut changed = false;
    for job in &mut list.jobs {
        if needs_calendar_refresh(job, offset) {
            // An already calculated DST transition can leave the due wall time unchanged.
            let already_due = job.next_ms != 0
                && job.next_ms <= now_ms
                && compute_next_ms(&job.spec(), job.next_ms - 1) == Some(job.next_ms);
            if !already_due {
                advance_job(job, now_ms);
            }
            job.utc_offset = Some(offset);
            changed = true;
        }
    }
    if changed {
        save_locked(project, &list)?;
    }
    Ok(list)
}

fn needs_calendar_refresh(job: &Job, offset: i32) -> bool {
    matches!(
        job.spec,
        Some(ScheduleSpec::Daily { .. } | ScheduleSpec::Weekly { .. })
    ) && job.utc_offset != Some(offset)
}

fn advance_job(job: &mut Job, now_ms: u64) {
    let spec = job.spec();
    let offset = calendar_offset(&spec, now_ms);
    job.next_ms = match spec {
        ScheduleSpec::Once { .. } => 0,
        _ => next_ms_with_fallback(&spec, now_ms, offset.or(job.utc_offset))
            .unwrap_or_else(|| now_ms.saturating_add(MINUTE_MS)),
    };
    job.utc_offset = offset.or(job.utc_offset);
}

pub fn compute_next_ms(spec: &ScheduleSpec, after_ms: u64) -> Option<u64> {
    next_ms_with_fallback(spec, after_ms, calendar_offset(spec, after_ms))
}

fn next_ms_with_fallback(spec: &ScheduleSpec, after_ms: u64, fallback: Option<i32>) -> Option<u64> {
    let offset = |at_ms| crate::sys::local_utc_offset(at_ms).or(fallback).or(Some(0));
    match spec {
        ScheduleSpec::EveryMinutes { every_mins } if *every_mins > 0 => {
            after_ms.checked_add(u64::from(*every_mins) * MINUTE_MS)
        }
        ScheduleSpec::Once { at_ms } => (*at_ms > after_ms).then_some(*at_ms),
        ScheduleSpec::Daily { hour, minute } => {
            next_calendar_ms(after_ms, &Weekday::ALL, *hour, *minute, offset)
        }
        ScheduleSpec::Weekly {
            weekdays,
            hour,
            minute,
        } => next_calendar_ms(after_ms, weekdays, *hour, *minute, offset),
        _ => None,
    }
}

fn next_calendar_ms(
    after_ms: u64,
    weekdays: &[Weekday],
    hour: u8,
    minute: u8,
    offset: impl Fn(u64) -> Option<i32>,
) -> Option<u64> {
    if hour >= 24 || minute >= 60 || weekdays.is_empty() {
        return None;
    }
    let local = i64::try_from(after_ms / 1000).ok()? + i64::from(offset(after_ms)?);
    let today = local.div_euclid(86_400);
    // Allow a second week when the next matching local time lands in a DST gap.
    (today..=today + 14)
        .filter(|day| weekdays.contains(&Weekday::ALL[(day + 3).rem_euclid(7) as usize]))
        .filter_map(|day| {
            local_instant(
                day * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60,
                &offset,
            )
        })
        .find(|at_ms| *at_ms > after_ms)
}

fn local_instant(local: i64, offset: &impl Fn(u64) -> Option<i32>) -> Option<u64> {
    // Check offsets on both sides of a clock change and round-trip the local time.
    // A missing wall time is skipped. A repeated wall time uses its first occurrence.
    [-86_400, 0, 86_400]
        .into_iter()
        .filter_map(|delta| {
            let probe = u64::try_from((local + delta).max(0))
                .ok()?
                .checked_mul(1000)?;
            let difference = offset(probe)?;
            let at_ms = u64::try_from(local - i64::from(difference))
                .ok()?
                .checked_mul(1000)?;
            (offset(at_ms) == Some(difference)).then_some(at_ms)
        })
        .min()
}

pub fn parse_local_datetime(date: &str, hour: u8, minute: u8) -> Option<u64> {
    let day = crate::sys::civil_day(date)?;
    if hour >= 24 || minute >= 60 {
        return None;
    }
    local_instant(
        day * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60,
        &crate::sys::local_utc_offset,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_due_advance() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let job = add(&dir, &dir, "a1", 10, 1_000).unwrap();
        assert_eq!(job.next_ms, 1_000 + 10 * 60_000);
        assert!(due(&load(&dir, &dir), 1_000).is_empty());
        set_next(&dir, &dir, &job.id, 50).unwrap();
        assert_eq!(due(&load(&dir, &dir), 50).len(), 1);
        let advanced = advance(&dir, &dir, &job.id, 50).unwrap();
        assert!(advanced.next_ms > 50);
        remove(&dir, &dir, &job.id).unwrap();
        assert!(load(&dir, &dir).jobs.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn schedule_calendar_uses_local_weekdays_and_dst() {
        let day = |date| crate::sys::civil_day(date).unwrap() as u64 * 86_400_000;
        let after = day("2026-12-07") + 7 * 60 * MINUTE_MS; // Monday 09:00 UTC+02.
        let utc_plus_two = |_| Some(7200);
        assert_eq!(
            next_calendar_ms(after - 1, &Weekday::ALL, 9, 0, utc_plus_two),
            Some(after)
        );
        assert_eq!(
            next_calendar_ms(after, &Weekday::ALL, 9, 0, utc_plus_two),
            Some(after + 86_400_000)
        );
        assert_eq!(
            next_calendar_ms(after, &[Weekday::Mon, Weekday::Wed], 9, 0, utc_plus_two),
            Some(after + 2 * 86_400_000)
        );
        let spring = day("2026-03-29") + 60 * MINUTE_MS;
        let spring_offset = |at| Some(if at < spring { 3600 } else { 7200 });
        assert_eq!(
            next_calendar_ms(spring - 1, &[Weekday::Sun], 2, 30, spring_offset),
            Some(day("2026-04-05") + 30 * MINUTE_MS)
        );
        let autumn = day("2026-10-25") + 60 * MINUTE_MS;
        let autumn_offset = |at| Some(if at < autumn { 7200 } else { 3600 });
        assert_eq!(
            next_calendar_ms(autumn - 60 * MINUTE_MS, &Weekday::ALL, 2, 30, autumn_offset),
            Some(autumn - 30 * MINUTE_MS)
        );
        assert_eq!(
            next_calendar_ms(autumn, &Weekday::ALL, 2, 30, autumn_offset),
            Some(day("2026-10-26") + 90 * MINUTE_MS)
        );
        assert!(parse_local_datetime("2026-02-29", 9, 0).is_none());
        let local = parse_local_datetime("2026-12-09", 9, 0).unwrap();
        assert_eq!(
            compute_next_ms(&ScheduleSpec::Daily { hour: 9, minute: 0 }, local - 1),
            Some(local)
        );
        assert_eq!(
            compute_next_ms(
                &ScheduleSpec::Weekly {
                    weekdays: vec![Weekday::Wed],
                    hour: 9,
                    minute: 0
                },
                local - 1
            ),
            Some(local)
        );
        assert_eq!(
            compute_next_ms(&ScheduleSpec::Once { at_ms: local }, local - 1),
            Some(local)
        );
        assert_eq!(
            compute_next_ms(&ScheduleSpec::Once { at_ms: local }, local),
            None
        );
        assert_eq!(
            compute_next_ms(&ScheduleSpec::EveryMinutes { every_mins: 12 }, after),
            Some(after + 12 * MINUTE_MS)
        );
    }

    #[test]
    fn schedule_due_respects_pause_grace_catch_up_and_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let folder = project.as_path();
        let draft = |spec, catch_up| JobDraft {
            name: None,
            spec,
            task: TaskKind::Action {
                action_id: "check".into(),
            },
            catch_up,
        };
        let once = put(
            &home, folder,
            None,
            draft(ScheduleSpec::Once { at_ms: 1000 }, false),
            0,
        )
        .unwrap();
        assert_eq!(evaluate_due(&once, 999, 100), None);
        assert_eq!(evaluate_due(&once, 1099, 100), Some(Due::Run));
        assert_eq!(evaluate_due(&once, 1100, 100), Some(Due::Skip));
        let paused = set_paused(&home, folder, &once.id, true, 999).unwrap();
        assert_eq!(evaluate_due(&paused, 1200, 100), None);
        let resumed = set_paused(&home, folder, &once.id, false, 1200).unwrap();
        assert_eq!(evaluate_due(&resumed, 1200, 100), None);
        assert!(advance_due(&home, folder, &resumed, 1200, false).unwrap().is_none());
        let recorded = history(&home, folder).unwrap().runs;
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].outcome, RunOutcome::Skipped);
        let completed = &load(&home, folder).jobs[0];
        assert_eq!(completed.next_ms, 0);
        assert_eq!(evaluate_due(completed, 1300, 100), None);
        let interval = put(
            &home, folder,
            None,
            draft(ScheduleSpec::EveryMinutes { every_mins: 1 }, true),
            0,
        )
        .unwrap();
        let now = 10 * MINUTE_MS;
        assert_eq!(evaluate_due(&interval, now, GRACE_MS), Some(Due::Run));
        set_paused(&home, folder, &interval.id, true, 0).unwrap();
        let next = set_paused(&home, folder, &interval.id, false, now).unwrap();
        assert_eq!(next.next_ms, now + MINUTE_MS);
        assert_eq!(evaluate_due(&next, now, GRACE_MS), None);
    }

    #[test]
    fn schedule_loads_legacy_jobs_and_keeps_last_200_records() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let folder = project.as_path();
        fs::create_dir(folder.join(".hisyocode")).unwrap();
        fs::write(
            path(folder),
            r#"{"jobs":[{"id":"s1","actionId":"a1","everyMins":10,"nextMs":600000}]}"#,
        )
        .unwrap();
        let job = load(&home, folder).jobs.remove(0);
        assert_eq!(
            job.task(),
            TaskKind::Action {
                action_id: "a1".into()
            }
        );
        assert_eq!(job.spec(), ScheduleSpec::EveryMinutes { every_mins: 10 });
        assert_eq!(evaluate_due(&job, 4_000_000, GRACE_MS), Some(Due::Run));
        assert!(!job.paused);
        let record = start_manual(&home, folder, &job, 205).unwrap();
        let lease = lock_for_update(&home, folder, LOCK_WAIT).unwrap();
        for n in 0..205 {
            let skipped = new_record(&job, n, RunOutcome::Skipped, Some("late".into()));
            append_record(folder, &skipped, None).unwrap();
        }
        drop(lease);
        let before = history(&home, folder).unwrap();
        assert_eq!(before.runs.len(), HISTORY_LIMIT + 1);
        assert_eq!(before.runs.first(), Some(&record));
        let record = finish_run(
            &home, folder,
            record,
            RunOutcome::Ran,
            None,
            Some("thread".into()),
            None,
            None,
        )
        .unwrap();
        let history = history(&home, folder).unwrap();
        assert_eq!(history.runs.len(), HISTORY_LIMIT);
        assert_eq!(history.runs[0].at_ms, 5);
        assert_eq!(record.outcome, RunOutcome::Ran);
        assert_eq!(load(&home, folder).jobs[0].last_run_ms, Some(205));
        assert_eq!(load(&home, folder).jobs[0].next_ms, 600000);
    }

    #[test]
    fn schedule_calendar_recomputes_after_offset_change_and_pause() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let folder = project.as_path();
        let now = 1_800_000_000_000;
        let offset = crate::sys::local_utc_offset(now).unwrap();
        for spec in [
            ScheduleSpec::Daily {
                hour: 9,
                minute: 15,
            },
            ScheduleSpec::Weekly {
                weekdays: vec![Weekday::Mon],
                hour: 9,
                minute: 15,
            },
        ] {
            let job = put(
                &home, folder,
                None,
                JobDraft {
                    name: None,
                    spec: spec.clone(),
                    task: TaskKind::Action {
                        action_id: "check".into(),
                    },
                    catch_up: true,
                },
                now,
            )
            .unwrap();
            update_job(&home, folder, &job.id, |job| {
                job.utc_offset = Some(offset + 3600);
                job.next_ms -= 3_600_000;
            })
            .unwrap();
            let refreshed = refresh_calendar(&home, folder, now).unwrap();
            let job = refreshed
                .jobs
                .iter()
                .find(|current| current.id == job.id)
                .unwrap();
            assert_eq!(job.utc_offset, Some(offset));
            assert_eq!(job.next_ms, compute_next_ms(&spec, now).unwrap());

            set_paused(&home, folder, &job.id, true, now).unwrap();
            let late = job.next_ms + MINUTE_MS;
            let resumed = set_paused(&home, folder, &job.id, false, late).unwrap();
            assert_eq!(resumed.next_ms, compute_next_ms(&spec, late).unwrap());
        }
    }

    #[test]
    fn schedule_reservation_recovers_history_written_before_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let folder = project.as_path();
        let job = put(
            &home, folder,
            None,
            JobDraft {
                name: None,
                spec: ScheduleSpec::Once { at_ms: 1 },
                task: TaskKind::Action {
                    action_id: "check".into(),
                },
                catch_up: true,
            },
            0,
        )
        .unwrap();
        let mut record = new_record(&job, 2, RunOutcome::Running, None);
        record.pid = None;
        write_json(
            &history_path(folder),
            &HistoryList {
                runs: vec![record],
                pending: Some(PendingAdvance {
                    job_id: job.id.clone(),
                    previous_ms: 1,
                    next_ms: 0,
                    last_run_ms: Some(2),
                    utc_offset: None,
                    paused: false,
                }),
            },
        )
        .unwrap();

        assert_eq!(
            history(&home, folder).unwrap().runs[0].outcome,
            RunOutcome::Unknown
        );
        assert!(advance_due(&home, folder, &job, 3, false).unwrap().is_none());
        assert_eq!(load(&home, folder).jobs[0].next_ms, 0);
        assert_eq!(history(&home, folder).unwrap().runs.len(), 1);
    }

    #[test]
    fn schedule_concurrent_processes_create_one_run() {
        const CHILD_PROJECT: &str = "HISYOCODE_SCHEDULE_TEST_CHILD_PROJECT";
        if let Some(folder) = std::env::var_os(CHILD_PROJECT) {
            let folder = Path::new(&folder);
            let home = folder.with_file_name("home");
            let job = load_checked(&home, folder).unwrap().jobs.remove(0);
            advance_due(&home, folder, &job, MINUTE_MS, false).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let folder = project.as_path();
        let job = add(&home, folder, "check", 1, 0).unwrap();
        let child = crate::sys::cmd(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "schedule::tests::schedule_concurrent_processes_create_one_run",
            ])
            .env(CHILD_PROJECT, folder)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let result = advance_due(&home, folder, &job, MINUTE_MS, false);
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let history = history(&home, folder).unwrap();
        assert_eq!(history.runs.len(), 1);
        assert_eq!(
            history.runs[0].outcome,
            if result.unwrap().is_some() {
                RunOutcome::Running
            } else {
                RunOutcome::Unknown
            }
        );
    }

    #[test]
    fn schedule_lease_stays_in_home_and_finish_waits_for_writer() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let job = add(&home, &project, "check", 1, 0).unwrap();
        let record = start_manual(&home, &project, &job, 1).unwrap();
        let lease = project_lease(&home, &project, LOCK_WAIT).unwrap();
        let store = path(&project);
        assert!(!store.with_extension("lease").exists());
        let leases = fs::read_dir(home.join(".hisyocode/schedule-leases"))
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].path().extension().unwrap(), "lease");
        assert_eq!(leases[0].path().file_stem().unwrap().len(), 64);
        std::thread::scope(|scope| {
            let (started, ready) = std::sync::mpsc::channel();
            let home = &home;
            let project = &project;
            let finish = scope.spawn(move || {
                started.send(()).unwrap();
                finish_run(home, project, record, RunOutcome::Ran, None, None, None, None)
            });
            ready.recv().unwrap();
            std::thread::sleep(Duration::from_millis(180));
            drop(lease);
            assert_eq!(finish.join().unwrap().unwrap().outcome, RunOutcome::Ran);
        });
    }

    #[test]
    fn schedule_history_recognizes_live_owner_in_another_process() {
        use std::io::BufRead;
        use std::process::Stdio;
        const CHILD_PROJECT: &str = "HISYOCODE_SCHEDULE_OWNER_TEST_PROJECT";
        if let Some(folder) = std::env::var_os(CHILD_PROJECT) {
            let project = Path::new(&folder);
            let home = project.with_file_name("home");
            let job = load_checked(&home, project).unwrap().jobs.remove(0);
            start_manual(&home, project, &job, 1).unwrap();
            println!("schedule-owner-ready");
            std::io::stdin().lock().read_line(&mut String::new()).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        add(&home, &project, "check", 1, 0).unwrap();
        let mut child = crate::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", "schedule::tests::schedule_history_recognizes_live_owner_in_another_process", "--nocapture"])
            .env(CHILD_PROJECT, &project)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        assert!((&mut stdout).lines().any(|line| line.unwrap() == "schedule-owner-ready"));
        let running = history(&home, &project);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        let record = running.unwrap().runs.remove(0);
        assert_eq!(record.pid, Some(child.id()));
        assert_eq!(record.outcome, RunOutcome::Running);
        assert_eq!(history(&home, &project).unwrap().runs[0].outcome, RunOutcome::Unknown);
    }

    #[test]
    fn schedule_registry_loads_legacy_paths_and_preserves_wsl() {
        use crate::agent::location::Location;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::create_dir(home.join(".hisyocode")).unwrap();
        fs::write(
            home.join(".hisyocode/schedule-projects.json"),
            r#"["/native"]"#,
        )
        .unwrap();
        let wsl = RegisteredProject {
            cwd: "/work".into(),
            location: Location::Wsl {
                distro: "Ubuntu".into(),
            },
        };
        register_project(home, wsl.clone()).unwrap();
        assert_eq!(
            registered_projects(home).unwrap(),
            [
                RegisteredProject {
                    cwd: "/native".into(),
                    location: Location::Native
                },
                wsl,
            ]
        );
    }

    #[test]
    fn rejects_bad_input() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        assert_eq!(
            add(&dir, &dir, "", 10, 0).unwrap_err(),
            "アクションを入力してください"
        );
        assert_eq!(add(&dir, &dir, "a1", 0, 0).unwrap_err(), "間隔が不正");
        let _ = fs::remove_dir_all(&dir);
    }
}
