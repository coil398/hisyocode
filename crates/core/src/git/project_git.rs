//! Git commands and working-tree patches for the active project.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::agent::location::{self, CommandSpec, HostOs, LaunchSpec, Location};
use crate::git::checkpoint::{parse_porcelain_z, WorkingChange};
use crate::project::project_files::{filesystem_root, git_path, parse_porcelain, GitStatus};
use crate::terminal::ProjectDirectory;

mod patch;
mod refresh;

use patch::{parse_diff, parse_patch};
pub use patch::{
    DiffScope, DiffSearchHit, FileDiff, Hunk, Line, ignore_whitespace, search_diff_files,
    split_rows,
};
use refresh::{
    PATCH_OPTIONS, batch_command, batch_output, frame_output, parse_refresh, parse_untracked,
    read_frame, read_line, read_patch, read_patch_data, run_batch, wsl_refresh,
};
pub use refresh::{
    PatchRequest, PatchUpdate, Refresh, UntrackedPatch, WorkingDiff, refresh, untracked_patch,
};
pub(crate) use refresh::{load_untracked_diffs, wsl_flow_info};

pub(crate) fn launch(project: &ProjectDirectory, program: &str, args: &[&str], host: HostOs) -> Result<LaunchSpec, String> {
    launch_with_env(project, program, args, host, Vec::new())
}

fn launch_with_env(project: &ProjectDirectory, program: &str, args: &[&str], host: HostOs, env: Vec<(String, String)>) -> Result<LaunchSpec, String> {
    let mut spec = CommandSpec {
        program: program.into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: Some(project.cwd.to_string_lossy().into_owned()),
        env: vec![
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("LC_ALL".into(), "C".into()),
            ("GH_PROMPT_DISABLED".into(), "1".into()),
        ],
    };
    spec.env.extend(env);
    let target = if host == HostOs::Windows { &project.location } else { &Location::Native };
    let mut launch = location::build_launch(target, &spec, host).map_err(|err| err.to_string())?;
    if matches!(target, Location::Native) {
        launch.cwd = Some(project.cwd.clone());
    }
    Ok(launch)
}

fn output(project: &ProjectDirectory, args: &[&str]) -> Result<Output, String> {
    let args: Vec<_> = ["--no-optional-locks"].into_iter().chain(args.iter().copied()).collect();
    project_output(project, "git", &args)
}

pub(crate) fn project_output(project: &ProjectDirectory, program: &str, args: &[&str]) -> Result<Output, String> {
    project_command(project, program, args)?.output().map_err(|err| err.to_string())
}

pub(crate) fn project_command(project: &ProjectDirectory, program: &str, args: &[&str]) -> Result<Command, String> {
    project_command_with_env(project, program, args, Vec::new())
}

fn project_command_with_env(project: &ProjectDirectory, program: &str, args: &[&str], env: Vec<(String, String)>) -> Result<Command, String> {
    // Also checks that the requested distro is local when running inside WSL.
    filesystem_root(project)?;
    let launch = if env.is_empty() {
        launch(project, program, args, HostOs::current())?
    } else {
        launch_with_env(project, program, args, HostOs::current(), env)?
    };
    let mut command = crate::sys::cmd(&launch.program);
    location::apply_to_command(&launch, &mut command);
    #[cfg(test)]
    tests::COMMANDS.with(|count| count.set(count.get() + 1));
    Ok(command)
}

fn stdout(output: Output, change_is_success: bool) -> Result<Vec<u8>, String> {
    if output.status.success() || (change_is_success && output.status.code() == Some(1)
        && (output.stderr.is_empty() || !output.stdout.is_empty())) {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(if stderr.is_empty() { format!("git: {}", output.status) } else { stderr })
}

pub(crate) fn git(project: &ProjectDirectory, args: &[&str]) -> Result<Vec<u8>, String> {
    stdout(output(project, args)?, false)
}

/// Return None if Git's stdout exceeds the byte budget.
pub(crate) fn git_limited(
    project: &ProjectDirectory, args: &[&str], remaining: usize, index: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let args: Vec<_> = ["--no-optional-locks"].into_iter().chain(args.iter().copied()).collect();
    let env = index.into_iter().map(|index| ("GIT_INDEX_FILE".into(), index.into())).collect();
    let mut child = project_command_with_env(project, "git", &args, env)?
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|error| error.to_string())?;
    let mut stderr = child.stderr.take().unwrap();
    std::thread::scope(|scope| {
        let diagnostics = scope.spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).map(|_| bytes)
        });
        let mut bytes = Vec::new();
        let mut stdout_pipe = child.stdout.take().unwrap().take(remaining as u64 + 1);
        let read = stdout_pipe.read_to_end(&mut bytes);
        drop(stdout_pipe);
        if read.is_err() || bytes.len() > remaining {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        let stderr = diagnostics.join().unwrap().map_err(|error| error.to_string())?;
        read.map_err(|error| error.to_string())?;
        if bytes.len() > remaining {
            return Ok(None);
        }
        stdout(Output { status, stdout: bytes, stderr }, false).map(Some)
    })
}

