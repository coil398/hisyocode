//! worktree と scratch の作成。場所は `~/.hisyocode/worktrees/<repo>/<branch>` と
//! `~/.hisyocode/scratch/<id>`。会話の worktree は保管してから整理する。

use std::fs;
use std::path::{Path, PathBuf};
use std::path::Component;

use crate::{agent::location::Location, ui_prefs::WorktreeCleanupPrefs};

pub fn worktree_include_path(repo: &Path) -> PathBuf { repo.join(".worktreeinclude") }

pub fn load_worktree_include(repo: &Path) -> Vec<String> {
    fs::read_to_string(worktree_include_path(repo)).unwrap_or_default().lines()
        .map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).map(str::to_owned).collect()
}

fn valid_include_pattern(pattern: &str) -> bool {
    !pattern.trim().is_empty() && !pattern.chars().any(char::is_control)
        && !pattern.starts_with('/') && !pattern.starts_with('\\')
        && !pattern.split(['/', '\\']).any(|part| part == "..")
}

fn include_lines(repo: &Path) -> Vec<String> {
    fs::read_to_string(worktree_include_path(repo)).unwrap_or_default().lines().map(str::to_owned).collect()
}

pub fn add_worktree_include(repo: &Path, pattern: &str) -> Result<Vec<String>, String> {
    if !valid_include_pattern(pattern) { return Err("コピー対象のパターンが不正です".into()); }
    let pattern = pattern.trim(); let mut lines = include_lines(repo);
    if !lines.iter().any(|line| line.trim() == pattern) { lines.push(pattern.to_owned()); }
    fs::write(worktree_include_path(repo), format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())?;
    Ok(load_worktree_include(repo))
}

pub fn remove_worktree_include(repo: &Path, pattern: &str) -> Result<Vec<String>, String> {
    let mut lines = include_lines(repo); lines.retain(|line| line.trim() != pattern);
    let path = worktree_include_path(repo);
    if lines.is_empty() { match fs::remove_file(path) { Ok(()) => {}, Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}, Err(e) => return Err(e.to_string()) } }
    else { fs::write(path, format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())?; }
    Ok(load_worktree_include(repo))
}

