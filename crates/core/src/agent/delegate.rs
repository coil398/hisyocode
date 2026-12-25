//! 親スレッドから子スレッドを起動し、最初の結果を親へ返す。

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use super::location::{self, HostOs, Location};
use super::{AgentError, AgentEvent, DeltaStream, ItemKind, ItemPhase, ProviderId, StartParams, Supervisor, ThreadEvent, ThreadId, TurnOutcome};
use crate::project::project_files::{filesystem_root, git_path};
use crate::git::project_git::git;
use crate::session::PermissionMode;
use crate::terminal::ProjectDirectory;

#[derive(Debug, Clone)]
pub struct DelegateRequest {
    pub parent: ThreadId,
    pub provider: ProviderId,
    pub task: String,
    pub model: Option<String>,
    pub location: Location,
    pub cwd: PathBuf,
    pub worktree: Option<WorktreeChoice>,
}

#[derive(Debug, Clone)]
pub struct WorktreeChoice {
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delegated {
    pub child: ThreadId,
    pub cwd: PathBuf,
    pub branch: Option<String>,
}

#[derive(Debug)]
pub enum DelegateError { Message(String), Uncertain(String), WorktreeSetup(crate::git::worktrees::WorktreeSetupFailure) }
impl std::fmt::Display for DelegateError { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { match self { Self::Message(s) | Self::Uncertain(s) => f.write_str(s), Self::WorktreeSetup(failure) => f.write_str(&failure.summary) } } }
impl From<String> for DelegateError { fn from(value: String) -> Self { Self::Message(value) } }

pub fn delegate(sup: &Supervisor, req: DelegateRequest) -> Result<Delegated, String> {
    delegate_detailed(sup, req).map_err(|e| e.to_string())
}

pub fn delegate_detailed(sup: &Supervisor, req: DelegateRequest) -> Result<Delegated, DelegateError> {
    delegate_detailed_in(&crate::sys::home_dir(), sup, req)
}

pub fn delegate_detailed_in(home: &Path, sup: &Supervisor, req: DelegateRequest) -> Result<Delegated, DelegateError> {
    let parent_id = req.parent.clone();
    delegate_with_wait(home, sup, req, move |rx| loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(ev) if ev.thread_id != parent_id => continue,
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => return true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    })
}

fn delegated_account(
    home: &Path, provider: &ProviderId, location: &Location, parent: Option<(&ProviderId, &StartParams)>,
) -> Option<String> {
    match parent {
        Some((parent_provider, params)) if &params.location == location => {
            if parent_provider == provider { params.account_profile.clone() } else { None }
        }
        _ if provider.as_str() == "claude" => crate::providers::account_profiles::last_claude(home, location),
        _ => None,
    }
}