pub(crate) fn git_with_index(project: &ProjectDirectory, index: &str, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    let command = project_command_with_env(project, "git", args, vec![("GIT_INDEX_FILE".into(), index.into())])?;
    stdout(command_input_output(command, input)?, false)
}

pub(crate) fn git_with_stdin(project: &ProjectDirectory, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    stdout(git_input_output(project, args, input)?, false)
}

pub(crate) fn git_input_output(project: &ProjectDirectory, args: &[&str], input: &[u8]) -> Result<Output, String> {
    command_input_output(project_command(project, "git", args)?, input)
}

fn command_input_output(mut command: Command, input: &[u8]) -> Result<Output, String> {
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|err| err.to_string())?;
    let mut stdin = child.stdin.take().unwrap();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output().map_err(|err| err.to_string())?;
        let write = writer.join().unwrap();
        if output.status.success() {
            write.map_err(|err| err.to_string())?;
        }
        Ok(output)
    })
}

pub fn head_file(project: &ProjectDirectory, path: &Path) -> Result<String, String> {
    let object = format!("HEAD:./{}", crate::project::project_files::relative_label(path));
    match read_blob(project, &object)? {
        Some(text) => Ok(text),
        None => {
            let prefix = git(project, &["rev-parse", "--show-prefix"])?;
            let mut destination = git_path(prefix.strip_suffix(b"\n").unwrap_or(&prefix));
            for part in path.components() {
                match part {
                    std::path::Component::Normal(name) => destination.push(name),
                    std::path::Component::ParentDir if destination.pop() => {}
                    _ => return Err("変更前のファイルを開けませんでした".into()),
                }
            }
            let renames = git(project, &["diff", "--name-status", "-z", "--find-renames", "--diff-filter=R", "HEAD", "--"])?;
            let entries: Vec<_> = renames.split(|byte| *byte == 0).collect();
            let previous = entries.chunks_exact(3).find_map(|entry| {
                (entry[0].starts_with(b"R") && git_path(entry[2]) == destination).then(|| git_path(entry[1]))
            }).ok_or("変更前のファイルを開けませんでした")?;
            let object = format!("HEAD:{}", crate::project::project_files::relative_label(&previous));
            read_blob(project, &object)?.ok_or_else(|| "変更前のファイルを開けませんでした".into())
        }
    }
}

fn read_blob(project: &ProjectDirectory, object: &str) -> Result<Option<String>, String> {
    let mut child = project_command(project, "git", &["cat-file", "blob", object])?
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    let read = child.stdout.take().expect("piped Git stdout").take(crate::text::file_view::MAX_BYTES + 1)
        .read_to_end(&mut bytes);
    let status = child.wait().map_err(|error| error.to_string())?;
    read.map_err(|error| error.to_string())?;
    if bytes.len() as u64 > crate::text::file_view::MAX_BYTES {
        bytes.truncate(crate::text::file_view::MAX_BYTES as usize);
    } else if !status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

#[derive(Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Branches {
    pub current: Option<String>,
    pub local: Vec<String>,
    pub changed: usize,
    pub has_head: bool,
    pub root: PathBuf,
}

pub fn branches(project: &ProjectDirectory) -> Result<Option<Branches>, String> {
    if uses_wsl_process(project) {
        return Ok(wsl_refresh(project, false, &[])?.map(|refresh| refresh.branches));
    }
    Ok(native_branches(project)?.map(|(branches, _, _, _)| branches))
}

pub fn branch_upstream(project: &ProjectDirectory, branch: &str) -> Result<Option<String>, String> {
    let upstream = git_text(project, &["for-each-ref", "--format=%(upstream)", "--", &format!("refs/heads/{branch}")])?;
    if upstream.is_empty() {
        return Ok(None);
    }
    let status = output(project, &["show-ref", "--verify", "--quiet", &upstream])?;
    if status.status.code() == Some(1) && status.stderr.is_empty() {
        return Ok(None);
    }
    stdout(status, false).map(|_| Some(upstream))
}

