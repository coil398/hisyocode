//! 親スレッドから子スレッドを起動し、最初の結果を親へ返す。

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use super::location::{self, HostOs, Location};
use super::{AgentError, AgentEvent, DeltaStream, ItemKind, ItemPhase, ProviderId, StartParams, Supervisor, ThreadEvent, ThreadId, TurnOutcome};
use crate::project_files::{filesystem_root, git_path};
use crate::project_git::git;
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
pub enum DelegateError { Message(String), Uncertain(String), WorktreeSetup(crate::worktrees::WorktreeSetupFailure) }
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
        _ if provider.as_str() == "claude" => crate::account_profiles::last_claude(home, location),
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
    let declared = crate::mode_filter::declared_for(req.provider.as_str());
    let allowed = crate::mode_filter::allowed(declared.as_deref());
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
pub enum WorktreePrepareError { Create(String), Setup(crate::worktrees::WorktreeSetupFailure) }
impl std::fmt::Display for WorktreePrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { match self { Self::Create(e) => f.write_str(e), Self::Setup(e) => write!(f, "{e}") } }
}
impl From<String> for WorktreePrepareError { fn from(value: String) -> Self { Self::Create(value) } }

#[derive(Debug)]
pub struct WorktreePreparation {
    pub branch_created: bool,
    pub setup: Option<crate::worktrees::WorktreeSetupReport>,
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
    mut failure: crate::worktrees::WorktreeSetupFailure,
) -> crate::worktrees::WorktreeSetupFailure {
    let cleanup = if matches!((HostOs::current(), location), (HostOs::Windows, Location::Wsl { .. })) {
        ProjectDirectory::new(&failure.worktree_path, location.clone())
            .and_then(|project| worktree_base(location).and_then(|base| {
                let (_, common, top) = read_child_worktree(&project, &base)?.ok_or("worktree が見つかりません")?;
                let repo = ProjectDirectory::new(&common, location.clone())?;
                let top = top.to_str().ok_or("worktree のパスを読めません")?;
                git(&repo, &["worktree", "remove", "--force", "--", top]).map(drop)
            }))
    } else {
        crate::worktrees::remove_managed(&home.join(".hisyocode"), &failure.worktree_path).map_err(|error| error.to_string())
    };
    if let Err(cleanup) = cleanup {
        failure.summary = format!("{}（worktree の後始末にも失敗しました: {cleanup}）", failure.summary);
    }
    failure
}

pub fn prepare_transfer_worktree(
    home: &Path, project: &ProjectDirectory, title: &str, branch: Option<String>, base: Option<&str>,
) -> Result<crate::transfer::CreatedWorktree, String> {
    prepare_worktree_with_setup(home, &project.location, &project.cwd, title, branch, base, true)
        .map(|(tree, _)| tree)
        .map_err(|error| error.to_string())
}

