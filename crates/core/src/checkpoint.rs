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

/// 履歴からターン番号を求めるのは linked worktree のときだけ。
pub fn save_for_turn_if_worktree(
    cwd: &Path, location: &Location, session: &SessionId, turn: impl FnOnce() -> Result<u32, String>,
) {
    let root = filesystem_cwd(cwd, Some(location));
    if quick_has_no_linked_worktree(&root) {
        return;
    }
    if is_linked_worktree(&root) {
        if let Err(error) = turn().and_then(|index| save(&root, session, index)) {
            crate::dlog::err("checkpoint.turn.save", &format!("thread={} {error}", session.0));
        }
    }
}

pub fn save_for_turn_repos(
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

pub fn save_for_turn_repos_in(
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
        .and_then(|project| crate::project_files::filesystem_root(&project).ok())
        .map_or(Cow::Borrowed(cwd), Cow::Owned)
}

pub fn save_turn_end(
    repo: &Path,
    session: &SessionId,
    turn: u32,
    started_at: u64,
    baseline: &CheckpointRef,
) -> Result<(), String> {
    let reference = phone_turn_ref(session, turn, started_at);
    save_at(
        repo,
        format!("{reference}-end"),
        format!("hisyocode turn {turn} end"),
    )?;
    git(
        repo,
        &[
            "update-ref",
            &format!("{reference}-start"),
            &baseline.commit,
        ],
    )?;
    record_checkpoint_repos(&crate::sys::home_dir(), session, std::iter::once(repo_root(repo)));
    Ok(())
}

pub fn turn_patch(
    repo: &Path,
    session: &SessionId,
    turn: u32,
    started_at: u64,
    path: Option<&Path>,
) -> Result<Option<Vec<crate::project_git::FileDiff>>, String> {
    let reference = phone_turn_ref(session, turn, started_at);
    let start = format!("{reference}-start");
    let end = format!("{reference}-end");
    let (Ok(from), Ok(to)) = (
        git(repo, &["rev-parse", "--verify", "--quiet", &start]),
        git(repo, &["rev-parse", "--verify", "--quiet", &end]),
    ) else {
        return Ok(None);
    };
    let project = crate::terminal::ProjectDirectory::new(repo, Default::default())?;
    crate::project_git::commit_diff(&project, &from, &to, path).map(Some)
}

fn phone_turn_ref(session: &SessionId, turn: u32, started_at: u64) -> String {
    format!("{}-phone-{started_at}", ref_name(session, turn))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnDiffRange {
    pub turn: u32,
    pub label: String,
    pub from_commit: String,
    pub to_commit: Option<String>,
}

pub fn turn_diff_label(turn: &crate::session::Turn) -> String {
    let text = turn.items.iter().find_map(|item| match item {
        crate::session::TurnItem::UserMessage { text } => text.trim().lines().next(),
        _ => None,
    }).unwrap_or_default();
    let end = text.char_indices().nth(60).map_or(text.len(), |(index, _)| index);
    format!("#{} {}{}", turn.index + 1, &text[..end], if end < text.len() { "…" } else { "" }).trim_end().into()
}

pub fn turn_diff_ranges(session: &Session) -> Vec<TurnDiffRange> {
    let Some(project) = session.cwd.as_deref().and_then(|cwd|
        ProjectDirectory::new(cwd, session.location.clone().unwrap_or_default()).ok()) else { return Vec::new(); };
    turn_diff_ranges_for(session, &project)
}

pub fn turn_diff_ranges_for(session: &Session, project: &ProjectDirectory) -> Vec<TurnDiffRange> {
    let main = session_repo_root(session);
    let repo = crate::project_files::filesystem_root(project).ok().and_then(|cwd| repo_root(&cwd).ok());
    let primary = repo == main;
    let private = !primary && repo.as_deref().is_some_and(|root| secondary_ref_is_private(root, main.as_deref()));
    let sample = repo_ref_name(&session.id, 0, private);
    let prefix = sample.trim_end_matches("/0");
    let refs = crate::project_git::git(project, &["for-each-ref", "--format=%(refname) %(objectname)", prefix])
        .unwrap_or_default();
    let refs = String::from_utf8_lossy(&refs);
    let commits: std::collections::HashMap<_, _> = refs.lines().filter_map(|line| line.split_once(' ')).collect();
    let mut ranges: Vec<_> = session.turns.iter().filter_map(|turn| {
        let standard = repo_ref_name(&session.id, turn.index, private);
        let phone = turn.started_at.filter(|_| primary).map(|at| phone_turn_ref(&session.id, turn.index, at));
        let phone_commit = |suffix| phone.as_ref().and_then(|name| commits.get(format!("{name}-{suffix}").as_str()).copied());
        let from = phone_commit("start")
            .or_else(|| commits.get(standard.as_str()).copied())
            .or_else(|| turn.checkpoint.as_ref().filter(|_| primary).map(|checkpoint| checkpoint.commit.as_str()))?;
        Some(TurnDiffRange {
            turn: turn.index, label: turn_diff_label(turn), from_commit: from.into(),
            to_commit: phone_commit("end").map(str::to_owned),
        })
    }).collect();
    for index in 1..ranges.len() {
        let next = &ranges[index];
        let to = ranges[index - 1].to_commit.clone().unwrap_or_else(|| next.from_commit.clone());
        ranges[index - 1].to_commit = Some(to);
    }
    ranges
}

pub fn diff_from_commit_to_working(
    project: &ProjectDirectory, from_commit: &str,
) -> Result<Vec<crate::project_git::FileDiff>, String> {
    use crate::project_git;
    let repo = project_git::repo_directory(project)?;
    let from = project_git::resolve_commit(&repo, from_commit)?;
    project_git::diff_from_commit_to_working(&repo, &from)
}

/// ログから再構築したターンに、送信前のファイル記録を載せる。
pub fn load_turn_baselines(session: &mut Session) {
    let Some(cwd) = session.cwd.as_deref() else { return; };
    if !session.turns.iter().any(|turn| turn.checkpoint.is_none()) {
        return;
    }
    let cwd = filesystem_cwd(cwd, session.location.as_ref());
    let prefix = format!("refs/hisyocode/checkpoints/{}/", sanitize_segment(&session.id.0));
    let Ok(refs) = git(&cwd, &["for-each-ref", "--format=%(refname) %(objectname)", &prefix]) else { return; };
    let commits: std::collections::HashMap<_, _> = refs.lines().filter_map(|line| line.split_once(' ')).collect();
    for turn in session.turns.iter_mut().filter(|turn| turn.checkpoint.is_none()) {
        let standard = ref_name(&session.id, turn.index);
        let phone = turn.started_at.map(|at| format!("{}-phone-{at}-start", standard));
        turn.checkpoint = [standard].into_iter().chain(phone).find_map(|git_ref| {
            let commit = (*commits.get(git_ref.as_str())?).into();
            Some(CheckpointRef { git_ref, commit })
        });
    }
}

fn save_turn_ref(repo: &Path, git_ref: String, message: String) -> Result<CheckpointRef, String> {
    save_at(repo, git_ref.clone(), message).inspect_err(|_| {
        let _ = git(repo, &["update-ref", "-d", &git_ref]);
    })
}

type TurnScan = (Instant, Option<String>, String);

fn save_turn_ref_for_turn(
    repo: &Path, git_dir: &Path, git_ref: String, message: String,
) -> Result<(CheckpointRef, bool), String> {
    static SLOTS: std::sync::OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<Option<TurnScan>>>>>> = std::sync::OnceLock::new();
    let arrived = Instant::now();
    let slot = {
        let mut slots = SLOTS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|error| error.into_inner());
        slots.entry(repo.to_path_buf()).or_default().clone()
    };
    let mut scan = slot.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((distro, cwd)) = cfg!(windows).then(|| crate::agent::location::unc_linux(&repo.to_string_lossy())).flatten() {
        let started = Instant::now();
        let cached = scan.as_ref().filter(|(started, _, _)| *started >= arrived);
        let location = Location::Wsl { distro };
        if let Some((commit, head, tree, reused)) = save_turn_ref_in_shell(repo, &location, &cwd, &git_ref, &message, cached)? {
            if !reused {
                *scan = Some((started, head, tree));
            }
            return Ok((CheckpointRef { git_ref, commit }, reused));
        }
    }
    let result = (|| {
        let head = head_commit(repo);
        let (tree, reused) = match scan.as_ref() {
            Some((started, cached_head, tree)) if *started >= arrived && *cached_head == head => (tree.clone(), true),
            _ => {
                let started = Instant::now();
                let tree = turn_worktree_tree_with(repo, head.as_deref(), Some(git_dir))?;
                *scan = Some((started, head.clone(), tree.clone()));
                (tree, false)
            }
        };
        let commit = commit_tree(repo, &tree, head.as_deref(), &message)?;
        git(repo, &["update-ref", &git_ref, &commit])?;
        Ok((CheckpointRef { git_ref: git_ref.clone(), commit }, reused))
    })();
    if result.is_err() {
        let _ = git(repo, &["update-ref", "-d", &git_ref]);
    }
    result
}

// Run all Git commands in the same WSL process tree. The script receives paths
// from Git as bytes and never passes a path list through the Windows bridge.
fn save_turn_ref_in_shell(
    repo: &Path,
    location: &Location,
    cwd: &str,
    git_ref: &str,
    message: &str,
    cached: Option<&TurnScan>,
) -> Result<Option<(String, Option<String>, String, bool)>, String> {
    use crate::agent::location::{self, CommandSpec, HostOs};
    use std::io::Write;
    use std::process::Stdio;

    let mut args = vec!["-s".into(), "--".into(), git_ref.into(), message.into()];
    if let Some((_, head, tree)) = cached {
        args.extend([head.clone().unwrap_or_default(), tree.clone()]);
    }
    let mut command = if matches!(location, Location::Wsl { .. }) {
        let spec = CommandSpec { program: "sh".into(), args, cwd: Some(cwd.into()), env: Vec::new() };
        let launch = location::build_launch(location, &spec, HostOs::Windows).map_err(|error| error.to_string())?;
        let mut command = crate::sys::cmd(&launch.program);
        location::apply_to_command(&launch, &mut command);
        command
    } else {
        let mut command = crate::sys::cmd("sh");
        command.args(args).current_dir(repo);
        command
    };
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|error| error.to_string())?;
    let written = child.stdin.take().unwrap().write_all(TURN_CHECKPOINT_SCRIPT.as_bytes());
    let output = git_output(&["checkpoint script"], child.wait_with_output())?;
    written.map_err(|error| error.to_string())?;
    let output = std::str::from_utf8(&output).map_err(|error| error.to_string())?;
    let mut lines = output.lines();
    match (lines.next(), lines.next(), lines.next(), lines.next()) {
        (Some("no-python3"), None, None, None) => Ok(None),
        (Some(commit), Some(head), Some(tree), Some(reused @ ("0" | "1"))) => {
            let head = (head != "-").then(|| head.to_owned());
            Ok(Some((commit.into(), head, tree.into(), reused == "1")))
        }
        _ => Err("git checkpoint script: unexpected output".into()),
    }
}

const TURN_CHECKPOINT_SCRIPT: &str = r#"
if ! command -v python3 >/dev/null 2>&1; then
    printf '%s\n' no-python3
    exit 0
fi
export LC_ALL=C GIT_TERMINAL_PROMPT=0
export GIT_AUTHOR_NAME=hisyocode GIT_AUTHOR_EMAIL=hisyocode@localhost
export GIT_COMMITTER_NAME=hisyocode GIT_COMMITTER_EMAIL=hisyocode@localhost
exec python3 - "$@" <<'PYTHON'
import os
import subprocess
import sys
import tempfile

ref, message, *cache = sys.argv[1:]


def git(*args, index=None, data=None, missing_ok=False):
    env = None if index is None else dict(os.environ, GIT_INDEX_FILE=os.fsdecode(index))
    result = subprocess.run(
        ["git", "-c", "core.longpaths=true", "-c", "user.name=hisyocode",
         "-c", "user.email=hisyocode@localhost", *args],
        input=data, stdin=subprocess.DEVNULL if data is None else None,
        stdout=subprocess.PIPE, env=env,
    )
    if missing_ok and result.returncode == 1:
        return b""
    result.check_returncode()
    return result.stdout


def paths(data):
    return data.split(b"\0")[:-1]


def nul(paths):
    return b"".join(path + b"\0" for path in paths)


def nested_head(path):
    try:
        top = git("-C", path, "rev-parse", "--show-toplevel")[:-1]
        if os.path.realpath(top) == os.path.realpath(path):
            return git("-C", path, "rev-parse", "--verify", "--quiet", "HEAD", missing_ok=True).strip()
    except subprocess.CalledProcessError:
        pass
    return b""


def worktree_tree(head, index, carry, real_index, destination):
    if os.path.isfile(real_index):
        subprocess.run(["cp", "-p", "--", real_index, index], check=True)
        if head:
            deleted = paths(git("diff-index", "--cached", "--diff-filter=D", "--no-renames",
                                "--raw", "--no-abbrev", "-z", head, index=index))
            entries = []
            for metadata, path in zip(deleted[::2], deleted[1::2]):
                mode, _, oid, *_ = metadata[1:].split()
                entries.append(mode + b" " + oid + b"\t" + path)
            if entries:
                git("update-index", "-z", "--index-info", index=index, data=nul(entries))
    elif head:
        git("read-tree", head, index=index)

    gitlinks = [entry.split(b"\t", 1)[1] for entry in paths(git("ls-files", "-s", "-z", index=index))
                if entry.startswith(b"160000 ")]
    if gitlinks:
        git("add", "-u", "--pathspec-from-file=-", "--pathspec-file-nul", index=index,
            data=nul(b":(exclude,literal)" + path for path in gitlinks))
    else:
        git("add", "-u", index=index)
    missing = [path for path in gitlinks if not os.path.exists(path)]
    if missing:
        git("update-index", "-z", "--force-remove", "--stdin", index=index, data=nul(missing))

    others = paths(git("ls-files", "-z", "--others", "--exclude-standard", index=index))
    untracked = [path for path in others if not path.endswith(b"/")]
    if os.path.exists(destination):
        subprocess.run(["cp", "-p", "--", destination, carry], check=True)
        live = set(untracked)
        stale = [path for path in paths(git("ls-files", "-z", index=carry)) if path not in live]
        if stale:
            git("update-index", "-z", "--force-remove", "--stdin", index=carry, data=nul(stale))
    if untracked:
        git("update-index", "--add", "-z", "--stdin", index=carry, data=nul(untracked))
    if os.path.exists(carry):
        entries = git("ls-files", "-s", "-z", index=carry)
        if entries:
            git("update-index", "-z", "--index-info", index=index, data=entries)

    nested = [path[:-1] for path in others if path.endswith(b"/")]
    updates = []
    for path in dict.fromkeys([*gitlinks, *nested]):
        if os.path.exists(path):
            oid = nested_head(path)
            if oid:
                updates.append(b"160000 " + oid + b"\t" + path)
    if updates:
        git("update-index", "-z", "--index-info", index=index, data=nul(updates))
    return git("write-tree", index=index).strip()


def publish(head, tree):
    parent = ["-p", head] if head else []
    commit = git("commit-tree", tree, *parent, "-m", message).strip()
    git("update-ref", ref, commit)
    return commit


try:
    head = git("rev-parse", "--verify", "--quiet", "HEAD", missing_ok=True).strip()
    reused = bool(cache and os.fsencode(cache[0]) == head)
    if reused:
        tree = os.fsencode(cache[1])
        commit = publish(head, tree)
    else:
        real_index = git("rev-parse", "--path-format=absolute", "--git-path", "index")[:-1]
        destination = git("rev-parse", "--path-format=absolute", "--git-path",
                          "hisyocode-untracked-index")[:-1]
        with tempfile.TemporaryDirectory(prefix=b"hisyocode-checkpoint-", dir=os.path.dirname(destination)) as temp:
            index = os.path.join(temp, b"index")
            carry = os.path.join(temp, b"carry")
            tree = worktree_tree(head, index, carry, real_index, destination)
            commit = publish(head, tree)
            if os.path.exists(carry):
                subprocess.run(["mv", "-f", "--", carry, destination], check=True)
    print(commit.decode("ascii"), (head or b"-").decode("ascii"), tree.decode("ascii"), int(reused), sep="\n")
except Exception:
    git("update-ref", "-d", ref)
    raise
PYTHON
"#;

fn checkpoint_repos_path(home: &Path, session: &SessionId) -> PathBuf {
    home.join(".hisyocode/checkpoint-repos").join(format!("{}.json", sanitize_segment(&session.0)))
}

fn load_checkpoint_repos(path: &Path) -> Result<Vec<PathBuf>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

