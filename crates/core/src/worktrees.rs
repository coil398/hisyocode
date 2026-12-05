//! worktree と scratch の作成。場所は `~/.hisyocode/worktrees/<repo>/<branch>` と
//! `~/.hisyocode/scratch/<id>`。settle では消さない。削除は手動だけ。

use std::fs;
use std::path::{Path, PathBuf};
use std::path::Component;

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
    let include = worktree_include_path(repo); if !include.exists() { return Ok(Vec::new()); }
    let patterns = load_worktree_include(repo);
    let mut candidates = std::collections::BTreeSet::new();
    let repo_arg = repo.to_string_lossy().into_owned();
    let output = crate::sys::cmd("git").args(["-C", repo_arg.as_str(), "ls-files", "--others", "-z"]).output().map_err(|e| e.to_string())?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).into_owned()); }
    candidates.extend(output.stdout.split(|b| *b == 0).filter(|v| !v.is_empty()).map(|v| String::from_utf8_lossy(v).into_owned()));
    let root = fs::canonicalize(repo).map_err(|e| e.to_string())?; let mut copied = Vec::new();
    for raw in candidates {
        let included = patterns.iter().fold(false, |included, pattern| {
            let (negated, pattern) = pattern.strip_prefix('!').map_or((false, pattern.as_str()), |p| (true, p));
            let matched = glob_match(pattern, &raw);
            if matched { !negated } else { included }
        });
        if !included { continue; }
        let rel = PathBuf::from(&raw);
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) || rel.components().next().is_some_and(|c| c.as_os_str() == ".git") { continue; }
        let src = repo.join(&rel); let canonical = match fs::canonicalize(&src) { Ok(p) if p.starts_with(&root) => p, _ => continue };
        if !canonical.is_file() { continue; }
        let target = dest.join(&rel); if target.exists() { continue; }
        if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        fs::copy(canonical, &target).map_err(|e| e.to_string())?; copied.push(rel);
    }
    Ok(copied)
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

/// 管理下のパスだけ消す。worktree は `git worktree remove`。自動では呼ばない。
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
    let output = crate::sys::cmd("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|err| WorkspaceError::Git(err.to_string()))?;
    if !output.status.success() {
        return Err(WorkspaceError::Git(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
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