pub fn copy_worktree_includes(repo: &Path, dest: &Path) -> Result<Vec<PathBuf>, String> {
    let include = match fs::read_to_string(worktree_include_path(repo)) {
        Ok(include) => include,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    let patterns: Vec<_> = include.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
    let mut candidates = std::collections::BTreeSet::new();
    let repo_arg = repo.to_string_lossy().into_owned();
    let output = crate::sys::cmd("git").args(["-C", repo_arg.as_str(), "ls-files", "--others", "-z"]).output().map_err(|e| e.to_string())?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).into_owned()); }
    candidates.extend(output.stdout.split(|b| *b == 0).filter(|v| !v.is_empty()).map(|v| String::from_utf8_lossy(v).into_owned()));
    let root = fs::canonicalize(repo).map_err(|e| e.to_string())?;
    let dest_root = fs::canonicalize(dest).map_err(|e| e.to_string())?;
    let mut copies = Vec::new();
    for raw in candidates {
        let included = patterns.iter().fold(false, |included, pattern| {
            let (negated, pattern) = pattern.strip_prefix('!').map_or((false, *pattern), |p| (true, p));
            let matched = glob_match(pattern, &raw);
            if matched { !negated } else { included }
        });
        if !included { continue; }
        let rel = PathBuf::from(&raw);
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) || rel.components().next().is_some_and(|c| c.as_os_str() == ".git") { continue; }
        let src = repo.join(&rel); let canonical = match fs::canonicalize(&src) { Ok(p) if p.starts_with(&root) => p, _ => continue };
        if !canonical.is_file() { continue; }
        let target = dest_root.join(&rel);
        for path in target.ancestors().take_while(|path| *path != dest_root) {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    let resolved = fs::canonicalize(path).map_err(|e| e.to_string())?;
                    if !resolved.starts_with(&dest_root) {
                        return Err(format!("コピー先が worktree の外を指しています: {}", path.display()));
                    }
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.to_string()),
            }
        }
        if !target.exists() { copies.push((rel, canonical, target)); }
    }
    let mut copied = Vec::new();
    let result = (|| -> std::io::Result<()> {
        for (rel, source, target) in copies {
            let mut input = fs::File::open(source)?;
            fs::create_dir_all(target.parent().unwrap())?;
            let mut output = match fs::OpenOptions::new().write(true).create_new(true).open(target) {
                Ok(output) => output,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            };
            copied.push(rel);
            std::io::copy(&mut input, &mut output)?;
            output.set_permissions(input.metadata()?.permissions())?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        rollback_include_copies(&dest_root, &copied);
        return Err(error.to_string());
    }
    Ok(copied)
}

fn rollback_include_copies(dest: &Path, copied: &[PathBuf]) {
    for rel in copied {
        if let Err(err) = fs::remove_file(dest.join(rel)) {
            crate::dlog::err("worktree.includes.rollback", &err.to_string());
        }
    }
}

fn glob_match(pattern: &str, value: &str) -> bool {
    fn matches(p: &[u8], v: &[u8]) -> bool {
        if p.is_empty() { return v.is_empty(); }
        if p.starts_with(b"**") {
            let rest = &p[2..];
            return matches(rest, v) || (!v.is_empty() && matches(p, &v[1..]));
        }
        if p[0] == b'*' {
            return matches(&p[1..], v) || (!v.is_empty() && v[0] != b'/' && matches(p, &v[1..]));
        }
        !v.is_empty() && (p[0] == b'?' && v[0] != b'/' || p[0] == v[0]) && matches(&p[1..], &v[1..])
    }
    let anchored = pattern.starts_with('/');
    let directory = pattern.ends_with('/');
    let pattern = pattern.trim_start_matches('/').trim_end_matches('/');
    if directory {
        return value.contains('/') && value.starts_with(&format!("{pattern}/"));
    }
    if anchored || pattern.contains('/') { matches(pattern.as_bytes(), value.as_bytes()) }
    else { value.split('/').any(|part| matches(pattern.as_bytes(), part.as_bytes())) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeSetupReport { pub copied_files: Vec<PathBuf>, pub ran_actions: Vec<crate::project::project_actions::ActionOutput> }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeSetupFailure { pub step: String, pub summary: String, pub detail: String, pub worktree_path: PathBuf, pub action_cwd: PathBuf, pub source_cwd: PathBuf, pub main_repo_cwd: PathBuf, pub exit_code: Option<i32>, pub stdout: String, pub stderr: String, pub log_path: Option<PathBuf> }
impl std::fmt::Display for WorktreeSetupFailure { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.summary) } }

pub fn run_worktree_setup(home: &Path, source: &crate::terminal::ProjectDirectory, worktree: &crate::terminal::ProjectDirectory) -> Result<WorktreeSetupReport, WorktreeSetupFailure> {
    run_worktree_setup_with_roots(home, source, source, worktree, worktree)
}

pub fn run_worktree_setup_with_roots(home: &Path, source: &crate::terminal::ProjectDirectory, main_repo: &crate::terminal::ProjectDirectory, worktree_root: &crate::terminal::ProjectDirectory, action_target: &crate::terminal::ProjectDirectory) -> Result<WorktreeSetupReport, WorktreeSetupFailure> {
    let fail = |step: &str, summary: String, detail: String| {
        let log_dir = home.join(".hisyocode/worktree-setup"); let _ = fs::create_dir_all(&log_dir);
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let log_path = log_dir.join(format!("{stamp}-{}.log", std::process::id()));
        let saved = fs::write(&log_path, &detail).is_ok();
        WorktreeSetupFailure { step: step.into(), summary, detail, worktree_path: worktree_root.cwd.clone(), action_cwd: action_target.cwd.clone(), source_cwd: source.cwd.clone(), main_repo_cwd: main_repo.cwd.clone(), exit_code: None, stdout: String::new(), stderr: String::new(), log_path: saved.then_some(log_path) }
    };
    let source_root = crate::project::project_actions::config_root(source).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    let dest_root = crate::project::project_actions::config_root(worktree_root).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    let main_root = crate::project::project_actions::config_root(main_repo).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    let mut copied_files = copy_worktree_includes(&main_root, &dest_root).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    if source_root != main_root {
        let action_root = crate::project::project_actions::config_root(action_target).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
        copied_files.extend(copy_worktree_includes(&source_root, &action_root).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?);
    }
    let source_actions = crate::project::project_actions::for_when(&crate::project::project_actions::load(&source_root), "worktree");
    let (actions, permitted, action_dir) = if !source_actions.is_empty() {
        (source_actions, crate::project::project_actions::permission(home, source) == Ok(Some(true)), action_target.clone())
    } else {
        let actions = crate::project::project_actions::for_when(&crate::project::project_actions::load(&main_root), "worktree");
        let action_dir = worktree_root.clone();
        (actions, crate::project::project_actions::permission(home, main_repo) == Ok(Some(true)), action_dir)
    };
    let mut ran_actions = Vec::new();
    if !actions.is_empty() && permitted {
        for action in actions {
            let result = crate::project::project_actions::run_action_full(&action_dir, &action);
            match result {
                Ok(out) if out.status == 0 => ran_actions.push(out),
                Ok(out) => { let detail = format!("step: {}\ncommand: {} {:?}\ncwd: {}\nexit: {}\nstdout:\n{}\nstderr:\n{}", action.label, action.program, action.args, action_dir.cwd.display(), out.status, out.stdout, out.stderr); let mut failure = fail("action", format!("worktree の準備に失敗しました: {}（終了コード {}）", action.label, out.status), detail); failure.exit_code = Some(out.status); failure.stdout = out.stdout; failure.stderr = out.stderr; return Err(failure); }
                Err(err) => { let detail = format!("step: {}\ncommand: {} {:?}\ncwd: {}\nerror: {}", action.label, action.program, action.args, action_dir.cwd.display(), err); return Err(fail("action", format!("worktree の準備に失敗しました: {}", action.label), detail)); }
            }
        }
    }
    Ok(WorktreeSetupReport { copied_files, ran_actions })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    InvalidName,
    EscapesRoot,
    Io(String),
    Git(String),
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkspaceError::InvalidName => write!(f, "invalid name"),
            WorkspaceError::EscapesRoot => write!(f, "path escapes root"),
            WorkspaceError::Io(message) | WorkspaceError::Git(message) => write!(f, "{message}"),
        }
    }
}

