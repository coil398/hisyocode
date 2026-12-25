//! チェックポイントは hidden ref だけを書く。HEAD・ブランチ・index・worktree は動かさない。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use crate::agent::location::Location;
use crate::session::{CheckpointRef, GitContext, Session, SessionId};
use crate::terminal::ProjectDirectory;

mod restore;
mod status;
mod tree;
mod turn;

use restore::{git_filesystem_path, normalize_git_path, session_repo_root};
#[cfg(test)]
use restore::ARCHIVE_EXISTS;
pub use restore::{
    WorktreeArchiveSnapshot, checkpoint_turns_for_repos, delete_worktree_archive,
    is_linked_worktree, preview_restore_repos, restore_previewed_repos, save_safety,
    save_worktree_archive,
};
pub(crate) use restore::worktree_git_operation;
use status::parse_numstat;
pub use status::{
    ArchiveGitStatus, WorkingChange, ahead_behind, checked_working_changes, git_context,
    parse_ahead_behind, parse_porcelain, working_changes,
};
pub(crate) use status::parse_porcelain_z;
use tree::{
    TempIndex, commit_tree, git, git_command, git_index, git_output, head_commit, sanitize_segment,
    save_at, turn_worktree_tree_with,
};
#[cfg(test)]
use tree::turn_worktree_tree;
pub use tree::strip_verbatim;
pub(crate) use tree::{commit_tree_id, index_tree, worktree_tree};
use turn::{phone_turn_ref, record_checkpoint_repos, save_turn_ref, save_turn_ref_for_turn};
#[cfg(all(test, unix))]
use turn::save_turn_ref_in_shell;
pub use turn::{
    TurnDiffRange, diff_from_commit_to_working, discard_turn_checkpoints_in, load_turn_baselines,
    save_turn_end, turn_diff_label, turn_diff_ranges_for, turn_patch,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStat {
    pub path: PathBuf,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTarget {
    pub repo: PathBuf,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoRestoreStatus {
    Ready { stats: Vec<DiffStat> },
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRestorePreview {
    pub repo: PathBuf,
    pub repo_root: PathBuf,
    pub commit: Option<String>,
    pub label: String,
    pub blocking: bool,
    pub status: RepoRestoreStatus,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RepoRestoreOutcome {
    pub repo: PathBuf,
    pub label: String,
    pub result: Result<Vec<DiffStat>, String>,
}

/// `refs/hisyocode/checkpoints/<session>/<turn>`。session は ref の1セグメントに収める。
pub fn ref_name(session: &SessionId, turn: u32) -> String {
    format!(
        "refs/hisyocode/checkpoints/{}/{}",
        sanitize_segment(&session.0),
        turn
    )
}

pub fn save(repo: &Path, session: &SessionId, turn: u32) -> Result<CheckpointRef, String> {
    let checkpoint = save_turn_ref(
        repo,
        ref_name(session, turn),
        format!("hisyocode checkpoint {turn}"),
    )?;
    record_checkpoint_repos(&crate::sys::home_dir(), session, std::iter::once(repo_root(repo)));
    Ok(checkpoint)
}

#[cfg(test)]
fn save_for_turn_repos(
    repos: &[PathBuf], location: &Location, session: &SessionId, turn: impl FnOnce() -> Result<u32, String>,
) {
    save_for_turn_repos_in(&crate::sys::home_dir(), repos, location, session, turn);
}

struct BackgroundSave {
    home: PathBuf,
    repos: Vec<PathBuf>,
    location: Location,
    session: SessionId,
    turn: u32,
}

struct ActiveSave {
    home: PathBuf,
    session: SessionId,
    turn: u32,
    cancelled: bool,
}

struct BackgroundSaves {
    pending: VecDeque<BackgroundSave>,
    active: Vec<ActiveSave>,
    // A cancelled save keeps its session slot until its refs have been deleted.
    cleaning_up: Vec<(PathBuf, SessionId)>,
}

impl BackgroundSaves {
    fn next_ready(&self) -> Option<usize> {
        self.pending.iter().position(|job| {
            !self.active.iter().any(|active| active.home == job.home && active.session == job.session)
                && !self.cleaning_up.iter().any(|(home, session)| home == &job.home && session == &job.session)
        })
    }
}

static BACKGROUND_SAVES: (Mutex<BackgroundSaves>, Condvar) = (
    Mutex::new(BackgroundSaves { pending: VecDeque::new(), active: Vec::new(), cleaning_up: Vec::new() }),
    Condvar::new(),
);

pub fn save_for_turn_repos_background_in(
    home: &Path, repos: &[PathBuf], location: &Location, session: &SessionId, turn: impl FnOnce() -> Result<u32, String>,
) {
    let Some(main) = repos.first() else { return };
    if repos.len() == 1 && quick_has_no_linked_worktree(&filesystem_cwd(main, Some(location))) {
        return;
    }
    let turn = match turn() {
        Ok(turn) => turn,
        Err(error) => {
            crate::dlog::err("checkpoint.turn.save", &format!("thread={} {error}", session.0));
            return;
        }
    };

    const MAX_WORKERS: usize = 4;
    static WORKERS: OnceLock<usize> = OnceLock::new();
    let workers = WORKERS.get_or_init(|| {
        let mut started = 0;
        for index in 0..MAX_WORKERS {
            match std::thread::Builder::new().name(format!("checkpoint-save-{index}")).spawn(run_background_saves) {
                Ok(_) => started += 1,
                Err(error) => crate::dlog::err("checkpoint.turn.save", &format!("worker={index} {error}")),
            }
        }
        started
    });
    if *workers == 0 {
        return;
    }

    let (queue, wake) = &BACKGROUND_SAVES;
    let mut queue = queue.lock().unwrap();
    if !queue.pending.iter().any(|job| job.home == home && &job.session == session && job.turn == turn) {
        queue.pending.push_back(BackgroundSave {
            home: home.to_owned(), repos: repos.to_vec(), location: location.clone(), session: session.clone(), turn,
        });
        wake.notify_all();
    }
}

/// Wait until queued saves and their cancellation cleanup have finished.
pub fn wait_for_background_saves() {
    let (queue, wake) = &BACKGROUND_SAVES;
    drop(wake.wait_while(queue.lock().unwrap(), |queue| {
        !queue.active.is_empty() || !queue.cleaning_up.is_empty() || !queue.pending.is_empty()
    }).unwrap());
}

fn run_background_saves() {
    let (queue, wake) = &BACKGROUND_SAVES;
    loop {
        let job = {
            let mut state = queue.lock().unwrap();
            loop {
                if let Some(index) = state.next_ready() {
                    let job = state.pending.remove(index).unwrap();
                    state.active.push(ActiveSave {
                        home: job.home.clone(), session: job.session.clone(), turn: job.turn, cancelled: false,
                    });
                    break job;
                }
                state = wake.wait(state).unwrap();
            }
        };
        let result = std::panic::catch_unwind(|| {
            save_turn_repos(&job.home, &job.repos, &job.location, &job.session, || Ok(job.turn))
        });
        let cancelled = {
            let mut state = queue.lock().unwrap();
            let index = state.active.iter().position(|active| active.home == job.home && active.session == job.session).unwrap();
            let active = state.active.swap_remove(index);
            if active.cancelled {
                state.cleaning_up.push((active.home, active.session));
            }
            active.cancelled
        };
        match result {
            Ok(saved) if cancelled => {
                for (root, checkpoint) in saved {
                    // Delete only the ref value published by this save.
                    if let Err(error) = git(&root, &["update-ref", "-d", &checkpoint.git_ref, &checkpoint.commit]) {
                        crate::dlog::err("checkpoint.turn.save",
                            &format!("thread={} turn={} repo={} {error}", job.session.0, job.turn, root.display()));
                    }
                }
            }
            Err(_) => crate::dlog::err("checkpoint.turn.save",
                &format!("thread={} turn={} checkpoint worker panicked", job.session.0, job.turn)),
            Ok(_) => {}
        }
        if cancelled {
            queue.lock().unwrap().cleaning_up.retain(|(home, session)| home != &job.home || session != &job.session);
        }
        wake.notify_all();
    }
}

#[cfg(test)]
fn save_for_turn_repos_in(
    home: &Path, repos: &[PathBuf], location: &Location, session: &SessionId, turn: impl FnOnce() -> Result<u32, String>,
) {
    let Some(main) = repos.first() else { return };
    if repos.len() == 1 && quick_has_no_linked_worktree(&filesystem_cwd(main, Some(location))) {
        return;
    }
    save_turn_repos(home, repos, location, session, turn);
}

fn save_turn_repos(
    home: &Path, repos: &[PathBuf], location: &Location, session: &SessionId, turn: impl FnOnce() -> Result<u32, String>,
) -> Vec<(PathBuf, CheckpointRef)> {
    let started = Instant::now();
    let inspect = |path: &PathBuf| {
        let repo = filesystem_cwd(path, Some(location));
        inspect_repo(&repo).unwrap_or_else(|error| {
            crate::dlog::err("checkpoint.turn.save", &format!("thread={} repo={} {error}", session.0, repo.display()));
            None
        })
    };
    let mut infos = std::thread::scope(|scope| {
        let handles: Vec<_> = repos.iter().skip(1).map(|path| scope.spawn(move || inspect(path))).collect();
        let main = repos.first().and_then(inspect);
        std::iter::once(main).chain(handles.into_iter().map(|handle| handle.join().unwrap())).collect::<Vec<_>>()
    }).into_iter();
    let main_info = infos.next().flatten();
    let main_common = main_info.as_ref().map(|info| info.common_dir.clone());
    let mut seen = std::collections::HashSet::new();
    let mut targets = Vec::new();
    if let Some(info) = main_info {
        seen.insert(info.root.clone());
        if info.linked {
            targets.push((info.root, info.git_dir, false));
        }
    }
    for info in infos.flatten() {
        if !seen.insert(info.root.clone()) {
            continue;
        }
        let private = info.linked || main_common.as_ref().is_some_and(|main| *main == info.common_dir);
        targets.push((info.root, info.git_dir, private));
    }
    if targets.is_empty() { return Vec::new(); }
    let index = match turn() {
        Ok(index) => index,
        Err(error) => {
            crate::dlog::err("checkpoint.turn.save", &format!("thread={} {error}", session.0));
            return Vec::new();
        }
    };
    let results = std::thread::scope(|scope| {
        let handles: Vec<_> = targets.iter().map(|(root, git_dir, private)| {
            scope.spawn(move || {
                let started = Instant::now();
                let git_ref = repo_ref_name(session, index, *private);
                let result = std::panic::catch_unwind(|| {
                    save_turn_ref_for_turn(root, git_dir, git_ref, format!("hisyocode checkpoint {index}"))
                }).unwrap_or_else(|_| Err("repository save panicked".into()));
                (result, started.elapsed().as_millis())
            })
        }).collect();
        handles.into_iter().map(|handle| handle.join().unwrap()).collect::<Vec<_>>()
    });
    let mut saved = Vec::new();
    let mut reused = 0;
    let slowest = targets.iter().zip(&results).max_by_key(|(_, (_, ms))| *ms)
        .map(|((root, _, _), (_, ms))| (root.display().to_string(), *ms));
    for ((root, _, _), (result, _)) in targets.iter().zip(results) {
        match result {
            Ok((checkpoint, was_reused)) => {
                saved.push((root.clone(), checkpoint));
                reused += usize::from(was_reused);
            }
            Err(error) => crate::dlog::err("checkpoint.turn.save",
                &format!("thread={} turn={index} repo={} {error}", session.0, root.display())),
        }
    }
    record_checkpoint_repos(home, session, saved.iter().map(|(root, _)| Ok(root.clone())));
    crate::dlog::kv("checkpoint.turn.repos", &[
        ("thread", &session.0), ("turn", &index.to_string()), ("candidates", &repos.len().to_string()),
        ("targets", &targets.len().to_string()), ("saved", &saved.len().to_string()),
        ("reused", &reused.to_string()),
        ("slowest", &slowest.as_ref().map_or(String::new(), |(root, _)| root.clone())),
        ("slowest_ms", &slowest.as_ref().map_or(0, |(_, ms)| *ms).to_string()),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    saved
}

fn quick_has_no_linked_worktree(path: &Path) -> bool {
    if !path.is_absolute()
        || std::env::var_os("GIT_DIR").is_some()
        || std::env::var_os("GIT_WORK_TREE").is_some()
    {
        return false;
    }
    for dir in path.ancestors() {
        match std::fs::symlink_metadata(dir.join(".git")) {
            Ok(meta) => return meta.is_dir(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    true
}

struct RepoInfo {
    root: PathBuf,
    git_dir: PathBuf,
    common_dir: String,
    linked: bool,
}

fn inspect_repo(cwd: &Path) -> Result<Option<RepoInfo>, String> {
    let args = ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-dir", "--git-common-dir"];
    let output = git_command(cwd, &args, None)?.output().map_err(|err| format!("git: {err}"))?;
    if output.status.code() == Some(128) {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.starts_with("fatal: not a git repository (or any ")
            || error.starts_with("fatal: this operation must be run in a work tree")
        {
            return Ok(None);
        }
    }
    let out = git_output(&args, Ok(output))?;
    let text = String::from_utf8_lossy(&out);
    let mut lines = text.lines().map(|line| line.trim_end_matches('\r')).filter(|line| !line.is_empty());
    let (Some(top), Some(git_dir_raw), Some(common_raw)) = (lines.next(), lines.next(), lines.next()) else {
        return Err("git rev-parse: unexpected output".into());
    };
    let root = std::fs::canonicalize(git_filesystem_path(cwd, top))
        .map(strip_verbatim)
        .map_err(|error| error.to_string())?;
    let git_dir_fs = git_filesystem_path(cwd, git_dir_raw);
    let git_dir = std::fs::canonicalize(&git_dir_fs)
        .map(strip_verbatim)
        .unwrap_or_else(|_| strip_verbatim(git_dir_fs));
    let norm_git = normalize_git_path(cwd, git_dir_raw);
    let norm_common = normalize_git_path(cwd, common_raw);
    Ok(Some(RepoInfo {
        root,
        git_dir,
        common_dir: norm_common.clone(),
        linked: norm_git != norm_common,
    }))
}

fn repo_root(cwd: &Path) -> Result<PathBuf, String> {
    find_repo_root(cwd)?.ok_or_else(|| "Git リポジトリがありません".into())
}

fn find_repo_root(cwd: &Path) -> Result<Option<PathBuf>, String> {
    let args = ["rev-parse", "--show-toplevel"];
    let output = git_command(cwd, &args, None)?.output().map_err(|err| format!("git: {err}"))?;
    if output.status.code() == Some(128) {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.starts_with("fatal: not a git repository (or any ")
            || error.starts_with("fatal: this operation must be run in a work tree")
        {
            return Ok(None);
        }
    }
    let root = git_output(&args, Ok(output))?;
    let root = String::from_utf8_lossy(&root);
    std::fs::canonicalize(git_filesystem_path(cwd, root.trim_end_matches(['\r', '\n'])))
        .map(strip_verbatim).map(Some).map_err(|error| error.to_string())
}

// linked worktree とその本体は通常の refs を共有する。
fn secondary_ref_is_private(root: &Path, main: Option<&Path>) -> bool {
    let common = |cwd: &Path| git(cwd, &["rev-parse", "--git-common-dir"]).ok()
        .map(|path| normalize_git_path(cwd, &path));
    is_linked_worktree(root) || main.is_some_and(|main| common(root).zip(common(main)).is_some_and(|(a, b)| a == b))
}

fn repo_ref_name(session: &SessionId, turn: u32, private: bool) -> String {
    let standard = ref_name(session, turn);
    if private {
        standard.replacen("refs/", "refs/worktree/", 1)
    } else {
        standard
    }
}

fn filesystem_cwd<'a>(cwd: &'a Path, location: Option<&Location>) -> Cow<'a, Path> {
    location.and_then(|loc| ProjectDirectory::with_default_location(cwd, loc.clone()).ok())
        .and_then(|project| crate::project::project_files::filesystem_root(&project).ok())
        .map_or(Cow::Borrowed(cwd), Cow::Owned)
}

pub fn delete(repo: &Path, git_ref: &str) -> Result<(), String> {
    if !git_ref.starts_with("refs/hisyocode/checkpoints/") {
        return Err("ref is not a hisyocode checkpoint".into());
    }
    git(repo, &["update-ref", "-d", git_ref])?;
    Ok(())
}

#[cfg(test)]
mod tests;
