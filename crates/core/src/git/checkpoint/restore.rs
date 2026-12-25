use super::*;

const WORKTREE_ARCHIVE_PREFIX: &str = "refs/hisyocode/worktree-archive/";

pub(super) const ARCHIVE_EXISTS: &str = "すでに保管したスナップショットがあります";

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

/// linked worktree（`git-dir` と `git-common-dir` が違う）なら true。
pub fn is_linked_worktree(cwd: &Path) -> bool {
    linked_worktree(cwd).unwrap_or(false)
}

fn linked_worktree(cwd: &Path) -> Result<bool, String> {
    let git_dir = git(cwd, &["rev-parse", "--git-dir"])?;
    Ok(normalize_git_path(cwd, &git_dir) != common_git_dir(cwd)?)
}

pub(super) fn common_git_dir(cwd: &Path) -> Result<String, String> {
    git(cwd, &["rev-parse", "--git-common-dir"]).map(|path| normalize_git_path(cwd, &path))
}

pub(super) fn git_filesystem_path(cwd: &Path, raw: &str) -> PathBuf {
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

pub(super) fn normalize_git_path(cwd: &Path, raw: &str) -> String {
    let path = cwd.join(git_filesystem_path(cwd, raw));
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let text = strip_verbatim(canonical).to_string_lossy().replace("\\", "/");
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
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

pub(super) fn path_key(path: &Path, ignorecase: bool) -> String {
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

pub(super) fn session_repo_root(session: &Session) -> Option<PathBuf> {
    let cwd = filesystem_cwd(session.cwd.as_deref()?, session.location.as_ref());
    repo_root(&cwd).ok()
}

pub(super) struct RepoCheckpoint {
    pub(super) root: PathBuf,
    pub(super) primary: bool,
    pub(super) private: bool,
    pub(super) unavailable: Option<&'static str>,
    pub(super) duplicate: bool,
}

impl RepoCheckpoint {
    pub(super) fn commit(&self, session: &Session, turn: u32) -> Result<Option<String>, String> {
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