/// `hisyocode_base` は通常 `~/.hisyocode`。
pub fn worktree_path(hisyocode_base: &Path, repo: &str, branch: &str) -> Result<PathBuf, WorkspaceError> {
    Ok(hisyocode_base
        .join("worktrees")
        .join(component(repo)?)
        .join(branch_component(branch)?))
}

pub fn scratch_path(hisyocode_base: &Path, id: &str) -> Result<PathBuf, WorkspaceError> {
    Ok(hisyocode_base.join("scratch").join(component(id)?))
}

pub fn repo_name(repo: &Path) -> Result<String, WorkspaceError> {
    let name = repo
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(WorkspaceError::InvalidName)?;
    Ok(component(name)?.to_string())
}

pub fn create_worktree(
    repo: &Path,
    branch: &str,
    hisyocode_base: &Path,
) -> Result<PathBuf, WorkspaceError> {
    create_worktree_from(repo, branch, hisyocode_base, None)
}

pub(crate) fn create_worktree_from_checked(
    repo: &Path,
    branch: &str,
    hisyocode_base: &Path,
    start: Option<&str>,
) -> Result<(PathBuf, bool, bool), WorkspaceError> {
    create_worktree_from_internal(repo, branch, hisyocode_base, start)
}

pub(crate) fn create_worktree_from(
    repo: &Path,
    branch: &str,
    hisyocode_base: &Path,
    start: Option<&str>,
) -> Result<PathBuf, WorkspaceError> {
    create_worktree_from_internal(repo, branch, hisyocode_base, start).map(|(path, _, _)| path)
}

fn create_worktree_from_internal(
    repo: &Path,
    branch: &str,
    hisyocode_base: &Path,
    start: Option<&str>,
) -> Result<(PathBuf, bool, bool), WorkspaceError> {
    let name = repo_name(repo)?;
    let dest = worktree_path(hisyocode_base, &name, branch)?;
    if dest.exists() {
        let matches = dest.join(".git").exists()
            && git(&dest, &["rev-parse", "--abbrev-ref", "HEAD"])
                .ok()
                .is_some_and(|head| head == branch)
            && git(&dest, &["rev-parse", "--git-common-dir"])
                .ok()
                .and_then(|dest_common| {
                    git(repo, &["rev-parse", "--git-common-dir"])
                        .ok()
                        .map(|repo_common| {
                            resolve_git_path(&dest, &dest_common) == resolve_git_path(repo, &repo_common)
                        })
                })
                .unwrap_or(false);
        if !matches {
            return Err(WorkspaceError::Io(format!(
                "worktree の作成先がすでにあり、ブランチ {branch} と一致しません: {}",
                dest.display()
            )));
        }
        return Ok((dest, false, false));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|err| WorkspaceError::Io(err.to_string()))?;
    }
    let dest_s = dest.to_string_lossy().to_string();
    let exists = git(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .is_ok();
    let status = if exists {
        git(repo, &["worktree", "add", &dest_s, branch])
    } else {
        let mut args = vec!["worktree", "add", "-b", branch, &dest_s];
        args.extend(start);
        git(repo, &args)
    };
    status?;
    Ok((dest, true, !exists))
}