pub(crate) fn uses_wsl_process(project: &ProjectDirectory) -> bool {
    HostOs::current() == HostOs::Windows && matches!(project.location, Location::Wsl { .. })
}

type Status = HashMap<PathBuf, GitStatus>;

fn native_branches(project: &ProjectDirectory) -> Result<Option<(Branches, Status, PathBuf, Vec<WorkingChange>)>, String> {
    let info = output(project, &["rev-parse", "--show-toplevel", "--absolute-git-dir", "--verify", "--quiet", "HEAD"])?;
    let has_head = info.status.success();
    let info = match stdout(info, true) {
        Ok(info) => info,
        Err(error) if error.contains("not a git repository") => return Ok(None),
        Err(error) => return Err(error),
    };
    let lines: Vec<_> = info.strip_suffix(b"\n").unwrap_or(&info).split(|byte| *byte == b'\n').collect();
    let (root, git_dir) = if lines.len() == 2 + usize::from(has_head) {
        (git_path(lines[0]), git_path(lines[1]))
    } else {
        // rev-parse separates paths with LF, which can itself occur in a path.
        let root = git(project, &["rev-parse", "--show-toplevel"])?;
        let git_dir = git(project, &["rev-parse", "--absolute-git-dir"])?;
        (git_path(root.strip_suffix(b"\n").unwrap_or(&root)), git_path(git_dir.strip_suffix(b"\n").unwrap_or(&git_dir)))
    };
    let repo = ProjectDirectory::new(&root, project.location.clone())?;
    let current = git(&repo, &["branch", "--show-current"])?;
    let local = git(&repo, &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads/"])?;
    let output = git(&repo, &["status", "--porcelain", "-z", "-uall", "--ignore-submodules=none"])?;
    let status = parse_porcelain(&output, b"");
    Ok(Some((branch_info(root, &current, &local, status.len(), has_head), status, git_dir, parse_porcelain_z(&output))))
}

fn branch_info(root: PathBuf, current: &[u8], local: &[u8], changed: usize, has_head: bool) -> Branches {
    let current = String::from_utf8_lossy(current).trim().to_owned();
    let local = String::from_utf8_lossy(local).lines().map(str::to_owned).collect();
    Branches { current: (!current.is_empty()).then_some(current), local, changed, has_head, root }
}

const AUTO_STASH: &str = "hisyocode-auto:";

fn auto_stash_ref(project: &ProjectDirectory, branch: &str) -> Result<Option<String>, String> {
    let list = git(project, &["stash", "list", "--format=%gd%x1f%gs"])?;
    let suffix = format!(": {AUTO_STASH}{branch}");
    Ok(String::from_utf8_lossy(&list).lines().find_map(|line| {
        let (name, message) = line.split_once('\u{1f}')?;
        message.ends_with(&suffix).then(|| name.to_owned())
    }))
}

/// ぶつかる変更があるときは退避して切り替え、戻ったブランチの退避分を元に戻す。
fn switch_with_stash(project: &ProjectDirectory, name: &str) -> Result<(), String> {
    let plain = git(project, &["switch", "--no-guess", "--", name]);
    let Err(error) = plain else { return restore_auto_stash(project, name) };
    let dirty = !git(project, &["status", "--porcelain", "-uall"])?.is_empty();
    if !dirty {
        return Err(error);
    }
    let current = String::from_utf8_lossy(&git(project, &["branch", "--show-current"])?).trim().to_owned();
    let current = if current.is_empty() { "(detached)" } else { &current };
    let message = format!("{AUTO_STASH}{current}");
    git(project, &["stash", "push", "-u", "-m", &message]).map_err(|_| error.clone())?;
    if let Err(error) = git(project, &["switch", "--no-guess", "--", name]) {
        let _ = git(project, &["stash", "pop", "--index"]);
        return Err(error);
    }
    restore_auto_stash(project, name)
}

fn restore_auto_stash(project: &ProjectDirectory, name: &str) -> Result<(), String> {
    let Some(stash) = auto_stash_ref(project, name)? else { return Ok(()) };
    git(project, &["stash", "pop", &stash]).map(drop).map_err(|_| "退避した変更を戻せませんでした".to_owned())
}

pub fn switch(project: &ProjectDirectory, name: &str, create: bool) -> Result<(), String> {
    let started = std::time::Instant::now();
    let result = if create {
        git(project, &["switch", "-c", name]).map(drop)
    } else {
        switch_with_stash(project, name)
    };
    crate::dlog::kv("project_git.switch", &[
        ("branch", name), ("create", &create.to_string()),
        ("ok", &result.is_ok().to_string()), ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    result
}

/// 上流が設定済み、または origin に同名がある。付け直すと push 先や PR から切れる。
pub fn is_published(project: &ProjectDirectory, branch: &str) -> bool {
    git(project, &["rev-parse", "--abbrev-ref", &format!("{branch}@{{u}}")]).is_ok()
        || git(project, &["show-ref", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")]).is_ok()
}

/// 最初の依頼から付けた仮のブランチ名を付け直す。同名があれば連番を付ける。
pub fn rename_branch(project: &ProjectDirectory, from: &str, to: &str) -> Result<String, String> {
    let exists = |name: &str| git(project, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).is_ok();
    let mut name = to.to_owned();
    let mut n = 1;
    while exists(&name) {
        name = format!("{to}-{n}");
        n += 1;
    }
    git(project, &["branch", "-m", "--", from, &name])?;
    Ok(name)
}

/// 変更をすべてステージしてコミットする。
pub fn commit_all(project: &ProjectDirectory, message: &str) -> Result<(), String> {
    git(project, &["add", "-A"])?;
    git(project, &["commit", "-m", message]).map(drop)
}

/// 上流があればそのまま、なければ origin に現在のブランチを作って push する。
pub fn push(project: &ProjectDirectory) -> Result<(), String> {
    let upstream = output(project, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])?;
    if upstream.status.success() {
        git(project, &["push"]).map(drop)
    } else {
        git(project, &["push", "-u", "origin", "HEAD"]).map(drop)
    }
}

const SCOPED_PATCH_OPTIONS: &[&str] = &[
    "diff", "--raw", "-z", "--patch", "--no-color", "--no-ext-diff", "--no-textconv", "--no-renames",
];
const EDITABLE_PATCH_OPTIONS: &[&str] = &[
    "--unified=3", "--output-indicator-new=+", "--output-indicator-old=-", "--output-indicator-context= ",
];
const PATCH_CONTEXT_CONFIG: [&str; 2] = ["-c", "diff.suppressBlankEmpty=false"];
const UNSTAGED_UNTRACKED_LIMIT: usize = 50;

fn git_text(project: &ProjectDirectory, args: &[&str]) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&git(project, args)?).trim().to_owned())
}

pub(crate) fn resolve_commit(project: &ProjectDirectory, revision: &str) -> Result<String, String> {
    if revision.starts_with('-') {
        return Err("リビジョン名の先頭に - は使えません".into());
    }
    git_text(project, &["rev-parse", "--verify", &format!("{revision}^{{commit}}")])
}

fn empty_tree(project: &ProjectDirectory) -> Result<String, String> {
    git_text(project, &["hash-object", "-t", "tree", "--stdin"])
}

pub(crate) fn repo_directory(project: &ProjectDirectory) -> Result<ProjectDirectory, String> {
    let root = git(project, &["rev-parse", "--show-toplevel"])?;
    ProjectDirectory::new(&git_path(root.strip_suffix(b"\n").unwrap_or(&root)), project.location.clone())
}

fn check_file_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() || !path.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
        return Err("Git リポジトリ内のファイルを指定してください".into());
    }
    Ok(())
}

