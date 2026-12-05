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
pub struct WorktreeSetupReport { pub copied_files: Vec<PathBuf>, pub ran_actions: Vec<crate::project_actions::ActionOutput> }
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
    let source_root = crate::project_actions::config_root(source).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    let dest_root = crate::project_actions::config_root(worktree_root).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    let main_root = crate::project_actions::config_root(main_repo).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    let mut copied_files = copy_worktree_includes(&main_root, &dest_root).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
    if source_root != main_root {
        let action_root = crate::project_actions::config_root(action_target).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?;
        copied_files.extend(copy_worktree_includes(&source_root, &action_root).map_err(|e| fail("copy", "worktree の準備に失敗しました: コピー対象".into(), e))?);
    }
    let source_actions = crate::project_actions::for_when(&crate::project_actions::load(&source_root), "worktree");
    let (actions, permitted, action_dir) = if !source_actions.is_empty() {
        (source_actions, crate::project_actions::permission(home, source) == Ok(Some(true)), action_target.clone())
    } else {
        let actions = crate::project_actions::for_when(&crate::project_actions::load(&main_root), "worktree");
        let action_dir = worktree_root.clone();
        (actions, crate::project_actions::permission(home, main_repo) == Ok(Some(true)), action_dir)
    };
    let mut ran_actions = Vec::new();
    if !actions.is_empty() && permitted {
        for action in actions {
            let result = crate::project_actions::run_action_full(&action_dir, &action);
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
) -> Result<(PathBuf, bool), WorkspaceError> {
    create_worktree_from_internal(repo, branch, hisyocode_base, start)
}

pub(crate) fn create_worktree_from(
    repo: &Path,
    branch: &str,
    hisyocode_base: &Path,
    start: Option<&str>,
) -> Result<PathBuf, WorkspaceError> {
    create_worktree_from_internal(repo, branch, hisyocode_base, start).map(|(path, _)| path)
}

fn create_worktree_from_internal(
    repo: &Path,
    branch: &str,
    hisyocode_base: &Path,
    start: Option<&str>,
) -> Result<(PathBuf, bool), WorkspaceError> {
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
        return Ok((dest, false));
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
    Ok((dest, true))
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
            let common_abs = crate::checkpoint::strip_verbatim(
                fs::canonicalize(&common_abs).unwrap_or(common_abs),
            );
            let repo_root = common_abs.parent().unwrap_or(&common_abs);
            let target = crate::checkpoint::strip_verbatim(path.clone());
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
    crate::checkpoint::strip_verbatim(fs::canonicalize(&abs).unwrap_or(abs))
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
    if let Ok(path) = fs::canonicalize(path) { return crate::checkpoint::strip_verbatim(path); }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => normalized_path(parent).join(name),
        _ => crate::checkpoint::strip_verbatim(path.to_path_buf()),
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

fn worktree_git_operation(path: &Path) -> Result<bool, String> {
    let git_path = |name: &str| git(path, &["rev-parse", "--path-format=absolute", "--git-path", name]).map(PathBuf::from).map_err(|err| err.to_string());
    for name in ["MERGE_HEAD", "REBASE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG", "rebase-merge", "rebase-apply", "sequencer"] {
        if git_path(name)?.exists() { return Ok(true); }
    }
    Ok(false)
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
    if worktree_git_operation(&worktree_path)? {
        return Err("Git の操作途中のため保管を中止しました".into());
    }
    crate::events::ensure_dir(&dir).map_err(str::to_owned)?;
    let snapshot = crate::checkpoint::save_worktree_archive(&worktree_path, &archive_key)?;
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
            || crate::checkpoint::worktree_tree(&record.worktree_path, current_head.as_deref(), true)? != snapshot.worktree_tree
            || crate::checkpoint::index_tree(&record.worktree_path)? != snapshot.index_tree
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
        crate::checkpoint::delete_worktree_archive(&main_repo, &snapshot.git_ref)?;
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

pub fn prune_worktrees(home: &Path, candidates: &[WorktreeCandidate], prefs: WorktreeCleanupPrefs, now_ms: u64) -> Vec<Result<ArchivedWorktree, String>> {
    let base = home.join(".hisyocode");
    select_worktrees_to_archive(candidates, prefs, now_ms, &base).into_iter().filter_map(|candidate| {
        let path = normalized_path(&candidate.worktree_path);
        let shared: std::collections::BTreeSet<_> = candidates.iter().filter(|other| {
                other.thread_id != candidate.thread_id
                    && managed_worktree_root(&base, &other.worktree_path, &other.location).as_ref() == Some(&path)
            }).map(|other| other.thread_id.clone()).collect();
        archive_worktree_for_threads_if(home, &candidate.thread_id, &path, &candidate.location, now_ms, shared.into_iter().collect(), || true).transpose()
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
                    if let Some(staged) = staged { crate::checkpoint::commit_tree_id(&dest, staged)? }
                    else { git(&dest, &["hash-object", "-t", "tree", "--stdin"]).map_err(|err| err.to_string())? }
                } else {
                    crate::checkpoint::commit_tree_id(&dest, staged.or(head).unwrap_or(snapshot))?
                };
                already_applied = crate::checkpoint::index_tree(&dest)? == index_tree
                    && crate::checkpoint::worktree_tree(&dest, head, true)? == crate::checkpoint::commit_tree_id(&dest, snapshot)?;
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
            let snapshot_tree = crate::checkpoint::commit_tree_id(&dest, snapshot)?;
            let checkout_tree = if let Some(head) = head {
                crate::checkpoint::commit_tree_id(&dest, head)?
            } else {
                crate::checkpoint::worktree_tree(&dest, None, true)?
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
            crate::checkpoint::delete_worktree_archive(&repo, git_ref)?;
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
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "hisyocode-wt-{name}-{n}-{nanos}-{}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn init_repo(path: &Path) {
        git(path, &["init", "-b", "main"]).unwrap();
        fs::write(path.join("a.txt"), "one").unwrap();
        git(path, &["add", "a.txt"]).unwrap();
        git(
            path,
            &[
                "-c",
                "user.name=hisyocode",
                "-c",
                "user.email=hisyocode@localhost",
                "commit",
                "-m",
                "init",
            ],
        )
        .unwrap();
    }

    fn archive_repo(home: &Path) -> PathBuf {
        let repo = home.join("repo");
        fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        repo
    }

    #[test]
    fn archives_and_restores_worktree_changes_without_ignored_files() {
        let tmp = Tmp::new("worktree-archive");
        let home = &tmp.0;
        let repo = archive_repo(home);
        fs::write(repo.join(".gitignore"), "local.env\nignored_dir/\n").unwrap();
        git(&repo, &["add", ".gitignore"]).unwrap();
        git(&repo, &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "-m", "ignore local files"]).unwrap();
        fs::write(repo.join(".worktreeinclude"), "local.env\n").unwrap();
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        let head = git(&path, &["rev-parse", "HEAD"]).unwrap();
        fs::write(path.join("a.txt"), "modified\n").unwrap();
        fs::write(path.join("new file.txt"), "untracked\n").unwrap();
        fs::write(path.join("local.env"), "worktree-only\n").unwrap();
        fs::create_dir(path.join("ignored_dir")).unwrap();
        fs::write(path.join("ignored_dir/build.bin"), "ignored\n").unwrap();
        let id = "codex/archive/a";
        let record = archive_worktree(home, id, &path, &Location::Native, 123).unwrap().unwrap();
        let reference = record.snapshot_ref.as_deref().unwrap();
        assert!(reference.starts_with("refs/hisyocode/worktree-archive/"));
        assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), record.snapshot_commit.as_deref().unwrap());
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(record.changed_files, ["a.txt", "new file.txt"]);
        assert_eq!(git(&repo, &["ls-tree", "-r", "--name-only", reference]).unwrap(), ".gitignore\na.txt\nnew file.txt");
        assert_eq!(load_archived_worktree(home, id), Some(record.clone()));
        assert_eq!(list_archived_worktrees(home), [record.clone()]);
        assert!(!path.exists());
        let diff_path = write_archived_worktree_diff(home, &record).unwrap();
        let diff = fs::read_to_string(&diff_path).unwrap();
        assert!(diff.contains("+modified") && diff.contains("+untracked"));
        assert!(!diff.contains("local.env") && !diff.contains("ignored_dir"));

        fs::write(repo.join("local.env"), "from main repo\n").unwrap();
        let restored = restore_archived_worktree(home, id).unwrap();
        assert_eq!(restored.path, normalized_path(&path));
        assert!(!restored.detached_at_archived_head);
        assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), "topic");
        assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(git(&path, &["diff", "--cached"]).unwrap(), "");
        assert!(git(&path, &["status", "--short"]).unwrap().contains("?? \"new file.txt\""));
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "modified\n");
        assert_eq!(fs::read_to_string(path.join("new file.txt")).unwrap(), "untracked\n");
        assert_eq!(fs::read_to_string(path.join("local.env")).unwrap(), "from main repo\n");
        assert!(!path.join("ignored_dir").exists());
        assert!(!diff_path.exists());
        assert!(load_archived_worktree(home, id).is_none());
        assert!(git(&repo, &["show-ref", "--verify", reference]).is_err());
    }

    #[test]
    fn worktree_archive_does_not_replace_existing_snapshot() {
        let tmp = Tmp::new("worktree-archive-existing");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("a.txt"), "first change").unwrap();
        let snapshot = crate::checkpoint::save_worktree_archive(&path, &archive_key("thread")).unwrap();
        fs::write(path.join("a.txt"), "second change").unwrap();
        assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err(), "すでに保管したスナップショットがあります");
        assert_eq!(git(&repo, &["rev-parse", &snapshot.git_ref]).unwrap(), snapshot.commit);
        assert_eq!(git(&repo, &["show", &format!("{}:a.txt", snapshot.commit)]).unwrap(), "first change");
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "second change");
        assert!(list_archived_worktrees(home).is_empty());
    }

    #[test]
    fn worktree_archive_remove_failure_keeps_restorable_snapshot() {
        let tmp = Tmp::new("worktree-archive-locked");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        let path_arg = path.to_str().unwrap();
        fs::write(path.join("missing.txt"), "recover me").unwrap();
        let error = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
            git(&repo, &["worktree", "lock", path_arg]).unwrap();
            true
        }).unwrap_err();
        assert!(error.contains("locked"), "{error}");
        let record = load_archived_worktree(home, "thread").unwrap();
        let reference = record.snapshot_ref.as_deref().unwrap();
        let snapshot = record.snapshot_commit.as_deref().unwrap();
        assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), snapshot);
        assert!(archive_worktree(home, "thread", &path, &Location::Native, 1).is_err());
        assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), snapshot);
        git(&repo, &["worktree", "unlock", path_arg]).unwrap();
        fs::remove_file(path.join("missing.txt")).unwrap();
        assert_eq!(restore_archived_worktree(home, "thread").unwrap().path, normalized_path(&path));
        assert_eq!(fs::read_to_string(path.join("missing.txt")).unwrap(), "recover me");
    }

    #[test]
    fn worktree_restore_uses_archived_head_when_branch_advances() {
        let tmp = Tmp::new("worktree-restore-advanced");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("a.txt"), "archived change\n").unwrap();
        let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
        git(&repo, &["switch", "topic"]).unwrap();
        fs::write(repo.join("later.txt"), "new commit\n").unwrap();
        git(&repo, &["add", "later.txt"]).unwrap();
        git(&repo, &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "-m", "advance branch"]).unwrap();
        let tip = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        git(&repo, &["switch", "main"]).unwrap();

        // 同じブランチ名でも先端が違う既存 worktree へは復元しない。
        git(&repo, &["worktree", "add", "--", path.to_str().unwrap(), "topic"]).unwrap();
        assert!(restore_archived_worktree(home, "thread").is_err());
        assert_eq!(git(&path, &["status", "--short"]).unwrap(), "");
        assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), tip);
        remove_managed(&home.join(".hisyocode"), &path).unwrap();

        let restored = restore_archived_worktree(home, "thread").unwrap();
        assert!(restored.detached_at_archived_head);
        assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), "");
        assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), record.head_commit.unwrap());
        assert_eq!(git(&path, &["status", "--short"]).unwrap(), "M a.txt");
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "archived change\n");
        assert_eq!(git(&repo, &["rev-parse", "refs/heads/topic"]).unwrap(), tip);
    }

    #[test]
    fn worktree_restore_retries_cleanup_after_snapshot_is_applied() {
        let tmp = Tmp::new("worktree-restore-retry");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("new.txt"), "archived change").unwrap();
        let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
        let reference = record.snapshot_ref.as_deref().unwrap();
        let diff = archived_worktree_diff_path(home, "thread");
        fs::create_dir(&diff).unwrap();
        assert!(restore_archived_worktree(home, "thread").is_err());
        assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "archived change");
        assert_eq!(load_archived_worktree(home, "thread"), Some(record.clone()));
        fs::remove_dir(&diff).unwrap();
        write_archived_worktree_diff(home, &record).unwrap();
        fs::write(path.join("new.txt"), "independent change").unwrap();
        assert_eq!(restore_archived_worktree(home, "thread").unwrap_err(), "復元先の worktree に変更があります");
        assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "independent change");
        fs::write(path.join("new.txt"), "archived change").unwrap();
        assert_eq!(restore_archived_worktree(home, "thread").unwrap().path, normalized_path(&path));
        assert!(load_archived_worktree(home, "thread").is_none());
        assert!(git(&repo, &["rev-parse", "--verify", reference]).is_err());
        assert!(!diff.exists());
    }

    #[test]
    fn worktree_archive_restores_changes_only_in_the_index() {
        let tmp = Tmp::new("archive-index");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        let head = git(&path, &["rev-parse", "HEAD"]).unwrap();
        fs::write(path.join("a.txt"), "only staged").unwrap();
        git(&path, &["add", "a.txt"]).unwrap();
        fs::write(path.join("a.txt"), "one").unwrap();
        let status = git(&path, &["status", "--porcelain"]).unwrap();
        let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
        let staged = record.staged_commit.as_deref().unwrap();
        let snapshot = record.snapshot_commit.as_deref().unwrap();
        assert_eq!(git(&repo, &["rev-parse", &format!("{snapshot}^")]).unwrap(), staged);
        assert!(record.had_changes);
        assert_eq!(record.changed_files, ["a.txt"]);
        let diff = fs::read_to_string(write_archived_worktree_diff(home, &record).unwrap()).unwrap();
        assert!(diff.contains("+only staged") && diff.contains("+one"));

        restore_archived_worktree(home, "thread").unwrap();
        assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), status);
        assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "only staged");
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "one");
        assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), "topic");
    }

    #[test]
    fn worktree_archive_restores_both_versions_of_force_added_ignored_file() {
        let tmp = Tmp::new("archive-force-added");
        let home = &tmp.0;
        let repo = archive_repo(home);
        fs::write(repo.join(".git/info/exclude"), "ignored.txt\n").unwrap();
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("ignored.txt"), "staged").unwrap();
        git(&path, &["add", "-f", "ignored.txt"]).unwrap();
        fs::write(path.join("ignored.txt"), "worktree").unwrap();
        archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
        restore_archived_worktree(home, "thread").unwrap();
        assert_eq!(git(&path, &["show", ":ignored.txt"]).unwrap(), "staged");
        assert_eq!(fs::read_to_string(path.join("ignored.txt")).unwrap(), "worktree");
    }

    #[test]
    fn worktree_archive_rolls_back_when_protection_changes_after_snapshot() {
        for edit_index in [false, true] {
            let tmp = Tmp::new("archive-edit");
            let home = &tmp.0;
            let repo = archive_repo(home);
            let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
            fs::write(path.join("a.txt"), "snapshot").unwrap();
            let result = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
                if edit_index {
                    git(&path, &["add", "a.txt"]).unwrap();
                } else {
                    fs::write(path.join("a.txt"), "new edit").unwrap();
                }
                false
            }).unwrap();
            assert!(result.is_none());
            if edit_index {
                assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "snapshot");
            } else {
                assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "new edit");
            }
            assert!(list_archived_worktrees(home).is_empty());
            assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
        }
    }

    #[test]
    fn worktree_archive_cancels_when_files_or_index_change_after_snapshot() {
        for edit_index in [false, true] {
            let tmp = Tmp::new("archive-change-during-check");
            let home = &tmp.0;
            let repo = archive_repo(home);
            let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
            fs::write(path.join("a.txt"), "snapshot").unwrap();
            let result = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
                if edit_index {
                    fs::write(path.join("a.txt"), "index edit").unwrap();
                    git(&path, &["add", "a.txt"]).unwrap();
                } else {
                    fs::write(path.join("a.txt"), "worktree edit").unwrap();
                }
                true
            }).unwrap_err();
            assert_eq!(result, "保管中に worktree の変更を検出したため、削除を中止しました");
            assert!(path.exists());
            if edit_index { assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "index edit"); }
            assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), if edit_index { "index edit" } else { "worktree edit" });
            assert!(load_archived_worktree(home, "thread").is_none());
            assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
        }
    }

    #[test]
    fn worktree_archive_refuses_repository_inside_ignored_directory() {
        let tmp = Tmp::new("archive-ignored-repo");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join(".gitignore"), "ignored_sub/\n").unwrap();
        let nested = path.join("ignored_sub");
        fs::create_dir(&nested).unwrap();
        git(&nested, &["init", "--bare"]).unwrap();
        assert!(git(&path, &["check-ignore", "ignored_sub"]).is_ok());
        let error = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err();
        assert_eq!(error, "入れ子の Git リポジトリがあるため保管を中止しました");
        assert!(nested.join("HEAD").is_file());
        assert!(nested.join("objects").is_dir());
        assert!(list_archived_worktrees(home).is_empty());
        assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
    }

    #[test]
    fn worktree_archive_refuses_during_merge_even_after_conflict_resolution() {
        let tmp = Tmp::new("archive-merge-operation");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        git(&path, &["checkout", "-b", "merge-source"]).unwrap();
        fs::write(path.join("a.txt"), "source").unwrap();
        git(&path, &["add", "a.txt"]).unwrap();
        git(&path, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "source"]).unwrap();
        git(&path, &["checkout", "topic"]).unwrap();
        fs::write(path.join("a.txt"), "target").unwrap();
        git(&path, &["add", "a.txt"]).unwrap();
        git(&path, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "target"]).unwrap();
        assert!(git(&path, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "merge", "--no-ff", "--no-commit", "merge-source"]).is_err());
        assert!(path.join(".git").is_file());
        let merge_head = PathBuf::from(git(&path, &["rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"]).unwrap());
        assert!(merge_head.exists());
        fs::write(path.join("a.txt"), "resolved").unwrap();
        git(&path, &["add", "a.txt"]).unwrap();

        assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err(), "Git の操作途中のため保管を中止しました");
        assert!(merge_head.exists());
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "resolved");
        assert!(list_archived_worktrees(home).is_empty());
    }

    #[test]
    fn worktree_archive_refuses_during_sequencer_operation() {
        let tmp = Tmp::new("archive-sequencer-operation");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        let sequencer = PathBuf::from(git(&path, &["rev-parse", "--path-format=absolute", "--git-path", "sequencer/todo"]).unwrap());
        fs::create_dir_all(sequencer.parent().unwrap()).unwrap();
        fs::write(&sequencer, "pick deadbeef commit\n").unwrap();
        assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err(), "Git の操作途中のため保管を中止しました");
        assert!(sequencer.is_file());
        assert!(list_archived_worktrees(home).is_empty());
        assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
    }

    #[test]
    fn worktree_restore_retains_archive_when_includes_fail_and_allows_retry() {
        let tmp = Tmp::new("restore-includes-retry");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("a.txt"), "staged change").unwrap();
        git(&path, &["add", "a.txt"]).unwrap();
        fs::write(path.join("a.txt"), "unstaged change").unwrap();
        let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
        let reference = record.snapshot_ref.as_deref().unwrap();
        let include = worktree_include_path(&repo);
        fs::create_dir(&include).unwrap();
        assert!(restore_archived_worktree(home, "thread").is_err());
        assert_eq!(load_archived_worktree(home, "thread"), Some(record.clone()));
        assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), record.snapshot_commit.as_deref().unwrap());
        assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "staged change");
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "unstaged change");

        fs::remove_dir(&include).unwrap();
        fs::write(&include, "example.env\n").unwrap();
        fs::write(repo.join("example.env"), "copy me").unwrap();
        restore_archived_worktree(home, "thread").unwrap();
        assert_eq!(fs::read_to_string(path.join("example.env")).unwrap(), "copy me");
        assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "staged change");
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "unstaged change");
        assert!(load_archived_worktree(home, "thread").is_none());
        assert!(git(&repo, &["rev-parse", "--verify", reference]).is_err());
    }

    #[test]
    fn worktree_restore_retries_includes_without_an_archived_head() {
        let tmp = Tmp::new("restore-unborn-retry");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        git(&path, &["update-ref", "-d", "HEAD"]).unwrap();
        git(&path, &["read-tree", "--empty"]).unwrap();
        fs::remove_file(path.join("a.txt")).unwrap();
        fs::write(path.join("new.txt"), "staged").unwrap();
        git(&path, &["add", "new.txt"]).unwrap();
        fs::write(path.join("new.txt"), "worktree").unwrap();
        let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
        assert!(record.head_commit.is_none());
        let include = worktree_include_path(&repo);
        fs::create_dir(&include).unwrap();
        assert!(restore_archived_worktree(home, "thread").is_err());
        assert_eq!(load_archived_worktree(home, "thread"), Some(record));
        fs::remove_dir(&include).unwrap();
        restore_archived_worktree(home, "thread").unwrap();
        assert_eq!(git(&path, &["show", ":new.txt"]).unwrap(), "staged");
        assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "worktree");
    }

    #[test]
    fn worktree_restore_retries_unborn_archive_after_fallback_branch_collision() {
        let tmp = Tmp::new("restore-unborn-fallback-retry");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        git(&path, &["update-ref", "-d", "HEAD"]).unwrap();
        git(&path, &["read-tree", "--empty"]).unwrap();
        fs::remove_file(path.join("a.txt")).unwrap();
        fs::write(path.join("new.txt"), "unborn contents").unwrap();
        git(&path, &["add", "new.txt"]).unwrap();
        archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();

        git(&repo, &["switch", "-c", "topic"]).unwrap();
        fs::write(repo.join("later.txt"), "collision commit").unwrap();
        git(&repo, &["add", "later.txt"]).unwrap();
        git(&repo, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "collision"]).unwrap();
        let include = worktree_include_path(&repo);
        fs::create_dir(&include).unwrap();
        assert!(restore_archived_worktree(home, "thread").is_err());
        assert!(path.exists());
        assert!(load_archived_worktree(home, "thread").is_some());
        fs::remove_dir(&include).unwrap();
        restore_archived_worktree(home, "thread").unwrap();
        assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), format!("hisyocode-restore-{}", archive_key("thread")));
        assert_eq!(git(&path, &["show", ":new.txt"]).unwrap(), "unborn contents");
    }

    #[test]
    fn worktree_restore_keeps_untracked_files_untracked_without_initial_commit() {
        let tmp = Tmp::new("restore-unborn-untracked");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        git(&path, &["update-ref", "-d", "HEAD"]).unwrap();
        git(&path, &["read-tree", "--empty"]).unwrap();
        fs::remove_file(path.join("a.txt")).unwrap();
        fs::write(path.join("new.txt"), "untracked").unwrap();
        let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
        assert!(record.head_commit.is_none());
        let include = worktree_include_path(&repo);
        fs::create_dir(&include).unwrap();
        assert!(restore_archived_worktree(home, "thread").is_err());
        assert_eq!(load_archived_worktree(home, "thread"), Some(record));
        assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), "?? new.txt");
        assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "untracked");
        assert_eq!(git(&path, &["symbolic-ref", "--short", "HEAD"]).unwrap(), "topic");
        fs::remove_dir(&include).unwrap();
        fs::write(&include, "").unwrap();
        restore_archived_worktree(home, "thread").unwrap();
        assert!(load_archived_worktree(home, "thread").is_none());
        assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), "?? new.txt");
    }

    #[cfg(unix)]
    #[test]
    fn worktree_includes_reject_destination_symlink_outside_worktree() {
        use std::os::unix::fs::symlink;

        let tmp = Tmp::new("include-destination");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let dest = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        let outside = home.join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, dest.join("config")).unwrap();
        fs::create_dir_all(repo.join("config/nested")).unwrap();
        fs::write(repo.join("config/nested/settings"), "private").unwrap();
        fs::write(worktree_include_path(&repo), "config/\n").unwrap();
        let error = copy_worktree_includes(&repo, &dest).unwrap_err();
        assert!(error.contains("worktree の外"));
        assert!(!outside.join("nested").exists());
    }

    #[test]
    fn worktree_archive_keeps_files_when_protection_changes_after_snapshot() {
        let tmp = Tmp::new("worktree-archive-protected");
        let home = &tmp.0;
        let repo = home.join("repo");
        fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("unfinished.txt"), "keep").unwrap();
        let records = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
            assert!(!git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
            false
        }).unwrap();
        assert!(records.is_none());
        assert_eq!(fs::read_to_string(path.join("unfinished.txt")).unwrap(), "keep");
        assert!(list_archived_worktrees(home).is_empty());
        assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
    }

    #[test]
    fn archive_leaves_unmanaged_and_nonlinked_repositories_alone() {
        let tmp = Tmp::new("worktree-unmanaged");
        let home = &tmp.0;
        for path in [home.join("external"), home.join(".hisyocode/worktrees/repo/standalone")] {
            fs::create_dir_all(&path).unwrap();
            init_repo(&path);
            assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap(), None);
            assert!(path.join("a.txt").is_file());
        }
        assert!(list_archived_worktrees(home).is_empty());
    }

    #[test]
    fn cleanup_ranks_old_worktrees_after_excluding_shared_protected_paths() {
        let tmp = Tmp::new("worktree-candidates");
        let base = tmp.0.join(".hisyocode");
        let day = 86_400_000;
        let make = |id: &str, path: &str, day_number, eligible, protected| WorktreeCandidate {
            thread_id: id.into(), worktree_path: base.join("worktrees/repo").join(path),
            location: Location::Native, last_activity_ms: day_number * day, eligible, protected,
        };
        let candidates = [
            make("running", "running", 1, true, true),
            make("shared-running", "running", 2, true, false),
            make("pin", "pin", 1, true, true),
            make("shared-pin", "pin", 2, true, false),
            make("selected", "selected", 1, true, true),
            make("active", "active", 1, false, false),
            make("shared-active", "active", 2, true, false),
            make("fresh", "fresh", 10, true, false),
            make("older-duplicate", "fresh", 1, true, false),
            make("over-count", "over-count", 9, true, false),
            make("over-age", "over-age", 3, true, false),
            make("unmanaged", "too/deep", 1, true, false),
        ];
        let ids = |max_kept, max_age_days| select_worktrees_to_archive(&candidates, WorktreeCleanupPrefs {
            archive_on_thread_archive: false, max_kept, max_age_days,
        }, 10 * day, &base).into_iter().map(|c| c.thread_id).collect::<Vec<_>>();
        assert_eq!(ids(0, 7), ["over-age"]);
        assert_eq!(ids(1, 0), ["over-count", "over-age"]);
        assert_eq!(ids(1, 7), ["over-count", "over-age"]);
        assert!(ids(0, 0).is_empty());
    }

    #[test]
    fn include_copy_matches_untracked_and_ignored_without_overwriting_or_following_symlinks() {
        let tmp = Tmp::new("include");
        let repo = tmp.0.join("repo");
        let dest = tmp.0.join("dest");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&dest).unwrap();
        init_repo(&repo);
        fs::write(repo.join(".gitignore"), ".env\n*.local\n").unwrap();
        git(&repo, &["add", ".gitignore"]).unwrap();
        git(&repo, &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "-m", "ignore"]).unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\nnested/certs/\n*.local\n!skip.local\ntracked.txt\n.git/config\noutside-link\n").unwrap();
        fs::create_dir_all(repo.join("nested/certs")).unwrap();
        fs::write(repo.join(".env"), "secret").unwrap();
        fs::write(dest.join(".env"), "keep-existing").unwrap();
        fs::write(repo.join("nested/certs/key.pem"), "cert").unwrap();
        fs::write(repo.join("keep.local"), "local").unwrap();
        fs::write(repo.join("skip.local"), "skip").unwrap();
        fs::write(repo.join("tracked.txt"), "source").unwrap();
        git(&repo, &["add", "tracked.txt"]).unwrap();
        git(&repo, &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "-m", "tracked"]).unwrap();
        fs::write(dest.join("tracked.txt"), "existing").unwrap();
        #[cfg(unix)] {
            use std::os::unix::fs::symlink;
            symlink("/etc/passwd", repo.join("outside-link")).unwrap();
        }
        let copied = copy_worktree_includes(&repo, &dest).unwrap();
        assert!(!copied.contains(&PathBuf::from(".env")));
        assert!(copied.contains(&PathBuf::from("nested/certs/key.pem")));
        assert!(copied.contains(&PathBuf::from("keep.local")));
        assert!(!copied.contains(&PathBuf::from("skip.local")));
        assert_eq!(fs::read_to_string(dest.join("tracked.txt")).unwrap(), "existing");
        assert_eq!(fs::read_to_string(dest.join(".env")).unwrap(), "keep-existing");
        assert!(!dest.join(".git/config").exists());
        #[cfg(unix)] assert!(!dest.join("outside-link").exists());
    }

    #[test]
    fn include_globs_respect_root_slashes_directories_and_single_star_boundaries() {
        assert!(!glob_match("config/*.json", "config/a/b.json"));
        assert!(glob_match("config/**/*.json", "config/a/b.json"));
        assert!(!glob_match("certs/", "certs"));
        assert!(glob_match("certs/", "certs/key.pem"));
        assert!(glob_match("/.env", ".env"));
        assert!(!glob_match("/.env", "sub/.env"));
    }

    #[test]
    fn include_editing_preserves_comments_and_rejects_escaping_patterns() {
        let tmp = Tmp::new("include-edit");
        fs::write(worktree_include_path(&tmp.0), "# keep\n.env\n").unwrap();
        add_worktree_include(&tmp.0, "*.local").unwrap();
        assert!(fs::read_to_string(worktree_include_path(&tmp.0)).unwrap().starts_with("# keep\n"));
        remove_worktree_include(&tmp.0, ".env").unwrap();
        assert_eq!(fs::read_to_string(worktree_include_path(&tmp.0)).unwrap(), "# keep\n*.local\n");
        for invalid in ["", "..", "../secret", "/secret"] { assert!(add_worktree_include(&tmp.0, invalid).is_err()); }
    }

    #[test]
    fn setup_skips_unapproved_actions_then_runs_approved_actions_in_order() {
        let tmp = Tmp::new("setup-actions");
        let repo = tmp.0.join("repo"); let dest = tmp.0.join("dest");
        fs::create_dir_all(&repo).unwrap(); fs::create_dir_all(&dest).unwrap(); init_repo(&repo);
        let first = crate::project_actions::add(&repo, "first", "sh", vec!["-c".into(), "echo first >> order".into()]).unwrap();
        crate::project_actions::set_when(&repo, &first.id, Some("worktree")).unwrap();
        let second = crate::project_actions::add(&repo, "second", "sh", vec!["-c".into(), "echo second >> order".into()]).unwrap();
        crate::project_actions::set_when(&repo, &second.id, Some("worktree")).unwrap();
        let source = crate::terminal::ProjectDirectory::new(&repo, crate::agent::location::Location::Native).unwrap();
        let worktree = crate::terminal::ProjectDirectory::new(&dest, crate::agent::location::Location::Native).unwrap();
        run_worktree_setup(&tmp.0, &source, &worktree).unwrap();
        assert!(!dest.join("order").exists());
        crate::project_actions::set_permission(&tmp.0, &source, true).unwrap();
        run_worktree_setup(&tmp.0, &source, &worktree).unwrap();
        assert_eq!(fs::read_to_string(dest.join("order")).unwrap(), "first\nsecond\n");
    }

    #[test]
    fn setup_failure_keeps_command_output_and_saved_log_and_stops_later_actions() {
        let tmp = Tmp::new("setup-failure");
        let repo = tmp.0.join("repo"); let dest = tmp.0.join("dest");
        fs::create_dir_all(&repo).unwrap(); fs::create_dir_all(&dest).unwrap(); init_repo(&repo);
        for (label, command) in [("fail", "echo out; echo err >&2; exit 7"), ("later", "touch later")] {
            let action = crate::project_actions::add(&repo, label, "sh", vec!["-c".into(), command.into()]).unwrap();
            crate::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
        }
        let source = crate::terminal::ProjectDirectory::new(&repo, crate::agent::location::Location::Native).unwrap();
        let worktree = crate::terminal::ProjectDirectory::new(&dest, crate::agent::location::Location::Native).unwrap();
        crate::project_actions::set_permission(&tmp.0, &source, true).unwrap();
        let failure = run_worktree_setup(&tmp.0, &source, &worktree).unwrap_err();
        assert_eq!(failure.exit_code, Some(7)); assert!(failure.stdout.contains("out")); assert!(failure.stderr.contains("err"));
        let log = failure.log_path.unwrap(); assert!(log.is_file()); assert_eq!(fs::read_to_string(log).unwrap(), failure.detail);
        assert!(!dest.join("later").exists());
    }

    #[test]
    fn setup_failure_log_preserves_root_cause_after_long_output() {
        let tmp = Tmp::new("setup-long-failure");
        let repo = tmp.0.join("repo"); let dest = tmp.0.join("dest");
        fs::create_dir_all(&repo).unwrap(); fs::create_dir_all(&dest).unwrap(); init_repo(&repo);
        let action = crate::project_actions::add(&repo, "fail", "sh", vec!["-c".into(), "head -c 6000 /dev/zero | tr '\\0' x; printf ROOT_CAUSE_MARKER; exit 9".into()]).unwrap();
        crate::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
        let source = crate::terminal::ProjectDirectory::new(&repo, crate::agent::location::Location::Native).unwrap();
        let worktree = crate::terminal::ProjectDirectory::new(&dest, crate::agent::location::Location::Native).unwrap();
        crate::project_actions::set_permission(&tmp.0, &source, true).unwrap();
        let failure = run_worktree_setup(&tmp.0, &source, &worktree).unwrap_err();
        let log = fs::read_to_string(failure.log_path.unwrap()).unwrap();
        assert!(log.contains("ROOT_CAUSE_MARKER"));
    }

    #[test]
    fn create_and_remove_worktree_and_scratch() {
        let repo_tmp = Tmp::new("repo");
        let repo = repo_tmp.0.join("example-repo");
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        let base = Tmp::new("base");
        let wt = create_worktree(&repo, "feat", &base.0).unwrap();
        assert_eq!(wt, base.0.join("worktrees").join("example-repo").join("feat"));
        let nested = create_worktree(&repo, "hisyocode/feat", &base.0).unwrap();
        assert_eq!(nested, base.0.join("worktrees").join("example-repo").join("hisyocode-feat"));
        assert!(nested.join("a.txt").exists());
        assert!(wt.join("a.txt").exists());
        fs::write(wt.join("a.txt"), "two").unwrap();
        // 元の worktree は変えない
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one");
        let scratch = create_scratch(&base.0, "s1").unwrap();
        assert!(scratch.starts_with(base.0.join("scratch")));
        remove_managed(&base.0, &wt).unwrap();
        assert!(!wt.exists());
        remove_managed(&base.0, &scratch).unwrap();
        assert!(!scratch.exists());
    }

    #[test]
    fn checked_creation_distinguishes_reused_worktree_and_preserves_files() {
        let repo_tmp = Tmp::new("checked-repo");
        let repo = repo_tmp.0.join("example-repo");
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        let base = Tmp::new("checked-base");
        let (path, created) = create_worktree_from_checked(&repo, "feature", &base.0, None).unwrap();
        assert!(created);
        fs::write(path.join("keep.txt"), "keep").unwrap();
        let (reused, created) = create_worktree_from_checked(&repo, "feature", &base.0, None).unwrap();
        assert_eq!(path, reused);
        assert!(!created);
        assert_eq!(fs::read_to_string(reused.join("keep.txt")).unwrap(), "keep");
    }

    #[test]
    fn identifies_scratch_paths_in_posix_and_windows_forms() {
        assert!(is_scratch_path_str("/home/user/.hisyocode/scratch/thread-1"));
        assert!(is_scratch_path_str("/home/user/.hisyocode/scratch/thread-1/"));
        assert!(is_scratch_path_str(r"C:\Users\user\.hisyocode\scratch\thread-1"));
        assert!(is_scratch_path_str(r"C:/Users/user/.hisyocode/scratch/thread-1/"));
        assert!(!is_scratch_path_str("/home/user/.hisyocode/worktrees/thread-1"));
        assert!(!is_scratch_path_str(".hisyocode/scratch"));
        assert!(!is_scratch_path_str("/home/user/.hisyocode/scratch/.."));
        assert!(!is_scratch_path_str("/home/user/.hisyocode/scratch/."));
        assert!(!is_scratch_path_str("/home/user/.hisyocode/scratch/"));
    }

    #[test]
    fn rejects_escaping_names_and_unmanaged_paths() {
        let base = Tmp::new("bad");
        assert!(worktree_path(&base.0, "..", "feat").is_err());
        assert!(scratch_path(&base.0, "a/b").is_err());
        assert!(worktree_path(&base.0, "example-repo", "../x").is_err());
        assert_eq!(
            worktree_path(&base.0, "example-repo", "hisyocode/feat").unwrap(),
            base.0.join("worktrees").join("example-repo").join("hisyocode-feat")
        );
        let outside = base.0.join("nope");
        fs::create_dir(&outside).unwrap();
        assert!(matches!(
            remove_managed(&base.0, &outside),
            Err(WorkspaceError::EscapesRoot)
        ));
    }

    #[test]
    fn rejects_leading_dash_branch_and_shallow_worktree_parent() {
        let base = Tmp::new("leading-dash");
        assert!(worktree_path(&base.0, "example-repo", "-evil").is_err());
        assert!(worktree_path(&base.0, "example-repo", "a/-b").is_err());
        let shallow = base.0.join("worktrees").join("example-repo");
        fs::create_dir_all(&shallow).unwrap();
        assert!(matches!(
            remove_managed(&base.0, &shallow),
            Err(WorkspaceError::EscapesRoot)
        ));
    }
}