pub fn create_scratch(hisyocode_base: &Path, id: &str) -> Result<PathBuf, WorkspaceError> {
    let dest = scratch_path(hisyocode_base, id)?;
    fs::create_dir_all(&dest).map_err(|err| WorkspaceError::Io(err.to_string()))?;
    Ok(dest)
}

/// OS に依存しない形式で、会話専用 scratch ディレクトリのパスか判定する。
pub fn is_scratch_path_str(path: &str) -> bool {
    let parts: Vec<_> = path.trim_end_matches(['/', '\\']).split(['/', '\\']).collect();
    parts.len() >= 3
        && parts[parts.len() - 3] == ".hisyocode"
        && parts[parts.len() - 2] == "scratch"
        && !parts[parts.len() - 1].is_empty()
        && !matches!(parts[parts.len() - 1], "." | "..")
}

/// 管理下のパスだけ消す。worktree は `git worktree remove`。
pub fn remove_managed(hisyocode_base: &Path, path: &Path) -> Result<(), WorkspaceError> {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let base = fs::canonicalize(hisyocode_base).unwrap_or_else(|_| hisyocode_base.to_path_buf());
    let worktrees_root = base.join("worktrees");
    let scratch_root = base.join("scratch");
    let is_worktree = path
        .strip_prefix(&worktrees_root)
        .ok()
        .is_some_and(|rel| rel.components().count() == 2);
    let is_scratch = path
        .strip_prefix(&scratch_root)
        .ok()
        .is_some_and(|rel| rel.components().count() == 1);
    if !is_worktree && !is_scratch {
        return Err(WorkspaceError::EscapesRoot);
    }
    if is_worktree {
        let repo = git(&path, &["rev-parse", "--git-common-dir"]).map(PathBuf::from);
        if let Ok(common) = repo {
            let common_abs = if common.is_absolute() {
                common
            } else {
                path.join(&common)
            };
            let common_abs = crate::git::checkpoint::strip_verbatim(
                fs::canonicalize(&common_abs).unwrap_or(common_abs),
            );
            let repo_root = common_abs.parent().unwrap_or(&common_abs);
            let target = crate::git::checkpoint::strip_verbatim(path.clone());
            git(repo_root, &["worktree", "remove", "--force", &target.to_string_lossy()])?;
        }
        if path.exists() {
            fs::remove_dir_all(&path).map_err(|err| WorkspaceError::Io(err.to_string()))?;
        }
        return Ok(());
    }
    fs::remove_dir_all(&path).map_err(|err| WorkspaceError::Io(err.to_string()))?;
    Ok(())
}

fn resolve_git_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    let abs = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
    crate::git::checkpoint::strip_verbatim(fs::canonicalize(&abs).unwrap_or(abs))
}

fn component(name: &str) -> Result<&str, WorkspaceError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(WorkspaceError::InvalidName);
    }
    Ok(name)
}

/// ディレクトリ名用。git のブランチは `hisyocode/feat` のままで、パスは `hisyocode-feat`。
fn branch_component(name: &str) -> Result<String, WorkspaceError> {
    if name.is_empty() || name.contains('\\') || name.contains('\0') {
        return Err(WorkspaceError::InvalidName);
    }
    let parts: Vec<&str> = name.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| *part == "." || *part == ".." || part.starts_with('-'))
    {
        return Err(WorkspaceError::InvalidName);
    }
    Ok(parts.join("-"))
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    git_output(cwd, args).map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string()).map_err(WorkspaceError::Git)
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = crate::sys::cmd("git")
        .args(["-c", "core.longpaths=true"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(output.stdout)
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ArchivedWorktree {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_thread_ids: Vec<String>,
    pub worktree_path: PathBuf,
    pub main_repo: PathBuf,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub snapshot_ref: Option<String>,
    pub snapshot_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_commit: Option<String>,
    pub had_changes: bool,
    pub changed_files: Vec<String>,
    pub archived_at_ms: u64,
    pub location: Location,
}

fn archive_dir(home: &Path) -> PathBuf {
    home.join(".hisyocode/worktree-archives")
}

fn archive_key(thread_id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(thread_id.as_bytes()))
}

fn read_archive(path: &Path) -> Option<ArchivedWorktree> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn load_archived_worktree(home: &Path, thread_id: &str) -> Option<ArchivedWorktree> {
    read_archive(&archive_dir(home).join(format!("{}.json", archive_key(thread_id))))
        .filter(|record| record.thread_id == thread_id)
}

pub fn list_archived_worktrees(home: &Path) -> Vec<ArchivedWorktree> {
    let Ok(entries) = fs::read_dir(archive_dir(home)) else { return Vec::new() };
    entries.flatten().filter_map(|entry| {
        let path = entry.path();
        if path.extension()?.to_str()? != "json" { return None; }
        let record = read_archive(&path)?;
        (path.file_stem()?.to_str()? == archive_key(&record.thread_id)).then_some(record)
    }).collect()
}

/// 復元先がまだなくても、既存の親ディレクトリにある symlink は解決する。
fn normalized_path(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) { return crate::git::checkpoint::strip_verbatim(path); }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => normalized_path(parent).join(name),
        _ => crate::git::checkpoint::strip_verbatim(path.to_path_buf()),
    }
}