fn delegate_with_wait(
    home: &Path,
    sup: &Supervisor,
    req: DelegateRequest,
    mut wait_for_parent_event: impl FnMut(&mpsc::Receiver<ThreadEvent>) -> bool + Send + 'static,
) -> Result<Delegated, DelegateError> {
    let parent_params = sup.start_meta_current(&req.parent)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "親スレッドが見つかりません".to_string())?;
    let child = sup.reserve_thread_id().map_err(|error| error.to_string())?;
    let (cwd, branch, created, branch_created) = if let Some(choice) = req.worktree {
        let (tree, _) = match prepare_worktree_with_setup(home, &req.location, &req.cwd, &req.task, choice.branch, None, false) {
            Ok(prepared) => prepared,
            Err(WorktreePrepareError::Create(message)) => return Err(DelegateError::Message(message)),
            Err(WorktreePrepareError::Setup(failure)) => {
                return Err(DelegateError::WorktreeSetup(cleanup_failed_worktree_setup(home, &req.location, failure)));
            }
        };
        (tree.worktree_root, Some(tree.branch), tree.created, tree.branch_created)
    } else { (req.cwd.clone(), None, false, false) };
    let account_profile = delegated_account(
        home, &req.provider, &req.location,
        Some((&parent_params.0, &parent_params.1)),
    );
    let permission_mode = parent_params.1.permission_mode;
    let declared = crate::providers::mode_filter::declared_for(req.provider.as_str());
    let allowed = crate::providers::mode_filter::allowed(declared.as_deref());
    let permission_mode = allowed.iter().find(|mode| **mode == permission_mode)
        .cloned().or_else(|| allowed.first().cloned()).unwrap_or(PermissionMode::Supervised);
    let (tx, rx) = mpsc::channel();
    let observed_parent = req.parent.clone();
    let observed_child = child.clone();
    let sub = sup.subscribe(Arc::new(move |event| {
        if event.thread_id == observed_parent || event.thread_id == observed_child {
            let _ = tx.send(event.clone());
        }
    }));
    let launched = sup.start_delegated_reserved(
        &req.provider,
        StartParams { project: None, side_session: false, account_profile, cwd: cwd.clone(), additional_folders: Vec::new(), model: req.model, permission_mode, initial_prompt: Some(req.task), resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None, location: req.location.clone() },
        req.parent.clone(), child.clone(),
    );
    if let Err(error) = launched {
        if matches!(error, AgentError::SupervisorOutcomeUnknown { .. }) {
            if !super::launch::confirmed_start(sup, home, &req.provider, &child) {
                sup.unsubscribe(sub);
                return Err(DelegateError::Uncertain(format!("{}（スレッド {}）", error, child.as_str())));
            }
        } else {
            sup.unsubscribe(sub);
            let mut message = error.to_string();
            if created {
                let cleanup = ProjectDirectory::new(&req.cwd, req.location).and_then(|project| {
                    cleanup_transfer_worktree(home, &project, &cwd, branch.as_deref().filter(|_| branch_created))
                });
                if let Err(error) = cleanup {
                    message.push_str(&format!("（worktree の後始末にも失敗しました: {error}）"));
                }
            }
            return Err(DelegateError::Message(message));
        }
    }
    let child_id = child.clone(); let parent_id = req.parent.clone();
    let provider = req.provider.0.clone(); let branch_name = branch.clone().unwrap_or_else(|| cwd.display().to_string());
    let supervisor = sup.handle();
    std::thread::spawn(move || {
        let mut text = String::new(); let mut deltas = String::new(); let mut result: Option<String> = None;
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(ev) if ev.thread_id == child_id => match ev.event {
                    AgentEvent::Item { kind: ItemKind::AgentMessage, phase: ItemPhase::Completed, text: body, .. } => text = body,
                    AgentEvent::Delta { stream: DeltaStream::Message, text: chunk, .. } => deltas.push_str(&chunk),
                    AgentEvent::TurnCompleted { outcome, .. } => { if text.is_empty() { text = std::mem::take(&mut deltas); } result = Some(match outcome { TurnOutcome::Completed => format!("子スレッド（{provider} / {branch_name}）の結果:\n\n{text}"), TurnOutcome::Interrupted => "子スレッドが中断されました".into(), TurnOutcome::Failed { message } => format!("子スレッドが失敗: {message}") }); },
                    AgentEvent::Exited { code } if result.is_none() => {
                        if text.is_empty() { text = std::mem::take(&mut deltas); }
                        result = Some(match code {
                            Some(0) if !text.is_empty() => format!("子スレッド（{provider} / {branch_name}）の結果:\n\n{text}"),
                            Some(code) => format!("子スレッドが終了しました（終了コード {code}）"),
                            None => "子スレッドが終了しました".into(),
                        });
                    }
                    _ => {}
                },
                Ok(_) => {},
                Err(mpsc::RecvTimeoutError::Timeout) => { if supervisor.status_current(&parent_id).is_ok_and(|status| status.is_none_or(|status| status.is_exited())) { break; } },
                Err(_) => break,
            }
            if let Some(message) = result.take() {
                loop {
                    let parent = supervisor.status_current(&parent_id);
                    match parent {
                        Ok(Some(crate::agent::SessionStatus::Idle)) => { let _ = supervisor.send(&parent_id, &message); break; }
                        Ok(status) if status.is_none_or(|status| status.is_exited()) => { crate::dlog::kv("delegate.parent_closed", &[("id", &parent_id.0)]); break; }
                        _ if wait_for_parent_event(&rx) => {}
                        _ => break,
                    }
                }
                break;
            }
        }
        supervisor.unsubscribe(sub);
    });
    Ok(Delegated { child, cwd, branch })
}

pub fn prepare_worktree(
    location: &Location,
    cwd: &Path,
    task: &str,
    branch: Option<String>,
    base: Option<&str>,
) -> Result<(PathBuf, String), String> {
    prepare_worktree_in(&crate::sys::home_dir().join(".hisyocode"), location, cwd, task, branch, base)
}

pub fn prepare_worktree_in(
    hisyocode_dir: &Path,
    location: &Location,
    cwd: &Path,
    task: &str,
    branch: Option<String>,
    base: Option<&str>,
) -> Result<(PathBuf, String), String> {
    let home = hisyocode_dir.parent().unwrap_or(hisyocode_dir);
    prepare_worktree_with_setup_in(home, location, cwd, task, branch, base).map(|(path, branch, _, _)| (path, branch)).map_err(|e| e.to_string())
}

#[derive(Debug)]
pub enum WorktreePrepareError { Create(String), Setup(crate::git::worktrees::WorktreeSetupFailure) }
impl std::fmt::Display for WorktreePrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { match self { Self::Create(e) => f.write_str(e), Self::Setup(e) => write!(f, "{e}") } }
}
impl From<String> for WorktreePrepareError { fn from(value: String) -> Self { Self::Create(value) } }