fn file_argument(path: &Path) -> Result<&str, String> {
    check_file_path(path)?;
    path.to_str().ok_or_else(|| "ファイル名を読み込めませんでした".into())
}

pub fn stage_file(project: &ProjectDirectory, path: &Path) -> Result<(), String> {
    git(&repo_directory(project)?, &["--literal-pathspecs", "add", "--", file_argument(path)?]).map(drop)
}

pub fn unstage_file(project: &ProjectDirectory, path: &Path) -> Result<(), String> {
    let repo = repo_directory(project)?;
    let path = file_argument(path)?;
    if staging_base(&repo)?.is_some() {
        git(&repo, &["--literal-pathspecs", "reset", "HEAD", "--", path])
    } else {
        git(&repo, &["--literal-pathspecs", "rm", "--cached", "-f", "--", path])
    }.map(drop)
}

pub fn discard_file(project: &ProjectDirectory, path: &Path, untracked: bool) -> Result<(), String> {
    let repo = repo_directory(project)?;
    let arg = file_argument(path)?;
    if untracked {
        let paths = git(&repo, &["--literal-pathspecs", "ls-files", "--others", "--exclude-standard", "-z", "--", arg])?;
        if !paths.split(|&byte| byte == 0).any(|entry| git_path(entry) == path) {
            return Err("未追跡のファイルが見つかりませんでした".into());
        }
        git(&repo, &["--literal-pathspecs", "clean", "-f", "--", arg]).map(drop)
    } else {
        let status = output(&repo, &["--literal-pathspecs", "diff", "--quiet", "--ignore-submodules=none", "--", arg])?;
        if status.status.success() {
            return Err("未ステージの変更がありません".into());
        }
        stdout(status, true)?;
        git(&repo, &["--literal-pathspecs", "checkout", "--", arg]).map(drop)
    }
}