fn has_worktree_components(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).ok().is_some_and(|relative| {
        let mut parts = relative.components();
        matches!(parts.next(), Some(Component::Normal(_)))
            && matches!(parts.next(), Some(Component::Normal(_)))
            && parts.next().is_none()
    })
}

pub fn is_managed_worktree_path(hisyocode_base: &Path, path: &Path) -> bool {
    let root = normalized_path(hisyocode_base).join("worktrees");
    has_worktree_components(&root, &normalized_path(path))
        && !path.components().any(|part| part == Component::ParentDir)
}

pub fn managed_worktree_root(hisyocode_base: &Path, path: &Path, location: &Location) -> Option<PathBuf> {
    if !local_location(location) { return None; }
    let root = normalized_path(hisyocode_base).join("worktrees");
    normalized_path(path).ancestors().find(|path| has_worktree_components(&root, path)).map(Path::to_owned)
}

fn local_location(location: &Location) -> bool {
    match location {
        Location::Native => true,
        Location::Wsl { distro } => cfg!(target_os = "linux")
            && std::env::var("WSL_DISTRO_NAME").is_ok_and(|current| current.eq_ignore_ascii_case(distro)),
    }
}

fn linked_repo(path: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
    let top = git(path, &["rev-parse", "--show-toplevel"])?;
    let git_dir = git(path, &["rev-parse", "--git-dir"])?;
    let common_dir = git(path, &["rev-parse", "--git-common-dir"])?;
    let common_dir = resolve_git_path(path, &common_dir);
    if resolve_git_path(path, &top) != path || resolve_git_path(path, &git_dir) == common_dir {
        return Ok(None);
    }
    Ok(common_dir.parent().map(Path::to_owned))
}

fn reject_nested_git_repositories(worktree: &Path) -> Result<(), String> {
    let mut pending = vec![worktree.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|err| err.to_string())? {
            let entry = entry.map_err(|err| err.to_string())?;
            if entry.file_name() == ".git" {
                if dir != worktree {
                    return Err("入れ子の Git リポジトリがあるため保管を中止しました".into());
                }
                continue;
            }
            if entry.file_type().map_err(|err| err.to_string())?.is_dir() {
                let path = entry.path();
                if path.join("HEAD").is_file() && path.join("objects").is_dir() && path.join("refs").is_dir() {
                    return Err("入れ子の Git リポジトリがあるため保管を中止しました".into());
                }
                pending.push(path);
            }
        }
    }
    Ok(())
}

pub fn archive_worktree(home: &Path, thread_id: &str, worktree_path: &Path, location: &Location, now_ms: u64) -> Result<Option<ArchivedWorktree>, String> {
    archive_worktree_if(home, thread_id, worktree_path, location, now_ms, || true)
}

pub fn archive_worktree_if(
    home: &Path, thread_id: &str, worktree_path: &Path, location: &Location, now_ms: u64,
    still_eligible: impl FnOnce() -> bool,
) -> Result<Option<ArchivedWorktree>, String> {
    archive_worktree_for_threads_if(home, thread_id, worktree_path, location, now_ms, Vec::new(), still_eligible)
}

