//! worktree と scratch の作成。場所は `~/.hisyocode/worktrees/<repo>/<branch>` と
//! `~/.hisyocode/scratch/<id>`。settle では消さない。削除は手動だけ。

use std::fs;
use std::path::{Path, PathBuf};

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