pub fn can_apply_hunk(file: &FileDiff, hunk_index: usize) -> bool {
    if file.untracked || file.summary.iter().any(|line| line.starts_with("rename ") || line.starts_with("Binary files ")) {
        return false;
    }
    let new = file.summary.iter().any(|line| line.starts_with("new file mode "));
    let deleted = file.summary.iter().any(|line| line.starts_with("deleted file mode "));
    !(new && deleted) && file.hunks.get(hunk_index).is_some_and(|hunk| {
        hunk.lines.iter().any(|line| matches!(line.mark, '+' | '-'))
            && hunk.lines.iter().all(|line| !line.text.contains('\u{fffd}'))
    })
}

pub fn build_hunk_patch(file: &FileDiff, hunk_index: usize) -> Result<String, String> {
    use std::fmt::Write as _;

    check_file_path(&file.path)?;
    if !can_apply_hunk(file, hunk_index) {
        return Err("このハンクはファイル単位で操作してください".into());
    }
    // Git's C-style paths use octal escapes for non-ASCII and control bytes.
    let quoted_path = |prefix| {
        let mut quoted = format!("\"{prefix}/");
        for &byte in file.path.as_os_str().as_encoded_bytes() {
            match byte {
                b'\\' | b'"' => { quoted.push('\\'); quoted.push(byte as char); }
                b' '..=b'~' => quoted.push(byte as char),
                _ => write!(quoted, "\\{byte:03o}").unwrap(),
            }
        }
        quoted.push('"');
        quoted
    };
    let old = quoted_path('a');
    let new = quoted_path('b');
    let added_mode = file.summary.iter().find(|line| line.starts_with("new file mode "));
    let deleted_mode = file.summary.iter().find(|line| line.starts_with("deleted file mode "));
    let mut patch = format!("diff --git {old} {new}\n");
    if let Some(mode) = added_mode.or(deleted_mode) {
        writeln!(patch, "{mode}").unwrap();
    }
    writeln!(patch, "--- {}\n+++ {}", if added_mode.is_some() { "/dev/null" } else { &old },
        if file.deleted || deleted_mode.is_some() { "/dev/null" } else { &new }).unwrap();
    let hunk = &file.hunks[hunk_index];
    writeln!(patch, "{}", hunk.header).unwrap();
    for line in &hunk.lines {
        writeln!(patch, "{}{}", line.mark, line.text).unwrap();
    }
    Ok(patch)
}

fn apply_hunk(project: &ProjectDirectory, file: &FileDiff, index: usize, options: &[&str]) -> Result<(), String> {
    let patch = build_hunk_patch(file, index)?;
    let repo = repo_directory(project)?;
    let mut args = vec!["apply", "--recount", "--whitespace=nowarn"];
    args.extend_from_slice(options);
    args.push("-");
    git_with_stdin(&repo, &args, patch.as_bytes()).map(drop)
}

pub fn stage_hunk(project: &ProjectDirectory, file: &FileDiff, index: usize) -> Result<(), String> {
    apply_hunk(project, file, index, &["--cached"])
}

pub fn unstage_hunk(project: &ProjectDirectory, file: &FileDiff, index: usize) -> Result<(), String> {
    apply_hunk(project, file, index, &["--cached", "--reverse"])
}

pub fn discard_hunk(project: &ProjectDirectory, file: &FileDiff, index: usize) -> Result<(), String> {
    apply_hunk(project, file, index, &["--reverse"])
}

pub struct StagedCommitContext {
    pub stat: String,
    pub diff: String,
}

fn staged_paths(project: &ProjectDirectory) -> Result<Vec<PathBuf>, String> {
    let paths = git(project, &["diff", "--cached", "--name-only", "--no-relative", "-z", "--"])?;
    Ok(paths.split(|&byte| byte == 0).filter(|path| !path.is_empty()).map(git_path).collect())
}

pub fn staged_file_count(project: &ProjectDirectory) -> Result<usize, String> {
    Ok(staged_paths(project)?.len())
}