fn record_checkpoint_repos(home: &Path, session: &SessionId, roots: impl IntoIterator<Item = Result<PathBuf, String>>) {
    use std::io::Write;
    static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let result = (|| -> Result<(), String> {
        let roots = roots.into_iter().collect::<Result<Vec<_>, _>>()?;
        if roots.is_empty() { return Ok(()); }
        let _guard = WRITE.lock().unwrap_or_else(|error| error.into_inner());
        let path = checkpoint_repos_path(home, session);
        let mut saved = load_checkpoint_repos(&path)?;
        let previous_count = saved.len();
        for root in roots {
            if !saved.contains(&root) { saved.push(root); }
        }
        if saved.len() == previous_count { return Ok(()); }
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|error| error.to_string())?;
        let bytes = serde_json::to_vec(&saved).map_err(|error| error.to_string())?;
        tmp.write_all(&bytes).map_err(|error| error.to_string())?;
        tmp.persist(path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if let Err(error) = result {
        crate::dlog::err("checkpoint.repos.record", &format!("thread={} {error}", session.0));
    }
}

/// 会話から削除したターンの記録を、通常・worktree 専用・スマホの各 ref から除く。
pub fn discard_turn_checkpoints(session: &Session, repos: &[RepoTarget], from: u32) -> Result<(), String> {
    discard_turn_checkpoints_in(&crate::sys::home_dir(), session, repos, from)
}

pub fn discard_turn_checkpoints_in(home: &Path, session: &Session, repos: &[RepoTarget], from: u32) -> Result<(), String> {
    {
        let mut queue = BACKGROUND_SAVES.0.lock().unwrap();
        let matches = |job_home: &Path, id: &SessionId, turn| job_home == home && id == &session.id && turn >= from;
        queue.pending.retain(|job| !matches(&job.home, &job.session, job.turn));
        for active in &mut queue.active {
            if matches(&active.home, &active.session, active.turn) {
                active.cancelled = true;
            }
        }
    }
    BACKGROUND_SAVES.1.notify_all();
    let recorded = load_checkpoint_repos(&checkpoint_repos_path(home, &session.id)).unwrap_or_else(|error| {
        crate::dlog::err("checkpoint.repos.load", &format!("thread={} {error}", session.id.0));
        Vec::new()
    });
    let mut seen = HashSet::new();
    let mut failures = Vec::new();
    let current = repos.iter().filter_map(|target| {
        let cwd = filesystem_cwd(&target.repo, session.location.as_ref());
        Some((repo_root(&cwd).ok()?, target.label.clone()))
    });
    let recorded = recorded.into_iter().map(|root| {
        let label = root.display().to_string();
        (root, label)
    });
    for (root, label) in current.chain(recorded) {
        if !seen.insert(root.clone()) { continue; }
        if !root.is_dir() || repo_root(&root).is_err() { continue; }
        if let Err(error) = discard_repo_turn_refs(&root, &session.id, from) {
            failures.push(format!("{label}（{error}）"));
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(failures.join("、")) }
}

fn discard_repo_turn_refs(repo: &Path, session: &SessionId, from: u32) -> Result<(), String> {
    for private in [false, true] {
        let sample = repo_ref_name(session, 0, private);
        let prefix = sample.trim_end_matches('0');
        let refs = git(repo, &["for-each-ref", "--format=%(refname)", prefix.trim_end_matches('/')])?;
        for name in refs.lines() {
            let Some(suffix) = name.strip_prefix(prefix) else { continue; };
            let turn = suffix.split_once("-phone-").map_or(suffix, |(turn, _)| turn);
            if turn.parse::<u32>().is_ok_and(|turn| turn >= from) {
                git(repo, &["update-ref", "-d", name])?;
            }
        }
    }
    Ok(())
}

fn save_at(repo: &Path, git_ref: String, message: String) -> Result<CheckpointRef, String> {
    let parent = head_commit(repo);
    let tree = worktree_tree(repo, parent.as_deref(), false)?;
    let commit = commit_tree(repo, &tree, parent.as_deref(), &message)?;
    git(repo, &["update-ref", &git_ref, &commit])?;
    Ok(CheckpointRef { git_ref, commit })
}

fn commit_tree(repo: &Path, tree: &str, parent: Option<&str>, message: &str) -> Result<String, String> {
    let mut args = vec!["commit-tree", tree];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    args.extend(["-m", message]);
    git(repo, &args)
}

pub(crate) fn commit_tree_id(repo: &Path, commit: &str) -> Result<String, String> {
    git(repo, &["rev-parse", &format!("{commit}^{{tree}}")])
}

pub(crate) fn index_tree(repo: &Path) -> Result<String, String> {
    git(repo, &["write-tree"])
}

pub(crate) fn worktree_tree(repo: &Path, head: Option<&str>, archive: bool) -> Result<String, String> {
    let index = TempIndex::create(repo)?;
    prepare_worktree_index(repo, head, &index.path)?;
    git_index(repo, &index.path, &["add", "-A"])?;
    if archive {
        let entries = git_index(repo, &index.path, &["ls-files", "--stage"])?;
        if entries.lines().any(|entry| entry.starts_with("160000 ")) {
            return Err("サブモジュールや入れ子の Git リポジトリを含む worktree は保管できません".into());
        }
    }
    git_index(repo, &index.path, &["write-tree"])
}

fn prepare_worktree_index(repo: &Path, head: Option<&str>, index: &Path) -> Result<(), String> {
    let real_index = git(repo, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let real_index = git_filesystem_path(repo, &real_index);
    prepare_worktree_index_with(repo, head, index, &real_index)
}

fn prepare_worktree_index_with(repo: &Path, head: Option<&str>, index: &Path, real_index: &Path) -> Result<(), String> {
    let copied_index = real_index.is_file();
    if copied_index {
        let modified = std::fs::metadata(real_index).map_err(|error| error.to_string())?.modified().map_err(|error| error.to_string())?;
        std::fs::copy(real_index, index).map_err(|error| error.to_string())?;
        std::fs::File::options().write(true).open(index).map_err(|error| error.to_string())?
            .set_modified(modified).map_err(|error| error.to_string())?;
        if let Some(head) = head {
            let args = ["diff-index", "--cached", "--diff-filter=D", "--no-renames", "--name-only", "-z", head];
            let deleted = git_output(&args, git_command(repo, &args, Some(index))?.output())?;
            if !deleted.is_empty() {
                let paths = deleted.split(|byte| *byte == 0).filter(|path| !path.is_empty())
                    .map(|path| String::from_utf8(path.to_vec()).map_err(|error| format!("Git パスを UTF-8 として読めません: {error}")))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", head, "--"];
                args.extend(paths.iter().map(String::as_str));
                let entries = git_output(&args, git_command(repo, &args, None)?.output())?;
                if !entries.is_empty() {
                    use std::io::Write;
                    use std::process::Stdio;
                    let args = ["update-index", "-z", "--index-info"];
                    let mut child = git_command(repo, &args, Some(index))?
                        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
                        .spawn().map_err(|err| err.to_string())?;
                    let written = child.stdin.take().unwrap().write_all(&entries);
                    git_output(&args, child.wait_with_output())?;
                    written.map_err(|err| err.to_string())?;
                }
            }
        }
    } else if let Some(head) = head {
        git_index(repo, index, &["read-tree", head])?;
    }
    Ok(())
}

#[cfg(test)]
fn turn_worktree_tree(repo: &Path, head: Option<&str>) -> Result<String, String> {
    turn_worktree_tree_with(repo, head, None)
}

fn turn_worktree_tree_with(repo: &Path, head: Option<&str>, git_dir: Option<&Path>) -> Result<String, String> {
    let index = TempIndex::create_in_git_dir(repo, git_dir)?;
    let paths_raw = git(repo, &["rev-parse", "--path-format=absolute", "--git-path", "index", "--git-path", "hisyocode-untracked-index"])?;
    let mut paths = paths_raw.lines().map(|line| line.trim_end_matches('\r'));
    let real_index = git_filesystem_path(repo, paths.next().ok_or("git rev-parse: missing index path")?);
    let q = git_filesystem_path(repo, paths.next().ok_or("git rev-parse: missing untracked index path")?);
    prepare_worktree_index_with(repo, head, &index.path, &real_index)?;

    let staged = git_index_bytes(repo, &index.path, &["ls-files", "-s", "-z"])?;
    let gitlinks: Vec<Vec<u8>> = staged.split(|byte| *byte == 0).filter_map(|entry| {
        entry.strip_prefix(b"160000 ").and_then(|rest| {
            let tab = rest.iter().position(|byte| *byte == b'\t')?;
            Some(rest[tab + 1..].to_vec())
        })
    }).collect();
    let mut add_args = vec!["add".to_string(), "-u".to_string(), "--".to_string()];
    for path in &gitlinks {
        let path = String::from_utf8(path.clone()).map_err(|error| format!("Git パスを UTF-8 として読めません: {error}"))?;
        add_args.push(format!(":(exclude,literal){path}"));
    }
    let add_args: Vec<_> = add_args.iter().map(String::as_str).collect();
    git_index(repo, &index.path, &add_args)?;

    let mut gitlink_updates = Vec::new();
    let mut missing_gitlinks = Vec::new();
    for path in &gitlinks {
        let relative = PathBuf::from(String::from_utf8(path.clone()).map_err(|error| format!("Git パスを UTF-8 として読めません: {error}"))?);
        let full = repo.join(&relative);
        if !full.exists() {
            missing_gitlinks.extend_from_slice(path);
            missing_gitlinks.push(0);
            continue;
        }
        if let Some(sha) = nested_repository_head(&full) {
            gitlink_updates.extend_from_slice(b"160000 ");
            gitlink_updates.extend_from_slice(sha.as_bytes());
            gitlink_updates.push(b'\t');
            gitlink_updates.extend_from_slice(path);
            gitlink_updates.push(0);
        }
    }
    if !missing_gitlinks.is_empty() {
        git_index_input(repo, &index.path, &["update-index", "-z", "--force-remove", "--stdin"], &missing_gitlinks)?;
    }
    if !gitlink_updates.is_empty() {
        git_index_input(repo, &index.path, &["update-index", "-z", "--index-info"], &gitlink_updates)?;
    }

    let others = git_index_bytes(repo, &index.path, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    let mut untracked = Vec::new();
    let mut nested_dirs = Vec::new();
    for path in others.split(|byte| *byte == 0).filter(|path| !path.is_empty()) {
        if let Some(dir) = path.strip_suffix(b"/") {
            nested_dirs.push(dir.to_vec());
        } else {
            untracked.push(path.to_vec());
        }
    }

    let mut carry = CarryIndex::create(&q)?;
    if q.exists() {
        // CarryIndex starts at a unique temporary path. Copy the persistent index only when it exists.
        let modified = std::fs::metadata(&q).map_err(|error| error.to_string())?.modified().map_err(|error| error.to_string())?;
        std::fs::copy(&q, &carry.path).map_err(|error| error.to_string())?;
        std::fs::File::options().write(true).open(&carry.path).map_err(|error| error.to_string())?
            .set_modified(modified).map_err(|error| error.to_string())?;
    }
    let listed = if carry.path.exists() {
        git_index_bytes(repo, &carry.path, &["ls-files", "-z"])?
    } else {
        Vec::new()
    };
    let live: HashSet<&[u8]> = untracked.iter().map(Vec::as_slice).collect();
    let stale: Vec<_> = listed.split(|byte| *byte == 0).filter(|path| !path.is_empty() && !live.contains(path)).collect();
    if !stale.is_empty() {
        let mut input = Vec::new();
        for path in stale { input.extend_from_slice(path); input.push(0); }
        git_index_input(repo, &carry.path, &["update-index", "-z", "--force-remove", "--stdin"], &input)?;
    }
    if !untracked.is_empty() {
        let mut input = Vec::new();
        for path in &untracked { input.extend_from_slice(path); input.push(0); }
        git_index_input(repo, &carry.path, &["update-index", "--add", "-z", "--stdin"], &input)?;
    }
    let carried = if carry.path.exists() { git_index_bytes(repo, &carry.path, &["ls-files", "-s", "-z"])? } else { Vec::new() };
    if !carried.is_empty() {
        git_index_input(repo, &index.path, &["update-index", "-z", "--index-info"], &carried)?;
    }
    for path in nested_dirs {
        let relative = PathBuf::from(String::from_utf8(path.clone()).map_err(|error| format!("Git パスを UTF-8 として読めません: {error}"))?);
        if let Some(sha) = nested_repository_head(&repo.join(relative)) {
            gitlink_updates.extend_from_slice(b"160000 ");
            gitlink_updates.extend_from_slice(sha.as_bytes());
            gitlink_updates.push(b'\t');
            gitlink_updates.extend_from_slice(&path);
            gitlink_updates.push(0);
        }
    }
    if !gitlink_updates.is_empty() {
        git_index_input(repo, &index.path, &["update-index", "-z", "--index-info"], &gitlink_updates)?;
    }
    git_index(repo, &index.path, &["write-tree"])
        .and_then(|tree| { carry.commit()?; Ok(tree) })
}

fn nested_repository_head(path: &Path) -> Option<String> {
    let sha = git(path, &["rev-parse", "--verify", "--quiet", "HEAD"]).ok()?;
    let top = git(path, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = std::fs::canonicalize(git_filesystem_path(path, &top)).ok()?;
    let path = std::fs::canonicalize(path).ok()?;
    (top == path).then_some(sha)
}

struct CarryIndex { path: PathBuf, destination: PathBuf }

impl CarryIndex {
    fn create(destination: &Path) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut name = destination.as_os_str().to_owned();
        name.push(format!(".tmp-{}-{n}", std::process::id()));
        Ok(Self { path: strip_verbatim(PathBuf::from(name)), destination: destination.to_path_buf() })
    }

    fn commit(&mut self) -> Result<(), String> {
        if self.path.exists() {
            std::fs::rename(&self.path, &self.destination).map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

impl Drop for CarryIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}

fn git_index_bytes(repo: &Path, index: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    git_output(args, git_command(repo, args, Some(index))?.output())
}

fn git_index_input(repo: &Path, index: &Path, args: &[&str], input: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = git_command(repo, args, Some(index))?
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|error| error.to_string())?;
    let written = child.stdin.take().unwrap().write_all(input);
    git_output(args, child.wait_with_output())?;
    written.map_err(|error| error.to_string())
}

const WORKTREE_ARCHIVE_PREFIX: &str = "refs/hisyocode/worktree-archive/";
const ARCHIVE_EXISTS: &str = "すでに保管したスナップショットがあります";

fn worktree_archive_exists(repo: &Path, git_ref: &str) -> bool {
    git(repo, &["rev-parse", "--verify", "--quiet", git_ref]).is_ok()
}

#[derive(Debug)]
pub struct WorktreeArchiveSnapshot {
    pub git_ref: String,
    pub commit: String,
    pub(crate) head_commit: Option<String>,
    pub staged_commit: Option<String>,
    pub worktree_tree: String,
    pub index_tree: String,
    pub had_changes: bool,
}

pub fn save_worktree_archive(repo: &Path, id: &str) -> Result<WorktreeArchiveSnapshot, String> {
    let git_ref = format!("{WORKTREE_ARCHIVE_PREFIX}{}", sanitize_segment(id));
    if worktree_archive_exists(repo, &git_ref) {
        return Err(ARCHIVE_EXISTS.into());
    }
    let head_commit = head_commit(repo);
    let head = head_commit.as_deref();
    let head_tree = match head {
        Some(head) => commit_tree_id(repo, head)?,
        None => git_index(repo, &TempIndex::create(repo)?.path, &["write-tree"])?,
    };
    let index_tree = index_tree(repo)?;
    let worktree_tree = worktree_tree(repo, head, true)?;
    let staged_commit = (index_tree != head_tree)
        .then(|| commit_tree(repo, &index_tree, head, "hisyocode worktree archive index"))
        .transpose()?;
    let commit = commit_tree(repo, &worktree_tree, staged_commit.as_deref().or(head), "hisyocode worktree archive")?;
    // ref がまだないときだけ作成する。
    if let Err(error) = git(repo, &["update-ref", &git_ref, &commit, ""]) {
        return Err(if worktree_archive_exists(repo, &git_ref) { ARCHIVE_EXISTS.into() } else { error });
    }
    let had_changes = worktree_tree != head_tree || staged_commit.is_some();
    Ok(WorktreeArchiveSnapshot { git_ref, commit, head_commit, staged_commit, worktree_tree, index_tree, had_changes })
}

pub fn delete_worktree_archive(repo: &Path, git_ref: &str) -> Result<(), String> {
    if !git_ref.starts_with(WORKTREE_ARCHIVE_PREFIX) {
        return Err("worktree の保管先を確認できませんでした".into());
    }
    git(repo, &["update-ref", "-d", git_ref])?;
    Ok(())
}

/// 復元前の安全用。ターン番号とは別の ref。
pub fn save_safety(repo: &Path, session: &SessionId) -> Result<CheckpointRef, String> {
    save_safety_snapshot(repo, session, false)
}

fn save_safety_snapshot(repo: &Path, session: &SessionId, include_index: bool) -> Result<CheckpointRef, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let session = sanitize_segment(&session.0);
    let tag = format!("{millis}-{}-{n}", std::process::id());
    if include_index {
        let index_ref = format!("refs/hisyocode/safety-index/{session}/{tag}");
        let staged = index_tree(repo)?;
        let commit = commit_tree(repo, &staged, head_commit(repo).as_deref(), &format!("hisyocode safety index {tag}"))?;
        git(repo, &["update-ref", &index_ref, &commit])?;
    }
    save_at(repo, format!("refs/hisyocode/checkpoints/{session}/safety-{tag}"), format!("hisyocode safety {tag}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub safety: CheckpointRef,
    pub restored: CheckpointRef,
}

/// linked worktree（`git-dir` と `git-common-dir` が違う）なら true。
pub fn is_linked_worktree(cwd: &Path) -> bool {
    linked_worktree(cwd).unwrap_or(false)
}

fn linked_worktree(cwd: &Path) -> Result<bool, String> {
    let git_dir = git(cwd, &["rev-parse", "--git-dir"])?;
    Ok(normalize_git_path(cwd, &git_dir) != common_git_dir(cwd)?)
}

fn common_git_dir(cwd: &Path) -> Result<String, String> {
    git(cwd, &["rev-parse", "--git-common-dir"]).map(|path| normalize_git_path(cwd, &path))
}

fn git_filesystem_path(cwd: &Path, raw: &str) -> PathBuf {
    if cfg!(windows) {
        use crate::agent::location::{unc_linux, wsl_unc};
        if let Some((distro, _)) = unc_linux(&cwd.to_string_lossy()) {
            if let Ok(path) = wsl_unc(raw, &distro) {
                return PathBuf::from(path);
            }
        }
    }
    PathBuf::from(raw)
}

fn normalize_git_path(cwd: &Path, raw: &str) -> String {
    let path = cwd.join(git_filesystem_path(cwd, raw));
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let text = strip_verbatim(canonical).to_string_lossy().replace("\\", "/");
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

/// ファイルを指定ターンのチェックポイントに戻す。linked worktree のスレッドだけ。
/// HEAD とブランチは動かさない。復元前に安全用チェックポイントを取る。
/// 既存の `save` は worktree を触らない。こちらは index と worktree を書き換える。
pub fn restore_files(session: &mut Session, turn: u32) -> Result<RestoreReport, String> {
    let (restored, ctx, root) = restore_target(session, turn)?;
    let restored = restored.clone();
    let commit = resolve_checkpoint(&root, &restored.git_ref)?;
    let safety = restore_repo_files(&root, &session.id, &commit)?;
    session.git = Some(ctx);
    Ok(RestoreReport { safety, restored })
}

fn restore_repo_files(root: &Path, session: &SessionId, commit: &str) -> Result<CheckpointRef, String> {
    check_restore_target(root, commit)?;
    let untracked = git_paths(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let target = git_paths(root, &["ls-tree", "-r", "--name-only", "-z", commit])?;
    protect_ignored_files(root, &target)?;
    let safety = save_safety_snapshot(root, session, true)?;
    let captured = git_paths(root, &["ls-tree", "-r", "--name-only", "-z", &safety.commit])?;
    ensure_no_git_operation(root)?;
    if !target.is_empty() || !git_paths(root, &["ls-files", "--cached", "-z"])?.is_empty() {
        git(root, &["restore", "--source", commit, "--worktree", "--staged", "--", "."])?;
    }
    let ignorecase = git(root, &["config", "--bool", "core.ignorecase"]).is_ok_and(|value| value.trim() == "true");
    let keys = |paths: &HashSet<PathBuf>| paths.iter().map(|path| path_key(path, ignorecase)).collect::<HashSet<_>>();
    let target_keys = keys(&target);
    for path in untracked.intersection(&captured).filter(|path| !target_keys.contains(&path_key(path, ignorecase))) {
        remove_restored_untracked(root, path).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(safety)
}

fn protect_ignored_files(root: &Path, target: &HashSet<PathBuf>) -> Result<(), String> {
    let ignored = git_paths(root, &["ls-files", "--others", "--ignored", "--exclude-standard", "-z"])?;
    if ignored.is_empty() { return Ok(()); }

    // Git restore は復元先と衝突した無視ファイルを上書きできる。
    let ignorecase = git(root, &["config", "--bool", "core.ignorecase"]).is_ok_and(|value| value.trim() == "true");
    let ignored: HashSet<_> = ignored.iter().map(|path| path_key(path, ignorecase)).collect();
    let ignored_parents: HashSet<_> = ignored.iter().flat_map(|path| Path::new(path).ancestors().skip(1).map(|part| part.to_string_lossy().into_owned())).collect();
    for path in target {
        let key = path_key(path, ignorecase);
        if ignored_parents.contains(&key) || Path::new(&key).ancestors().any(|part| ignored.contains(&part.to_string_lossy().into_owned())) {
            return Err(format!("無視されているファイルと復元先が重なるため戻せません（{}）", path.display()));
        }
    }
    Ok(())
}

fn path_key(path: &Path, ignorecase: bool) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    if ignorecase { path.to_lowercase() } else { path }
}

fn git_paths(root: &Path, args: &[&str]) -> Result<HashSet<PathBuf>, String> {
    let output = git_output(args, git_command(root, args, None)?.output())?;
    output.split(|byte| *byte == 0).filter(|path| !path.is_empty()).map(|path| {
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStrExt;
            Path::new(std::ffi::OsStr::from_bytes(path))
        };
        #[cfg(not(unix))]
        let path = Path::new(std::str::from_utf8(path).map_err(|error| error.to_string())?);
        Ok(path.to_owned())
    }).collect()
}

fn remove_restored_untracked(root: &Path, path: &Path) -> std::io::Result<()> {
    use std::{fs, io::ErrorKind};
    let mut parents = Vec::new();
    let mut absolute = root.to_owned();
    let mut components = path.components().peekable();
    while let Some(std::path::Component::Normal(part)) = components.next() {
        absolute.push(part);
        let metadata = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if components.peek().is_some() {
            if !metadata.is_dir() || metadata.is_symlink() { return Ok(()); }
            parents.push(absolute.clone());
        } else {
            if metadata.is_dir() { return Ok(()); }
            fs::remove_file(absolute)?;
            for parent in parents.into_iter().rev() {
                match fs::remove_dir(parent) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => break,
                    Err(error) => return Err(error),
                }
            }
            break;
        }
    }
    Ok(())
}

/// 現在の作業コピーから、指定ターンに戻すと変わるファイルを調べる。
pub fn preview_restore_files(session: &Session, turn: u32) -> Result<Vec<DiffStat>, String> {
    let (restored, _, root) = restore_target(session, turn)?;
    preview_repo_files(&root, &resolve_checkpoint(&root, &restored.git_ref)?)
}

fn preview_repo_files(root: &Path, commit: &str) -> Result<Vec<DiffStat>, String> {
    let current = worktree_tree(root, head_commit(root).as_deref(), false)?;
    let worktree = git(root, &["-c", "core.quotepath=false", "diff", "--numstat", "--no-renames", &current, commit, "--"])?;
    let mut stats = parse_numstat(&worktree)?;
    let staged = git(root, &["-c", "core.quotepath=false", "diff", "--cached", "--numstat", "--no-renames", "-R", commit, "--"])?;
    for stat in parse_numstat(&staged)? {
        if let Some(existing) = stats.iter_mut().find(|existing| existing.path == stat.path) {
            existing.additions = existing.additions.max(stat.additions);
            existing.deletions = existing.deletions.max(stat.deletions);
        } else {
            stats.push(stat);
        }
    }
    stats.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(stats)
}

fn ensure_no_git_operation(root: &Path) -> Result<(), String> {
    if worktree_git_operation(root)? {
        return Err("Git 操作の途中のため戻せません".into());
    }
    Ok(())
}

pub(crate) fn worktree_git_operation(path: &Path) -> Result<bool, String> {
    for name in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG", "rebase-merge", "rebase-apply", "sequencer"] {
        let git_path = git(path, &["rev-parse", "--path-format=absolute", "--git-path", name])?;
        if git_filesystem_path(path, &git_path).try_exists().map_err(|error| error.to_string())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resolve_checkpoint(root: &Path, reference: &str) -> Result<String, String> {
    git(root, &["rev-parse", "--verify", "--quiet", &format!("{reference}^{{commit}}")])
        .map_err(|_| "この発言にはファイルの記録がありません".into())
}

fn check_restore_target(root: &Path, commit: &str) -> Result<(), String> {
    if repo_root(root).as_deref() != Ok(root) {
        return Err("確認した Git リポジトリが見つかりません".into());
    }
    ensure_no_git_operation(root)?;
    if resolve_checkpoint(root, commit).as_deref() != Ok(commit) {
        return Err("この発言にはファイルの記録がありません".into());
    }
    Ok(())
}

fn session_repo_root(session: &Session) -> Option<PathBuf> {
    let cwd = filesystem_cwd(session.cwd.as_deref()?, session.location.as_ref());
    repo_root(&cwd).ok()
}

struct RepoCheckpoint {
    root: PathBuf,
    primary: bool,
    private: bool,
    unavailable: Option<&'static str>,
    duplicate: bool,
}

impl RepoCheckpoint {
    fn commit(&self, session: &Session, turn: u32) -> Result<Option<String>, String> {
        let name = repo_ref_name(&session.id, turn, self.private);
        let phone = session.turns.iter().find(|entry| self.primary && entry.index == turn)
            .and_then(|entry| entry.started_at)
            .map(|at| format!("{}-start", phone_turn_ref(&session.id, turn, at)));
        let (prefix, _) = name.rsplit_once('/').unwrap();
        let args = ["for-each-ref", "--format=%(refname)", prefix];
        let output = git_command(&self.root, &args, None)?.output().map_err(|error| format!("git: {error}"))?;
        if output.status.success() && !output.stderr.is_empty() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        let refs = git_output(&args, Ok(output))?;
        let refs = String::from_utf8_lossy(&refs);
        for reference in std::iter::once(name).chain(phone) {
            if refs.lines().any(|line| line == reference) {
                return git(&self.root, &["rev-parse", "--verify", &format!("{reference}^{{commit}}")]).map(Some);
            }
        }
        Ok(None)
    }
}

fn repo_checkpoints<'a>(
    session: &Session, repos: &'a [RepoTarget], multi: bool,
) -> impl Iterator<Item = (&'a RepoTarget, Result<Option<RepoCheckpoint>, String>)> {
    let main = session_repo_root(session);
    let location = session.location.clone();
    let mut seen = std::collections::HashSet::new();
    repos.iter().map(move |target| {
        let cwd = filesystem_cwd(&target.repo, location.as_ref());
        let result = find_repo_root(&cwd).and_then(|root| {
            let Some(root) = root else { return Ok(None); };
            let primary = main.as_ref() == Some(&root);
            if !seen.insert(root.clone()) {
                return Ok(Some(RepoCheckpoint { root, primary, private: false, duplicate: true,
                    unavailable: Some("同じ作業フォルダです") }));
            }
            let linked = linked_worktree(&root)?;
            let unavailable = ((!multi || primary) && !linked)
                .then_some("ファイルを戻せるのは worktree の会話だけです");
            let private = !primary && (linked || if let Some(main) = &main {
                common_git_dir(&root)? == common_git_dir(main)?
            } else { false });
            Ok(Some(RepoCheckpoint { root, primary, private, unavailable, duplicate: false }))
        });
        (target, result)
    })
}

/// タイムラインに表示する送信前の記録をまとめて調べる。
pub fn checkpoint_turns_for_repos(session: &Session, repos: &[RepoTarget]) -> std::collections::HashSet<u32> {
    let mut turns = std::collections::HashSet::new();
    for (_, repo) in repo_checkpoints(session, repos, repos.len() > 1) {
        let Ok(Some(repo)) = repo else { continue; };
        if repo.unavailable.is_some() { continue; }
        let sample = repo_ref_name(&session.id, 0, repo.private);
        let prefix = sample.trim_end_matches('0');
        if let Ok(refs) = git(&repo.root, &["for-each-ref", "--format=%(refname)", prefix.trim_end_matches('/')]) {
            turns.extend(refs.lines().filter_map(|name| name.strip_prefix(prefix)?.parse::<u32>().ok()));
        }
    }
    turns
}

pub fn preview_restore_repos(session: &Session, repos: &[RepoTarget], turn: u32) -> Vec<RepoRestorePreview> {
    repo_checkpoints(session, repos, repos.len() > 1).map(|(target, repo)| {
        let mut row = RepoRestorePreview {
            repo: target.repo.clone(), repo_root: PathBuf::new(), commit: None,
            label: target.label.clone(), blocking: false,
            status: RepoRestoreStatus::Unavailable(String::new()),
        };
        let result = (|| {
            let Some(repo) = repo? else {
                return Ok(RepoRestoreStatus::Unavailable("Git リポジトリがありません".into()));
            };
            let cwd = filesystem_cwd(&target.repo, session.location.as_ref());
            if cwd.file_name() != repo.root.file_name()
                || std::fs::canonicalize(&cwd).ok().map(strip_verbatim).as_ref() != Some(&repo.root)
            {
                let name = repo.root.file_name().unwrap_or(repo.root.as_os_str()).to_string_lossy();
                row.label = format!("{name}（{} のリポジトリ全体）", target.label);
            }
            row.repo_root = repo.root.clone();
            if let Some(reason) = repo.unavailable { return Ok(RepoRestoreStatus::Unavailable(reason.into())); }
            let Some(commit) = repo.commit(session, turn)? else {
                return Ok(RepoRestoreStatus::Unavailable("この発言にはファイルの記録がありません".into()));
            };
            if !repo.duplicate { ensure_no_git_operation(&repo.root)?; }
            let stats = preview_repo_files(&repo.root, &commit)?;
            row.commit = Some(commit);
            Ok(RepoRestoreStatus::Ready { stats })
        })();
        row.status = match result {
            Ok(status) => status,
            Err(error) => {
                row.blocking = true;
                RepoRestoreStatus::Unavailable(error)
            }
        };
        row
    }).collect()
}

pub fn restore_files_repos(session: &Session, repos: &[RepoTarget], turn: u32) -> Vec<RepoRestoreOutcome> {
    restore_repos(session, preview_restore_repos(session, repos, turn).iter(), false)
}

/// 確定時は確認済みのルートとコミットを使う。会話も戻す場合は全対象を先に検証する。
pub fn restore_previewed_repos(session: &Session, previews: &[RepoRestorePreview], require_all: bool) -> Vec<RepoRestoreOutcome> {
    restore_repos(session, previews.iter().filter(|repo| {
        matches!(repo.status, RepoRestoreStatus::Ready { .. }) || require_all && repo.blocking
    }), require_all)
}

fn restore_repos<'a>(
    session: &Session, previews: impl Iterator<Item = &'a RepoRestorePreview>, require_all: bool,
) -> Vec<RepoRestoreOutcome> {
    let checked: Vec<_> = previews.map(|repo| {
        let result = match (&repo.status, &repo.commit) {
            (RepoRestoreStatus::Ready { .. }, Some(commit)) => check_restore_target(&repo.repo_root, commit)
                .and_then(|()| ensure_no_git_operation(&repo.repo_root))
                .and_then(|()| protect_ignored_files(&repo.repo_root, &git_paths(&repo.repo_root, &["ls-tree", "-r", "--name-only", "-z", commit])?))
                .and_then(|()| preview_repo_files(&repo.repo_root, commit))
                .map(|stats| (commit, stats)),
            (RepoRestoreStatus::Unavailable(error), _) => Err(error.clone()),
            _ => Err("この発言にはファイルの記録がありません".into()),
        };
        (repo, result)
    }).collect();
    let blocked = require_all && checked.iter().any(|(_, result)| result.is_err());
    checked.into_iter().map(|(repo, result)| {
        let result = result.and_then(|(commit, stats)| {
            if blocked { return Err("別のリポジトリを戻せないため中止しました".into()); }
            restore_repo_files(&repo.repo_root, &session.id, commit)?;
            Ok(stats)
        });
        let path = if repo.repo_root.as_os_str().is_empty() { &repo.repo } else { &repo.repo_root };
        RepoRestoreOutcome { repo: path.clone(), label: repo.label.clone(), result }
    }).collect()
}

fn restore_target(session: &Session, turn: u32) -> Result<(&CheckpointRef, GitContext, PathBuf), String> {
    let restored = session
        .turns
        .iter()
        .find(|item| item.index == turn)
        .and_then(|item| item.checkpoint.as_ref())
        .ok_or_else(|| format!("turn {turn} has no checkpoint"))?;
    let cwd = session
        .cwd
        .as_deref()
        .ok_or_else(|| "session has no cwd".to_string())?;
    let cwd = filesystem_cwd(cwd, session.location.as_ref());
    if !is_linked_worktree(&cwd) {
        return Err("file restore is only allowed on a worktree thread".into());
    }
    ensure_no_git_operation(&cwd)?;
    let ctx = git_context(&cwd).ok_or_else(|| "cwd is not a git work tree".to_string())?;
    let root = ctx
        .worktree
        .clone()
        .ok_or_else(|| "git work tree has no root".to_string())?;
    let root = repo_root(&root)?;
    Ok((restored, ctx, root))
}

pub fn delete(repo: &Path, git_ref: &str) -> Result<(), String> {
    if !git_ref.starts_with("refs/hisyocode/checkpoints/") {
        return Err("ref is not a hisyocode checkpoint".into());
    }
    git(repo, &["update-ref", "-d", git_ref])?;
    Ok(())
}

pub fn diff(repo: &Path, from: &CheckpointRef, to: &CheckpointRef) -> Result<Vec<DiffStat>, String> {
    diff_trees(repo, &from.commit, &to.commit)
}

fn diff_trees(repo: &Path, from: &str, to: &str) -> Result<Vec<DiffStat>, String> {
    let text = git(repo, &["-c", "core.quotepath=false", "diff", "--numstat", from, to])?;
    parse_numstat(&text)
}

fn parse_numstat(text: &str) -> Result<Vec<DiffStat>, String> {
    let mut stats = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let additions = parts.next().unwrap_or("");
        let deletions = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        if path.is_empty() {
            return Err(format!("numstat: {line}"));
        }
        let additions = if additions == "-" {
            0
        } else {
            additions
                .parse()
                .map_err(|_| format!("numstat additions: {line}"))?
        };
        let deletions = if deletions == "-" {
            0
        } else {
            deletions
                .parse()
                .map_err(|_| format!("numstat deletions: {line}"))?
        };
        stats.push(DiffStat {
            path: PathBuf::from(path),
            additions,
            deletions,
        });
    }
    Ok(stats)
}

/// `turn` に checkpoint を載せ、`session.git` をその work tree にする。
/// cwd が無い、work tree の外、または turn が無いときは Err で session はそのまま。
pub fn attach(session: &mut Session, turn: u32) -> Result<CheckpointRef, String> {
    if !session.turns.iter().any(|item| item.index == turn) {
        return Err(format!("turn {turn} not in session"));
    }
    let ctx = match session.cwd.as_deref() {
        Some(cwd) => git_context(cwd).ok_or_else(|| "cwd is not a git work tree".to_string())?,
        None => return Err("session has no cwd".to_string()),
    };
    let root = ctx
        .worktree
        .clone()
        .ok_or_else(|| "git work tree has no root".to_string())?;
    let checkpoint = save(&root, &session.id, turn)?;
    if let Some(item) = session.turns.iter_mut().find(|item| item.index == turn) {
        item.checkpoint = Some(checkpoint.clone());
    }
    session.git = Some(ctx);
    Ok(checkpoint)
}

/// cwd の work tree を読む。ref・HEAD・index は更新しない。work tree の外なら None。
pub fn git_context(cwd: &Path) -> Option<GitContext> {
    let top = git(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    if top.is_empty() {
        return None;
    }
    let branch = match git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(name) if !name.is_empty() && name != "HEAD" => Some(name),
        _ => None,
    };
    Some(GitContext {
        branch,
        worktree: Some(git_filesystem_path(cwd, &top)),
    })
}

/// `/`、空白、`..` と、ref に置けない文字を `_` にする。
fn sanitize_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().max(1));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

fn head_commit(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .filter(|sha| !sha.is_empty())
}

struct TempIndex {
    path: PathBuf,
}

impl TempIndex {
    fn create(repo: &Path) -> Result<Self, String> {
        Self::create_in_git_dir(repo, None)
    }

    fn create_in_git_dir(repo: &Path, git_dir: Option<&Path>) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("hisyocode-index-{}-{n}", std::process::id());
        let owned_git_dir;
        let git_dir = if let Some(dir) = git_dir {
            dir
        } else if cfg!(windows) && crate::agent::location::unc_linux(&repo.to_string_lossy()).is_some() {
            let dir = git(repo, &["rev-parse", "--absolute-git-dir"])?;
            owned_git_dir = git_filesystem_path(repo, &dir);
            &owned_git_dir
        } else {
            owned_git_dir = repo.join(".git");
            &owned_git_dir
        };
        let path = match std::fs::canonicalize(git_dir) {
            Ok(dir) if dir.is_dir() => dir.join(name),
            _ => std::env::temp_dir().join(name),
        };
        // Windows の canonicalize は \\?\ を付けるが、git の GIT_INDEX_FILE はそれを受け付けない。
        Ok(Self { path: strip_verbatim(path) })
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}


/// パスから Windows の verbatim 接頭辞（`\\?\`）を外す。
pub fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        let Some(Component::Prefix(prefix)) = components.next() else {
            return path;
        };
        match prefix.kind() {
            Prefix::VerbatimDisk(disk) => {
                let mut out = PathBuf::from(format!("{}:\\", disk as char));
                append_non_prefix(&mut out, components);
                out
            }
            Prefix::VerbatimUNC(server, share) => {
                let mut out = PathBuf::from(format!(
                    r"\\{}\{}",
                    server.to_string_lossy(),
                    share.to_string_lossy()
                ));
                append_non_prefix(&mut out, components);
                out
            }
            _ => path,
        }
    }
    #[cfg(not(windows))]
    {
        path
    }
}

#[cfg(windows)]
fn append_non_prefix(out: &mut PathBuf, components: std::path::Components<'_>) {
    for component in components {
        match component {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let _ = out.pop();
            }
            std::path::Component::Prefix(_) => {}
        }
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_at(repo, args, None)
}

fn git_index(repo: &Path, index: &Path, args: &[&str]) -> Result<String, String> {
    git_at(repo, args, Some(index))
}

fn git_at(repo: &Path, args: &[&str], index: Option<&Path>) -> Result<String, String> {
    let output = git_output(args, git_command(repo, args, index)?.output())?;
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

fn git_command(repo: &Path, args: &[&str], index: Option<&Path>) -> Result<std::process::Command, String> {
    use crate::agent::location::{self, CommandSpec, HostOs, WslPathCfg};

    let mut env = vec![
        ("GIT_AUTHOR_NAME".into(), "hisyocode".into()),
        ("GIT_AUTHOR_EMAIL".into(), "hisyocode@localhost".into()),
        ("GIT_COMMITTER_NAME".into(), "hisyocode".into()),
        ("GIT_COMMITTER_EMAIL".into(), "hisyocode@localhost".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("LC_ALL".into(), "C".into()),
    ];
    let args = [
        "-c",
        "core.longpaths=true",
        "-c",
        "user.name=hisyocode",
        "-c",
        "user.email=hisyocode@localhost",
    ]
        .into_iter().chain(args.iter().copied());
    if let Some((distro, cwd)) = (cfg!(windows)).then(|| location::unc_linux(&repo.to_string_lossy())).flatten() {
        let target = Location::Wsl { distro };
        if let Some(index) = index {
            let path = location::to_location_path(&index.to_string_lossy(), &target, HostOs::Windows, &WslPathCfg::default())
                .map_err(|error| error.to_string())?;
            env.push(("GIT_INDEX_FILE".into(), path));
        }
        let spec = CommandSpec { program: "git".into(), args: args.map(str::to_owned).collect(), cwd: Some(cwd), env };
        let launch = location::build_launch(&target, &spec, HostOs::Windows).map_err(|error| error.to_string())?;
        let mut command = crate::sys::cmd(&launch.program);
        location::apply_to_command(&launch, &mut command);
        return Ok(command);
    }
    let mut command = crate::sys::cmd("git");
    command.args(args).current_dir(repo).envs(env);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", strip_verbatim(index.to_path_buf()));
    }
    Ok(command)
}

fn git_output(args: &[&str], output: std::io::Result<std::process::Output>) -> Result<Vec<u8>, String> {
    let output = output.map_err(|err| format!("git: {err}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let name = args.first().copied().unwrap_or("git");
        return Err(format!("git {name}: {}", err.trim()));
    }
    Ok(output.stdout)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingChange {
    pub path: String,
    pub status: String,
}

/// `git status --porcelain`。リポジトリを変更しない。失敗時は空。
pub fn working_changes(cwd: &Path) -> Vec<WorkingChange> {
    checked_working_changes(cwd).unwrap_or_default()
}

pub fn checked_working_changes(cwd: &Path) -> Result<Vec<WorkingChange>, String> {
    git(cwd, &["status", "--porcelain", "-uall"]).map(|text| parse_porcelain(&text))
}

#[derive(Clone, Copy, Default)]
pub struct ArchiveGitStatus {
    modified: usize,
    unpushed: u64,
    changes_unknown: bool,
    commits_unknown: bool,
}

impl ArchiveGitStatus {
    pub fn inspect(cwd: &Path) -> Self {
        let mut status = Self::default();
        match checked_working_changes(cwd) {
            Ok(changes) => status.modified = changes.len(),
            Err(error) => {
                crate::dlog::err("thread.archive.git_status", &error);
                status.changes_unknown = true;
                return status;
            }
        }
        match unpushed_commits(cwd) {
            Ok(count) => status.unpushed = count,
            Err(error) => {
                crate::dlog::err("thread.archive.git_commits", &error);
                status.commits_unknown = true;
            }
        }
        status
    }

    pub fn warnings(checks: impl IntoIterator<Item = Self>) -> Vec<String> {
        let mut total = Self::default();
        for check in checks {
            total.modified += check.modified;
            total.unpushed += check.unpushed;
            total.changes_unknown |= check.changes_unknown;
            total.commits_unknown |= check.commits_unknown;
        }
        let mut warnings = Vec::new();
        if total.modified > 0 {
            warnings.push(format!("未コミットの変更 {} 件", total.modified));
        }
        if total.unpushed > 0 {
            warnings.push(format!("未プッシュのコミット {} 件", total.unpushed));
        }
        if total.changes_unknown {
            warnings.push("変更の有無を確認できませんでした".into());
        }
        if total.commits_unknown {
            warnings.push("未プッシュのコミットを確認できませんでした".into());
        }
        warnings
    }
}

fn unpushed_commits(cwd: &Path) -> Result<u64, String> {
    let count = match git(cwd, &["rev-list", "--count", "@{upstream}..HEAD"]) {
        Ok(count) => count,
        Err(_) => {
            if git(cwd, &["for-each-ref", "--count=1", "refs/remotes/"])?.is_empty() {
                return Err("比較するリモート追跡ブランチが見つかりません".into());
            }
            git(cwd, &["rev-list", "--count", "HEAD", "--not", "--remotes"])?
        }
    };
    count.parse().map_err(|error: std::num::ParseIntError| error.to_string())
}

pub fn parse_porcelain(text: &str) -> Vec<WorkingChange> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.len() < 3 {
            continue;
        }
        let status = line[..2].trim().to_string();
        let rest = line[2..].trim();
        let path = rest
            .split_once(" -> ")
            .map(|(_, after)| after)
            .unwrap_or(rest)
            .to_string();
        if status.is_empty() || path.is_empty() {
            continue;
        }
        out.push(WorkingChange { path, status });
    }
    out
}

/// `@{upstream}...HEAD` の (behind, ahead)。upstream が無いときは None。
pub fn ahead_behind(cwd: &Path) -> Option<(u64, u64)> {
    let text = git(cwd, &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"]).ok()?;
    parse_ahead_behind(&text)
}

pub fn parse_ahead_behind(text: &str) -> Option<(u64, u64)> {
    let mut parts = text.split_whitespace();
    let behind = parts.next()?.parse().ok()?;
    let ahead = parts.next()?.parse().ok()?;
    Some((behind, ahead))
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AgentKind, ModelSelection, Session, TokenUsage, Turn, TurnStatus};
    use std::fs;
    use std::path::{Path, PathBuf};

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hisyocode-ckpt-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sh(repo: &Path, args: &[&str]) -> String {
        let output = crate::sys::cmd("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "hisyocode")
            .env("GIT_AUTHOR_EMAIL", "hisyocode@localhost")
            .env("GIT_COMMITTER_NAME", "hisyocode")
            .env("GIT_COMMITTER_EMAIL", "hisyocode@localhost")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// 初期コミット `a.txt` = "one"。turn 0 のあと `a.txt` = "two\nthree" と `b.txt` = "beta\n"。
    fn two_turns() -> (Tmp, String, CheckpointRef, CheckpointRef) {
        let tmp = Tmp::new("turns");
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        sh(repo, &["config", "core.autocrlf", "false"]);
        fs::write(repo.join("a.txt"), "one").unwrap();
        sh(repo, &["add", "a.txt"]);
        sh(
            repo,
            &[
                "-c",
                "user.name=hisyocode",
                "-c",
                "user.email=hisyocode@localhost",
                "commit",
                "-m",
                "init",
            ],
        );
        let head = sh(repo, &["rev-parse", "HEAD"]);
        let session = SessionId("s1".into());
        let turn0 = save(repo, &session, 0).unwrap();
        fs::write(repo.join("a.txt"), "two\nthree").unwrap();
        fs::write(repo.join("b.txt"), "beta\n").unwrap();
        let turn1 = save(repo, &session, 1).unwrap();
        (tmp, head, turn0, turn1)
    }

    #[test]
    fn checkpoint_worktree_archive_rejects_existing_ref() {
        let (tmp, _, _, _) = two_turns();
        let repo = tmp.path();
        let snapshot = save_worktree_archive(repo, "thread").unwrap();
        fs::write(repo.join("a.txt"), "later change").unwrap();
        assert_eq!(save_worktree_archive(repo, "thread").unwrap_err(), ARCHIVE_EXISTS);
        assert_eq!(sh(repo, &["rev-parse", "--verify", &snapshot.git_ref]), snapshot.commit);
        assert_eq!(sh(repo, &["show", &format!("{}:a.txt", snapshot.commit)]), "two\nthree");
    }

    #[test]
    fn checkpoint_writes_hidden_ref_without_moving_head() {
        let dirty = ref_name(&SessionId("a/b .. c".into()), 3);
        assert_eq!(dirty, "refs/hisyocode/checkpoints/a_b____c/3");
        assert!(!dirty.contains(".."));
        assert!(!dirty.contains(' '));

        let (tmp, head, turn0, turn1) = two_turns();
        let repo = tmp.path();
        let session = SessionId("s1".into());
        assert_eq!(turn0.git_ref, ref_name(&session, 0));
        assert_eq!(turn1.git_ref, ref_name(&session, 1));
        assert_ne!(turn0.commit, turn1.commit);
        assert_eq!(sh(repo, &["rev-parse", "--verify", &turn0.git_ref]), turn0.commit);
        assert_eq!(sh(repo, &["rev-parse", "--verify", &turn1.git_ref]), turn1.commit);
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(repo, &["rev-parse", &format!("{}^", turn0.commit)]), head);
        assert_eq!(sh(repo, &["rev-parse", &format!("{}^", turn1.commit)]), head);
        assert_eq!(fs::read(repo.join("a.txt")).unwrap(), b"two\nthree");
        assert_eq!(fs::read(repo.join("b.txt")).unwrap(), b"beta\n");
    }

    #[test]
    fn checkpoint_numstat_between_turns() {
        let (tmp, _, turn0, turn1) = two_turns();
        let stats = diff(tmp.path(), &turn0, &turn1).unwrap();
        assert_eq!(
            stats,
            vec![
                DiffStat {
                    path: PathBuf::from("a.txt"),
                    additions: 2,
                    deletions: 1,
                },
                DiffStat {
                    path: PathBuf::from("b.txt"),
                    additions: 1,
                    deletions: 0,
                },
            ]
        );
    }

    /// `bytes` を一時 index にして write-tree する。実 index は更新しない。
    fn write_tree_of(repo: &Path, bytes: &[u8]) -> String {
        let path = repo.join(".git").join(format!("index-probe-{}", std::process::id()));
        fs::write(&path, bytes).unwrap();
        let output = crate::sys::cmd("git")
            .args(["write-tree"])
            .current_dir(repo)
            .env("GIT_INDEX_FILE", &path)
            .output()
            .unwrap();
        let _ = fs::remove_file(&path);
        let mut lock = path.into_os_string();
        lock.push(".lock");
        let _ = fs::remove_file(lock);
        assert!(
            output.status.success(),
            "write-tree: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn save_snapshots_worktree_and_leaves_the_index() {
        let tmp = Tmp::new("index");
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        sh(repo, &["config", "core.autocrlf", "false"]);
        fs::write(repo.join("a.txt"), "base").unwrap();
        fs::write(repo.join("deleted.txt"), "remove me").unwrap();
        fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
        sh(repo, &["add", "a.txt", ".gitignore"]);
        sh(
            repo,
            &[
                "-c",
                "user.name=hisyocode",
                "-c",
                "user.email=hisyocode@localhost",
                "commit",
                "-m",
                "init",
            ],
        );
        fs::write(repo.join("a.txt"), "staged").unwrap();
        sh(repo, &["add", "a.txt"]);
        fs::write(repo.join("a.txt"), "unstaged").unwrap();
        fs::write(repo.join("b.txt"), "fresh").unwrap();
        fs::remove_file(repo.join("deleted.txt")).unwrap();
        fs::write(repo.join("ignored.txt"), "secret").unwrap();

        let index_path = repo.join(".git/index");
        let stage_before = sh(repo, &["ls-files", "--stage"]);
        let head_before = sh(repo, &["rev-parse", "HEAD"]);
        let bytes_before = fs::read(&index_path).unwrap();
        let tree_before = write_tree_of(repo, &bytes_before);

        let ckpt = save(repo, &SessionId("s1".into()), 1).unwrap();

        assert_eq!(fs::read(&index_path).unwrap(), bytes_before);
        assert_eq!(sh(repo, &["ls-files", "--stage"]), stage_before);
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(sh(repo, &["write-tree"]), tree_before);
        assert_eq!(sh(repo, &["show", ":a.txt"]), "staged");
        assert_eq!(
            sh(repo, &["rev-parse", &format!("{}^", ckpt.commit)]),
            head_before
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:a.txt", ckpt.commit)]),
            "unstaged"
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:b.txt", ckpt.commit)]),
            "fresh"
        );
        assert!(git(repo, &["cat-file", "-e", &format!("{}:deleted.txt", ckpt.commit)]).is_err());
        let names = sh(repo, &["ls-tree", "-r", "--name-only", &ckpt.commit]);
        assert!(names.lines().any(|line| line == "a.txt"));
        assert!(names.lines().any(|line| line == "b.txt"));
        assert!(!names.lines().any(|line| line == "ignored.txt"));
        assert_eq!(fs::read(repo.join("a.txt")).unwrap(), b"unstaged");
        assert_eq!(fs::read(repo.join("ignored.txt")).unwrap(), b"secret");
        let leftover = fs::read_dir(repo.join(".git")).unwrap().flatten().any(|ent| {
            ent.file_name()
                .to_string_lossy()
                .starts_with("hisyocode-index-")
        });
        assert!(!leftover);
    }

    #[test]
    fn checkpoint_snapshots_non_cone_sparse_checkout_and_keeps_skipped_paths() {
        let repo = Tmp::new("sparse-checkout");
        sh(repo.path(), &["init", "-b", "main"]);
        sh(repo.path(), &["config", "core.autocrlf", "false"]);
        fs::create_dir_all(repo.path().join("in")).unwrap();
        fs::create_dir_all(repo.path().join("out")).unwrap();
        fs::write(repo.path().join("in/a.txt"), "base\n").unwrap();
        fs::write(repo.path().join("out/b.txt"), "outside\n").unwrap();
        sh(repo.path(), &["add", "."]);
        sh(repo.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "init"]);
        sh(repo.path(), &["config", "core.sparseCheckout", "true"]);
        sh(repo.path(), &["config", "core.sparseCheckoutCone", "false"]);
        fs::create_dir_all(repo.path().join(".git/info")).unwrap();
        fs::write(repo.path().join(".git/info/sparse-checkout"), "/in/\n").unwrap();
        sh(repo.path(), &["read-tree", "-mu", "HEAD"]);
        assert!(!repo.path().join("out/b.txt").exists());
        assert!(sh(repo.path(), &["ls-files", "-t", "out/b.txt"]).starts_with("S "));
        fs::write(repo.path().join("in/a.txt"), "changed\n").unwrap();

        let checkpoint = save(repo.path(), &SessionId("sparse".into()), 0).unwrap();

        assert_eq!(sh(repo.path(), &["show", &format!("{}:in/a.txt", checkpoint.commit)]), "changed");
        assert_eq!(sh(repo.path(), &["show", &format!("{}:out/b.txt", checkpoint.commit)]), "outside");
    }

    #[test]
    fn checkpoint_keeps_cached_removed_ignored_file_from_head() {
        let repo = repo_on_main("cached-removed-ignored");
        fs::write(repo.path().join("ignored.txt"), "tracked\n").unwrap();
        sh(repo.path(), &["add", "ignored.txt"]);
        sh(repo.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "add ignored file"]);
        fs::write(repo.path().join(".gitignore"), "ignored.txt\n").unwrap();
        sh(repo.path(), &["add", ".gitignore"]);
        sh(repo.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "ignore file"]);
        sh(repo.path(), &["rm", "--cached", "ignored.txt"]);

        let checkpoint = save(repo.path(), &SessionId("cached-removed".into()), 0).unwrap();

        assert_eq!(sh(repo.path(), &["show", &format!("{}:ignored.txt", checkpoint.commit)]), "tracked");
    }

    #[test]
    fn temp_index_path_has_no_verbatim_prefix() {
        let tmp = Tmp::new("verbatim");
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        sh(repo, &["config", "core.autocrlf", "false"]);
        let index = TempIndex::create(repo).unwrap();
        let displayed = index.path.to_string_lossy();
        assert!(
            !displayed.starts_with(r"\\?\"),
            "GIT_INDEX_FILE must not be verbatim: {displayed}"
        );
        assert!(index.path.is_absolute());
    }

    #[cfg(windows)]
    #[test]
    fn strip_verbatim_removes_extended_prefix() {
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\C:\tmp\hisyocode-index-1-0")),
            PathBuf::from(r"C:\tmp\hisyocode-index-1-0")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(
                r"\\?\UNC\server\share\repo\.git\hisyocode-index-1-0"
            )),
            PathBuf::from(r"\\server\share\repo\.git\hisyocode-index-1-0")
        );
        let already = PathBuf::from(r"C:\tmp\index");
        assert_eq!(strip_verbatim(already.clone()), already);
    }

    fn repo_on_main(name: &str) -> Tmp {
        let tmp = Tmp::new(name);
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        sh(repo, &["config", "core.autocrlf", "false"]);
        fs::write(repo.join("a.txt"), "one").unwrap();
        sh(repo, &["add", "a.txt"]);
        sh(
            repo,
            &[
                "-c",
                "user.name=hisyocode",
                "-c",
                "user.email=hisyocode@localhost",
                "commit",
                "-m",
                "init",
            ],
        );
        tmp
    }

    fn assert_turn_tree_matches_worktree(repo: &Path) -> String {
        let head = head_commit(repo);
        let turn = turn_worktree_tree(repo, head.as_deref()).unwrap();
        let baseline = worktree_tree(repo, head.as_deref(), false).unwrap();
        assert_eq!(turn, baseline);
        turn
    }

    #[test]
    fn turn_checkpoint_refreshes_and_removes_carried_untracked_files() {
        let repo = repo_on_main("turn-untracked-refresh");
        fs::write(repo.path().join("changing.txt"), "first\n").unwrap();
        fs::write(repo.path().join("removed.txt"), "remove\n").unwrap();
        assert_turn_tree_matches_worktree(repo.path());

        fs::write(repo.path().join("changing.txt"), "second content\n").unwrap();
        fs::remove_file(repo.path().join("removed.txt")).unwrap();
        fs::write(repo.path().join("added.txt"), "new\n").unwrap();
        let tree = assert_turn_tree_matches_worktree(repo.path());

        assert_eq!(sh(repo.path(), &["show", &format!("{tree}:changing.txt")]), "second content");
        assert_eq!(sh(repo.path(), &["show", &format!("{tree}:added.txt")]), "new");
        assert!(git(repo.path(), &["cat-file", "-e", &format!("{tree}:removed.txt")]).is_err());
    }

    #[test]
    fn turn_checkpoint_rechecks_untracked_file_rewritten_with_same_size_and_mtime() {
        let repo = repo_on_main("turn-untracked-racy");
        let head = head_commit(repo.path());
        fs::write(repo.path().join("f.txt"), "aaaa\n").unwrap();
        turn_worktree_tree(repo.path(), head.as_deref()).unwrap();

        let qraw = sh(repo.path(), &["rev-parse", "--path-format=absolute", "--git-path", "hisyocode-untracked-index"]);
        let q = git_filesystem_path(repo.path(), &qraw);
        let q_modified = fs::metadata(&q).unwrap().modified().unwrap();
        fs::write(repo.path().join("f.txt"), "bbbb\n").unwrap();
        fs::File::options().write(true).open(repo.path().join("f.txt")).unwrap()
            .set_modified(q_modified).unwrap();

        let tree = turn_worktree_tree(repo.path(), head.as_deref()).unwrap();
        let baseline = worktree_tree(repo.path(), head.as_deref(), false).unwrap();
        assert_eq!(tree, baseline);
        assert_eq!(sh(repo.path(), &["show", &format!("{tree}:f.txt")]), "bbbb");
    }

    #[test]
    fn turn_checkpoint_drops_carried_file_after_it_becomes_ignored() {
        let repo = repo_on_main("turn-untracked-becomes-ignored");
        fs::write(repo.path().join("later-ignored.txt"), "private\n").unwrap();
        assert_turn_tree_matches_worktree(repo.path());

        fs::write(repo.path().join(".gitignore"), "later-ignored.txt\n").unwrap();
        let tree = assert_turn_tree_matches_worktree(repo.path());

        assert!(git(repo.path(), &["cat-file", "-e", &format!("{tree}:later-ignored.txt")]).is_err());
        assert_eq!(sh(repo.path(), &["show", &format!("{tree}:.gitignore")]), "later-ignored.txt");
    }

    #[test]
    fn turn_checkpoint_keeps_force_added_ignored_file() {
        let repo = repo_on_main("turn-force-added-ignored");
        fs::write(repo.path().join(".gitignore"), "secret.txt\n").unwrap();
        fs::write(repo.path().join("secret.txt"), "tracked despite ignore\n").unwrap();
        sh(repo.path(), &["add", ".gitignore"]);
        sh(repo.path(), &["add", "-f", "secret.txt"]);

        let tree = assert_turn_tree_matches_worktree(repo.path());

        assert_eq!(sh(repo.path(), &["show", &format!("{tree}:secret.txt")]), "tracked despite ignore");
    }

    #[test]
    fn turn_checkpoint_updates_submodule_gitlink_to_head_ignoring_dirty_child() {
        let parent = repo_on_main("turn-submodule-parent");
        let child = repo_on_main("turn-submodule-child");
        sh(parent.path(), &["-c", "protocol.file.allow=always", "submodule", "add", &child.path().to_string_lossy(), "child"]);
        sh(parent.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "add submodule"]);
        let submodule = parent.path().join("child");
        fs::write(submodule.join("a.txt"), "advanced\n").unwrap();
        sh(&submodule, &["add", "a.txt"]);
        sh(&submodule, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "advance child"]);
        let new_head = sh(&submodule, &["rev-parse", "HEAD"]);
        fs::write(submodule.join("a.txt"), "dirty after commit\n").unwrap();

        let tree = assert_turn_tree_matches_worktree(parent.path());

        assert_eq!(sh(parent.path(), &["ls-tree", &tree, "child"]), format!("160000 commit {new_head}\tchild"));
    }

    #[test]
    fn turn_checkpoint_records_untracked_nested_repository_as_gitlink() {
        let repo = repo_on_main("turn-nested-repo-parent");
        let nested = repo.path().join("nested");
        fs::create_dir_all(&nested).unwrap();
        sh(&nested, &["init", "-b", "main"]);
        sh(&nested, &["config", "core.autocrlf", "false"]);
        fs::write(nested.join("file.txt"), "nested\n").unwrap();
        sh(&nested, &["add", "file.txt"]);
        sh(&nested, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "nested"]);
        let nested_head = sh(&nested, &["rev-parse", "HEAD"]);

        let tree = assert_turn_tree_matches_worktree(repo.path());

        assert_eq!(sh(repo.path(), &["ls-tree", &tree, "nested"]), format!("160000 commit {nested_head}\tnested"));
    }

    #[cfg(unix)]
    #[test]
    fn shell_turn_checkpoint_preserves_index_and_carry_semantics() {
        use std::os::unix::fs::PermissionsExt;
        let repo = repo_on_main("shell-checkpoint");
        let root = repo.path();
        let id = SessionId("shell".into());
        let reference = ref_name(&id, 0);
        let save = || save_turn_ref_in_shell(root, &Location::Native, "", &reference, "shell checkpoint", None);

        let restored = "フォルダ/space [file]\tline\n.txt";
        fs::create_dir(root.join("フォルダ")).unwrap();
        fs::write(root.join(restored), "original").unwrap();
        sh(root, &["add", "--", restored]);
        sh(root, &["commit", "-qm", "track file"]);
        sh(root, &["rm", "--cached", "--", restored]);
        fs::write(root.join(".git/info/exclude"), "フォルダ/\n").unwrap();
        fs::write(root.join(restored), "working copy").unwrap();

        let nested = root.join("nested repo");
        let missing = root.join("missing repo");
        for child in [&nested, &missing] {
            fs::create_dir(child).unwrap();
            sh(child, &["init", "-q"]);
            sh(child, &["commit", "--allow-empty", "-qm", "initial"]);
        }
        sh(root, &["add", "--", "missing repo"]);
        fs::remove_dir_all(missing).unwrap();
        let untracked = root.join("日本語 [file]\t\n.txt");
        sh(root, &["config", "core.trustctime", "false"]);
        fs::write(&untracked, "aaaa").unwrap();
        let racy_mtime = fs::metadata(&untracked).unwrap().modified().unwrap();
        fs::write(root.join("disappear.txt"), "removed").unwrap();
        fs::write(root.join("ignore-later.txt"), "ignored later").unwrap();

        let actual_index = root.join(".git/index");
        let before_index = fs::read(&actual_index).unwrap();
        let (commit, head, tree, reused) = save().unwrap().expect("python3 is required for this test");
        assert!(!reused);
        assert_eq!(head, head_commit(root));
        assert_eq!(sh(root, &["rev-parse", &reference]), commit);
        assert_eq!(sh(root, &["show", &format!("{commit}:{restored}")]), "working copy");
        assert!(git(root, &["cat-file", "-e", &format!("{commit}:missing repo")]).is_err());
        let nested_head = sh(&nested, &["rev-parse", "HEAD"]);
        assert_eq!(sh(root, &["ls-tree", &tree, "nested repo"]), format!("160000 commit {nested_head}\tnested repo"));
        assert_eq!(fs::read(&actual_index).unwrap(), before_index);

        let carry = root.join(".git/hisyocode-untracked-index");
        fs::File::options().write(true).open(&carry).unwrap().set_modified(racy_mtime).unwrap();
        fs::write(&untracked, "bbbb").unwrap();
        fs::File::options().write(true).open(&untracked).unwrap().set_modified(racy_mtime).unwrap();
        fs::remove_file(root.join("disappear.txt")).unwrap();
        fs::write(root.join(".gitignore"), "ignore-later.txt\n").unwrap();
        sh(root, &["add", "--", "nested repo"]);
        sh(&nested, &["commit", "--allow-empty", "-qm", "advanced"]);
        let nested_head = sh(&nested, &["rev-parse", "HEAD"]);
        let (commit, head, tree, _) = save().unwrap().unwrap();
        assert_eq!(sh(root, &["show", &format!("{commit}:{}", untracked.file_name().unwrap().to_str().unwrap())]), "bbbb");
        for path in ["ignore-later.txt", "disappear.txt"] {
            assert!(git(root, &["cat-file", "-e", &format!("{commit}:{path}")]).is_err());
        }
        assert_eq!(sh(root, &["ls-tree", &tree, "nested repo"]), format!("160000 commit {nested_head}\tnested repo"));

        let cache = (Instant::now(), head, tree);
        let reused_ref = ref_name(&id, 1);
        let (_, _, reused_tree, reused) = save_turn_ref_in_shell(
            root, &Location::Native, "", &reused_ref, "cached", Some(&cache),
        ).unwrap().unwrap();
        assert!(reused);
        assert_eq!(reused_tree, cache.2);

        let carry_before_failure = fs::read(&carry).unwrap();
        fs::write(&untracked, "changed before failure").unwrap();
        sh(root, &["config", "core.hooksPath", ".git/hooks"]);
        let hook = root.join(".git/hooks/reference-transaction");
        fs::write(&hook, r#"#!/bin/sh
if [ "$1" = prepared ]; then
    read -r old new ref
    case "$new" in *[!0]*) exit 1 ;; esac
fi
"#).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(save().is_err());
        assert!(git(root, &["rev-parse", "--verify", &reference]).is_err());
        assert_eq!(fs::read(&carry).unwrap(), carry_before_failure);
        assert!(fs::read_dir(root.join(".git")).unwrap().all(|entry| {
            !entry.unwrap().file_name().to_string_lossy().starts_with("hisyocode-checkpoint-")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn shell_turn_checkpoint_supports_unborn_head() {
        let repo = Tmp::new("shell-unborn");
        sh(repo.path(), &["init", "-q"]);
        let reference = ref_name(&SessionId("unborn".into()), 0);
        let (_, head, _, _) = save_turn_ref_in_shell(
            repo.path(), &Location::Native, "", &reference, "unborn", None,
        ).unwrap().expect("python3 is required for this test");
        assert!(head.is_none());
        assert!(sh(repo.path(), &["ls-tree", &reference]).is_empty());
        assert_eq!(sh(repo.path(), &["rev-list", "--count", &reference]), "1");
    }

    #[cfg(unix)]
    fn install_checkpoint_gate(repo: &Path) {
        use std::os::unix::fs::PermissionsExt;

        sh(repo, &["config", "core.hooksPath", ".git/hooks"]);
        let hook = repo.join(".git/hooks/reference-transaction");
        fs::write(&hook, r#"#!/bin/sh
[ "$1" = prepared ] || exit 0
read -r old new ref
case "$new" in
    *[!0]*) phase=save ;;
    *) phase=cleanup ;;
esac
touch ".git/checkpoint-entered-$phase"
for i in $(seq 400); do
    [ -f ".git/checkpoint-release-$phase" ] && exit 0
    sleep 0.025
done
exit 1
"#).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn checkpoint_gate_entered(repo: &Path, phase: &str) -> bool {
        repo.join(format!(".git/checkpoint-entered-{phase}")).exists()
    }

    #[cfg(unix)]
    fn release_checkpoint_gate(repo: &Path, phase: &str) {
        fs::write(repo.join(format!(".git/checkpoint-release-{phase}")), "").unwrap();
    }

    #[cfg(unix)]
    fn wait_for_checkpoint_test(mut ready: impl FnMut() -> bool) -> bool {
        use std::time::Duration;

        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[cfg(unix)]
    #[test]
    fn background_checkpoint_returns_and_discard_cancels_pending_saves() {
        use std::sync::mpsc;
        use std::time::Duration;

        let home = tempfile::tempdir().unwrap();
        let main = repo_on_main("background-main");
        let extra = repo_on_main("background-extra");
        let mut session = test_session(None, Vec::new());
        session.id = SessionId("background-cancel".into());
        let reference = ref_name(&session.id, 0);
        let repos = vec![main.path().to_owned(), extra.path().to_owned()];
        save_for_turn_repos_background_in(home.path(), &repos[..1], &Location::Native, &session.id, || {
            panic!("a lone main checkout does not evaluate the turn")
        });

        install_checkpoint_gate(extra.path());

        std::thread::scope(|scope| {
            let (returned, done) = mpsc::channel();
            let home = home.path();
            let repos = &repos;
            let id = &session.id;
            scope.spawn(move || {
                save_for_turn_repos_background_in(home, repos, &Location::Native, id, || Ok(0));
                returned.send(()).unwrap();
            });
            done.recv_timeout(Duration::from_secs(5)).expect("enqueue returned before Git was released");
        });
        assert!(wait_for_checkpoint_test(|| checkpoint_gate_entered(extra.path(), "save")));
        assert!(git(extra.path(), &["rev-parse", "--verify", &reference]).is_err());

        for _ in 0..2 {
            save_for_turn_repos_background_in(home.path(), &repos, &Location::Native, &session.id, || Ok(1));
        }
        let count_pending = || BACKGROUND_SAVES.0.lock().unwrap().pending.iter()
            .filter(|job| job.home == home.path() && job.session == session.id && job.turn == 1).count();
        assert_eq!(count_pending(), 1);
        discard_turn_checkpoints_in(home.path(), &session, &[], 1).unwrap();
        assert_eq!(count_pending(), 0);

        release_checkpoint_gate(extra.path(), "save");
        wait_for_background_saves();
        assert_eq!(sh(extra.path(), &["show", &format!("{reference}:a.txt")]), "one");
        let cancelled_ref = ref_name(&session.id, 1);
        assert!(git(extra.path(), &["rev-parse", "--verify", &cancelled_ref]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn background_checkpoint_waits_for_cancelled_active_save_cleanup() {
        use std::sync::mpsc;
        use std::time::Duration;

        let home = tempfile::tempdir().unwrap();
        let main = repo_on_main("active-cancel-main");
        let extra = repo_on_main("active-cancel-extra");
        let mut session = test_session(None, Vec::new());
        session.id = SessionId("active-cancel".into());
        let repos = [main.path().to_owned(), extra.path().to_owned()];
        let reference = ref_name(&session.id, 0);
        install_checkpoint_gate(extra.path());

        save_for_turn_repos_background_in(home.path(), &repos, &Location::Native, &session.id, || Ok(0));
        assert!(wait_for_checkpoint_test(|| checkpoint_gate_entered(extra.path(), "save")));
        discard_turn_checkpoints_in(home.path(), &session, &[], 0).unwrap();
        release_checkpoint_gate(extra.path(), "save");
        let cleanup_started = wait_for_checkpoint_test(|| checkpoint_gate_entered(extra.path(), "cleanup"));

        std::thread::scope(|scope| {
            let (finished, done) = mpsc::channel();
            scope.spawn(move || {
                wait_for_background_saves();
                finished.send(()).unwrap();
            });
            let while_cleanup_is_blocked = done.recv_timeout(Duration::from_millis(100));
            let ref_during_cleanup = git(extra.path(), &["rev-parse", "--verify", &reference]);
            release_checkpoint_gate(extra.path(), "cleanup");
            assert!(cleanup_started, "cancelled save never reached ref deletion");
            assert_eq!(while_cleanup_is_blocked, Err(mpsc::RecvTimeoutError::Timeout));
            assert!(ref_during_cleanup.is_ok());
            done.recv_timeout(Duration::from_secs(5)).expect("wait returned after ref deletion");
        });
        assert!(git(extra.path(), &["rev-parse", "--verify", &reference]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn background_checkpoint_saves_another_session_while_first_is_blocked() {
        let home = tempfile::tempdir().unwrap();
        let main = repo_on_main("parallel-main");
        let slow = repo_on_main("parallel-slow");
        let fast = repo_on_main("parallel-fast");
        let first = SessionId("parallel-first".into());
        let second = SessionId("parallel-second".into());
        install_checkpoint_gate(slow.path());

        let first_repos = [main.path().to_owned(), slow.path().to_owned()];
        save_for_turn_repos_background_in(home.path(), &first_repos, &Location::Native, &first, || Ok(0));
        assert!(wait_for_checkpoint_test(|| checkpoint_gate_entered(slow.path(), "save")));

        let second_repos = [main.path().to_owned(), fast.path().to_owned()];
        save_for_turn_repos_background_in(home.path(), &second_repos, &Location::Native, &second, || Ok(0));
        let first_ref = ref_name(&first, 0);
        let second_ref = ref_name(&second, 0);
        let second_finished = wait_for_checkpoint_test(|| git(fast.path(), &["rev-parse", "--verify", &second_ref]).is_ok());
        let first_still_blocked = git(slow.path(), &["rev-parse", "--verify", &first_ref]).is_err();
        release_checkpoint_gate(slow.path(), "save");
        wait_for_background_saves();

        assert!(second_finished && first_still_blocked, "the second session must save before releasing the first");
        assert_eq!(sh(fast.path(), &["show", &format!("{second_ref}:a.txt")]), "one");
        assert_eq!(sh(slow.path(), &["show", &format!("{first_ref}:a.txt")]), "one");
    }

    fn assert_same_worktree(ctx: &GitContext, root: &Path) {
        let worktree = ctx.worktree.as_deref().expect("worktree");
        assert_eq!(
            fs::canonicalize(worktree).unwrap(),
            fs::canonicalize(root).unwrap()
        );
    }

    #[test]
    fn checkpoint_archive_counts_commits_from_remote_refs_without_upstream() {
        let repo = repo_on_main("archive-commits");
        let home = tempfile::tempdir().unwrap();
        sh(repo.path(), &["checkout", "-b", "alternate"]);
        sh(repo.path(), &["commit", "--allow-empty", "-m", "alternate base"]);
        let worktree = crate::worktrees::create_worktree(repo.path(), "topic", &home.path().join(".hisyocode")).unwrap();
        assert!(ArchiveGitStatus::inspect(&worktree).commits_unknown);
        let remote = home.path().join("remote.git");
        sh(repo.path(), &["init", "--bare", remote.to_str().unwrap()]);
        sh(&remote, &["config", "core.autocrlf", "false"]);
        sh(repo.path(), &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(repo.path(), &["push", "origin", "alternate:main"]);
        assert!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]).is_empty());
        sh(&worktree, &["commit", "--allow-empty", "-m", "local one"]);
        sh(&worktree, &["commit", "--allow-empty", "-m", "local two"]);
        assert_eq!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]), ["未プッシュのコミット 2 件"]);
        sh(&worktree, &["push", "origin", "HEAD:topic"]);
        assert!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]).is_empty());
        sh(&worktree, &["branch", "--set-upstream-to=origin/topic"]);
        sh(&worktree, &["commit", "--allow-empty", "-m", "local three"]);
        std::fs::write(worktree.join("dirty"), "working").unwrap();
        assert_eq!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]), ["未コミットの変更 1 件", "未プッシュのコミット 1 件"]);
        sh(&worktree, &["push", "origin", "HEAD:main"]);
        sh(&worktree, &["push", "origin", "--delete", "topic"]);
        assert_eq!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]), ["未コミットの変更 1 件"]);
    }

    #[test]
    fn git_context_on_main() {
        let tmp = repo_on_main("ctx-main");
        let ctx = git_context(tmp.path()).expect("context");
        assert_eq!(ctx.branch.as_deref(), Some("main"));
        assert_same_worktree(&ctx, tmp.path());
    }

    #[test]
    fn git_context_from_subdirectory() {
        let tmp = repo_on_main("ctx-sub");
        let sub = tmp.path().join("nested");
        fs::create_dir(&sub).unwrap();
        let ctx = git_context(&sub).expect("context");
        assert_eq!(ctx.branch.as_deref(), Some("main"));
        assert_same_worktree(&ctx, tmp.path());
    }

    #[test]
    fn git_context_outside_a_work_tree() {
        let tmp = Tmp::new("ctx-none");
        assert_eq!(git_context(tmp.path()), None);
    }

    #[test]
    fn git_context_detached_head() {
        let tmp = repo_on_main("ctx-detach");
        sh(tmp.path(), &["checkout", "--detach", "HEAD"]);
        let ctx = git_context(tmp.path()).expect("context");
        assert_eq!(ctx.branch, None);
        assert_same_worktree(&ctx, tmp.path());
    }

    fn test_session(cwd: Option<PathBuf>, turns: Vec<Turn>) -> Session {
        Session {
            id: SessionId("s1".into()),
            agent: AgentKind::Other("test".into()),
            title: None,
            title_from_provider: false,
            cwd,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns,
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: None,
        }
    }

    fn completed(index: u32) -> Turn {
        Turn {
            index,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: Vec::new(),
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        }
    }

    fn dirty_worktree(repo: &Path) {
        fs::write(repo.join("a.txt"), "unstaged").unwrap();
        fs::write(repo.join("b.txt"), "fresh").unwrap();
    }

    #[test]
    fn attach_records_the_worktree_on_the_turn() {
        let tmp = repo_on_main("attach-root");
        let repo = tmp.path();
        dirty_worktree(repo);
        let head = sh(repo, &["rev-parse", "HEAD"]);
        let branch = sh(repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let index = fs::read(repo.join(".git/index")).unwrap();

        let mut session = test_session(Some(repo.to_path_buf()), vec![completed(0), completed(4)]);
        let ckpt = attach(&mut session, 4).unwrap();

        assert!(session.turns[0].checkpoint.is_none());
        let stored = session.turns[1].checkpoint.clone().expect("checkpoint");
        assert_eq!(stored, ckpt);
        assert_eq!(stored.git_ref, ref_name(&session.id, session.turns[1].index));
        assert_eq!(
            sh(repo, &["rev-parse", "--verify", &stored.git_ref]),
            stored.commit
        );
        let git = session.git.as_ref().expect("git");
        assert_eq!(git.branch.as_deref(), Some("main"));
        assert_same_worktree(git, repo);
        assert_eq!(
            sh(repo, &["show", &format!("{}:a.txt", stored.commit)]),
            "unstaged"
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:b.txt", stored.commit)]),
            "fresh"
        );
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(repo, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
    }

    #[test]
    fn attach_from_subdirectory_snapshots_the_worktree_root() {
        let tmp = repo_on_main("attach-sub");
        let repo = tmp.path();
        dirty_worktree(repo);
        let sub = repo.join("nested");
        fs::create_dir(&sub).unwrap();
        let head = sh(repo, &["rev-parse", "HEAD"]);
        let index = fs::read(repo.join(".git/index")).unwrap();

        let mut session = test_session(Some(sub), vec![completed(1)]);
        let ckpt = attach(&mut session, 1).unwrap();

        assert_eq!(ckpt.git_ref, ref_name(&session.id, 1));
        let git = session.git.as_ref().expect("git");
        assert_eq!(git.branch.as_deref(), Some("main"));
        assert_same_worktree(git, repo);
        assert_eq!(
            sh(repo, &["show", &format!("{}:a.txt", ckpt.commit)]),
            "unstaged"
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:b.txt", ckpt.commit)]),
            "fresh"
        );
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
    }

    #[test]
    fn attach_rejects_a_cwd_outside_a_work_tree() {
        let mut missing = test_session(None, vec![completed(0)]);
        let before = missing.clone();
        assert!(attach(&mut missing, 0).is_err());
        assert_eq!(missing, before);

        let repo = repo_on_main("attach-elsewhere");
        let outside = Tmp::new("attach-outside");
        let mut session = test_session(Some(outside.path().to_path_buf()), vec![completed(0)]);
        let before = session.clone();
        assert!(attach(&mut session, 0).is_err());
        assert_eq!(session, before);
        assert!(session.git.is_none());
        assert!(session.turns[0].checkpoint.is_none());
        assert!(sh(repo.path(), &["for-each-ref", "refs/hisyocode"]).is_empty());
    }

    #[test]
    fn attach_rejects_an_unknown_turn_without_writing_a_ref() {
        let tmp = repo_on_main("attach-unknown");
        let repo = tmp.path();
        fs::write(repo.join("a.txt"), "dirty").unwrap();
        let mut session = test_session(Some(repo.to_path_buf()), vec![completed(0), completed(2)]);
        let before = session.clone();
        assert!(attach(&mut session, 1).is_err());
        assert_eq!(session, before);
        assert!(sh(repo, &["for-each-ref", "refs/hisyocode"]).is_empty());
    }

    #[test]
    fn checkpoint_multi_repo_preview_restore_and_independent_failures() {
        let main = repo_on_main("multi-main");
        let extra = repo_on_main("multi-extra");
        let worktree = main.path().join("linked");
        sh(main.path(), &["worktree", "add", "-b", "multi", &worktree.to_string_lossy()]);
        let paths = [worktree.clone(), extra.path().to_owned()];
        let targets = [
            RepoTarget { repo: worktree.clone(), label: "main".into() },
            RepoTarget { repo: extra.path().into(), label: "extra".into() },
        ];
        let session = test_session(Some(worktree.clone()), vec![completed(0), completed(1)]);
        fs::write(worktree.join("a.txt"), "baseline main\n").unwrap();
        fs::write(extra.path().join("a.txt"), "baseline extra\n").unwrap();
        let git_state = || paths.each_ref().map(|repo| [
            sh(repo, &["rev-parse", "HEAD"]),
            sh(repo, &["symbolic-ref", "HEAD"]),
            sh(repo, &["ls-files", "--stage"]),
            sh(repo, &["diff", "--no-ext-diff"]),
        ]);
        let before = git_state();
        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
        save_for_turn_repos(&paths[..1], &Location::Native, &session.id, || Ok(1));
        assert_eq!(git_state(), before);

        fs::write(worktree.join("a.txt"), "changed main\nsecond line\n").unwrap();
        fs::write(extra.path().join("a.txt"), "changed extra\n").unwrap();
        let changed = git_state();
        let expected = [
            DiffStat { path: "a.txt".into(), additions: 1, deletions: 2 },
            DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 },
        ];
        let preview = preview_restore_repos(&session, &targets, 0);
        for (row, stat) in preview.iter().zip(&expected) {
            assert_eq!(&row.status, &RepoRestoreStatus::Ready { stats: vec![stat.clone()] });
        }
        assert_eq!(git_state(), changed);
        let missing = preview_restore_repos(&session, &targets, 1);
        assert!(matches!(missing[0].status, RepoRestoreStatus::Ready { .. }));
        assert!(matches!(&missing[1].status, RepoRestoreStatus::Unavailable(reason) if reason.contains("記録がありません")));
        assert_eq!(checkpoint_turns_for_repos(&session, &targets), [0, 1].into_iter().collect());

        let outcomes = restore_files_repos(&session, &targets, 0);
        for (outcome, stat) in outcomes.iter().zip(&expected) {
            assert_eq!(outcome.result, Ok(vec![stat.clone()]));
        }
        assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "baseline main\n");
        assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "baseline extra\n");

        fs::write(worktree.join("a.txt"), "after preview main\n").unwrap();
        fs::write(extra.path().join("a.txt"), "after preview extra\n").unwrap();
        let index = sh(&worktree, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
        fs::write(format!("{index}.lock"), "").unwrap();
        let outcomes = restore_previewed_repos(&session, &preview, false);
        assert!(outcomes[0].result.is_err());
        assert!(outcomes[1].result.is_ok());
        assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "after preview main\n");
        assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "baseline extra\n");
    }

    #[test]
    fn checkpoint_multi_repo_keeps_shared_worktree_refs_separate() {
        let main = repo_on_main("multi-shared");
        let worktree = main.path().join("linked");
        sh(main.path(), &["worktree", "add", "-b", "multi", &worktree.to_string_lossy()]);
        let nested = worktree.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(worktree.join("a.txt"), "linked baseline\n").unwrap();
        fs::write(main.path().join("a.txt"), "main baseline\n").unwrap();
        let paths = [worktree.clone(), nested.clone(), main.path().to_owned()];
        let targets: Vec<_> = paths.iter().enumerate().map(|(i, repo)| RepoTarget { repo: repo.clone(), label: i.to_string() }).collect();
        let session = test_session(Some(worktree.clone()), vec![completed(0)]);
        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
        assert_eq!(sh(&worktree, &["show", &format!("{}:a.txt", ref_name(&session.id, 0))]), "linked baseline");
        assert_eq!(sh(main.path(), &["show", &format!("{}:a.txt", repo_ref_name(&session.id, 0, true))]), "main baseline");
        let preview = preview_restore_repos(&session, &targets, 0);
        let expected = RepoRestoreStatus::Ready { stats: vec![DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 }] };
        assert_eq!(preview[0].status, expected);
        assert!(matches!(preview[1].status, RepoRestoreStatus::Unavailable(_)));
        assert_eq!(preview[2].status, RepoRestoreStatus::Ready { stats: vec![
            DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 },
            DiffStat { path: "linked".into(), additions: 1, deletions: 0 },
        ] });
    }

    #[test]
    fn checkpoint_multi_repo_can_restore_only_the_recorded_extra() {
        let main = repo_on_main("multi-unlinked");
        let extra = repo_on_main("multi-extra-only");
        let paths = [main.path().to_owned(), extra.path().to_owned()];
        let targets: Vec<_> = paths.iter().enumerate().map(|(i, repo)| RepoTarget { repo: repo.clone(), label: i.to_string() }).collect();
        let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
        assert!(git(main.path(), &["rev-parse", "--verify", &ref_name(&session.id, 0)]).is_err());
        let before = fs::read_to_string(extra.path().join("a.txt")).unwrap();
        fs::write(main.path().join("a.txt"), "main change\n").unwrap();
        fs::write(extra.path().join("a.txt"), "extra change\n").unwrap();
        let preview = preview_restore_repos(&session, &targets, 0);
        assert!(matches!(preview[0].status, RepoRestoreStatus::Unavailable(_)));
        assert!(matches!(preview[1].status, RepoRestoreStatus::Ready { .. }));
        assert!(matches!(preview_restore_repos(&session, &targets[1..], 0)[0].status, RepoRestoreStatus::Unavailable(_)));
        assert_eq!(restore_previewed_repos(&session, &preview, false).len(), 1);
        assert_eq!(fs::read_to_string(main.path().join("a.txt")).unwrap(), "main change\n");
        assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), before);
    }

    #[test]
    fn checkpoint_restore_detects_index_only_changes_and_backs_up_staged_content() {
        let tmp = repo_on_main("restore-index");
        let worktree = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "restore-index", &worktree.to_string_lossy()]);
        let path = worktree.join("a.txt");
        let mut session = test_session(Some(worktree.clone()), vec![completed(0)]);
        attach(&mut session, 0).unwrap();
        fs::write(&path, "staged\n").unwrap();
        sh(&worktree, &["add", "a.txt"]);
        fs::write(&path, "staged plus unstaged\n").unwrap();
        sh(&worktree, &["restore", "--source=HEAD", "--worktree", "--", "a.txt"]);

        let stats = [DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 }];
        assert_eq!(preview_restore_files(&session, 0).unwrap(), stats);
        let targets = [RepoTarget { repo: worktree.clone(), label: "linked".into() }];
        let preview = preview_restore_repos(&session, &targets, 0);
        assert_eq!(preview[0].status, RepoRestoreStatus::Ready { stats: stats.to_vec() });
        let report = restore_files(&mut session, 0).unwrap();
        let tag = report.safety.git_ref.rsplit_once("/safety-").unwrap().1;
        let safety_index = format!("refs/hisyocode/safety-index/{}/{tag}", session.id.0);
        assert_eq!(sh(&worktree, &["show", &format!("{safety_index}:a.txt")]), "staged");
        assert_eq!(sh(&worktree, &["show", ":a.txt"]), "one");
        assert_eq!(fs::read_to_string(path).unwrap(), "one");
    }

    #[test]
    fn checkpoint_restore_backs_up_an_empty_index_in_an_unborn_repo() {
        let main = repo_on_main("restore-unborn-main");
        let extra = Tmp::new("restore-unborn-extra");
        sh(extra.path(), &["init", "-b", "main"]);
        sh(extra.path(), &["config", "core.autocrlf", "false"]);
        let paths = [main.path().to_owned(), extra.path().to_owned()];
        let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
            RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
        let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
        fs::write(extra.path().join("a.txt"), "baseline\n").unwrap();
        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
        fs::write(extra.path().join("a.txt"), "changed\n").unwrap();

        let preview = preview_restore_repos(&session, &targets, 0);
        let result = restore_previewed_repos(&session, &preview, false);
        assert!(result[0].result.is_ok(), "{result:?}");
        let index_ref = sh(extra.path(), &["for-each-ref", "--format=%(refname)", "refs/hisyocode/safety-index"]);
        assert!(!index_ref.is_empty());
        assert!(sh(extra.path(), &["ls-tree", &index_ref]).is_empty());
        assert_eq!(sh(extra.path(), &["show", ":a.txt"]), "baseline");
        assert!(head_commit(extra.path()).is_none());
    }

    #[test]
    fn checkpoint_restore_rejects_merge_conflicts_in_an_extra_repo() {
        let main = repo_on_main("restore-merge-main");
        let extra = repo_on_main("restore-merge-extra");
        let paths = [main.path().to_owned(), extra.path().to_owned()];
        let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
            RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
        let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
        let ready = preview_restore_repos(&session, &targets, 0);
        assert!(matches!(ready[1].status, RepoRestoreStatus::Ready { .. }));
        sh(extra.path(), &["switch", "-c", "other"]);
        fs::write(extra.path().join("a.txt"), "other\n").unwrap();
        sh(extra.path(), &["commit", "-am", "other"]);
        sh(extra.path(), &["switch", "main"]);
        fs::write(extra.path().join("a.txt"), "main\n").unwrap();
        sh(extra.path(), &["commit", "-am", "main"]);
        assert!(git(extra.path(), &["merge", "other"]).is_err());
        let worktree = fs::read(extra.path().join("a.txt")).unwrap();
        let staged = sh(extra.path(), &["ls-files", "--stage"]);
        let refs = sh(extra.path(), &["for-each-ref", "refs/hisyocode"]);

        let reason = "Git 操作の途中のため戻せません";
        let preview = preview_restore_repos(&session, &targets, 0);
        assert_eq!(preview[1].status, RepoRestoreStatus::Unavailable(reason.into()));
        assert!(preview[1].blocking);
        let outcomes = restore_previewed_repos(&session, &ready, false);
        assert_eq!(outcomes[0].result, Err(reason.into()));
        assert_eq!(fs::read(extra.path().join("a.txt")).unwrap(), worktree);
        assert_eq!(sh(extra.path(), &["ls-files", "--stage"]), staged);
        assert_eq!(sh(extra.path(), &["for-each-ref", "refs/hisyocode"]), refs);
    }

    #[test]
    fn checkpoint_restore_ignores_a_leftover_rebase_head() {
        let main = repo_on_main("restore-rebase-head-main");
        let extra = repo_on_main("restore-rebase-head-extra");
        let paths = [main.path().to_owned(), extra.path().to_owned()];
        let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
            RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
        let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
        let head = sh(extra.path(), &["rev-parse", "HEAD"]);
        fs::write(extra.path().join(".git").join("REBASE_HEAD"), format!("{head}\n")).unwrap();
        fs::write(extra.path().join("a.txt"), "changed\n").unwrap();
        let preview = preview_restore_repos(&session, &targets, 0);
        assert!(matches!(preview[1].status, RepoRestoreStatus::Ready { .. }));
        let outcomes = restore_previewed_repos(&session, &preview, false);
        assert!(outcomes.iter().all(|outcome| outcome.result.is_ok()));
        assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "one");
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_restore_uses_the_previewed_root_and_commit_after_aliases_change() {
        use std::os::unix::fs::symlink;
        let main = repo_on_main("restore-pin-main");
        let extra = repo_on_main("restore-pin-extra");
        let other = repo_on_main("restore-pin-other");
        let sub = extra.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let alias = main.path().join("alias");
        symlink(&sub, &alias).unwrap();
        let paths = [main.path().to_owned(), alias.clone()];
        let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
            RepoTarget { repo: alias.clone(), label: "alias".into() }];
        let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
        let preview = preview_restore_repos(&session, &targets, 0);
        assert_eq!(preview[1].repo_root, fs::canonicalize(extra.path()).unwrap());
        assert!(preview[1].label.starts_with(&extra.path().file_name().unwrap().to_string_lossy().into_owned()));
        let pinned = preview[1].commit.as_deref().unwrap();

        fs::write(extra.path().join("a.txt"), "new extra\n").unwrap();
        let new = save(extra.path(), &session.id, 0).unwrap();
        assert_ne!(new.commit, pinned);
        fs::write(other.path().join("a.txt"), "new other\n").unwrap();
        save(other.path(), &session.id, 0).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(other.path(), &alias).unwrap();

        assert!(restore_previewed_repos(&session, &preview, false)[0].result.is_ok());
        assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(other.path().join("a.txt")).unwrap(), "new other\n");
    }

    #[test]
    fn checkpoint_discards_rewound_turn_refs_and_clears_a_reused_ref_on_save_failure() {
        let tmp = repo_on_main("discard-reused");
        let worktree = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "discard-reused", &worktree.to_string_lossy()]);
        let paths = [tmp.path().to_owned(), worktree.clone()];
        let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
            RepoTarget { repo: paths[1].clone(), label: "linked".into() }];
        let session = test_session(Some(paths[0].clone()), vec![completed(0), completed(1), completed(2)]);
        let kept = save(tmp.path(), &session.id, 0).unwrap();
        save(tmp.path(), &session.id, 1).unwrap();
        save_turn_end(tmp.path(), &session.id, 2, 22, &kept).unwrap();
        for turn in 0..3 {
            save_for_turn_repos_in(tmp.path(), &paths, &Location::Native, &session.id, || Ok(turn));
        }
        discard_turn_checkpoints_in(tmp.path(), &session, &targets, 1).unwrap();
        assert_eq!(sh(tmp.path(), &["for-each-ref", "--format=%(refname)", "refs/hisyocode"]), kept.git_ref);
        assert_eq!(sh(&worktree, &["for-each-ref", "--format=%(refname)", "refs/worktree"]),
            repo_ref_name(&session.id, 0, true));

        save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(1));
        let old = repo_ref_name(&session.id, 1, true);
        assert!(git(&worktree, &["rev-parse", "--verify", &old]).is_ok());
        let broken = worktree.join("nested");
        sh(&worktree, &["init", broken.to_str().unwrap()]);
        sh(&broken, &["config", "core.autocrlf", "false"]);
        // A nested repository without a checked-out commit makes git add -A fail.
        assert!(save_turn_ref(&worktree, old.clone(), "new turn".into()).is_err());
        fs::remove_dir_all(broken).unwrap();
        assert!(git(&worktree, &["rev-parse", "--verify", &old]).is_err());
        assert!(matches!(&preview_restore_repos(&session, &targets, 1)[1].status,
            RepoRestoreStatus::Unavailable(reason) if reason.contains("記録がありません")));
    }

    #[test]
    fn checkpoint_discards_refs_in_a_removed_extra_repo() {
        let home = tempfile::tempdir().unwrap();
        let main = repo_on_main("discard-removed-main");
        let extra = repo_on_main("discard-removed-extra");
        let worktree = main.path().join("linked");
        sh(main.path(), &["worktree", "add", "-b", "discard-removed", &worktree.to_string_lossy()]);
        let paths = [worktree.clone(), extra.path().to_owned()];
        let targets = [RepoTarget { repo: worktree.clone(), label: "main".into() },
            RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
        let session = test_session(Some(worktree.clone()), vec![completed(0), completed(1)]);
        for turn in 0..=1 {
            save_for_turn_repos_in(home.path(), &paths, &Location::Native, &session.id, || Ok(turn));
        }
        let removed_ref = repo_ref_name(&session.id, 1, false);
        assert!(git(&worktree, &["rev-parse", "--verify", &removed_ref]).is_ok());
        fs::remove_dir_all(extra.path()).unwrap();
        discard_turn_checkpoints_in(home.path(), &session, &targets, 1).unwrap();
        assert!(git(&worktree, &["rev-parse", "--verify", &removed_ref]).is_err());
    }

    #[test]
    fn checkpoint_restore_backs_up_latest_edit_of_force_added_ignored_file() {
        let repo = repo_on_main("restore-force-added");
        let worktree = repo.path().join("linked");
        sh(repo.path(), &["worktree", "add", "-b", "restore-force-added", &worktree.to_string_lossy()]);
        let mut session = test_session(Some(worktree.clone()), vec![completed(0)]);
        fs::write(worktree.join(".gitignore"), "ignored.txt\n").unwrap();
        attach(&mut session, 0).unwrap();
        let path = worktree.join("ignored.txt");
        fs::write(&path, "staged\n").unwrap();
        sh(&worktree, &["add", "-f", "ignored.txt"]);
        fs::write(&path, "latest\nedit\n").unwrap();

        assert!(preview_restore_files(&session, 0).unwrap().contains(&DiffStat {
            path: "ignored.txt".into(), additions: 0, deletions: 2,
        }));
        let report = restore_files(&mut session, 0).unwrap();
        assert!(!path.exists());
        assert_eq!(sh(&worktree, &["show", &format!("{}:ignored.txt", report.safety.git_ref)]), "latest\nedit");
    }

    #[test]
    fn checkpoint_restore_preserves_files_ignored_before_rolling_back_gitignore() {
        let repo = repo_on_main("restore-ignored-before");
        let worktree = repo.path().join("linked");
        sh(repo.path(), &["worktree", "add", "-b", "restore-ignored-before", &worktree.to_string_lossy()]);
        let mut session = test_session(Some(worktree.clone()), vec![completed(0), completed(1)]);
        fs::write(worktree.join(".gitignore"), "# original\n").unwrap();
        attach(&mut session, 0).unwrap();
        fs::write(worktree.join(".gitignore"), ".env\n").unwrap();
        fs::write(worktree.join(".env"), "KEEP=value\n").unwrap();
        attach(&mut session, 1).unwrap();
        fs::create_dir(worktree.join("new")).unwrap();
        fs::write(worktree.join("new/untracked"), "recoverable\n").unwrap();

        let report = restore_files(&mut session, 0).unwrap();
        assert_eq!(fs::read_to_string(worktree.join(".env")).unwrap(), "KEEP=value\n");
        assert_eq!(fs::read_to_string(worktree.join(".gitignore")).unwrap(), "# original\n");
        assert!(!worktree.join("new").exists());
        assert_eq!(sh(&worktree, &["show", &format!("{}:new/untracked", report.safety.git_ref)]), "recoverable");
    }

    #[test]
    fn checkpoint_restore_preserves_ignored_directory_where_the_target_has_a_file() {
        let repo = repo_on_main("restore-ignored-collision");
        let worktree = repo.path().join("linked");
        sh(repo.path(), &["worktree", "add", "-b", "restore-ignored-collision", &worktree.to_string_lossy()]);
        let mut session = test_session(Some(worktree.clone()), vec![completed(0)]);
        attach(&mut session, 0).unwrap();
        sh(&worktree, &["rm", "a.txt"]);
        fs::write(worktree.join(".gitignore"), "a.txt\n").unwrap();
        fs::create_dir(worktree.join("a.txt")).unwrap();
        let ignored = worktree.join("a.txt/private");
        fs::write(&ignored, "private\n").unwrap();

        let error = restore_files(&mut session, 0).unwrap_err();
        assert!(error.contains("復元先が重なる"), "{error}");
        assert_eq!(fs::read_to_string(ignored).unwrap(), "private\n");
        assert_eq!(fs::read_to_string(worktree.join(".gitignore")).unwrap(), "a.txt\n");
    }

    #[test]
    fn checkpoint_restore_preflights_ignored_collisions_for_all_repos() {
        let main = repo_on_main("restore-preflight-main");
        let worktree = main.path().join("linked");
        sh(main.path(), &["worktree", "add", "-b", "restore-preflight", &worktree.to_string_lossy()]);
        let extra = repo_on_main("restore-preflight-extra");
        let paths = [worktree.clone(), extra.path().to_owned()];
        let targets: Vec<_> = paths.iter().enumerate().map(|(i, repo)| RepoTarget { repo: repo.clone(), label: i.to_string() }).collect();
        let session = test_session(Some(worktree.clone()), vec![completed(0)]);
        let home = tempfile::tempdir().unwrap();
        save_for_turn_repos_in(home.path(), &paths, &Location::Native, &session.id, || Ok(0));
        fs::write(worktree.join("a.txt"), "changed main\n").unwrap();
        fs::write(extra.path().join("a.txt"), "changed extra\n").unwrap();
        let preview = preview_restore_repos(&session, &targets, 0);
        assert!(matches!(preview[0].status, RepoRestoreStatus::Ready { .. }));
        assert!(matches!(preview[1].status, RepoRestoreStatus::Ready { .. }));
        fs::write(extra.path().join(".gitignore"), "a.txt\n").unwrap();
        sh(extra.path(), &["update-index", "--force-remove", "a.txt"]);
        fs::write(extra.path().join("a.txt"), "private\n").unwrap();
        let before_main = fs::read_to_string(worktree.join("a.txt")).unwrap();
        let result = restore_previewed_repos(&session, &preview, true);
        assert!(result.iter().any(|row| row.result.is_err()));
        assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "changed main\n");
        assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), before_main);
    }

    #[test]
    fn checkpoint_restore_detects_ignorecase_collision() {
        let repo = repo_on_main("restore-ignorecase");
        let worktree = repo.path().join("linked");
        sh(repo.path(), &["worktree", "add", "-b", "restore-ignorecase", &worktree.to_string_lossy()]);
        let mut session = test_session(Some(worktree.clone()), vec![completed(0)]);
        fs::write(worktree.join(".env"), "saved\n").unwrap();
        attach(&mut session, 0).unwrap();
        sh(&worktree, &["config", "core.ignorecase", "true"]);
        fs::write(worktree.join(".gitignore"), ".ENV\n").unwrap();
        fs::remove_file(worktree.join(".env")).unwrap();
        fs::write(worktree.join(".ENV"), "private\n").unwrap();
        let error = restore_files(&mut session, 0).unwrap_err();
        assert!(error.contains("復元先が重なる"), "{error}");
        assert_eq!(fs::read_to_string(worktree.join(".ENV")).unwrap(), "private\n");
    }

    #[test]
    fn restore_files_rejects_the_main_work_tree() {
        let tmp = repo_on_main("restore-main");
        let repo = tmp.path();
        dirty_worktree(repo);
        let mut session = test_session(Some(repo.to_path_buf()), vec![completed(0)]);
        attach(&mut session, 0).unwrap();
        assert!(!is_linked_worktree(repo));
        let err = restore_files(&mut session, 0).unwrap_err();
        assert_eq!(err, "file restore is only allowed on a worktree thread");
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "unstaged");
    }

    #[test]
    fn restore_files_on_a_linked_worktree_keeps_head_and_takes_safety() {
        let tmp = repo_on_main("restore-wt-main");
        let repo = tmp.path();
        let wt = repo.join("linked");
        sh(
            repo,
            &["worktree", "add", "-b", "feat", &wt.to_string_lossy()],
        );
        assert!(!is_linked_worktree(repo));
        assert!(is_linked_worktree(&wt));
        fs::write(wt.join("a.txt"), "snap").unwrap();
        let mut session = test_session(Some(wt.clone()), vec![completed(0)]);
        let snap = attach(&mut session, 0).unwrap();
        fs::write(wt.join("a.txt"), "dirty").unwrap();
        fs::write(wt.join("extra.txt"), "new").unwrap();
        let head = sh(&wt, &["rev-parse", "HEAD"]);
        let branch = sh(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let report = restore_files(&mut session, 0).unwrap();
        assert_eq!(report.restored, snap);
        assert_eq!(fs::read_to_string(wt.join("a.txt")).unwrap(), "snap");
        assert!(!wt.join("extra.txt").exists());
        assert_eq!(sh(&wt, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
        assert_eq!(
            sh(&wt, &["show", &format!("{}:a.txt", report.safety.commit)]),
            "dirty"
        );
        assert_eq!(
            sh(&wt, &["show", &format!("{}:extra.txt", report.safety.commit)]),
            "new"
        );
    }

    #[test]
    fn restore_files_requires_a_checkpoint_on_the_turn() {
        let tmp = repo_on_main("restore-none");
        let wt = tmp.path().join("linked");
        sh(
            tmp.path(),
            &["worktree", "add", "-b", "feat", &wt.to_string_lossy()],
        );
        let mut session = test_session(Some(wt), vec![completed(0)]);
        let err = restore_files(&mut session, 0).unwrap_err();
        assert_eq!(err, "turn 0 has no checkpoint");
    }

    #[test]
    fn checkpoint_restore_preview_reads_dirty_worktree_without_changes() {
        let tmp = repo_on_main("preview-worktree");
        let wt = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
        let mut session = test_session(Some(wt.clone()), vec![completed(0)]);
        fs::write(wt.join("a.txt"), "checkpoint\n").unwrap();
        attach(&mut session, 0).unwrap();
        fs::write(wt.join("a.txt"), "staged\n").unwrap();
        sh(&wt, &["add", "a.txt"]);
        fs::write(wt.join("a.txt"), "dirty\nsecond line\n").unwrap();
        fs::write(wt.join("untracked.txt"), "new\n").unwrap();
        let index = sh(&wt, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
        let index_before = fs::read(&index).unwrap();
        let head = sh(&wt, &["rev-parse", "HEAD"]);
        let refs = sh(&wt, &["show-ref"]);
        let branch = sh(&wt, &["symbolic-ref", "HEAD"]);

        assert_eq!(preview_restore_files(&session, 0).unwrap(), [
            DiffStat { path: "a.txt".into(), additions: 1, deletions: 2 },
            DiffStat { path: "untracked.txt".into(), additions: 0, deletions: 1 },
        ]);
        assert_eq!(fs::read_to_string(wt.join("a.txt")).unwrap(), "dirty\nsecond line\n");
        assert_eq!(fs::read_to_string(wt.join("untracked.txt")).unwrap(), "new\n");
        assert_eq!(fs::read(index).unwrap(), index_before);
        assert_eq!(sh(&wt, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(&wt, &["symbolic-ref", "HEAD"]), branch);
        assert_eq!(sh(&wt, &["show-ref"]), refs);
    }

    #[test]
    fn checkpoint_restore_preview_requires_a_checkpoint_and_linked_worktree() {
        let tmp = repo_on_main("preview-unavailable");
        let mut session = test_session(Some(tmp.path().to_owned()), vec![completed(0)]);
        assert_eq!(preview_restore_files(&session, 0).unwrap_err(), "turn 0 has no checkpoint");
        attach(&mut session, 0).unwrap();
        assert_eq!(preview_restore_files(&session, 0).unwrap_err(), "file restore is only allowed on a worktree thread");
    }

    #[test]
    fn checkpoint_turn_ranges_pair_standard_and_phone_refs_and_include_live_changes() {
        let tmp = repo_on_main("turn-ranges");
        let repo = tmp.path();
        let mut session = test_session(Some(repo.to_owned()), (0..4).map(completed).collect());
        session.turns[0].items.push(crate::session::TurnItem::UserMessage { text: "最初の依頼\n詳細".into() });
        session.turns[2].started_at = Some(22);
        let first = save(repo, &session.id, 0).unwrap();
        fs::write(repo.join("a.txt"), "phone baseline\n").unwrap();
        let phone_start = save_safety(repo, &session.id).unwrap();
        fs::write(repo.join("a.txt"), "phone end\n").unwrap();
        save_turn_end(repo, &session.id, 2, 22, &phone_start).unwrap();
        fs::write(repo.join("a.txt"), "last baseline\n").unwrap();
        let last = save(repo, &session.id, 3).unwrap();
        let ranges = turn_diff_ranges(&session);
        assert_eq!(ranges.iter().map(|range| range.turn).collect::<Vec<_>>(), [0, 2, 3]);
        assert_eq!(ranges[0].label, "#1 最初の依頼");
        assert_eq!(ranges[0].from_commit, first.commit);
        assert_eq!(ranges[0].to_commit.as_deref(), Some(phone_start.commit.as_str()));
        assert_eq!(ranges[1].from_commit, phone_start.commit);
        let phone_end = sh(repo, &["rev-parse", &format!("{}-end", phone_turn_ref(&session.id, 2, 22))]);
        assert_eq!(ranges[1].to_commit, Some(phone_end));
        assert_eq!((ranges[2].from_commit.as_str(), &ranges[2].to_commit), (last.commit.as_str(), &None));

        fs::write(repo.join("a.txt"), "staged\n").unwrap();
        sh(repo, &["add", "--", "a.txt"]);
        fs::write(repo.join("a.txt"), "live\n").unwrap();
        fs::write(repo.join("untracked.txt"), "live untracked\n").unwrap();
        fs::write(repo.join(".git/info/exclude"), "ignored.txt\n").unwrap();
        fs::write(repo.join("ignored.txt"), "ignored\n").unwrap();
        let index = fs::read(repo.join(".git/index")).unwrap();
        let head = sh(repo, &["rev-parse", "HEAD"]);
        fn git_entries(root: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut entries = Vec::new();
            for entry in fs::read_dir(root).unwrap() {
                let path = entry.unwrap().path();
                entries.push(path.strip_prefix(root).unwrap().to_owned());
                if path.is_dir() { entries.extend(git_entries(&path).into_iter().map(|child| path.strip_prefix(root).unwrap().join(child))); }
            }
            entries.sort();
            entries
        }
        let git_entries_before = git_entries(&repo.join(".git"));
        let project = ProjectDirectory::new(repo, Location::Native).unwrap();
        let files = diff_from_commit_to_working(&project, &ranges[2].from_commit).unwrap();
        assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), ["a.txt", "untracked.txt"]);
        assert_eq!(files[0].hunks[0].lines[1].text, "live");
        assert_eq!(files[1].hunks[0].lines[0].text, "live untracked");
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
        assert_eq!(git_entries(&repo.join(".git")), git_entries_before);
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn checkpoint_loads_the_start_ref_for_the_logged_turn() {
        let tmp = repo_on_main("preview-baseline");
        let repo = tmp.path();
        let mut session = test_session(Some(repo.to_owned()), vec![completed(0), completed(1)]);
        let baseline = save_safety(repo, &session.id).unwrap();
        fs::write(repo.join("a.txt"), "after").unwrap();
        save_turn_end(repo, &session.id, 0, 10, &baseline).unwrap();
        save_turn_end(repo, &session.id, 1, 20, &baseline).unwrap();
        session.turns[0].started_at = Some(10);
        session.turns[1].started_at = Some(30);

        load_turn_baselines(&mut session);

        let checkpoint = session.turns[0].checkpoint.as_ref().unwrap();
        assert!(checkpoint.git_ref.ends_with("-start"));
        assert_eq!(checkpoint.commit, baseline.commit);
        assert!(session.turns[1].checkpoint.is_none());
    }

    #[test]
    fn checkpoint_loads_standard_refs_without_turn_timestamps() {
        let tmp = repo_on_main("standard-baseline");
        let wt = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
        let mut turn = completed(0);
        turn.started_at = None;
        let mut session = test_session(Some(wt.clone()), vec![turn]);
        save_for_turn_if_worktree(tmp.path(), &Location::Native, &session.id, || {
            panic!("main worktree should not record a turn")
        });
        assert!(sh(tmp.path(), &["for-each-ref", "refs/hisyocode"]).is_empty());
        save_for_turn_if_worktree(&wt, &Location::Native, &session.id, || Ok(0));
        load_turn_baselines(&mut session);
        assert_eq!(session.turns[0].checkpoint.as_ref().unwrap().git_ref, ref_name(&session.id, 0));
    }

    #[test]
    fn checkpoint_restore_preview_preserves_japanese_file_names() {
        let tmp = repo_on_main("preview-japanese");
        let wt = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
        sh(&wt, &["config", "core.quotepath", "true"]);
        let mut session = test_session(Some(wt.clone()), vec![completed(0)]);
        fs::write(wt.join("日本語.txt"), "checkpoint\n").unwrap();
        attach(&mut session, 0).unwrap();
        fs::write(wt.join("日本語.txt"), "changed\n").unwrap();
        assert_eq!(preview_restore_files(&session, 0).unwrap(), [
            DiffStat { path: PathBuf::from("日本語.txt"), additions: 1, deletions: 1 },
        ]);
    }

    #[test]
    fn porcelain_and_ahead_behind_parsers() {
        let changes = parse_porcelain(" M src/lib.rs\n?? new.txt\nR  old.txt -> new-name.txt\n");
        assert_eq!(
            changes,
            vec![
                WorkingChange { path: "src/lib.rs".into(), status: "M".into() },
                WorkingChange { path: "new.txt".into(), status: "??".into() },
                WorkingChange { path: "new-name.txt".into(), status: "R".into() },
            ]
        );
        assert_eq!(parse_ahead_behind("3\t1"), Some((3, 1)));
        assert_eq!(parse_ahead_behind("bad"), None);
        assert!(parse_porcelain("").is_empty());
    }

    #[test]
    fn working_changes_reads_dirty_tree_without_moving_head() {
        let tmp = repo_on_main("status");
        let repo = tmp.path();
        let head = sh(repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("dirty.txt"), "x").unwrap();
        let changes = working_changes(repo);
        assert!(
            changes.iter().any(|c| c.path == "dirty.txt"),
            "{changes:?}"
        );
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert!(ahead_behind(repo).is_none());
    }

    #[test]
    fn diff_handles_binary_numstat_without_error() {
        let tmp = repo_on_main("binary-diff");
        let repo = tmp.path();
        let sid = SessionId("bin-s1".into());
        let from = save(repo, &sid, 0).unwrap();
        fs::write(repo.join("blob.bin"), [0u8, 1, 2, 0, 255]).unwrap();
        let to = save(repo, &sid, 1).unwrap();
        let stats = diff(repo, &from, &to).unwrap();
        let blob = stats
            .iter()
            .find(|s| s.path == Path::new("blob.bin"))
            .expect("binary entry missing");
        assert_eq!((blob.additions, blob.deletions), (0, 0));
    }

    #[test]
    fn quick_worktree_check_skips_main_repo_and_detects_linked_worktree() {
        let tmp = repo_on_main("quick-worktree");
        let main = tmp.path();
        let sub = main.join("sub/dir");
        fs::create_dir_all(&sub).unwrap();
        let worktree = main.join("linked");
        sh(main, &["worktree", "add", "-b", "quick-wt", &worktree.to_string_lossy()]);
        let worktree_sub = worktree.join("nested/dir");
        fs::create_dir_all(&worktree_sub).unwrap();
        let outside = tempfile::tempdir().unwrap();

        assert!(quick_has_no_linked_worktree(main));
        assert!(quick_has_no_linked_worktree(&sub));
        assert!(quick_has_no_linked_worktree(outside.path()));
        assert!(!quick_has_no_linked_worktree(&worktree));
        assert!(!quick_has_no_linked_worktree(&worktree_sub));
        assert!(!quick_has_no_linked_worktree(Path::new("relative/path")));

        let session = test_session(Some(main.to_owned()), vec![completed(0)]);
        save_for_turn_repos_in(tmp.path(), &[sub], &Location::Native, &session.id, || {
            panic!("non-worktree single repo should not compute turn number");
        });

        save_for_turn_repos_in(tmp.path(), &[worktree.clone()], &Location::Native, &session.id, || Ok(0));
        let first_ref = repo_ref_name(&session.id, 0, false);
        assert!(git(&worktree, &["rev-parse", "--verify", &first_ref]).is_ok());

        // Overwrite existing ref on failure should delete stale ref.
        let info = inspect_repo(&worktree).unwrap().unwrap();
        let blocker = info.git_dir.join("hisyocode-untracked-index");
        let _ = fs::remove_file(&blocker);
        fs::create_dir_all(&blocker).unwrap();
        assert!(save_turn_ref_for_turn(&info.root, &info.git_dir, first_ref.clone(), "retry".into()).is_err());
        fs::remove_dir_all(&blocker).unwrap();
        assert!(git(&worktree, &["rev-parse", "--verify", &first_ref]).is_err());
    }
}