#[derive(Debug)]
pub struct WorktreePreparation {
    pub branch_created: bool,
    pub setup: Option<crate::git::worktrees::WorktreeSetupReport>,
}

pub fn prepare_worktree_with_setup_in(home: &Path, location: &Location, cwd: &Path, task: &str, branch: Option<String>, base: Option<&str>) -> Result<(PathBuf, String, bool, WorktreePreparation), WorktreePrepareError> {
    prepare_worktree_with_setup(home, location, cwd, task, branch, base, false)
        .map(|(tree, setup)| (tree.worktree_root, tree.branch, tree.created, WorktreePreparation {
            branch_created: tree.branch_created,
            setup,
        }))
}

pub(crate) fn cleanup_failed_worktree_setup(
    home: &Path,
    location: &Location,
    mut failure: crate::git::worktrees::WorktreeSetupFailure,
) -> crate::git::worktrees::WorktreeSetupFailure {
    let cleanup = if matches!((HostOs::current(), location), (HostOs::Windows, Location::Wsl { .. })) {
        ProjectDirectory::new(&failure.worktree_path, location.clone())
            .and_then(|project| worktree_base(location).and_then(|base| {
                let (_, common, top) = read_child_worktree(&project, &base)?.ok_or("worktree が見つかりません")?;
                let repo = ProjectDirectory::new(&common, location.clone())?;
                let top = top.to_str().ok_or("worktree のパスを読めません")?;
                git(&repo, &["worktree", "remove", "--force", "--", top]).map(drop)
            }))
    } else {
        crate::git::worktrees::remove_managed(&home.join(".hisyocode"), &failure.worktree_path).map_err(|error| error.to_string())
    };
    if let Err(cleanup) = cleanup {
        failure.summary = format!("{}（worktree の後始末にも失敗しました: {cleanup}）", failure.summary);
    }
    failure
}

pub fn prepare_transfer_worktree(
    home: &Path, project: &ProjectDirectory, title: &str, branch: Option<String>, base: Option<&str>,
) -> Result<crate::remote::transfer::CreatedWorktree, String> {
    prepare_worktree_with_setup(home, &project.location, &project.cwd, title, branch, base, true)
        .map(|(tree, _)| tree)
        .map_err(|error| error.to_string())
}

fn prepare_worktree_with_setup(
    home: &Path, location: &Location, cwd: &Path, task: &str, branch: Option<String>, base: Option<&str>,
    cleanup_transfer: bool,
) -> Result<(crate::remote::transfer::CreatedWorktree, Option<crate::git::worktrees::WorktreeSetupReport>), WorktreePrepareError> {
    let hisyocode_dir = home.join(".hisyocode");
    let prepared = if matches!((HostOs::current(), location), (HostOs::Windows, Location::Wsl { .. })) {
        None
    } else {
        let worktree_root = git_root(cwd).map_err(WorktreePrepareError::Create)?;
        let git_dir = git_metadata_dir(cwd, "--git-dir").map_err(WorktreePrepareError::Create)?;
        let common_dir = git_metadata_dir(cwd, "--git-common-dir").map_err(WorktreePrepareError::Create)?;
        let main_repo = if git_dir != common_dir { common_dir.parent().ok_or_else(|| WorktreePrepareError::Create("git common dir に親がありません".into()))?.to_path_buf() } else { worktree_root.clone() };
        let prefix = git_output(cwd, "--show-prefix").map_err(WorktreePrepareError::Create)?;
        let rel = prefix.trim_end_matches(['\r', '\n', '/']);
        Some((worktree_root, main_repo, PathBuf::from(rel)))
    };
    let project = ProjectDirectory::new(cwd, location.clone()).map_err(WorktreePrepareError::Create)?;
    let relative = if let Some((_, _, relative)) = &prepared {
        relative.clone()
    } else if cleanup_transfer {
        let prefix = git(&project, &["rev-parse", "--show-prefix"]).map_err(WorktreePrepareError::Create)?;
        git_path(prefix.strip_suffix(b"\n").unwrap_or(&prefix))
    } else {
        PathBuf::new()
    };
    let relative = relative
        .to_str()
        .ok_or_else(|| WorktreePrepareError::Create("Git パスを解決できません".into()))?
        .trim_end_matches('/');
    let (dir, branch, created, branch_created) = prepare_worktree_in_with_branch(&hisyocode_dir, location, cwd, task, branch, base).map_err(WorktreePrepareError::Create)?;
    let worktree = ProjectDirectory::new(&dir, location.clone()).map_err(WorktreePrepareError::Create)?;
    let target = ProjectDirectory::new(
        &crate::remote::transfer::join_location_path(&worktree.cwd, relative, location),
        location.clone(),
    )
    .map_err(WorktreePrepareError::Create)?;
    let transfer_cwd = if filesystem_root(&target).is_ok_and(|path| path.is_dir()) {
        target.clone()
    } else {
        worktree.clone()
    };
    let setup = || {
        if !created {
            return Ok(None);
        }
        let (source, main_repo, root, target) = if matches!((HostOs::current(), location), (HostOs::Windows, Location::Wsl { .. })) {
            let target = if cleanup_transfer { transfer_cwd.clone() } else { worktree.clone() };
            (project.clone(), project.clone(), worktree.clone(), Ok(target))
        } else {
            let (_, main_repo, rel_subdir) = prepared.as_ref().ok_or_else(|| WorktreePrepareError::Create("Git パスを解決できません".into()))?;
            let source_cwd = if rel_subdir.as_os_str().is_empty() { main_repo.clone() } else { main_repo.join(rel_subdir) };
            let target = if cleanup_transfer { transfer_cwd.clone() } else { target };
            (ProjectDirectory::new(&source_cwd, location.clone()).map_err(WorktreePrepareError::Create)?, ProjectDirectory::new(main_repo, location.clone()).map_err(WorktreePrepareError::Create)?, worktree.clone(), Ok(target))
        };
        let (source, main_repo, root, target) = (source, main_repo, root, target.map_err(WorktreePrepareError::Create)?);
        crate::git::worktrees::run_worktree_setup_with_roots(home, &source, &main_repo, &root, &target)
            .map(Some)
            .map_err(WorktreePrepareError::Setup)
    };
    let report = setup().map_err(|error: WorktreePrepareError| {
        if cleanup_transfer && created {
            let cleanup = ProjectDirectory::new(cwd, location.clone()).and_then(|project| {
                cleanup_transfer_worktree(home, &project, &dir, branch_created.then_some(branch.as_str()))
            });
            if let Err(cleanup) = cleanup {
                return WorktreePrepareError::Create(format!(
                    "{error}（worktree の後始末にも失敗しました: {cleanup}）"
                ));
            }
        }
        error
    })?;
    Ok((crate::remote::transfer::CreatedWorktree {
        worktree_root: dir,
        cwd: transfer_cwd.cwd,
        branch,
        created,
        branch_created,
        relative_subdir: (!relative.is_empty()).then(|| relative.to_owned()),
    }, report))
}