fn prepare_worktree_with_setup(
    home: &Path, location: &Location, cwd: &Path, task: &str, branch: Option<String>, base: Option<&str>,
    cleanup_transfer: bool,
) -> Result<(crate::transfer::CreatedWorktree, Option<crate::worktrees::WorktreeSetupReport>), WorktreePrepareError> {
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
        &crate::transfer::join_location_path(&worktree.cwd, relative, location),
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
        crate::worktrees::run_worktree_setup_with_roots(home, &source, &main_repo, &root, &target)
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
    Ok((crate::transfer::CreatedWorktree {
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
    std::fs::canonicalize(if path.is_absolute() { path } else { cwd.join(path) }).map(crate::checkpoint::strip_verbatim).map_err(|e| e.to_string())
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
    let (dir, created, branch_created) = crate::worktrees::create_worktree_from_checked(&repo, &branch, hisyocode_dir, base)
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
    let repo_name = crate::worktrees::repo_name(repo).map_err(|e| e.to_string())?;
    let path = crate::worktrees::worktree_path(&PathBuf::from(home).join(".hisyocode"), &repo_name, branch).map_err(|e| e.to_string())?;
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
    pub launch_route: Option<crate::links::Route>,
    pub provider: ProviderId,
    pub model: Option<String>,
    pub cwd: PathBuf,
    pub branch: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_split_attempt: Option<crate::work_split::UuidString>,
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
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn scripted(outcome: TurnOutcome, status: super::super::RunStatus) -> super::super::FakeScript {
        let mut script = super::super::FakeScript::new("fake");
        script.after_start = vec![
            AgentEvent::TurnStarted { turn_id: "turn-1".into() },
            AgentEvent::Item { turn_id: "turn-1".into(), item_id: "answer".into(), phase: ItemPhase::Completed, kind: ItemKind::AgentMessage, text: "child answer".into(), exit_code: None, outcome: None },
            AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome },
            AgentEvent::Status { status },
        ];
        script
    }

    fn start_parent(sup: &Supervisor) -> ThreadId {
        sup.start(&ProviderId("fake".into()), StartParams { project: None, side_session: false, account_profile: None, cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native }).unwrap()
    }

    #[test]
    fn delegate_saved_first_reply_uses_the_contiguous_live_tail_before_it_is_persisted() {
        let home = tempfile::tempdir().unwrap();
        let script = scripted(TurnOutcome::Completed, super::super::RunStatus::Idle);
        let sup = Supervisor::new(vec![Arc::new(super::super::FakeAdapter::new(script))]);
        let child = start_parent(&sup);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let events = loop {
            let window = sup.events_since(&child, 0).unwrap();
            if window.events.iter().any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. })) {
                break window.events;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        };
        for event in events.iter().take_while(|event| !matches!(event.event, AgentEvent::TurnCompleted { .. })) {
            crate::events::append(home.path(), event).unwrap();
        }
        assert_eq!(saved_first_reply(home.path(), &child, None), None);
        assert_eq!(
            saved_first_reply(home.path(), &child, Some(&sup)),
            Some(FirstReplyResult::Completed("child answer".into())),
        );
    }

    #[test]
    fn delegate_accounts_follow_provider_and_execution_location() {
        let home = tempfile::tempdir().unwrap();
        let sup = Supervisor::new(vec![Arc::new(super::super::FakeAdapter::new(super::super::FakeScript::new("parent")))]);
        let (_, mut params, _) = sup.start_meta(&start_parent(&sup)).unwrap();
        let wsl = Location::Wsl { distro: "TestDistro".into() };
        params.location = wsl.clone();
        params.account_profile = Some("remote-work".into());
        let claude = ProviderId("claude".into());
        let codex = ProviderId("codex".into());
        let accounts = crate::account_profiles::AccountHome::for_location(home.path(), &Location::Native).unwrap();
        accounts.create("claude", "local-work").unwrap();
        crate::account_profiles::remember_claude(home.path(), &Location::Native, Some("local-work")).unwrap();

        assert_eq!(delegated_account(home.path(), &claude, &wsl, Some((&claude, &params))).as_deref(), Some("remote-work"));
        assert_eq!(delegated_account(home.path(), &claude, &Location::Native, Some((&claude, &params))).as_deref(), Some("local-work"));
        assert_eq!(delegated_account(home.path(), &codex, &Location::Native, Some((&codex, &params))), None);
        assert_eq!(delegated_account(home.path(), &codex, &wsl, Some((&claude, &params))), None);
        params.location = Location::Native;
        assert_eq!(delegated_account(home.path(), &claude, &Location::Native, Some((&codex, &params))), None);
    }

    fn saved_link(id: usize) -> RemoteDelegation {
        use crate::threads::ThreadKey;
        RemoteDelegation {
            parent_key: ThreadKey("codex/parent".into()),
            parent_remote: None,
            parent_thread: ThreadId("parent".into()),
            child_key: ThreadKey(format!("@peer:child-{id}")),
            child_remote: Some("peer".into()),
            child_thread: ThreadId(format!("child-{id}")),
            target_label: "Peer".into(),
            launch_route: None,
            provider: ProviderId("claude".into()),
            model: Some("test-model".into()),
            cwd: "/repo".into(),
            branch: None,
            created_at: id as u64,
            delivered: id != 0,
            work_split_attempt: None,
        }
    }

    #[test]
    fn remote_delegation_history_prunes_only_delivered_inactive_links() {
        let home = tempfile::tempdir().unwrap();
        let file = delegation_file(home.path());
        assert!(remote_delegations(home.path()).unwrap().is_empty());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, serde_json::to_vec(&(0..REMOTE_DELEGATION_LIMIT + 2).map(saved_link).collect::<Vec<_>>()).unwrap()).unwrap();
        let mut latest = saved_link(REMOTE_DELEGATION_LIMIT + 1);
        latest.branch = Some("new-branch".into());
        let inactive = std::collections::BTreeSet::from([
            saved_link(0).child_key, saved_link(2).child_key, saved_link(REMOTE_DELEGATION_LIMIT).child_key,
        ]);
        latest.delivered = false;
        save_remote_delegation(home.path(), latest.clone(), &inactive).unwrap();
        let links = remote_delegations(home.path()).unwrap();
        assert_eq!(links.len(), REMOTE_DELEGATION_LIMIT);
        assert_eq!(links.first().unwrap().created_at, 0);
        assert_eq!(links[1].created_at, 1);
        assert_eq!(links.last().unwrap().branch, latest.branch);
        assert!(links.iter().all(|link| link.created_at != 2 && link.created_at != REMOTE_DELEGATION_LIMIT as u64));
        assert!(links.last().unwrap().delivered);
        mark_remote_delegation_delivered(home.path(), &saved_link(0).child_key).unwrap();
        assert!(remote_delegations(home.path()).unwrap()[0].delivered);
        assert_eq!(links.iter().filter(|link| link.child_key == latest.child_key).count(), 1);
    }

    #[test]
    fn remote_delegation_lease_merges_concurrent_writes_and_delivery() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path();
        let file = delegation_file(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut legacy = serde_json::to_value(saved_link(0)).unwrap();
        legacy.as_object_mut().unwrap().remove("delivered");
        std::fs::write(&file, serde_json::to_vec(&vec![legacy]).unwrap()).unwrap();
        assert!(!remote_delegations(path).unwrap()[0].delivered);

        let writers = std::sync::Barrier::new(9);
        std::thread::scope(|scope| {
            for id in 1..=8 {
                let writers = &writers;
                scope.spawn(move || {
                    writers.wait();
                    save_remote_delegation(path, saved_link(id), &Default::default()).unwrap();
                });
            }
            writers.wait();
            mark_remote_delegation_delivered(path, &saved_link(0).child_key).unwrap();
        });
        let links = remote_delegations(path).unwrap();
        assert_eq!(links.iter().map(|link| link.created_at).collect::<Vec<_>>(), (0..=8).collect::<Vec<_>>());
        assert!(links[0].delivered);
        assert!(file.with_extension("lease").is_file());
    }

    fn wait_send(adapter: &super::super::FakeAdapter, contains: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(text) = adapter.calls().into_iter().find_map(|op| match op { super::super::fake::FakeOp::Send(text) if text.contains(contains) => Some(text), _ => None }) { return text; }
            assert!(std::time::Instant::now() < deadline, "parent did not receive result");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn sends_child_result_to_idle_parent_and_keeps_initial_prompt() {
        let adapter = Arc::new(super::super::FakeAdapter::new(scripted(TurnOutcome::Completed, super::super::RunStatus::Idle)));
        let sup = Supervisor::new(vec![adapter.clone()]); let parent = start_parent(&sup);
        let out = delegate(&sup, DelegateRequest { parent: parent.clone(), provider: ProviderId("fake".into()), task: "fix it".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }).unwrap();
        assert_eq!(adapter.calls().iter().filter_map(|op| match op { super::super::fake::FakeOp::StartPrompt(text) => Some(text.as_str()), _ => None }).last(), Some("fix it"));
        assert!(wait_send(&adapter, "子スレッド（fake /").contains("child answer"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!sup.list().iter().find(|t| t.thread_id == parent).unwrap().status.is_exited());
        sup.send(&parent, "again").unwrap();
        assert_ne!(out.child.0, "");
    }

    #[test]
    fn waits_for_running_parent_to_become_idle() {
        use super::super::{fake::FakeOp, RunStatus};

        let mut script = scripted(TurnOutcome::Completed, RunStatus::Running);
        script.rules.push(super::super::FakeRule { text: "release".into(), events: vec![AgentEvent::Status { status: RunStatus::Idle }] });
        let adapter = Arc::new(super::super::FakeAdapter::new(script));
        let sup = Supervisor::new(vec![adapter.clone()]);
        let deadline = Duration::from_secs(5);
        let (events_tx, events_rx) = mpsc::channel();
        let sub = sup.subscribe(Arc::new(move |event| {
            let _ = events_tx.send(event.clone());
        }));
        let parent = start_parent(&sup);
        let running = std::iter::from_fn(|| events_rx.recv_timeout(deadline).ok()).any(|event| {
            event.thread_id == parent && matches!(event.event, AgentEvent::Status { status: RunStatus::Running })
        });
        assert!(running, "parent did not start running");

        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut release_rx = Some(release_rx);
        delegate_with_wait(&std::env::temp_dir(), &sup, DelegateRequest { parent: parent.clone(), provider: ProviderId("fake".into()), task: "task".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }, move |rx| {
            if let Some(release) = release_rx.take() {
                waiting_tx.send(()).unwrap();
                release.recv_timeout(deadline).unwrap();
            }
            rx.recv_timeout(deadline).is_ok()
        }).unwrap();
        waiting_rx.recv_timeout(deadline).expect("delegate did not wait for parent");
        assert!(!adapter.calls().iter().any(|op| matches!(op, FakeOp::Send(text) if text.starts_with("子スレッド"))));
        sup.send(&parent, "release").unwrap();
        release_tx.send(()).unwrap();
        loop {
            let event = events_rx.recv_timeout(deadline).expect("parent did not receive result");
            if event.thread_id == parent {
                if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = event.event {
                    if text.starts_with("子スレッド（fake /") {
                        assert!(text.contains("child answer"));
                        break;
                    }
                }
            }
        }
        sup.unsubscribe(sub);
    }

    #[test]
    fn sends_failed_child_result() {
        let adapter = Arc::new(super::super::FakeAdapter::new(scripted(TurnOutcome::Failed { message: "broken".into() }, super::super::RunStatus::Idle)));
        let sup = Supervisor::new(vec![adapter.clone()]); let parent = start_parent(&sup);
        delegate(&sup, DelegateRequest { parent, provider: ProviderId("fake".into()), task: "task".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }).unwrap();
        assert_eq!(wait_send(&adapter, "子スレッドが失敗"), "子スレッドが失敗: broken");
    }

    #[test]
    fn worktree_branch_uses_task_slug_and_unique_suffix() {
        let path = std::env::temp_dir().join(format!("hisyocode-delegate-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&path).unwrap();
        let git = |args: &[&str]| crate::sys::cmd("git").current_dir(&path).args(args).output().unwrap();
        assert!(git(&["init", "-q"]).status.success());
        git(&["config", "user.email", "test@example.com"]); git(&["config", "user.name", "Test"]);
        std::fs::write(path.join("README"), "test").unwrap(); git(&["add", "README"]); assert!(git(&["commit", "-qm", "init"]).status.success());
        let slug = crate::generate::branch_name("Fix the parser").unwrap();
        let first = format!("hisyocode/{slug}");
        assert_eq!(unique_branch(&path, &first), first);
        assert!(git(&["branch", &first]).status.success());
        assert_eq!(unique_branch(&path, &first), format!("{first}-1"));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn worktree_setup_runs_only_for_a_new_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| crate::sys::cmd("git").args(args).output().unwrap();
        assert!(git(&["-C", repo.to_str().unwrap(), "init", "-q", "-b", "main"]).status.success());
        assert!(git(&["-C", repo.to_str().unwrap(), "-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "-qm", "initial", "--allow-empty"]).status.success());
        std::fs::write(repo.join(".worktreeinclude"), "included.txt\n").unwrap();
        std::fs::write(repo.join("included.txt"), "copied").unwrap();
        let action = crate::project_actions::add(&repo, "mark", "sh", vec!["-c".into(), "touch action-ran".into()]).unwrap();
        crate::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
        let source = ProjectDirectory::new(&repo, Location::Native).unwrap();
        crate::project_actions::set_permission(tmp.path(), &source, true).unwrap();

        let (worktree, _, created, report) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &repo, "task", Some("issue-61-test".into()), None).unwrap();
        assert!(created);
        assert_eq!(report.setup.unwrap().copied_files, vec![PathBuf::from("included.txt")]);
        assert!(worktree.join("action-ran").exists());
        std::fs::remove_file(worktree.join("action-ran")).unwrap();
        std::fs::remove_file(worktree.join("included.txt")).unwrap();

        let (reused, _, created, report) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &repo, "task", Some("issue-61-test".into()), None).unwrap();
        assert!(!created);
        assert!(report.setup.is_none());
        assert!(!reused.join("action-ran").exists());
        assert!(!reused.join("included.txt").exists());
    }

    #[test]
    fn setup_from_linked_worktree_uses_main_checkout_includes_and_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo"); std::fs::create_dir_all(&repo).unwrap();
        let git = |cwd: &Path, args: &[&str]| crate::sys::cmd("git").args(["-C", cwd.to_str().unwrap()]).args(args).output().unwrap();
        assert!(git(&repo, &["init", "-q", "-b", "main"]).status.success());
        assert!(git(&repo, &["config", "user.name", "Test"]).status.success()); assert!(git(&repo, &["config", "user.email", "test@example.org"]).status.success());
        std::fs::write(repo.join("tracked"), "tracked").unwrap(); assert!(git(&repo, &["add", "tracked"]).status.success()); assert!(git(&repo, &["commit", "-qm", "init"]).status.success());
        std::fs::write(repo.join(".worktreeinclude"), "included.txt\n").unwrap(); std::fs::write(repo.join("included.txt"), "included").unwrap();
        let action = crate::project_actions::add(&repo, "main-action", "sh", vec!["-c".into(), "touch main-action-ran".into()]).unwrap();
        crate::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
        let source = ProjectDirectory::new(&repo, Location::Native).unwrap(); crate::project_actions::set_permission(tmp.path(), &source, true).unwrap();
        let linked = crate::worktrees::create_worktree(&repo, "linked", &tmp.path().join(".hisyocode")).unwrap();
        let (new, _, _, report) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &linked, "task", Some("from-linked".into()), None).unwrap();
        assert!(report.setup.unwrap().copied_files.contains(&PathBuf::from("included.txt")));
        assert_eq!(std::fs::read_to_string(new.join("included.txt")).unwrap(), "included");
        assert!(new.join("main-action-ran").exists());
    }

    fn monorepo(home: &Path) -> (PathBuf, PathBuf) {
        let repo = home.join("repo");
        let sub = repo.join("packages/app");
        std::fs::create_dir_all(&sub).unwrap();
        let git = |args: &[&str]| crate::sys::cmd("git").args(["-C", repo.to_str().unwrap()]).args(args).output().unwrap();
        assert!(git(&["init", "-q", "-b", "main"]).status.success());
        assert!(git(&["config", "user.name", "Test"]).status.success()); assert!(git(&["config", "user.email", "test@example.org"]).status.success());
        std::fs::write(sub.join("tracked"), "tracked").unwrap(); assert!(git(&["add", "."]).status.success()); assert!(git(&["commit", "-qm", "init"]).status.success());
        (repo, sub)
    }

    #[test]
    fn setup_from_monorepo_subfolder_uses_its_action_and_permission_and_target() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, sub) = monorepo(tmp.path());
        let (program, args) = if cfg!(windows) {
            ("cmd", vec!["/C".into(), "cd > action-cwd".into()])
        } else {
            ("sh", vec!["-c".into(), "pwd > action-cwd".into()])
        };
        let action = crate::project_actions::add(&sub, "sub-action", program, args).unwrap();
        crate::project_actions::set_when(&sub, &action.id, Some("worktree")).unwrap();
        let source = ProjectDirectory::new(&sub, Location::Native).unwrap(); crate::project_actions::set_permission(tmp.path(), &source, true).unwrap();
        let (new, _, _, _) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &sub, "task", Some("from-subfolder".into()), None).unwrap();
        let target = new.join("packages/app");
        let actual = std::fs::read_to_string(target.join("action-cwd")).unwrap();
        let actual = actual.trim();
        let actual = std::fs::canonicalize(actual).unwrap_or_else(|_| actual.into());
        let expected = std::fs::canonicalize(&target).unwrap_or(target);
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[test]
    fn setup_through_repo_and_subfolder_symlinks_copies_includes_and_runs_action() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let (repo, sub) = monorepo(tmp.path());
        let repo_link = tmp.path().join("repo-link");
        let sub_link = tmp.path().join("sub-link");
        symlink(&repo, &repo_link).unwrap();
        symlink(&sub, &sub_link).unwrap();
        std::fs::write(repo.join(".worktreeinclude"), "root-only.txt\n").unwrap();
        std::fs::write(repo.join("root-only.txt"), "root").unwrap();
        std::fs::write(sub.join(".worktreeinclude"), "sub-only.txt\n").unwrap();
        std::fs::write(sub.join("sub-only.txt"), "subfolder").unwrap();
        let action = crate::project_actions::add(&sub, "sub-action", "sh", vec!["-c".into(), "cat sub-only.txt > action-ran".into()]).unwrap();
        crate::project_actions::set_when(&sub, &action.id, Some("worktree")).unwrap();
        let source = ProjectDirectory::new(&sub, Location::Native).unwrap();
        crate::project_actions::set_permission(tmp.path(), &source, true).unwrap();

        for (cwd, branch) in [(repo_link.join("packages/app"), "via-repo"), (sub_link, "via-subfolder")] {
            let (worktree, _, created, report) = prepare_worktree_with_setup_in(
                tmp.path(), &Location::Native, &cwd, "task", Some(branch.into()), None,
            ).unwrap();
            assert!(created);
            assert_eq!(report.setup.unwrap().ran_actions.len(), 1);
            assert_eq!(std::fs::read_to_string(worktree.join("root-only.txt")).unwrap(), "root");
            let target = worktree.join("packages/app");
            assert_eq!(std::fs::read_to_string(target.join("sub-only.txt")).unwrap(), "subfolder");
            assert_eq!(std::fs::read_to_string(target.join("action-ran")).unwrap(), "subfolder");
            assert!(!worktree.join("sub-only.txt").exists());
        }
    }

    #[test]
    fn delegate_failed_launch_removes_only_new_worktree_and_branch() {
        let home = tempfile::tempdir().unwrap();
        let (repo, _) = monorepo(home.path());
        let sup = Supervisor::new(vec![Arc::new(super::super::FakeAdapter::new(super::super::FakeScript::new("parent")))]);
        let parent = start_parent(&sup);
        let git = |args: &[&str]| crate::sys::cmd("git").current_dir(&repo).args(args).output().unwrap();
        assert!(git(&["branch", "existing"]).status.success());
        for branch in ["new-launch", "existing"] {
            let request = DelegateRequest {
                parent: parent.clone(), provider: ProviderId("missing".into()), task: "launch".into(),
                model: None, location: Location::Native, cwd: repo.clone(),
                worktree: Some(WorktreeChoice { branch: Some(branch.into()) }),
            };
            let error = delegate_detailed_in(home.path(), &sup, request).unwrap_err().to_string();
            assert!(!error.contains("後始末"), "{error}");
            let trees = git(&["worktree", "list", "--porcelain"]);
            assert_eq!(String::from_utf8_lossy(&trees.stdout).matches("worktree ").count(), 1);
            assert_eq!(git(&["show-ref", "--verify", &format!("refs/heads/{branch}")]).status.success(), branch == "existing");
        }
    }

    #[test]
    fn delegate_detailed_in_returns_worktree_setup_failure_with_log() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, _) = monorepo(tmp.path());
        let action = crate::project_actions::add(&repo, "fail setup", "sh", vec!["-c".into(), "echo setup-broken >&2; exit 7".into()]).unwrap();
        crate::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
        let source = ProjectDirectory::new(&repo, Location::Native).unwrap();
        crate::project_actions::set_permission(tmp.path(), &source, true).unwrap();
        let adapter = Arc::new(super::super::FakeAdapter::new(super::super::FakeScript::new("fake")));
        let sup = Supervisor::new(vec![adapter]);
        let parent = start_parent(&sup);
        let error = delegate_detailed_in(tmp.path(), &sup, DelegateRequest {
            parent, provider: ProviderId("fake".into()), task: "task".into(), model: None,
            location: Location::Native, cwd: repo, worktree: Some(WorktreeChoice { branch: Some("fail-setup".into()) }),
        }).unwrap_err();
        let DelegateError::WorktreeSetup(failure) = error else { panic!("unexpected error: {error:?}") };
        assert_eq!(failure.exit_code, Some(7));
        assert!(!failure.worktree_path.exists());
        let log = failure.log_path.unwrap();
        assert!(log.starts_with(tmp.path().join(".hisyocode/worktree-setup")));
        assert!(std::fs::read_to_string(log).unwrap().contains("stderr:\nsetup-broken"));
        assert_eq!(sup.list().len(), 1);
    }

    #[test]
    fn wsl_reuse_checks_the_git_directory_and_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ["source", "dest", "other"].map(|name| tmp.path().join(name));
        let [source, dest, other] = paths.each_ref().map(|path| path.to_str().unwrap());
        let git = |args: &[&str]| {
            let output = crate::sys::cmd("git").args(args).output().unwrap();
            if output.status.success() {
                Ok(String::from_utf8(output.stdout).unwrap().trim_end().to_string())
            } else {
                Err(String::from_utf8_lossy(&output.stderr).into_owned())
            }
        };
        for dir in [source, other] {
            git(&["init", "-q", "-b", "main", dir]).unwrap();
            git(&["-C", dir, "-c", "user.name=Test", "-c", "user.email=test@example.org",
                "-c", "commit.gpgsign=false", "commit", "-qm", "initial", "--allow-empty"]).unwrap();
        }
        git(&["-C", source, "worktree", "add", "-b", "task", dest]).unwrap();
        check_wsl_worktree(source, dest, "task", git).unwrap();
        assert!(check_wsl_worktree(source, dest, "main", git).is_err());
        assert!(check_wsl_worktree(other, dest, "task", git).is_err());
        let subdir = paths[1].join("nested");
        std::fs::create_dir(&subdir).unwrap();
        assert!(check_wsl_worktree(source, subdir.to_str().unwrap(), "task", git).is_err());
    }

    #[test]
    fn child_worktree_removal_rechecks_changes_and_keeps_the_branch() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().join(".hisyocode");
        let repo = ProjectDirectory::new(&fixture.path().join("parent repo"), Location::Native).unwrap();
        std::fs::create_dir(&repo.cwd).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        let commit = |project: &ProjectDirectory| {
            git(project, &[
                "-c", "core.hooksPath=.", "-c", "user.email=test@example.com", "-c", "user.name=Test",
                "commit", "-qm", "fixture",
            ]).unwrap();
        };
        std::fs::write(repo.cwd.join("file"), "initial").unwrap();
        std::fs::write(repo.cwd.join(".gitignore"), "ignored\n").unwrap();
        git(&repo, &["add", "file", ".gitignore"]).unwrap();
        commit(&repo);
        let path = crate::worktrees::create_worktree(&repo.cwd, "hisyocode/child", &base).unwrap();
        let child = ProjectDirectory::new(&path, Location::Native).unwrap();
        let status = || read_child_worktree(&child, &base).unwrap().unwrap().0;
        assert!(is_child_worktree_path(&child.cwd));
        assert_eq!(status().branch.as_deref(), Some("hisyocode/child"));
        assert!(!status().dirty);

        std::fs::write(path.join("file"), "edited").unwrap();
        let assert_preserved = |name: &str, content: &str| {
            assert!(status().dirty);
            assert_eq!(remove_child_worktree_in(&child, &base).unwrap_err(), "未コミットのファイルがある");
            assert_eq!(std::fs::read_to_string(path.join(name)).unwrap(), content);
        };
        assert_preserved("file", "edited");
        git(&child, &["add", "file"]).unwrap();
        assert_preserved("file", "edited");
        commit(&child);
        std::fs::write(path.join("untracked"), "keep").unwrap();
        assert_preserved("untracked", "keep");
        std::fs::remove_file(path.join("untracked")).unwrap();
        std::fs::write(path.join("ignored"), "build output").unwrap();
        assert!(!status().dirty);

        let head = git(&child, &["rev-parse", "HEAD"]).unwrap();
        remove_child_worktree_in(&child, &base).unwrap();
        assert!(!path.exists());
        assert!(read_child_worktree(&child, &base).unwrap().is_none());
        assert_eq!(git(&repo, &["rev-parse", "refs/heads/hisyocode/child"]).unwrap(), head);
        assert_eq!(std::fs::read_to_string(repo.cwd.join("file")).unwrap(), "initial");
    }

    #[test]
    fn child_worktree_removal_rejects_an_ordinary_repo_at_a_managed_path() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().join(".hisyocode");
        let path = base.join("worktrees").join("project").join("ordinary");
        std::fs::create_dir_all(&path).unwrap();
        let repo = ProjectDirectory::new(&path, Location::Native).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        assert!(is_child_worktree_path(&path));
        assert!(remove_child_worktree_in(&repo, &base).is_err());
        assert!(path.join(".git").is_dir());
    }

    #[test]
    fn wsl_worktree_argv_and_destination_are_linux_paths() {
        assert_eq!(
            wsl_git_argv("Ubuntu", &["-C", "/home/me/repo", "rev-parse", "--show-toplevel"]),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "rev-parse", "--show-toplevel"]
        );
        assert_eq!(
            wsl_show_ref_argv("Ubuntu", "/home/me/repo", "hisyocode/task"),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "show-ref", "--verify", "--quiet", "refs/heads/hisyocode/task"]
        );
        assert_eq!(
            wsl_worktree_add_argv("Ubuntu", "/home/me/repo", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task", true),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "worktree", "add", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task"]
        );
        assert_eq!(
            wsl_worktree_add_argv("Ubuntu", "/home/me/repo", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task", false),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "worktree", "add", "-b", "hisyocode/task", "/home/me/.hisyocode/worktrees/repo/hisyocode-task"]
        );
        assert_eq!(
            wsl_worktree_path("/home/me", Path::new("/work/repo"), "hisyocode/task-1").unwrap(),
            PathBuf::from("/home/me/.hisyocode/worktrees/repo/hisyocode-task-1")
        );
    }
}