pub fn archive_worktree_for_threads_if(
    home: &Path, thread_id: &str, worktree_path: &Path, location: &Location, now_ms: u64,
    shared_thread_ids: Vec<String>, still_eligible: impl FnOnce() -> bool,
) -> Result<Option<ArchivedWorktree>, String> {
    let base = home.join(".hisyocode");
    if !local_location(location) || !worktree_path.is_dir() || !is_managed_worktree_path(&base, worktree_path) {
        return Ok(None);
    }
    let worktree_path = normalized_path(worktree_path);
    let Ok(Some(main_repo)) = linked_repo(&worktree_path) else { return Ok(None) };
    let archive_key = archive_key(thread_id);
    let dir = archive_dir(home);
    let dest = dir.join(format!("{archive_key}.json"));
    if dest.exists() {
        return Err("この会話の worktree は保管されています".into());
    }
    let branch = git(&worktree_path, &["branch", "--show-current"]).map_err(|err| err.to_string())?;
    reject_nested_git_repositories(&worktree_path)?;
    if crate::git::checkpoint::worktree_git_operation(&worktree_path)? {
        return Err("Git の操作途中のため保管を中止しました".into());
    }
    crate::events::ensure_dir(&dir).map_err(str::to_owned)?;
    let snapshot = crate::git::checkpoint::save_worktree_archive(&worktree_path, &archive_key)?;
    let mut removal_started = false;
    let save = (|| {
        let mut changed_files = std::collections::BTreeSet::new();
        for commit in snapshot.staged_commit.iter().chain(std::iter::once(&snapshot.commit)) {
            let names = git_output(&worktree_path, &["diff-tree", "--root", "-r", "--no-renames", "--no-commit-id", "--name-only", "-z", commit])?;
            changed_files.extend(names.split(|byte| *byte == 0).filter(|name| !name.is_empty())
                .map(|name| String::from_utf8_lossy(name).into_owned()));
        }
        let record = ArchivedWorktree {
            thread_id: thread_id.into(), shared_thread_ids, worktree_path, main_repo: main_repo.clone(),
            branch: (!branch.is_empty()).then_some(branch), head_commit: snapshot.head_commit.clone(),
            snapshot_ref: Some(snapshot.git_ref.clone()), snapshot_commit: Some(snapshot.commit.clone()),
            staged_commit: snapshot.staged_commit.clone(),
            had_changes: snapshot.had_changes, changed_files: changed_files.into_iter().collect(),
            archived_at_ms: now_ms, location: location.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&record).map_err(|err| err.to_string())?;
        crate::events::save_atomic(&dir, &dest, &bytes).map_err(str::to_owned)?;
        if !still_eligible() { return Ok(None) }
        let current_head = git(&record.worktree_path, &["rev-parse", "--verify", "HEAD"]).ok();
        if current_head != record.head_commit
            || crate::git::checkpoint::worktree_tree(&record.worktree_path, current_head.as_deref(), true)? != snapshot.worktree_tree
            || crate::git::checkpoint::index_tree(&record.worktree_path)? != snapshot.index_tree
        {
            return Err("保管中に worktree の変更を検出したため、削除を中止しました".into());
        }
        removal_started = true;
        remove_managed(&base, &record.worktree_path).map_err(|err| err.to_string())?;
        Ok(Some(record))
    })();
    if !removal_started {
        if let Err(err) = fs::remove_file(&dest) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(err.to_string());
            }
        }
        crate::git::checkpoint::delete_worktree_archive(&main_repo, &snapshot.git_ref)?;
    }
    save
}

#[derive(Clone, Debug)]
pub struct WorktreeCandidate {
    pub thread_id: String,
    pub worktree_path: PathBuf,
    pub location: Location,
    pub last_activity_ms: u64,
    pub eligible: bool,
    pub protected: bool,
}

pub fn select_worktrees_to_archive(candidates: &[WorktreeCandidate], prefs: WorktreeCleanupPrefs, now_ms: u64, hisyocode_base: &Path) -> Vec<WorktreeCandidate> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut blocked = BTreeSet::new();
    let mut newest: BTreeMap<PathBuf, &WorktreeCandidate> = BTreeMap::new();
    for candidate in candidates {
        if !local_location(&candidate.location) || !is_managed_worktree_path(hisyocode_base, &candidate.worktree_path) {
            continue;
        }
        let path = normalized_path(&candidate.worktree_path);
        if candidate.protected || !candidate.eligible {
            blocked.insert(path);
        } else {
            let kept = newest.entry(path).or_insert(candidate);
            if (candidate.last_activity_ms, &candidate.thread_id) > (kept.last_activity_ms, &kept.thread_id) {
                *kept = candidate;
            }
        }
    }
    let mut ranked: Vec<_> = newest.into_iter().filter_map(|(path, candidate)| (!blocked.contains(&path)).then_some(candidate)).collect();
    ranked.sort_by_key(|c| (std::cmp::Reverse(c.last_activity_ms), &c.thread_id));
    ranked.into_iter().enumerate().filter_map(|(rank, c)| {
        let too_old = prefs.max_age_days > 0 && now_ms.saturating_sub(c.last_activity_ms) >= u64::from(prefs.max_age_days) * 86_400_000;
        let over_limit = prefs.max_kept > 0 && rank >= prefs.max_kept as usize;
        (too_old || over_limit).then(|| c.clone())
    }).collect()
}

pub fn archived_worktree_diff_path(home: &Path, thread_id: &str) -> PathBuf {
    archive_dir(home).join(format!("{}.diff", archive_key(thread_id)))
}