fn git_output(cwd: &Path, arg: &str) -> Result<String, String> {
    let output = crate::sys::cmd("git").args(["-C", &cwd.to_string_lossy(), "rev-parse", arg]).output().map_err(|e| e.to_string())?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).into_owned()); }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_metadata_dir(cwd: &Path, arg: &str) -> Result<PathBuf, String> {
    let output = crate::sys::cmd("git").args(["-C", &cwd.to_string_lossy(), "rev-parse", arg]).output().map_err(|e| e.to_string())?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).into_owned()); }
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    std::fs::canonicalize(if path.is_absolute() { path } else { cwd.join(path) }).map(crate::git::checkpoint::strip_verbatim).map_err(|e| e.to_string())
}

pub fn prepare_worktree_in_checked(
    hisyocode_dir: &Path,
    location: &Location,
    cwd: &Path,
    task: &str,
    branch: Option<String>,
    base: Option<&str>,
) -> Result<(PathBuf, String, bool), String> {
    prepare_worktree_in_with_branch(hisyocode_dir, location, cwd, task, branch, base)
        .map(|(path, branch, created, _)| (path, branch, created))
}

fn prepare_worktree_in_with_branch(
    hisyocode_dir: &Path, location: &Location, cwd: &Path, task: &str, branch: Option<String>, base: Option<&str>,
) -> Result<(PathBuf, String, bool, bool), String> {
    if let Location::Wsl { distro } = location {
        if HostOs::current() == HostOs::Windows {
            return create_wsl_worktree(distro, cwd, task, branch, base);
        }
        if !std::env::var("WSL_DISTRO_NAME").is_ok_and(|local| local.eq_ignore_ascii_case(distro)) {
            return Err(format!("この PC から WSL の {distro} を開けません"));
        }
    }
    let repo = git_root(cwd)?;
    let branch = branch.unwrap_or_else(|| unique_branch(&repo, &branch_base(task)));
    let (dir, created, branch_created) = crate::git::worktrees::create_worktree_from_checked(&repo, &branch, hisyocode_dir, base)
        .map_err(|e| e.to_string())?;
    Ok((dir, branch, created, branch_created))
}

#[derive(Debug)]
pub struct ChildWorktreeStatus {
    pub branch: Option<String>,
    pub dirty: bool,
}

pub fn is_child_worktree_path(path: &Path) -> bool {
    path.ancestors().nth(2).is_some_and(|root| root.ends_with(".hisyocode/worktrees"))
}