pub fn staged_commit_context(project: &ProjectDirectory) -> Result<StagedCommitContext, String> {
    let repo = repo_directory(project)?;
    if staged_file_count(&repo)? == 0 {
        return Err("ステージした変更がありません".into());
    }
    let stat = git_text(&repo, &["diff", "--cached", "--stat", "--no-color", "--"])?;
    let raw = git(&repo, &["diff", "--cached", "--patch", "--no-color", "--no-ext-diff", "--no-textconv", "--"])?;
    let mut diff = String::from_utf8_lossy(&raw).into_owned();
    diff.truncate(diff.floor_char_boundary(16 * 1024));
    Ok(StagedCommitContext { stat, diff })
}

pub fn commit_staged(project: &ProjectDirectory, message: &str) -> Result<String, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("コミットメッセージを入力してください".into());
    }
    let repo = repo_directory(project)?;
    if staged_file_count(&repo)? == 0 {
        return Err("ステージした変更がありません".into());
    }
    git_with_stdin(&repo, &["commit", "-F", "-"], message.as_bytes())
        .map_err(|err| format!("コミットできませんでした: {err}"))?;
    Ok("コミットしました".into())
}

pub const COMMITTED_PUSH_FAILED: &str = "コミットしましたが、push できませんでした";

pub fn commit_and_push(project: &ProjectDirectory, message: &str) -> Result<String, String> {
    commit_staged(project, message)?;
    crate::git::git_flow::push_current(project).map_err(|err| format!("{COMMITTED_PUSH_FAILED}: {err}"))?;
    Ok("コミットして push しました".into())
}

pub fn working_diff_summary(project: &ProjectDirectory) -> Result<String, String> {
    let status = git(project, &["status", "--porcelain", "-uall"])?;
    Ok(crate::git::turn_diff::format_working(&crate::git::checkpoint::parse_porcelain(&String::from_utf8_lossy(&status))))
}

pub fn branch_diff_counts(project: &ProjectDirectory, base: &str) -> Result<(u64, u64), String> {
    let base = resolve_commit(project, base)?;
    let range = format!("{base}...HEAD");
    let counts = git_text(project, &["rev-list", "--left-right", "--count", &range, "--"])?;
    crate::git::checkpoint::parse_ahead_behind(&counts)
        .ok_or_else(|| "ブランチの先行と遅れを読み込めませんでした".into())
}

