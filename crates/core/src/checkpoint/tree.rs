use super::*;

pub(super) fn save_at(repo: &Path, git_ref: String, message: String) -> Result<CheckpointRef, String> {
    let parent = head_commit(repo);
    let tree = worktree_tree(repo, parent.as_deref(), false)?;
    let commit = commit_tree(repo, &tree, parent.as_deref(), &message)?;
    git(repo, &["update-ref", &git_ref, &commit])?;
    Ok(CheckpointRef { git_ref, commit })
}

pub(super) fn commit_tree(repo: &Path, tree: &str, parent: Option<&str>, message: &str) -> Result<String, String> {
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
pub(super) fn turn_worktree_tree(repo: &Path, head: Option<&str>) -> Result<String, String> {
    turn_worktree_tree_with(repo, head, None)
}

pub(super) fn turn_worktree_tree_with(repo: &Path, head: Option<&str>, git_dir: Option<&Path>) -> Result<String, String> {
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
    pub(super) fn create(destination: &Path) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut name = destination.as_os_str().to_owned();
        name.push(format!(".tmp-{}-{n}", std::process::id()));
        Ok(Self { path: strip_verbatim(PathBuf::from(name)), destination: destination.to_path_buf() })
    }

    pub(super) fn commit(&mut self) -> Result<(), String> {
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

/// `/`、空白、`..` と、ref に置けない文字を `_` にする。
pub(super) fn sanitize_segment(raw: &str) -> String {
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

pub(super) fn head_commit(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .filter(|sha| !sha.is_empty())
}

pub(super) struct TempIndex {
    pub(super) path: PathBuf,
}

impl TempIndex {
    pub(super) fn create(repo: &Path) -> Result<Self, String> {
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

pub(super) fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_at(repo, args, None)
}

pub(super) fn git_index(repo: &Path, index: &Path, args: &[&str]) -> Result<String, String> {
    git_at(repo, args, Some(index))
}

fn git_at(repo: &Path, args: &[&str], index: Option<&Path>) -> Result<String, String> {
    let output = git_output(args, git_command(repo, args, index)?.output())?;
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

pub(super) fn git_command(repo: &Path, args: &[&str], index: Option<&Path>) -> Result<std::process::Command, String> {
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

pub(super) fn git_output(args: &[&str], output: std::io::Result<std::process::Output>) -> Result<Vec<u8>, String> {
    let output = output.map_err(|err| format!("git: {err}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let name = args.first().copied().unwrap_or("git");
        return Err(format!("git {name}: {}", err.trim()));
    }
    Ok(output.stdout)
}