pub fn child_worktree_status(project: &ProjectDirectory) -> Result<Option<ChildWorktreeStatus>, String> {
    read_child_worktree(project, &worktree_base(&project.location)?)
        .map(|worktree| worktree.map(|(status, _, _)| status))
}

pub fn remove_child_worktree(project: &ProjectDirectory) -> Result<(), String> {
    let start = std::time::Instant::now();
    let result = worktree_base(&project.location).and_then(|base| remove_child_worktree_in(project, &base));
    crate::dlog::kv("delegate.worktree.remove", &[
        ("path", &project.cwd.to_string_lossy()),
        ("result", result.as_ref().err().map_or("ok", String::as_str)),
        ("ms", &start.elapsed().as_millis().to_string()),
    ]);
    result
}

fn worktree_base(location: &Location) -> Result<PathBuf, String> {
    if let Location::Wsl { distro } = location {
        if HostOs::current() == HostOs::Windows {
            location::validate_distro(distro).map_err(|err| err.to_string())?;
            let home = wsl_worktree_home(distro)?;
            return Ok(PathBuf::from(format!("{}/.hisyocode", home.trim_end_matches('/'))));
        }
    }
    Ok(crate::sys::home_dir().join(".hisyocode"))
}

fn read_child_worktree(
    project: &ProjectDirectory,
    base: &Path,
) -> Result<Option<(ChildWorktreeStatus, PathBuf, PathBuf)>, String> {
    let root = base.join("worktrees");
    let outside = || "管理下の worktree ではない".to_string();
    let relative = project.cwd.strip_prefix(&root).map_err(|_| outside())?;
    if relative.components().count() != 2
        || !relative.components().all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(outside());
    }
    let canonicalize = |path: &Path| std::fs::canonicalize(path).map_err(|err| err.to_string());
    let target = match std::fs::canonicalize(filesystem_root(project)?) {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let fs_base = filesystem_root(&ProjectDirectory::new(base, project.location.clone())?)?;
    if target != canonicalize(&fs_base)?.join("worktrees").join(relative) {
        return Err(outside());
    }

    let paths = git(project, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir", "--show-toplevel"])?;
    let paths: Vec<_> = paths.strip_suffix(b"\n").unwrap_or(&paths).split(|byte| *byte == b'\n')
        .map(|line| if cfg!(windows) { line.strip_suffix(b"\r").unwrap_or(line) } else { line }).collect();
    let [git_dir, common, top] = paths.as_slice() else { return Err(outside()) };
    let top = git_path(top);
    let top_project = ProjectDirectory::new(&top, project.location.clone())?;
    if git_dir == common || canonicalize(&filesystem_root(&top_project)?)? != target {
        return Err(outside());
    }

    let branch = git(project, &["branch", "--show-current"])?;
    let branch = String::from_utf8_lossy(&branch).trim().to_owned();
    // Ignored files are build output; Git's unforced remove deletes them with the worktree.
    let status = git(project, &["status", "--porcelain", "-z", "-unormal", "--ignore-submodules=none"])?;
    let status = ChildWorktreeStatus { branch: (!branch.is_empty()).then_some(branch), dirty: !status.is_empty() };
    Ok(Some((status, git_path(common), top)))
}

fn remove_child_worktree_in(project: &ProjectDirectory, base: &Path) -> Result<(), String> {
    let (status, common, top) = read_child_worktree(project, base)?.ok_or("worktree が見つかりません")?;
    if status.dirty {
        return Err("未コミットのファイルがある".into());
    }
    let repo = ProjectDirectory::new(&common, project.location.clone())?;
    let top = top.to_str().ok_or("worktree のパスを読めません")?;
    git(&repo, &["worktree", "remove", "--", top]).map(drop)
}

/// Remove a linked worktree after a transfer failure, including files written by setup.
pub fn cleanup_transfer_worktree(home: &Path, project: &ProjectDirectory, path: &Path, delete_branch: Option<&str>) -> Result<(), String> {
    let base = if matches!((HostOs::current(), &project.location), (HostOs::Windows, Location::Wsl { .. })) {
        worktree_base(&project.location)?
    } else {
        home.join(".hisyocode")
    };
    let target = ProjectDirectory::new(path, project.location.clone())?;
    let outside = || "管理下の worktree を確認できませんでした".to_owned();
    let (status, common, top) = read_child_worktree(&target, &base)?.ok_or_else(outside)?;
    let source_common = git(project, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let source_common = source_common.strip_suffix(b"\n").unwrap_or(&source_common);
    let source_common = git_path(if cfg!(windows) { source_common.strip_suffix(b"\r").unwrap_or(source_common) } else { source_common });
    let canonical = |path| filesystem_root(&ProjectDirectory::new(path, project.location.clone())?)?
        .canonicalize().map_err(|error| error.to_string());
    if canonical(&project.cwd)?.starts_with(canonical(&top)?) || canonical(&source_common)? != canonical(&common)? {
        return Err(outside());
    }
    let repo = ProjectDirectory::new(&common, project.location.clone())?;
    let top = top.to_str().ok_or("worktree のパスを読めませんでした")?;
    if let Some(branch) = delete_branch {
        if status.branch.as_deref() != Some(branch) {
            return Err("worktree のブランチを確認できませんでした".into());
        }
    }
    git(&repo, &["worktree", "remove", "--force", "--", top])?;
    if let Some(branch) = delete_branch {
        git(&repo, &["branch", "-D", "--", branch])?;
    }
    Ok(())
}

fn git_root(path: &Path) -> Result<PathBuf, String> {
    let out = crate::sys::cmd("git").args(["-C", &path.to_string_lossy(), "rev-parse", "--show-toplevel"]).output().map_err(|e| e.to_string())?;
    if !out.status.success() { return Err("git リポジトリが見つかりません".into()); }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn unique_branch(repo: &Path, base: &str) -> String {
    let exists = |name: &str| crate::sys::cmd("git").args(["-C", &repo.to_string_lossy(), "show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).status().map(|s| s.success()).unwrap_or(false);
    if !exists(base) { return base.into(); }
    for i in 1.. { let candidate = format!("{base}-{i}"); if !exists(&candidate) { return candidate; } }
    unreachable!()
}

fn branch_base(task: &str) -> String {
    format!("{}{}", crate::generate::branch_prefix(&crate::sys::home_dir()), crate::generate::branch_name(task).unwrap_or_else(|| "task".into()))
}

fn wsl_git_argv(distro: &str, args: &[&str]) -> Vec<String> {
    let mut argv = vec!["-d".into(), distro.into(), "--exec".into(), "git".into()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    argv
}

fn wsl_home_argv(distro: &str) -> Vec<String> {
    vec!["-d".into(), distro.into(), "--exec".into(), "sh".into(), "-c".into(), r#"printf %s "$HOME""#.into()]
}

fn wsl_worktree_home(distro: &str) -> Result<String, String> {
    let bytes = location::capture_wsl(&wsl_home_argv(distro)).map_err(|e| e.to_string())?;
    let home = location::decode_wsl_text(&bytes).trim().to_string();
    if !home.starts_with('/') || home.contains('\n') || home.contains('\0') {
        return Err("WSL の HOME が Linux パスではない".into());
    }
    Ok(home)
}

fn wsl_show_ref_argv(distro: &str, repo: &str, branch: &str) -> Vec<String> {
    let ref_name = format!("refs/heads/{branch}");
    wsl_git_argv(distro, &["-C", repo, "show-ref", "--verify", "--quiet", &ref_name])
}

fn wsl_worktree_add_argv(distro: &str, repo: &str, dest: &str, branch: &str, branch_exists: bool) -> Vec<String> {
    if branch_exists {
        wsl_git_argv(distro, &["-C", repo, "worktree", "add", dest, branch])
    } else {
        wsl_git_argv(distro, &["-C", repo, "worktree", "add", "-b", branch, dest])
    }
}

fn wsl_worktree_path(home: &str, repo: &Path, branch: &str) -> Result<PathBuf, String> {
    let repo_name = crate::git::worktrees::repo_name(repo).map_err(|e| e.to_string())?;
    let path = crate::git::worktrees::worktree_path(&PathBuf::from(home).join(".hisyocode"), &repo_name, branch).map_err(|e| e.to_string())?;
    Ok(PathBuf::from(path.to_string_lossy().replace('\\', "/")))
}

fn create_wsl_worktree(distro: &str, cwd: &Path, task: &str, branch: Option<String>, base: Option<&str>) -> Result<(PathBuf, String, bool, bool), String> {
    location::validate_distro(distro).map_err(|e| e.to_string())?;
    let location = Location::Wsl { distro: distro.to_string() };
    let cwd = location::location_cwd(&cwd.to_string_lossy(), &location, HostOs::current()).map_err(|e| e.to_string())?;
    let root_argv = wsl_git_argv(distro, &["-C", &cwd, "rev-parse", "--show-toplevel"]);
    let root_bytes = location::capture_wsl(&root_argv).map_err(|e| e.to_string())?;
    let root = location::decode_wsl_text(&root_bytes).trim().to_string();
    if !root.starts_with('/') || root.contains('\n') || root.contains('\0') {
        return Err("git リポジトリのパスが不正".into());
    }
    let root = location::location_cwd(&root, &location, HostOs::current()).map_err(|e| e.to_string())?;
    let branch = match branch {
        Some(branch) => branch,
        None => unique_wsl_branch(distro, &root, &branch_base(task)),
    };
    let home = wsl_worktree_home(distro)?;
    let dest = wsl_worktree_path(&home, Path::new(&root), &branch)?;
    let dest_s = dest.to_string_lossy().to_string();
    let exists = location::capture_wsl(&["-d".into(), distro.into(), "--exec".into(), "test".into(), "-d".into(), dest_s.clone()]).is_ok();
    let created = !exists;
    let branch_created;
    if exists {
        branch_created = false;
        check_wsl_worktree(&root, &dest_s, &branch, |args| {
            let bytes = location::capture_wsl(&wsl_git_argv(distro, args)).map_err(|e| e.to_string())?;
            Ok(location::decode_wsl_text(&bytes).trim_end().to_owned())
        })?;
    } else {
        let parent = dest.parent().ok_or_else(|| "worktree の保存先が不正".to_string())?.to_string_lossy().to_string();
        location::capture_wsl(&["-d".into(), distro.into(), "--exec".into(), "mkdir".into(), "-p".into(), parent]).map_err(|e| e.to_string())?;
        let exists = wsl_branch_exists(distro, &root, &branch);
        let mut args = wsl_worktree_add_argv(distro, &root, &dest_s, &branch, exists);
        branch_created = !exists;
        if branch_created {
            args.extend(base.map(str::to_owned));
        }
        location::capture_wsl(&args).map_err(|e| e.to_string())?;
    }
    Ok((dest, branch, created, branch_created))
}

fn check_wsl_worktree(
    root: &str, dest: &str, branch: &str, git: impl Fn(&[&str]) -> Result<String, String>,
) -> Result<(), String> {
    let common = |dir| git(&["-C", dir, "rev-parse", "--path-format=absolute", "--git-common-dir"]);
    if common(root)? != common(dest)?
        || !git(&["-C", dest, "rev-parse", "--show-prefix"])?.is_empty()
        || git(&["-C", dest, "rev-parse", "--abbrev-ref", "HEAD"])? != branch
    {
        return Err("同名の worktree が別のリポジトリにあります".into());
    }
    Ok(())
}

fn wsl_branch_exists(distro: &str, repo: &str, branch: &str) -> bool {
    location::capture_wsl(&wsl_show_ref_argv(distro, repo, branch)).is_ok()
}

fn unique_wsl_branch(distro: &str, repo: &str, base: &str) -> String {
    if !wsl_branch_exists(distro, repo, base) { return base.into(); }
    for i in 1.. {
        let candidate = format!("{base}-{i}");
        if !wsl_branch_exists(distro, repo, &candidate) { return candidate; }
    }
    unreachable!()
}

/// A parent/child relationship owned by the desktop that requested a cross-PC delegation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RemoteDelegation {
    pub parent_key: crate::threads::ThreadKey,
    pub parent_remote: Option<String>,
    pub parent_thread: ThreadId,
    pub child_key: crate::threads::ThreadKey,
    pub child_remote: Option<String>,
    pub child_thread: ThreadId,
    pub target_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_route: Option<crate::text::links::Route>,
    pub provider: ProviderId,
    pub model: Option<String>,
    pub cwd: PathBuf,
    pub branch: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_split_attempt: Option<crate::project::work_split::UuidString>,
}

impl RemoteDelegation {
    pub fn launch_label(&self, lang: crate::ui_prefs::UiLanguage) -> std::borrow::Cow<'_, str> {
        match &self.launch_route {
            Some(route) => format!("{} · {}", self.target_label, route.display(lang)).into(),
            None => self.target_label.as_str().into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum FirstReplyResult {
    Completed(String),
    Interrupted,
    Failed(String),
    Exited(Option<i32>),
}

impl FirstReplyResult {
    pub fn message(self, label: &str, detail: &str) -> String {
        match self {
            Self::Completed(body) => format!("子スレッド（{label} / {detail}）の結果:\n\n{body}"),
            Self::Interrupted => format!("子スレッド（{label}）が中断されました"),
            Self::Failed(message) => format!("子スレッド（{label}）が失敗しました: {message}"),
            Self::Exited(Some(code)) => format!("子スレッド（{label}）が終了しました（終了コード {code}）"),
            Self::Exited(None) => format!("子スレッド（{label}）が終了しました"),
        }
    }
}

#[derive(Default)]
pub struct FirstReply {
    pub cursor: u64,
    message: String,
    deltas: String,
}

impl FirstReply {
    pub(crate) fn after(cursor: u64) -> Self {
        Self { cursor, ..Self::default() }
    }

    pub(crate) fn body(&self) -> &str {
        if self.message.is_empty() { &self.deltas } else { &self.message }
    }

    pub fn read(
        &mut self,
        events: impl IntoIterator<Item = ThreadEvent>,
    ) -> Result<Option<FirstReplyResult>, u64> {
        for event in events {
            if event.seq <= self.cursor {
                continue;
            }
            if event.seq != self.cursor + 1 {
                return Err(event.seq);
            }
            self.cursor = event.seq;
            match event.event {
                AgentEvent::Item { kind: ItemKind::AgentMessage, phase: ItemPhase::Completed, text, .. } => {
                    self.message = text;
                }
                AgentEvent::Delta { stream: DeltaStream::Message, text, .. } => self.deltas.push_str(&text),
                AgentEvent::TurnCompleted { outcome, .. } => {
                    return Ok(Some(match outcome {
                        TurnOutcome::Completed => FirstReplyResult::Completed(self.take_body()),
                        TurnOutcome::Interrupted => FirstReplyResult::Interrupted,
                        TurnOutcome::Failed { message } => FirstReplyResult::Failed(message),
                    }));
                }
                AgentEvent::Exited { code } => {
                    let body = self.take_body();
                    return Ok(Some(if code == Some(0) && !body.is_empty() {
                        FirstReplyResult::Completed(body)
                    } else {
                        FirstReplyResult::Exited(code)
                    }));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    fn take_body(&mut self) -> String {
        if self.message.is_empty() {
            std::mem::take(&mut self.deltas)
        } else {
            std::mem::take(&mut self.message)
        }
    }
}

pub fn saved_first_reply(
    home: &Path,
    thread: &ThreadId,
    supervisor: Option<&Supervisor>,
) -> Option<FirstReplyResult> {
    let events = match crate::events::load(home, &thread.0) {
        Ok(events) => events,
        Err(error) => {
            crate::dlog::kv("delegate.reply.read", &[("child", &thread.0), ("error", error)]);
            return None;
        }
    };
    let mut reply = FirstReply::default();
    if let Some(result) = reply.read(events).ok()? {
        return Some(result);
    }
    // The supervisor updates status before the history subscriber appends each event.
    // Complete a contiguous saved prefix with the in-memory tail during that interval.
    let tail = supervisor?.events_since(thread, reply.cursor).ok()?;
    reply.read(tail.events).ok().flatten()
}

pub fn remote_delegation_lease(home: &Path, key: &crate::threads::ThreadKey) -> Result<std::fs::File, String> {
    use sha2::{Digest, Sha256};

    let dir = home.join(".hisyocode");
    let digest = Sha256::digest(key.0.as_bytes());
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(dir.join(format!("delegation-{digest:x}.lease"))).map_err(|error| error.to_string())
}

const REMOTE_DELEGATION_LIMIT: usize = 1024;

fn delegation_file(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("remote-delegations.json")
}

pub fn remote_delegations(home: &Path) -> Result<Vec<RemoteDelegation>, String> {
    match std::fs::read(delegation_file(home)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

pub fn save_remote_delegation(
    home: &Path,
    link: RemoteDelegation,
    inactive: &std::collections::BTreeSet<crate::threads::ThreadKey>,
) -> Result<Vec<RemoteDelegation>, String> {
    update_remote_delegations(home, |links| {
        if let Some(saved) = links.iter_mut().find(|saved| saved.child_key == link.child_key) {
            let delivered = saved.delivered || link.delivered;
            *saved = RemoteDelegation { delivered, ..link };
        } else {
            links.push(link);
        }
        links.sort_by_key(|link| link.created_at);
        let mut excess = links.len().saturating_sub(REMOTE_DELEGATION_LIMIT);
        links.retain(|link| {
            if excess > 0 && link.delivered && inactive.contains(&link.child_key) {
                excess -= 1;
                false
            } else {
                true
            }
        });
    })
}

pub fn mark_remote_delegation_delivered(
    home: &Path,
    key: &crate::threads::ThreadKey,
) -> Result<(), String> {
    update_remote_delegations(home, |links| {
        if let Some(link) = links.iter_mut().find(|link| &link.child_key == key) {
            link.delivered = true;
        }
    }).map(drop)
}

fn update_remote_delegations(
    home: &Path,
    update: impl FnOnce(&mut Vec<RemoteDelegation>),
) -> Result<Vec<RemoteDelegation>, String> {
    edit_remote_delegations(home, |links| {
        update(links);
        true
    })
}

pub(crate) fn edit_remote_delegations(
    home: &Path,
    edit: impl FnOnce(&mut Vec<RemoteDelegation>) -> bool,
) -> Result<Vec<RemoteDelegation>, String> {
    let file = delegation_file(home);
    let dir = file.parent().expect("delegation directory");
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let lease = std::fs::OpenOptions::new()
        .read(true).write(true).create(true).truncate(false)
        .open(file.with_extension("lease")).map_err(|error| error.to_string())?;
    lease.lock().map_err(|error| error.to_string())?;
    let mut links = remote_delegations(home)?;
    if edit(&mut links) {
        let bytes = serde_json::to_vec_pretty(&links).map_err(|error| error.to_string())?;
        crate::events::save_atomic(dir, &file, &bytes)?;
    }
    Ok(links)
}

#[cfg(test)]
mod tests;