fn staging_base(project: &ProjectDirectory) -> Result<Option<String>, String> {
    match resolve_commit(project, "HEAD") {
        Ok(head) => Ok(Some(head)),
        Err(error) => {
            let Ok(reference) = git_text(project, &["symbolic-ref", "--quiet", "HEAD"]) else { return Err(error); };
            let status = output(project, &["show-ref", "--verify", "--quiet", &reference])?;
            if reference.starts_with("refs/heads/") && status.status.code() == Some(1) && status.stderr.is_empty() {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

pub struct ReviewFile {
    pub path: PathBuf,
    pub added: Option<usize>,
    pub removed: Option<usize>,
    pub untracked: bool,
    renamed_from: Option<PathBuf>,
}

fn review_comparison<'a>(
    project: &ProjectDirectory, scope: &DiffScope, base: &'a mut String,
) -> Result<Vec<&'a str>, String> {
    match scope {
        DiffScope::Working | DiffScope::Staged => {
            *base = match staging_base(project)? {
                Some(head) => head,
                None => empty_tree(project)?,
            };
            if matches!(scope, DiffScope::Staged) {
                Ok(vec!["--cached", "--no-renames", base])
            } else {
                Ok(vec!["--find-renames", "--ignore-submodules=none", base])
            }
        }
        DiffScope::Unstaged => Ok(vec!["--no-renames"]),
        _ => Err("差分の種類を選んでください".into()),
    }
}

/// List the complete review without loading any file patches.
pub fn scoped_review_files(project: &ProjectDirectory, scope: &DiffScope) -> Result<Vec<ReviewFile>, String> {
    let mut base = String::new();
    let mut args = vec!["diff", "--numstat", "-z", "--no-ext-diff", "--no-textconv"];
    args.extend(review_comparison(project, scope, &mut base)?);
    args.push("--");
    let stats = git(project, &args)?;
    let mut records = stats.split(|&byte| byte == 0);
    let mut files = Vec::new();
    while let Some(record) = records.next().filter(|record| !record.is_empty()) {
        let mut fields = record.splitn(3, |&byte| byte == b'\t');
        let mut count = || fields.next().and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|count| count.parse().ok());
        let added = count();
        let removed = count();
        let path = fields.next().ok_or("変更一覧を読めませんでした")?;
        let (path, renamed_from) = if path.is_empty() {
            let from = records.next().ok_or("変更一覧を読めませんでした")?;
            let to = records.next().ok_or("変更一覧を読めませんでした")?;
            (git_path(to), Some(git_path(from)))
        } else {
            (git_path(path), None)
        };
        files.push(ReviewFile { path, added, removed, untracked: false, renamed_from });
    }
    if !matches!(scope, DiffScope::Staged) {
        let paths = git(project, &["ls-files", "--others", "--exclude-standard", "-z", "--"])?;
        files.extend(paths.split(|&byte| byte == 0).filter(|path| !path.is_empty()).map(|path| ReviewFile {
            path: git_path(path), added: None, removed: None, untracked: true, renamed_from: None,
        }));
    }
    files.sort_by(|a, b| a.path.cmp(&b.path).then(a.untracked.cmp(&b.untracked)));
    Ok(files)
}

pub fn scoped_review_patch(
    project: &ProjectDirectory, scope: &DiffScope, file: &ReviewFile,
) -> Result<FileDiff, String> {
    if file.untracked {
        return untracked_patch(project, &file.path).result;
    }
    let mut base = String::new();
    let mut args = vec!["--no-optional-locks", "--literal-pathspecs"];
    args.extend(PATCH_CONTEXT_CONFIG);
    args.extend(["diff", "--raw", "-z", "--patch"]);
    args.extend(PATCH_OPTIONS);
    args.extend(EDITABLE_PATCH_OPTIONS);
    args.extend(review_comparison(project, scope, &mut base)?);
    args.push("--");
    let paths = [Some(file.path.as_path()), file.renamed_from.as_deref()];
    let mut raw_paths = Vec::new();
    // Native Git can receive exact OS strings. The WSL launcher takes UTF-8 arguments.
    if uses_wsl_process(project) {
        for path in paths.into_iter().flatten() {
            args.push(path.to_str().ok_or("ファイル名を読み込めませんでした")?);
        }
    } else {
        raw_paths.extend(paths.into_iter().flatten());
    }
    let patch = project_command(project, "git", &args)?.args(raw_paths)
        .output().map_err(|error| error.to_string())?;
    parse_diff(&stdout(patch, false)?).into_iter().find(|patch| patch.path == file.path)
        .ok_or_else(|| "差分が見つかりません。更新してください".into())
}

pub fn load_scoped_diff(project: &ProjectDirectory, scope: &DiffScope) -> Result<Vec<FileDiff>, String> {
    match scope {
        DiffScope::Working => {
            let refresh = refresh(project, true, &[])?.ok_or("Git リポジトリがありません")?;
            let repo = ProjectDirectory::new(&refresh.branches.root, project.location.clone())?;
            let files = refresh.diff.ok_or("差分がありません")??.files;
            let tracked: Vec<_> = files.into_iter().filter(|file| !file.untracked).collect();
            let paths = git(&repo, &["ls-files", "--others", "--exclude-standard", "-z", "--"])?;
            let untracked = load_untracked_diffs(&repo, paths.split(|&byte| byte == 0).filter(|path| !path.is_empty()), &[]);
            let mut files = tracked;
            files.extend(untracked);
            files.sort_by(|a, b| a.path.cmp(&b.path).then(a.untracked.cmp(&b.untracked)));
            Ok(files)
        }
        DiffScope::Staged => {
            let repo = repo_directory(project)?;
            let head = match staging_base(&repo)? {
                Some(head) => head,
                None => empty_tree(&repo)?,
            };
            let mut args = PATCH_CONTEXT_CONFIG.to_vec();
            args.extend(SCOPED_PATCH_OPTIONS);
            args.extend(EDITABLE_PATCH_OPTIONS);
            args.extend(["--cached", &head, "--"]);
            Ok(parse_diff(&git(&repo, &args)?))
        }
        DiffScope::Unstaged => {
            let repo = repo_directory(project)?;
            let mut args = PATCH_CONTEXT_CONFIG.to_vec();
            args.extend(SCOPED_PATCH_OPTIONS);
            args.extend(EDITABLE_PATCH_OPTIONS);
            args.push("--");
            let mut files = parse_diff(&git(&repo, &args)?);
            let paths = git(&repo, &["ls-files", "--others", "--exclude-standard", "-z", "--"])?;
            let existing = files.iter().map(|file| file.path.clone()).collect::<Vec<_>>();
            files.extend(load_untracked_diffs(&repo, paths.split(|&byte| byte == 0).filter(|path| !path.is_empty()), &existing));
            files.sort_by(|a, b| a.path.cmp(&b.path).then(a.untracked.cmp(&b.untracked)));
            Ok(files)
        }
        DiffScope::Turn { from_commit, to_commit: Some(to), .. } => {
            let from = resolve_commit(project, from_commit)?;
            let to = resolve_commit(project, to)?;
            commit_diff(project, &from, &to, None)
        }
        DiffScope::Turn { from_commit, to_commit: None, .. } => {
            crate::git::checkpoint::diff_from_commit_to_working(project, from_commit)
        }
        DiffScope::Branch { base } => {
            let base = resolve_commit(project, base)?;
            let head = resolve_commit(project, "HEAD")?;
            let from = branch_diff_base(project, &base, &head)?;
            commit_diff(project, &from, &head, None)
        }
        DiffScope::Commit { sha } => {
            let sha = resolve_commit(project, sha)?;
            let parent = resolve_commit(project, &format!("{sha}^")).or_else(|_| empty_tree(project))?;
            commit_diff(project, &parent, &sha, None)
        }
    }
}

fn branch_diff_base(project: &ProjectDirectory, base: &str, head: &str) -> Result<String, String> {
    let merge = output(project, &["merge-base", base, head])?;
    if merge.status.code() == Some(1) && merge.stderr.is_empty() {
        Ok(base.to_owned())
    } else {
        Ok(String::from_utf8_lossy(&stdout(merge, false)?).trim().to_owned())
    }
}

/// Reads the index or commit side of a review location. Working files use the normal file preview.
pub fn review_snapshot(
    project: &ProjectDirectory, scope: &DiffScope, path: &Path, side: crate::git::diff_review::FindingSide,
) -> Result<String, String> {
    use crate::git::diff_review::FindingSide::{New, Old};
    let path = crate::project::project_files::relative_label(path);
    if matches!((scope, side), (DiffScope::Working | DiffScope::Staged, Old)) {
        return head_file(project, Path::new(&path));
    }
    let revision = match (scope, side) {
        (DiffScope::Staged, New) | (DiffScope::Unstaged, Old) => String::new(),
        (DiffScope::Turn { from_commit, .. }, Old) => from_commit.clone(),
        (DiffScope::Turn { to_commit: Some(to), .. }, New) => to.clone(),
        (DiffScope::Branch { base }, Old) => {
            let base = resolve_commit(project, base)?;
            let head = resolve_commit(project, "HEAD")?;
            branch_diff_base(project, &base, &head)?
        }
        (DiffScope::Branch { .. }, New) => "HEAD".into(),
        (DiffScope::Commit { sha }, Old) => format!("{sha}^"),
        (DiffScope::Commit { sha }, New) => sha.clone(),
        _ => return Err("指摘のファイルを開けませんでした".into()),
    };
    read_blob(project, &format!("{revision}:{path}"))?
        .ok_or_else(|| "指摘のファイルを開けませんでした".into())
}

pub(crate) fn commit_diff(
    project: &ProjectDirectory,
    from: &str,
    to: &str,
    path: Option<&Path>,
) -> Result<Vec<FileDiff>, String> {
    let mut args = vec!["--literal-pathspecs"];
    args.extend(SCOPED_PATCH_OPTIONS);
    args.extend([from, to, "--"]);
    let path = path.map(Path::to_string_lossy);
    args.extend(path.as_deref());
    Ok(parse_diff(&git(project, &args)?))
}

pub(crate) fn diff_from_commit_to_working(project: &ProjectDirectory, from: &str) -> Result<Vec<FileDiff>, String> {
    let mut args = vec!["--literal-pathspecs"];
    args.extend(SCOPED_PATCH_OPTIONS);
    args.extend([from, "--"]);
    let mut files = parse_diff(&git(project, &args)?);
    let paths = git(project, &["ls-files", "--others", "--exclude-standard", "-z", "--"])?;
    let existing = files.iter().map(|file| file.path.clone()).collect::<Vec<_>>();
    files.extend(load_untracked_diffs(project, paths.split(|&byte| byte == 0).filter(|path| !path.is_empty()), &existing));
    files.sort_by(|a, b| a.path.cmp(&b.path).then(a.untracked.cmp(&b.untracked)));
    Ok(files)
}

#[cfg(test)]
mod tests;