pub fn write_archived_worktree_diff(home: &Path, record: &ArchivedWorktree) -> Result<PathBuf, String> {
    let dir = archive_dir(home);
    let dest = archived_worktree_diff_path(home, &record.thread_id);
    let mut bytes = format!("保管した worktree\nブランチ: {}\nコミット: {}\n\n",
        record.branch.as_deref().unwrap_or("detached"), record.head_commit.as_deref().unwrap_or("—")).into_bytes();
    if let Some(snapshot) = record.snapshot_commit.as_deref().filter(|_| record.had_changes) {
        let head = record.head_commit.as_deref();
        let staged = record.staged_commit.as_deref();
        let layers = [(head, staged, "ステージした変更"), (staged.or(head), Some(snapshot), "作業コピーの変更")];
        for (base, commit, label) in layers {
            let Some(commit) = commit else { continue };
            if staged.is_some() { bytes.extend(format!("{label}\n").as_bytes()); }
            if let Some(base) = base {
                bytes.extend(git_output(&record.main_repo, &["diff", "--no-color", "--no-ext-diff", "--stat", base, commit, "--"])?);
                bytes.push(b'\n');
                bytes.extend(git_output(&record.main_repo, &["diff", "--no-color", "--no-ext-diff", base, commit, "--"])?);
            } else {
                bytes.extend(git_output(&record.main_repo, &["show", "--no-color", "--no-ext-diff", "--stat", "--patch", commit, "--"])?);
            }
            bytes.push(b'\n');
        }
    } else {
        bytes.extend("残っていた変更はありません\n".as_bytes());
    }
    crate::events::ensure_dir(&dir).map_err(str::to_owned)?;
    crate::events::save_atomic(&dir, &dest, &bytes).map_err(str::to_owned)?;
    Ok(dest)
}

#[derive(Debug, PartialEq, Eq)]
pub struct RestoredWorktree {
    pub path: PathBuf,
    pub detached_at_archived_head: bool,
}

