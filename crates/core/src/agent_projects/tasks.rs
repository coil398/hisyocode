//! プロジェクトの調整役と仕事の記録。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{AgentProject, accounts, read_json, save_json, transact};
use crate::agent::{
    AgentError, ProjectLaunch, ProviderId, StartParams, Supervisor, ThreadId, delegate, launch,
    location::Location,
};
use crate::session::{PermissionMode, Timestamp};
use crate::terminal::ProjectDirectory;
use crate::threads::ThreadKey;
use crate::usage::usage_history::LimitCache;
use crate::project::work_split::UuidString;

const FILE: &str = "tasks.json";
const TASK_NOT_FOUND: &str = "仕事が見つかりません";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    pub coordinator: Option<ThreadKey>,
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub sending: Option<Sending>,
    #[serde(default)]
    pub delivery_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sending {
    pub coordinator: ThreadId,
    pub after_seq: u64,
    pub text: String,
    pub reports: Vec<(UuidString, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub seq: u64,
    #[serde(default)]
    pub at_ms: Timestamp,
    pub outcome: ReportOutcome,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReportOutcome {
    Completed,
    Failed,
    UsageLimit,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: UuidString,
    pub title: String,
    pub prompt: String,
    pub launch: TaskLaunch,
    pub thread: Option<ThreadId>,
    pub state: TaskState,
    #[serde(default)]
    pub seen: u64,
    #[serde(default)]
    pub reports: Vec<Report>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) reported_before_start: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Proposed,
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BoardStatus {
    Attention,
    Running,
    Starting,
    Proposed,
    Report,
    Idle,
    Closed,
}

impl BoardStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Attention => "要対応",
            Self::Running => "実行中",
            Self::Starting => "開始しています",
            Self::Proposed => "提案",
            Self::Report => "報告あり",
            Self::Idle => "待機中",
            Self::Closed => "終了",
        }
    }

    fn from_task(task: &Task, activity: &TaskActivity) -> Self {
        if activity.starting {
            return Self::Starting;
        }
        match task.state {
            TaskState::Closed => Self::Closed,
            TaskState::Proposed => Self::Proposed,
            TaskState::Open if activity.status == Some(ThreadActivity::Attention) => Self::Attention,
            TaskState::Open if activity.status == Some(ThreadActivity::Running) => Self::Running,
            TaskState::Open if activity.interrupted || task.reports.last().is_some_and(|report| {
                matches!(report.outcome, ReportOutcome::Failed | ReportOutcome::UsageLimit | ReportOutcome::Interrupted)
            }) => Self::Attention,
            TaskState::Open if !task.reports.is_empty() => Self::Report,
            TaskState::Open => Self::Idle,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadActivity {
    Attention,
    Running,
}

#[derive(Clone, Debug, Default)]
pub struct TaskActivity {
    pub key: Option<ThreadKey>,
    pub status: Option<ThreadActivity>,
    pub interrupted: bool,
    pub starting: bool,
    pub updated_at: Option<Timestamp>,
}

pub struct BoardRow<'a> {
    pub task: &'a Task,
    pub key: Option<ThreadKey>,
    pub status: BoardStatus,
    pub updated_at: Timestamp,
}

pub fn board_rows(board: &Board, mut activity: impl FnMut(&Task) -> TaskActivity) -> Vec<BoardRow<'_>> {
    let mut rows: Vec<_> = board.tasks.iter().map(|task| {
        let activity = activity(task);
        BoardRow {
            task,
            status: BoardStatus::from_task(task, &activity),
            key: activity.key,
            updated_at: task.updated_at.max(activity.updated_at.unwrap_or_default()),
        }
    }).collect();
    rows.sort_by_key(|row| (row.status, std::cmp::Reverse(row.updated_at)));
    rows
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLaunch {
    pub provider: ProviderId,
    pub account: Option<String>,
    #[serde(default)]
    pub auto_account: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission: PermissionMode,
    pub location: Location,
    pub folder: PathBuf,
    pub additional_folders: Vec<String>,
    pub worktree: bool,
}

#[derive(Debug)]
pub struct TaskRequest {
    pub title: String,
    pub prompt: String,
    pub launch: TaskLaunch,
}

#[derive(Debug)]
pub enum StartTask {
    New(TaskRequest),
    Proposed(UuidString),
}

impl TaskRequest {
    fn into_task(self) -> Task {
        let now = crate::storage::now_ms();
        Task {
            id: UuidString::new_v4(),
            title: self.title,
            prompt: self.prompt,
            launch: self.launch,
            thread: None,
            state: TaskState::Proposed,
            seen: 0,
            reports: Vec::new(),
            reported_before_start: false,
            created_at: now,
            updated_at: now,
        }
    }
}

pub fn load(home: &Path, project: &UuidString) -> Result<Board, String> {
    Ok(
        read_json(&super::directory(home).join(project.to_string()).join(FILE))?
            .unwrap_or_default(),
    )
}

fn edit<T>(
    home: &Path,
    project: &UuidString,
    change: impl FnOnce(&mut Board) -> Result<T, String>,
) -> Result<T, String> {
    edit_if_changed(home, project, |board| {
        change(board).map(|result| (result, true))
    })
}

pub(super) fn edit_if_changed<T>(
    home: &Path,
    project: &UuidString,
    change: impl FnOnce(&mut Board) -> Result<(T, bool), String>,
) -> Result<T, String> {
    edit_with_project(home, project, |_, board| change(board))
}

fn edit_with_project<T>(
    home: &Path,
    project: &UuidString,
    change: impl FnOnce(&AgentProject, &mut Board) -> Result<(T, bool), String>,
) -> Result<T, String> {
    transact(home, |dir| {
        let config = super::load(home, project)?.ok_or("プロジェクトが見つかりません")?;
        let mut board = load(home, project)?;
        let (result, changed) = change(&config, &mut board)?;
        if changed {
            save_json(&dir.join(project.to_string()), FILE, &board)?;
        }
        Ok(result)
    })
}

pub(crate) fn visit_coordinator(
    home: &Path, project: &UuidString, mut visit: impl FnMut(&mut Option<ThreadKey>) -> bool,
) -> Result<(), String> {
    if visit(&mut load(home, project)?.coordinator) {
        edit_if_changed(home, project, |board| Ok(((), visit(&mut board.coordinator))))?;
    }
    Ok(())
}

/// プロジェクトの調整役を `thread` にする。前の調整役は普通のスレッドに戻る。
/// 役割が変わったスレッドには、次の依頼で最新の指示が届く。
pub fn set_coordinator(home: &Path, project: &UuidString, thread: ThreadKey) -> Result<(), String> {
    transact(home, |dir| {
        super::load(home, project)?.ok_or("プロジェクトが見つかりません")?;
        let mut board = load(home, project)?;
        let mut members = super::members(home)?;
        let mut changed = false;
        for (key, member) in &mut members {
            let coordinator = *key == thread;
            if member.project.as_ref() == Some(project) && member.coordinator != coordinator {
                member.coordinator = coordinator;
                member.delivered = None;
                changed = true;
            }
        }
        if changed {
            save_json(dir, "members.json", &members)?;
        }
        board.coordinator = Some(thread);
        save_json(&dir.join(project.to_string()), FILE, &board)
    })
}

pub fn propose(home: &Path, project: &UuidString, request: TaskRequest) -> Result<Task, String> {
    edit(home, project, |board| {
        let task = request.into_task();
        board.tasks.push(task.clone());
        Ok(task)
    })
}

pub fn close(home: &Path, project: &UuidString, id: &UuidString) -> Result<Task, String> {
    edit(home, project, |board| {
        let task = board
            .tasks
            .iter_mut()
            .find(|task| &task.id == id)
            .ok_or(TASK_NOT_FOUND)?;
        if task.state != TaskState::Closed || !task.reports.is_empty() {
            task.state = TaskState::Closed;
            task.reports.clear();
            task.updated_at = crate::storage::now_ms();
        }
        Ok(task.clone())
    })
}

pub fn reopen_for_send(
    supervisor: &Supervisor,
    home: &Path,
    project: &UuidString,
    id: &UuidString,
) -> Result<(ThreadId, bool), String> {
    edit_if_changed(home, project, |board| {
        let task = board.tasks.iter_mut().find(|task| &task.id == id).ok_or(TASK_NOT_FOUND)?;
        let thread = task.thread.clone().ok_or("まだ始めていません")?;
        let reopened = task.state == TaskState::Closed;
        if reopened {
            task.seen = match supervisor.last_event_seq(&thread).map_err(|error| error.to_string())? {
                Some(seq) => seq,
                None => crate::events::load(home, thread.as_str())?.last().map_or(0, |event| event.seq),
            };
            task.state = TaskState::Open;
            task.updated_at = crate::storage::now_ms();
        }
        Ok(((thread, reopened), reopened))
    })
}

pub fn cancel(home: &Path, project: &UuidString, id: &UuidString) -> Result<(), String> {
    edit(home, project, |board| {
        let index = board
            .tasks
            .iter()
            .position(|task| &task.id == id)
            .ok_or(TASK_NOT_FOUND)?;
        if board.tasks[index].state != TaskState::Proposed {
            return Err("取り消せるのは提案だけです".into());
        }
        board.tasks.remove(index);
        Ok(())
    })
}

pub fn start(
    supervisor: &Supervisor,
    home: &Path,
    project: &UuidString,
    request: StartTask,
) -> Result<Task, AgentError> {
    let thread = supervisor.reserve_thread_id()?;
    let (task, previous, coordinator) = edit_with_project(home, project, |config, board| {
        let (mut task, previous) = match request {
            StartTask::New(request) => (request.into_task(), None),
            StartTask::Proposed(id) => {
                let task = board
                    .tasks
                    .iter()
                    .find(|task| task.id == id)
                    .ok_or(TASK_NOT_FOUND)?;
                if task.state != TaskState::Proposed {
                    return Err("始められるのは提案だけです".into());
                }
                (task.clone(), Some(task.clone()))
            }
        };
        let spec = &mut task.launch;
        if spec.auto_account {
            if let Some(allowed) = config.accounts.get(spec.provider.as_str()) {
                select_launch_account(home, spec, allowed);
            }
        }
        task.thread = Some(thread.clone());
        task.state = TaskState::Open;
        task.updated_at = crate::storage::now_ms();
        if let Some(saved) = board.tasks.iter_mut().find(|saved| saved.id == task.id) {
            *saved = task.clone();
        } else {
            board.tasks.push(task.clone());
        }
        Ok(((task, previous, board.coordinator.clone()), true))
    }).map_err(|message| AgentError::Io { message })?;

    let timer = std::time::Instant::now();
    let project_id = project.to_string();
    let task_id = task.id.to_string();
    crate::dlog::kv(
        "agent_projects.task_start",
        &[
            ("project", &project_id),
            ("task", &task_id),
            ("thread", thread.as_str()),
            ("provider", task.launch.provider.as_str()),
        ],
    );
    if let Err(error) = launch_task(supervisor, home, &project_id, &task, &thread, coordinator) {
        crate::dlog::err(
            "agent_projects.task_start",
            &format!("project={project_id} task={task_id} thread={thread:?} {error}"),
        );
        if let AgentError::SupervisorOutcomeUnknown { message } = error {
            return Err(AgentError::SupervisorOutcomeUnknown {
                message: format!("{message}（仕事 {task_id} / スレッド {thread}）", thread = thread.as_str()),
            });
        }
        let rollback = edit(home, project, |board| {
            let index = board
                .tasks
                .iter()
                .position(|saved| saved.id == task.id && saved.thread.as_ref() == Some(&thread))
                .ok_or(TASK_NOT_FOUND)?;
            if let Some(previous) = previous {
                board.tasks[index] = previous;
            } else {
                board.tasks.remove(index);
            }
            Ok(())
        });
        return Err(match rollback {
            Ok(()) => error,
            Err(rollback) => AgentError::Io { message: format!("{error}（仕事の記録を戻せませんでした: {rollback}）") },
        });
    }
    crate::dlog::kv(
        "agent_projects.task_started",
        &[
            ("project", &project_id),
            ("task", &task_id),
            ("thread", thread.as_str()),
            ("elapsed_ms", &timer.elapsed().as_millis().to_string()),
        ],
    );
    Ok(task)
}

fn select_launch_account(home: &Path, spec: &mut TaskLaunch, allowed: &[String]) {
    if allowed.is_empty() {
        return;
    }
    let limits = LimitCache::load(home);
    if let Some(selection) = accounts::choose(
        allowed,
        &limits.local,
        &spec.location,
        &spec.provider,
        spec.model.as_deref(),
        crate::storage::now_ms(),
    ) {
        let selected = &allowed[selection.index];
        spec.account = (!selected.is_empty()).then(|| selected.clone());
        crate::dlog::kv(
            "agent_projects.account_selected",
            &[
                ("position", &(selection.index + 1).to_string()),
                ("candidates", &allowed.len().to_string()),
                ("all_limited", &selection.all_limited.to_string()),
            ],
        );
    }
}

fn launch_task(
    supervisor: &Supervisor,
    home: &Path,
    project: &str,
    task: &Task,
    thread: &ThreadId,
    coordinator: Option<ThreadKey>,
) -> Result<(), AgentError> {
    let spec = &task.launch;
    let worktree = if spec.worktree {
        Some(
            delegate::prepare_worktree_with_setup_in(
                home,
                &spec.location,
                &spec.folder,
                &task.prompt,
                None,
                None,
            )
            .map_err(|error| AgentError::Io { message: match error {
                delegate::WorktreePrepareError::Create(message) => message,
                delegate::WorktreePrepareError::Setup(failure) => {
                    delegate::cleanup_failed_worktree_setup(home, &spec.location, failure)
                        .to_string()
                }
            } })?,
        )
    } else {
        None
    };
    let cwd = worktree
        .as_ref()
        .map_or(&spec.folder, |(folder, _, _, _)| folder);
    let started = launch::start_thread(
        supervisor,
        home,
        &spec.provider,
        StartParams {
            project: Some(ProjectLaunch {
                id: project.to_owned(),
                coordinator: false,
                instructions: None,
            }),
            side_session: false,
            account_profile: spec.account.clone(),
            cwd: cwd.clone(),
            additional_folders: spec.additional_folders.clone(),
            model: spec.model.clone(),
            permission_mode: spec.permission.clone(),
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: spec.effort.clone(),
            service_tier: None,
            location: spec.location.clone(),
        },
        task.prompt.clone(),
        Some(&task.title),
        Some(thread.clone()),
        coordinator,
    );
    started.map(drop).map_err(|error| {
        if matches!(error, AgentError::SupervisorOutcomeUnknown { .. }) {
            return error;
        }
        if let Some((path, branch, true, prepared)) = worktree {
            let cleanup =
                ProjectDirectory::new(&spec.folder, spec.location.clone()).and_then(|source| {
                    delegate::cleanup_transfer_worktree(
                        home,
                        &source,
                        &path,
                        prepared.branch_created.then_some(branch.as_str()),
                    )
                });
            if let Err(cleanup) = cleanup {
                return AgentError::Io { message: format!("{error}（worktree の後始末にも失敗しました: {cleanup}）") };
            }
        }
        error
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        Adapter, AgentEvent, Availability, Capabilities, FakeAdapter, FakeScript, Live,
    };
    use std::sync::{Arc, Mutex, mpsc};

    fn project(home: &Path) -> UuidString {
        super::super::create(
            home,
            "課題".into(),
            String::new(),
            "プロジェクトの指示".into(),
            vec![],
        )
        .unwrap()
        .id
    }

    fn request(folder: &Path, worktree: bool) -> TaskRequest {
        TaskRequest {
            title: "仕事の題名".into(),
            prompt: "作業を確認する".into(),
            launch: TaskLaunch {
                provider: ProviderId("fake".into()),
                account: None,
                auto_account: false,
                model: None,
                effort: None,
                permission: PermissionMode::Supervised,
                location: Location::Native,
                folder: folder.to_owned(),
                additional_folders: vec![],
                worktree,
            },
        }
    }

    #[test]
    fn start_from_proposal_saves_the_thread_in_its_project() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let id = project(home);
        let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new(
            "native-task",
        )))]);
        crate::event_replay::persist_supervised(home.to_owned(), &sup);
        let proposal = propose(home, &id, request(home, false)).unwrap();
        let recorded = Arc::new(Mutex::new(None));
        let observed = Arc::clone(&recorded);
        let observer_home = home.to_owned();
        let observer_project = id.clone();
        sup.subscribe(Arc::new(move |event| {
            if matches!(event.event, AgentEvent::Started { .. }) {
                *observed.lock().unwrap() = Some(load(&observer_home, &observer_project).unwrap());
            }
        }));
        let task = start(&sup, home, &id, StartTask::Proposed(proposal.id.clone())).unwrap();

        assert_eq!(task.id, proposal.id);
        assert_eq!(task.state, TaskState::Open);
        assert_eq!(
            recorded.lock().unwrap().as_ref().unwrap().tasks,
            [task.clone()]
        );
        let key = ThreadKey::for_runtime("fake", task.thread.as_ref().unwrap().as_str());
        let member = &super::super::members(home).unwrap()[&key];
        assert_eq!(member.project.as_ref(), Some(&id));
        assert!(!member.coordinator);
        assert_eq!(sup.list()[0].parent, None);
        let meta = crate::threads::MetaStore::load(home).unwrap();
        assert_eq!(meta.threads[&key].title.as_deref(), Some("仕事の題名"));
        assert_eq!(meta.threads[&key].launched_by, None);
        let coordinator = ThreadKey::for_runtime("codex", "h-coordinator");
        set_coordinator(home, &id, coordinator.clone()).unwrap();
        let reported = start(&sup, home, &id, StartTask::New(request(home, false))).unwrap();
        let reported_key = ThreadKey::for_runtime("fake", reported.thread.as_ref().unwrap().as_str());
        let meta = crate::threads::MetaStore::load(home).unwrap();
        assert_eq!(meta.threads[&reported_key].launched_by.as_ref(), Some(&coordinator));
        assert!(sup.list().iter().all(|info| info.parent.is_none() && !info.delegated));
        edit(home, &id, |board| {
            board.tasks.retain(|task| task.id != reported.id);
            Ok(())
        }).unwrap();
        assert!(cancel(home, &id, &task.id).is_err());
        assert_eq!(close(home, &id, &task.id).unwrap().state, TaskState::Closed);
        let canceled = propose(home, &id, request(home, false)).unwrap();
        cancel(home, &id, &canceled.id).unwrap();
        assert_eq!(load(home, &id).unwrap().tasks.len(), 1);
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = crate::sys::cmd("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn repo(root: &Path) -> PathBuf {
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("tracked"), "fixture").unwrap();
        git(&repo, &["add", "tracked"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-qm",
                "initial",
            ],
        );
        repo
    }

    #[test]
    fn task_starts_in_the_prepared_worktree_with_the_source_saved() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let repo = repo(home);
        std::fs::write(repo.join(".worktreeinclude"), "included.txt\n").unwrap();
        std::fs::write(repo.join("included.txt"), "copied").unwrap();
        let id = project(home);
        let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new(
            "native-worktree",
        )))]);
        crate::event_replay::persist_supervised(home.to_owned(), &sup);
        let task = start(&sup, home, &id, StartTask::New(request(&repo, true))).unwrap();
        let (_, params, _) = sup.start_meta(task.thread.as_ref().unwrap()).unwrap();
        assert_ne!(params.cwd, repo);
        assert_eq!(
            std::fs::read_to_string(params.cwd.join("tracked")).unwrap(),
            "fixture"
        );
        assert_eq!(
            std::fs::read_to_string(params.cwd.join("included.txt")).unwrap(),
            "copied"
        );
        assert_eq!(task.launch.folder, repo);
        assert_eq!(load(home, &id).unwrap().tasks, [task]);
    }

    struct FailsInWorktree {
        fake: FakeAdapter,
        seen: Mutex<Vec<PathBuf>>,
    }

    impl Adapter for FailsInWorktree {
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
            _: mpsc::Sender<AgentEvent>,
        ) -> Result<Box<dyn Live>, AgentError> {
            assert!(params.cwd.join(".git").is_file());
            assert!(params.cwd.join("tracked").is_file());
            self.seen.lock().unwrap().push(params.cwd);
            Err(AgentError::Rejected {
                message: "仕事を起動できません".into(),
            })
        }
    }

    #[test]
    fn failed_task_launch_restores_the_board_and_removes_the_prepared_worktree() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let repo = repo(home);
        git(&repo, &["branch", "existing"]);
        let worktrees = git(&repo, &["worktree", "list", "--porcelain"]);
        let refs = git(&repo, &["for-each-ref", "refs/heads"]);
        let id = project(home);
        let fake = Arc::new(FailsInWorktree {
            fake: FakeAdapter::new(FakeScript::new("fails")),
            seen: Mutex::new(Vec::new()),
        });
        let sup = Supervisor::new(vec![fake.clone()]);
        crate::event_replay::persist_supervised(home.to_owned(), &sup);

        let error = start(&sup, home, &id, StartTask::New(request(&repo, true))).unwrap_err();
        assert!(error.to_string().contains("仕事を起動できません"));
        assert!(load(home, &id).unwrap().tasks.is_empty());

        let proposal = propose(home, &id, request(&repo, true)).unwrap();
        let error = start(&sup, home, &id, StartTask::Proposed(proposal.id.clone())).unwrap_err();
        assert!(error.to_string().contains("仕事を起動できません"));
        assert_eq!(load(home, &id).unwrap().tasks, [proposal]);
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|cwd| !cwd.exists()));
        assert_eq!(git(&repo, &["worktree", "list", "--porcelain"]), worktrees);
        assert_eq!(git(&repo, &["for-each-ref", "refs/heads"]), refs);
    }
}