pub fn restore_archived_worktree(home: &Path, thread_id: &str) -> Result<RestoredWorktree, String> {
    let record = load_archived_worktree(home, thread_id).ok_or("保管した worktree はありません")?;
    let dest = &record.worktree_path;
    if !record.main_repo.is_dir() || !local_location(&record.location)
        || !is_managed_worktree_path(&home.join(".hisyocode"), dest)
    {
        return Err("worktree の復元先を確認できませんでした".into());
    }
    let repo = normalized_path(&record.main_repo);
    let dest = normalized_path(dest);
    let branch = record.branch.as_deref();
    let head = record.head_commit.as_deref();
    let snapshot = record.snapshot_commit.as_deref();
    let staged = record.staged_commit.as_deref();
    if record.had_changes && snapshot.is_none() {
        return Err("保管した変更が見つかりませんでした".into());
    }
    if let Some(snapshot) = snapshot {
        git(&repo, &["cat-file", "-e", &format!("{snapshot}^{{commit}}")])
            .map_err(|error| error.to_string())?;
    }
    let dest_arg = dest.to_str().ok_or("worktree の復元先を確認できませんでした")?;
    let mut already_applied = false;
    let mut detached_at_archived_head = false;
    if dest.exists() {
        let repo_matches = linked_repo(&dest).ok().flatten().as_ref() == Some(&repo);
        let current_branch = git(&dest, &["branch", "--show-current"]).map_err(|err| err.to_string())?;
        let detached = current_branch.is_empty();
        detached_at_archived_head = branch.is_some() && detached && head.is_some();
        let fallback_branch = format!("hisyocode-restore-{}", archive_key(thread_id));
        let fallback_branch_matches = current_branch == fallback_branch
            || current_branch.strip_prefix(&format!("{fallback_branch}-"))
                .is_some_and(|suffix| suffix.parse::<u32>().is_ok_and(|number| number > 0));
        let branch_matches = detached || current_branch == branch.unwrap_or("")
            || (head.is_none() && fallback_branch_matches);
        let expected_head = if detached { head.or(snapshot) } else { head };
        let head_matches = git(&dest, &["rev-parse", "--verify", "HEAD"]).ok().as_deref() == expected_head;
        if !repo_matches || !branch_matches || !head_matches {
            return Err("復元先に別の worktree があります".into());
        }
        if !git_output(&dest, &["status", "--porcelain", "-z", "--untracked-files=all"])?.is_empty() {
            if let Some(snapshot) = snapshot.filter(|_| record.had_changes) {
                let index_tree = if head.is_none() {
                    if let Some(staged) = staged { crate::git::checkpoint::commit_tree_id(&dest, staged)? }
                    else { git(&dest, &["hash-object", "-t", "tree", "--stdin"]).map_err(|err| err.to_string())? }
                } else {
                    crate::git::checkpoint::commit_tree_id(&dest, staged.or(head).unwrap_or(snapshot))?
                };
                already_applied = crate::git::checkpoint::index_tree(&dest)? == index_tree
                    && crate::git::checkpoint::worktree_tree(&dest, head, true)? == crate::git::checkpoint::commit_tree_id(&dest, snapshot)?;
            }
            if !already_applied {
                return Err("復元先の worktree に変更があります".into());
            }
        }
    } else {
        let args = if let (Some(branch), Some(head)) = (branch, head) {
            let branch_ref = format!("refs/heads/{branch}");
            if let Ok(tip) = git(&repo, &["rev-parse", "--verify", "--quiet", &branch_ref]) {
                if head != tip {
                    detached_at_archived_head = true;
                    vec!["worktree", "add", "--detach", "--", dest_arg, head]
                } else {
                    vec!["worktree", "add", "--", dest_arg, branch]
                }
            } else {
                vec!["worktree", "add", "-b", branch, "--", dest_arg, head]
            }
        } else {
            vec!["worktree", "add", "--detach", "--", dest_arg, head.or(snapshot).ok_or("復元するコミットがありません")?]
        };
        git(&repo, &args).map_err(|err| err.to_string())?;
        if let Some(expected) = head {
            if git(&dest, &["rev-parse", "--verify", "HEAD"]).map_err(|err| err.to_string())? != expected {
                return Err("復元先に別の worktree があります".into());
            }
        }
    }
    if let Some(snapshot) = snapshot.filter(|_| record.had_changes && !already_applied) {
        if let Some(staged) = staged {
            // HEAD と snapshot のパスを使って作業コピーの削除も反映してから、実インデックスを戻す。
            let snapshot_tree = crate::git::checkpoint::commit_tree_id(&dest, snapshot)?;
            let checkout_tree = if let Some(head) = head {
                crate::git::checkpoint::commit_tree_id(&dest, head)?
            } else {
                crate::git::checkpoint::worktree_tree(&dest, None, true)?
            };
            if checkout_tree != snapshot_tree {
                git(&dest, &["restore", "--source", snapshot, "--worktree", "--", ":"]).map_err(|err| err.to_string())?;
            }
            git(&dest, &["read-tree", "--reset", staged]).map_err(|err| err.to_string())?;
        } else {
            git(&dest, &["restore", "--source", snapshot, "--worktree", "--staged", "--", ":"]).map_err(|err| err.to_string())?;
            if head.is_some() {
                git(&dest, &["reset", "--mixed", "HEAD"]).map_err(|err| err.to_string())?;
            }
        }
    }
    if head.is_none() {
        let branch = branch.map(str::to_owned).unwrap_or_else(|| format!("hisyocode-restore-{}", archive_key(thread_id)));
        let mut branch_ref = format!("refs/heads/{branch}");
        if git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref]).is_ok() {
            branch_ref = format!("refs/heads/hisyocode-restore-{}", archive_key(thread_id));
            let mut suffix = 0;
            while git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref]).is_ok() {
                suffix += 1;
                branch_ref = format!("refs/heads/hisyocode-restore-{}-{suffix}", archive_key(thread_id));
            }
        }
        git(&dest, &["symbolic-ref", "HEAD", &branch_ref]).map_err(|err| err.to_string())?;
        if let Some(staged) = staged {
            git(&dest, &["read-tree", "--reset", staged]).map_err(|err| err.to_string())?;
        } else {
            git(&dest, &["read-tree", "--empty"]).map_err(|err| err.to_string())?;
        }
    }
    let copied = copy_worktree_includes(&record.main_repo, &dest)?;
    let cleanup = (|| {
        if let Err(err) = fs::remove_file(archived_worktree_diff_path(home, thread_id)) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(err.to_string());
            }
        }
        if let Some(git_ref) = &record.snapshot_ref {
            crate::git::checkpoint::delete_worktree_archive(&repo, git_ref)?;
        }
        let metadata = archive_dir(home).join(format!("{}.json", archive_key(thread_id)));
        if let Err(err) = fs::remove_file(metadata) {
            if let (Some(git_ref), Some(commit)) = (&record.snapshot_ref, snapshot) {
                git(&repo, &["update-ref", git_ref, commit]).map_err(|rollback| format!("{err} / {rollback}"))?;
            }
            return Err(err.to_string());
        }
        Ok(())
    })();
    if let Err(error) = cleanup {
        rollback_include_copies(&dest, &copied);
        return Err(error);
    }
    Ok(RestoredWorktree { path: dest, detached_at_archived_head })
}

#[cfg(test)]
mod tests;
