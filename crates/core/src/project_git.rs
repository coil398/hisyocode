//! Git commands and working-tree patches for the active project.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::agent::location::{self, CommandSpec, HostOs, LaunchSpec, Location};
use crate::checkpoint::{parse_porcelain_z, WorkingChange};
use crate::project_files::{filesystem_root, git_path, parse_porcelain, GitStatus};
use crate::terminal::ProjectDirectory;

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
    let object = format!("HEAD:./{}", crate::project_files::relative_label(path));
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
            let object = format!("HEAD:{}", crate::project_files::relative_label(&previous));
            read_blob(project, &object)?.ok_or_else(|| "変更前のファイルを開けませんでした".into())
        }
    }
}

fn read_blob(project: &ProjectDirectory, object: &str) -> Result<Option<String>, String> {
    let mut child = project_command(project, "git", &["cat-file", "blob", object])?
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    let read = child.stdout.take().expect("piped Git stdout").take(crate::file_view::MAX_BYTES + 1)
        .read_to_end(&mut bytes);
    let status = child.wait().map_err(|error| error.to_string())?;
    read.map_err(|error| error.to_string())?;
    if bytes.len() as u64 > crate::file_view::MAX_BYTES {
        bytes.truncate(crate::file_view::MAX_BYTES as usize);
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

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct FileDiff {
    pub path: PathBuf,
    pub deleted: bool,
    pub untracked: bool,
    pub added: usize,
    pub removed: usize,
    pub hunks: Vec<Hunk>,
    pub summary: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<Line>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Line {
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub mark: char,
    pub text: String,
}

fn parse_patch(path: PathBuf, deleted: bool, patch: &str) -> FileDiff {
    let mut file = FileDiff { path, deleted, untracked: false, added: 0, removed: 0, hunks: Vec::new(), summary: Vec::new() };
    let (mut old, mut new) = (0, 0);
    let start = |word: &str, mark| word.strip_prefix(mark)?.split(',').next()?.parse::<u32>().ok();
    for line in patch.split_terminator('\n') {
        if line.starts_with("@@ ") {
            let mut words = line.split_ascii_whitespace().skip(1);
            if let (Some(a), Some(b)) = (words.next().and_then(|w| start(w, '-')), words.next().and_then(|w| start(w, '+'))) {
                (old, new) = (a, b);
                file.hunks.push(Hunk { header: line.into(), lines: Vec::new() });
            }
        } else if let Some(hunk) = file.hunks.last_mut() {
            let (mark, text) = match line.as_bytes().first() {
                Some(b' ' | b'+' | b'-' | b'\\') => (line.as_bytes()[0] as char, &line[1..]),
                _ => continue,
            };
            let old_no = matches!(mark, ' ' | '-').then_some(old);
            let new_no = matches!(mark, ' ' | '+').then_some(new);
            old += u32::from(old_no.is_some());
            new += u32::from(new_no.is_some());
            file.added += usize::from(mark == '+');
            file.removed += usize::from(mark == '-');
            hunk.lines.push(Line { old: old_no, new: new_no, mark, text: text.into() });
        } else if ["Binary files ", "old mode ", "new mode ", "new file mode ", "deleted file mode ", "rename from ", "rename to "]
            .iter().any(|prefix| line.starts_with(prefix)) {
            file.summary.push(line.into());
        }
    }
    file
}

fn is_diff_header_next_line(rest: &str) -> bool {
    let after_first = match rest.split_once('\n') {
        Some((_, after)) => after,
        None => return false,
    };
    [
        "old mode ",
        "new mode ",
        "deleted file mode ",
        "new file mode ",
        "copy from ",
        "rename from ",
        "similarity index ",
        "dissimilarity index ",
        "index ",
        "Binary files ",
        "GIT binary patch",
        "--- ",
    ]
    .iter()
    .any(|prefix| after_first.starts_with(prefix))
}

fn split_patch_blocks(patch: &str) -> Vec<&str> {
    if patch.is_empty() {
        return Vec::new();
    }
    let mut starts = Vec::new();
    let mut offset = 0usize;
    for line in patch.split_inclusive('\n') {
        if let Some(after) = line.strip_prefix("diff --git ") {
            if is_diff_header_next_line(&patch[offset..]) || after.starts_with("a/") {
                starts.push((offset, true));
            }
        } else if line.starts_with("diff --cc ") || line.starts_with("diff --combined ") || line.starts_with("* Unmerged path ") {
            starts.push((offset, false));
        }
        offset += line.len();
    }
    if starts.is_empty() {
        return Vec::new();
    }
    let mut blocks = Vec::with_capacity(starts.len());
    for i in 0..starts.len() {
        let (offset, ordinary) = starts[i];
        if !ordinary { continue; }
        let start = offset + "diff --git ".len();
        let end = starts.get(i + 1).map_or(patch.len(), |(offset, _)| *offset);
        let block = patch[start..end].trim_end_matches('\n');
        blocks.push(block);
    }
    blocks
}

fn parse_diff(bytes: &[u8]) -> Vec<FileDiff> {
    // --raw -z supplies exact paths (including whitespace and non-UTF-8).
    // With --patch the raw records are followed by an empty NUL record.
    let mut records = bytes.split(|byte| *byte == 0);
    let mut files = Vec::new();
    while let Some(meta) = records.next().filter(|meta| meta.starts_with(b":")) {
        let status = meta.rsplit(|byte| *byte == b' ').next().and_then(|code| code.first()).copied();
        let Some(mut path) = records.next() else { return Vec::new() };
        if matches!(status, Some(b'R' | b'C')) {
            let Some(destination) = records.next() else { return Vec::new() };
            path = destination;
        }
        // Unmerged and combined records have no ordinary diff --git block.
        if status == Some(b'U') || meta.starts_with(b"::") { continue; }
        files.push((git_path(path), status == Some(b'D'), status == Some(b'T')));
    }
    let remaining = records.collect::<Vec<_>>();
    let patch = String::from_utf8_lossy(remaining.first().copied().unwrap_or_default());
    let blocks = split_patch_blocks(&patch);
    let mut idx = 0usize;
    let mut out = Vec::with_capacity(files.len());
    for (path, deleted, typechange) in files {
        let first = blocks.get(idx).copied().unwrap_or_default();
        if idx < blocks.len() {
            idx += 1;
        }
        let mut parsed = parse_patch(path.clone(), deleted, first);
        if typechange {
            if let Some(second) = blocks.get(idx).copied() {
                let first_head = first.lines().next().unwrap_or("");
                let second_head = second.lines().next().unwrap_or("");
                if !first_head.is_empty() && first_head == second_head {
                    idx += 1;
                    let extra = parse_patch(path, deleted, second);
                    parsed.added += extra.added;
                    parsed.removed += extra.removed;
                    parsed.hunks.extend(extra.hunks);
                    parsed.summary.extend(extra.summary);
                }
            }
        }
        out.push(parsed);
    }
    out
}

/// 空白だけが違う行を文脈行にし、変更の残らないハンクを除く。
pub fn ignore_whitespace(file: &FileDiff) -> FileDiff {
    let squash = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let mut out = FileDiff {
        path: file.path.clone(),
        deleted: file.deleted,
        untracked: file.untracked,
        added: 0,
        removed: 0,
        hunks: Vec::new(),
        summary: file.summary.clone(),
    };
    for hunk in &file.hunks {
        let mut lines: Vec<Line> = Vec::new();
        let copy = |line: &Line, mark| Line { old: line.old, new: line.new, mark, text: line.text.clone() };
        let mut index = 0;
        while index < hunk.lines.len() {
            if hunk.lines[index].mark == ' ' || hunk.lines[index].mark == '\\' {
                lines.push(copy(&hunk.lines[index], hunk.lines[index].mark));
                index += 1;
                continue;
            }
            let start = index;
            while index < hunk.lines.len() && hunk.lines[index].mark != ' ' {
                index += 1;
            }
            let run = &hunk.lines[start..index];
            let removed: Vec<_> = run.iter().filter(|line| line.mark == '-').collect();
            let added: Vec<_> = run.iter().filter(|line| line.mark == '+').collect();
            if removed.len() != added.len() {
                lines.extend(removed.iter().map(|line| copy(line, '-')));
                lines.extend(added.iter().map(|line| copy(line, '+')));
            } else {
                let (mut gone, mut came) = (Vec::new(), Vec::new());
                for (old, new) in removed.into_iter().zip(added) {
                    if squash(&old.text) == squash(&new.text) {
                        lines.extend(gone.drain(..).map(|line: &Line| copy(line, '-')));
                        lines.extend(came.drain(..).map(|line: &Line| copy(line, '+')));
                        lines.push(Line { old: old.old, new: new.new, mark: ' ', text: new.text.clone() });
                    } else {
                        gone.push(old);
                        came.push(new);
                    }
                }
                lines.extend(gone.into_iter().map(|line| copy(line, '-')));
                lines.extend(came.into_iter().map(|line| copy(line, '+')));
            }
            lines.extend(run.iter().filter(|line| line.mark == '\\').map(|line| copy(line, '\\')));
        }
        let added = lines.iter().filter(|line| line.mark == '+').count();
        let removed = lines.iter().filter(|line| line.mark == '-').count();
        if added + removed > 0 {
            out.added += added;
            out.removed += removed;
            out.hunks.push(Hunk { header: hunk.header.clone(), lines });
        }
    }
    out
}

/// 左右並べ用に、削除行と追加行を同じ段へ並べる。
pub fn split_rows(lines: &[Line]) -> Vec<(Option<&Line>, Option<&Line>)> {
    let mut rows = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        match lines[index].mark {
            '-' | '+' => {
                let start = index;
                while index < lines.len() && matches!(lines[index].mark, '-' | '+') {
                    index += 1;
                }
                let run = &lines[start..index];
                let mut removed = run.iter().filter(|line| line.mark == '-');
                let mut added = run.iter().filter(|line| line.mark == '+');
                loop {
                    let (left, right) = (removed.next(), added.next());
                    if left.is_none() && right.is_none() {
                        break;
                    }
                    rows.push((left, right));
                }
            }
            '\\' => index += 1,
            _ => {
                rows.push((Some(&lines[index]), Some(&lines[index])));
                index += 1;
            }
        }
    }
    rows
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DiffScope {
    #[default]
    Working,
    Staged,
    Unstaged,
    Turn { turn: u32, from_commit: String, to_commit: Option<String> },
    Branch { base: String },
    Commit { sha: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffSearchHit {
    pub file_index: usize,
    pub hunk_index: usize,
    pub line_index: usize,
    pub path: PathBuf,
    pub line_number: Option<u32>,
    pub preview: String,
}

pub fn search_diff_files(files: &[FileDiff], query: &str) -> Vec<DiffSearchHit> {
    let query = query.trim().to_lowercase();
    let mut hits = Vec::new();
    if query.is_empty() {
        return hits;
    }
    for (file_index, file) in files.iter().enumerate() {
        for (hunk_index, hunk) in file.hunks.iter().enumerate() {
            for (line_index, line) in hunk.lines.iter().enumerate() {
                if line.text.to_lowercase().contains(&query) {
                    hits.push(DiffSearchHit {
                        file_index, hunk_index, line_index, path: file.path.clone(),
                        line_number: line.new.or(line.old), preview: line.text.clone(),
                    });
                }
            }
        }
    }
    hits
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
    crate::git_flow::push_current(project).map_err(|err| format!("{COMMITTED_PUSH_FAILED}: {err}"))?;
    Ok("コミットして push しました".into())
}

pub fn working_diff_summary(project: &ProjectDirectory) -> Result<String, String> {
    let status = git(project, &["status", "--porcelain", "-uall"])?;
    Ok(crate::turn_diff::format_working(&crate::checkpoint::parse_porcelain(&String::from_utf8_lossy(&status))))
}

pub fn branch_diff_counts(project: &ProjectDirectory, base: &str) -> Result<(u64, u64), String> {
    let base = resolve_commit(project, base)?;
    let range = format!("{base}...HEAD");
    let counts = git_text(project, &["rev-list", "--left-right", "--count", &range, "--"])?;
    crate::checkpoint::parse_ahead_behind(&counts)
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
            crate::checkpoint::diff_from_commit_to_working(project, from_commit)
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
    project: &ProjectDirectory, scope: &DiffScope, path: &Path, side: crate::diff_review::FindingSide,
) -> Result<String, String> {
    use crate::diff_review::FindingSide::{New, Old};
    let path = crate::project_files::relative_label(path);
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

#[derive(serde::Deserialize, serde::Serialize)]
pub struct WorkingDiff {
    pub files: Vec<FileDiff>,
    #[serde(skip)]
    pub watch: HashSet<PathBuf>,
    pub patches: Vec<PatchUpdate>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct Refresh {
    pub branches: Branches,
    pub diff: Option<Result<WorkingDiff, String>>,
    /// 同じ `git status` の一覧。この PC で直接読んだときだけ入る。
    #[serde(skip)]
    pub changes: Option<Vec<WorkingChange>>,
}

const PATCH_OPTIONS: [&str; 4] = ["--no-ext-diff", "--no-textconv", "--no-color", "--no-indent-heuristic"];

#[derive(serde::Deserialize, serde::Serialize)]
pub struct PatchRequest {
    pub path: PathBuf,
    pub version: String,
    pub open: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct UntrackedPatch {
    pub version: String,
    pub result: Result<FileDiff, String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub enum PatchUpdate {
    Unchanged,
    Invalidated,
    Loaded(UntrackedPatch),
}

pub fn refresh(project: &ProjectDirectory, with_diff: bool, patches: &[PatchRequest]) -> Result<Option<Refresh>, String> {
    if uses_wsl_process(project) {
        return wsl_refresh(project, with_diff, patches);
    }
    let Some((branches, status, git_dir, changes)) = native_branches(project)? else { return Ok(None) };
    let diff = with_diff.then(|| native_diff(project, &branches, status, git_dir, patches));
    Ok(Some(Refresh { branches, diff, changes: Some(changes) }))
}

fn native_diff(
    project: &ProjectDirectory,
    branches: &Branches,
    status: Status,
    git_dir: PathBuf,
    patches: &[PatchRequest],
) -> Result<WorkingDiff, String> {
    let repo = ProjectDirectory::new(&branches.root, project.location.clone())?;
    let tracked = if branches.has_head && status.values().all(|status| *status == GitStatus::Untracked) {
        Vec::new()
    } else {
        let empty;
        let head = if branches.has_head {
            "HEAD"
        } else {
            empty = String::from_utf8_lossy(&git(&repo, &["hash-object", "-t", "tree", "--stdin"])?).trim().to_owned();
            &empty
        };
        let mut args = vec!["diff", "--raw", "-z", "--patch", "--find-renames", "--ignore-submodules=none"];
        args.extend(PATCH_OPTIONS);
        args.extend([head, "--", "."]);
        git(&repo, &args)?
    };
    let root = filesystem_root(&repo)?;
    let limit = OnceCell::new();
    let patches = patches.iter().map(|request| {
        let version = native_version(&root.join(&request.path));
        if version == request.version {
            PatchUpdate::Unchanged
        } else if request.open {
            PatchUpdate::Loaded(UntrackedPatch { version, result: native_patch(&repo, &request.path, &limit) })
        } else {
            PatchUpdate::Invalidated
        }
    }).collect();
    Ok(WorkingDiff { files: diff_files(&tracked, status), watch: HashSet::from([root, git_dir]), patches })
}

fn diff_files(tracked: &[u8], status: Status) -> Vec<FileDiff> {
    let mut files = parse_diff(tracked);
    files.extend(status.into_iter().filter_map(|(path, status)| {
        (status == GitStatus::Untracked).then(|| parse_untracked(path, b""))
    }));
    files.sort_by(|a, b| a.path.cmp(&b.path).then(a.untracked.cmp(&b.untracked)));
    files
}

fn parse_untracked(path: PathBuf, patch: &[u8]) -> FileDiff {
    let mut file = parse_patch(path, false, &String::from_utf8_lossy(patch));
    file.untracked = true;
    file
}

pub fn untracked_patch(repo: &ProjectDirectory, path: &Path) -> UntrackedPatch {
    if uses_wsl_process(repo) {
        let data = run_batch(repo, "patch", &[(path, "", "force")]);
        return match data.and_then(|data| read_patch(&mut data.as_slice(), path)) {
            Ok(patch) => patch,
            Err(error) => UntrackedPatch { version: String::new(), result: Err(error) },
        };
    }
    let version = filesystem_root(repo).map_or_else(|_| String::new(), |root| native_version(&root.join(path)));
    UntrackedPatch { version, result: native_patch(repo, path, &OnceCell::new()) }
}

pub(crate) fn load_untracked_diffs<'a>(
    repo: &ProjectDirectory, paths: impl IntoIterator<Item = &'a [u8]>, existing: &[PathBuf],
) -> Vec<FileDiff> {
    let mut paths = paths.into_iter().filter_map(|path| {
        let path = git_path(path);
        (!existing.contains(&path)).then_some(path)
    }).take(UNSTAGED_UNTRACKED_LIMIT).collect::<Vec<_>>();
    paths.dedup();
    if paths.is_empty() { return Vec::new(); }
    if uses_wsl_process(repo) {
        let requests = paths.iter().map(|path| (path.as_path(), "", "force")).collect::<Vec<_>>();
        return match run_batch(repo, "patches", &requests) {
            Ok(data) => {
                let mut cursor = data.as_slice();
                paths.iter().filter_map(|path| read_patch_data(&mut cursor, path).ok()?.ok()).collect()
            },
            Err(_) => Vec::new()
        };
    }
    let attrs = diff_attributes(repo, &paths);
    let limit = OnceCell::new();
    paths.into_iter().enumerate().filter_map(|(index, path)| {
        native_patch_with_attr(repo, &path, attrs.get(index).copied().flatten(), &limit).ok()
    }).collect()
}

fn native_patch(repo: &ProjectDirectory, path: &Path, limit: &OnceCell<u64>) -> Result<FileDiff, String> {
    let attrs = diff_attributes(repo, &[path]);
    native_patch_with_attr(repo, path, attrs.first().copied().flatten(), limit)
}

const FAST_UNTRACKED_MAX_BYTES: u64 = 8 * 1024 * 1024;

fn untracked_read_limit(repo: &ProjectDirectory) -> u64 {
    let Ok(config) = output(repo, &["config", "--type=int", "--get", "core.bigFileThreshold"]) else {
        return 0;
    };
    let big_file_threshold = match config.status.code() {
        Some(0) => String::from_utf8_lossy(&config.stdout).trim().parse().unwrap_or(0),
        Some(1) if config.stderr.is_empty() => 512 * 1024 * 1024,
        _ => 0,
    };
    big_file_threshold.min(FAST_UNTRACKED_MAX_BYTES)
}

// None leaves the patch to Git. Some indicates plain text, with or without binary detection.
fn diff_attributes(repo: &ProjectDirectory, paths: &[impl AsRef<Path>]) -> Vec<Option<bool>> {
    let result = project_command(repo, "git", &["check-attr", "-z", "diff", "--"])
        .and_then(|mut command| {
            command.args(paths.iter().map(|path| git_untracked_path_arg(path.as_ref())))
                .output().map_err(|error| error.to_string())
        }).and_then(|output| stdout(output, false));
    let Ok(bytes) = result else { return Vec::new() };
    bytes.split(|byte| *byte == 0).skip(2).step_by(3).map(|value| match value {
        b"set" => Some(true),
        b"unspecified" => Some(false),
        _ => None,
    }).collect()
}

fn git_untracked_path_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("./");
    arg.push(path);
    arg
}

fn native_patch_with_attr(
    repo: &ProjectDirectory, path: &Path, force_text: Option<bool>, limit: &OnceCell<u64>,
) -> Result<FileDiff, String> {
    let full_path = repo.cwd.join(path);
    let meta = std::fs::symlink_metadata(&full_path).map_err(|error| error.to_string())?;
    if let Some(force_text) = force_text.filter(|_| meta.is_file() && meta.len() < FAST_UNTRACKED_MAX_BYTES) {
        let limit = *limit.get_or_init(|| untracked_read_limit(repo));
        if meta.len() < limit {
            let mut file = std::fs::File::open(&full_path).map_err(|error| error.to_string())?.take(limit);
            let mut bytes = Vec::new();
            if !force_text {
                (&mut file).take(8_000).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
            }
            if !bytes.contains(&0) {
                file.read_to_end(&mut bytes).map_err(|error| error.to_string())?;
                if (bytes.len() as u64) < limit {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    return Ok(text_untracked_patch(path, executable, &bytes));
                }
            }
        }
    }
    // Preserve Git's output for large files, symlinks, binaries, and custom diff drivers.
    let mut args = vec!["--no-optional-locks", "diff", "--no-index"];
    args.extend(PATCH_OPTIONS);
    args.extend(["--", "/dev/null"]);
    let patch = project_command(repo, "git", &args)?
        .arg(git_untracked_path_arg(path)).output().map_err(|err| err.to_string())?;
    Ok(parse_untracked(path.to_owned(), &stdout(patch, true)?))
}

fn text_untracked_patch(path: &Path, executable: bool, bytes: &[u8]) -> FileDiff {
    let mut file = parse_untracked(path.to_owned(), b"");
    let mode = if executable { "100755" } else { "100644" };
    file.summary.push(format!("new file mode {mode}"));
    if bytes.is_empty() {
        return file;
    }
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<_> = text.split_terminator('\n').enumerate().map(|(index, text)| Line {
        old: None,
        new: Some(index as u32 + 1),
        mark: '+',
        text: text.to_owned(),
    }).collect();
    file.added = lines.len();
    let header = if file.added == 1 {
        "@@ -0,0 +1 @@".to_owned()
    } else {
        format!("@@ -0,0 +1,{} @@", file.added)
    };
    if !bytes.ends_with(b"\n") {
        lines.push(Line { old: None, new: None, mark: '\\', text: " No newline at end of file".into() });
    }
    file.hunks.push(Hunk { header, lines });
    file
}

fn native_version(path: &Path) -> String {
    let Ok(metadata) = path.symlink_metadata() else { return String::new() };
    let version = format!("{:?} {}", metadata.modified().ok(), metadata.len());
    #[cfg(unix)]
    let version = {
        use std::os::unix::fs::MetadataExt;
        format!("{version} {} {} {}", metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
    };
    version
}

fn wsl_refresh(project: &ProjectDirectory, with_diff: bool, patches: &[PatchRequest]) -> Result<Option<Refresh>, String> {
    let requests = patches.iter().map(|patch| {
        (patch.path.as_path(), patch.version.as_str(), if patch.open { "open" } else { "closed" })
    }).collect::<Vec<_>>();
    let data = run_batch(project, if with_diff { "diff" } else { "branches" }, &requests)?;
    parse_refresh(&data, with_diff, patches)
}

pub(crate) fn wsl_flow_info(project: &ProjectDirectory) -> Result<(Vec<u8>, PathBuf), String> {
    let data = run_batch(project, "flow", &[])?;
    let mut frames = data.as_slice();
    let status = frame_output(read_frame(&mut frames)?, false)?.to_vec();
    let dir = frame_output(read_frame(&mut frames)?, false)?;
    Ok((status, git_path(dir.strip_suffix(b"\n").unwrap_or(dir))))
}

fn batch_command(project: &ProjectDirectory, mode: &str) -> Result<Command, String> {
    let max_bytes = FAST_UNTRACKED_MAX_BYTES.to_string();
    let mut args = vec!["-c", WSL_REFRESH, "hisyocode-git", mode, &max_bytes];
    args.extend(PATCH_OPTIONS);
    project_command(project, "bash", &args)
}

fn run_batch(project: &ProjectDirectory, mode: &str, requests: &[(&Path, &str, &str)]) -> Result<Vec<u8>, String> {
    batch_output(batch_command(project, mode)?, requests)
}

fn batch_output(mut command: Command, requests: &[(&Path, &str, &str)]) -> Result<Vec<u8>, String> {
    let mut input = Vec::new();
    for (path, version, mode) in requests {
        for field in [path.as_os_str().as_encoded_bytes(), version.as_bytes(), mode.as_bytes()] {
            input.extend(field);
            input.push(0);
        }
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|err| err.to_string())?;
    // The script reads the complete request before writing any frames.
    let written = child.stdin.take().unwrap().write_all(&input);
    let data = stdout(child.wait_with_output().map_err(|err| err.to_string())?, false)?;
    written.map_err(|err| err.to_string())?;
    Ok(data)
}

// Each frame carries an exit code and byte length, followed by raw stdout
// (stderr on failure). Git's raw diff and status both contain NULs.
const WSL_REFRESH: &str = r#"
set -e
mode=$1
max_bytes=$2
shift 2
options=("$@")
requests=()
while IFS= read -r -d '' field; do requests+=("$field"); done
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
g() { git --no-optional-locks "$@" </dev/null; }
frame() {
    local allow_change=$1 size data="$tmp/out"
    shift
    code=0
    "$@" >"$tmp/out" 2>"$tmp/err" || code=$?
    if (( allow_change && code == 1 )) && [[ ! -s "$tmp/out" && -s "$tmp/err" ]]; then
        # git diff --no-index also exits 1 if it cannot read the file.
        code=2
    fi
    if (( code != 0 && !(allow_change && code == 1) )); then data="$tmp/err"; fi
    size=$(wc -c <"$data")
    printf '%s %s\n' "$code" "$size"
    cat -- "$data"
}
patch_version() { stat -c '%y %z %s %i %d' -- "$1" 2>/dev/null || :; }
limit=
patch_limit() {
    local configured status=0
    [[ -z $limit ]] || return 0
    # Git's default of 512 MiB is above the fast path cap.
    configured=$(g config --type=int --get core.bigFileThreshold 2>"$tmp/config-error") || status=$?
    limit=$max_bytes
    if (( status == 0 )) && [[ $configured =~ ^[0-9]+$ ]]; then
        if (( configured < limit )); then limit=$configured; fi
    elif (( status != 1 )) || [[ -s $tmp/config-error ]]; then
        limit=0
    fi
}
read_text_patch() {
    local source sample result=1 sample_limit=$(( limit < 8000 ? limit : 8000 ))
    exec {source}<"$path" || return 1
    if [[ $1 == set ]]; then
        head -c "$limit" <&"$source" >"$tmp/contents" && result=0
    elif head -c "$sample_limit" <&"$source" >"$tmp/contents"; then
        # With LC_ALL=C, a successful short read encountered NUL in Git's binary sample.
        if ! IFS= read -r -d '' -n "$sample_limit" sample <"$tmp/contents" || (( ${#sample} == sample_limit )); then
            head -c "$((limit - ${#sample}))" <&"$source" >>"$tmp/contents" && result=0
        fi
    fi
    exec {source}<&-
    return "$result"
}
patch_data() {
    local attribute=$1 permissions size
    if [[ -f $path && ! -L $path ]] &&
        [[ $attribute == unspecified || $attribute == set ]] &&
        read -r permissions size < <(stat -c '%a %s' -- "$path") &&
        (( size < max_bytes )) && patch_limit && (( size < limit )) &&
        read_text_patch "$attribute" &&
        size=$(wc -c <"$tmp/contents") && (( size < limit ))
    then
        printf 'text\n0 %s\n%s\n' "$((size + 2))" "$(( (8#$permissions & 0100) != 0 ))"
        cat -- "$tmp/contents"
        return
    fi
    printf 'git\n'
    frame 1 g diff --no-index "${options[@]}" -- /dev/null "$path"
}
load_patch() {
    local attr=()
    if [[ -f $path && ! -L $path ]]; then
        mapfile -d '' -t attr < <(g check-attr -z diff -- "$path")
    fi
    printf '%s\n' "$version"
    patch_data "${attr[2]-}"
}
if [[ $mode == patch || $mode == patches ]]; then
    if [[ $mode == patches && ${#requests[@]} -gt 0 ]]; then
        paths=()
        for ((i=0; i<${#requests[@]}; i+=3)); do paths+=("./${requests[i]}"); done
        mapfile -d '' -t attributes < <(g check-attr -z diff -- "${paths[@]}")
    fi
    for ((i=0; i<${#requests[@]}; i+=3)); do
        path="./${requests[i]}"
        if [[ $mode == patch ]]; then
            version=$(patch_version "$path")
            load_patch
        else
            patch_data "${attributes[i+2]-}"
        fi
    done
    exit 0
fi
if [[ $mode == flow ]]; then
    frame 0 g status --porcelain=v2 --branch -z -uno
    (( code == 0 )) || exit 0
    frame 0 g rev-parse --absolute-git-dir
    exit 0
fi
frame 1 g rev-parse --show-toplevel --verify --quiet HEAD
(( code <= 1 )) || exit 0
unborn=$code
IFS= read -r -d '' root <"$tmp/out" || :
root=${root%$'\n'}
if (( !unborn )); then root=${root%$'\n'*}; fi
cd -- "$root"
frame 0 g branch --show-current
(( code == 0 )) || exit 0
frame 0 g for-each-ref '--format=%(refname:lstrip=2)' refs/heads/
(( code == 0 )) || exit 0
frame 0 g status --porcelain -z -uall --ignore-submodules=none
(( code == 0 )) || exit 0
[[ $mode == diff ]] || exit 0
tracked_diff() {
    local head=HEAD
    if (( unborn )); then
        head=$(g hash-object -t tree --stdin) || return "$?"
    fi
    g diff --raw -z --patch --find-renames --ignore-submodules=none "${options[@]}" "$head" -- .
}
tracked=$unborn
if (( !tracked )); then
    while IFS= read -r -d '' record; do
        if [[ $record != '?? '* ]]; then
            tracked=1
            break
        fi
    done <"$tmp/out"
fi
if (( tracked )); then
    frame 0 tracked_diff
    (( code == 0 )) || exit 0
else
    printf '0 0\n'
fi
for ((i=0; i<${#requests[@]}; i+=3)); do
    path="./${requests[i]}"
    version=$(patch_version "$path")
    if [[ $version == "${requests[i+1]}" ]]; then
        printf 'u\n'
    elif [[ ${requests[i+2]} == closed ]]; then
        printf 'i\n'
    else
        printf 'l\n'
        load_patch
    fi
done
"#;

fn read_line<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let index = data.iter().position(|byte| *byte == b'\n').ok_or_else(invalid_batch)?;
    let (line, rest) = data.split_at(index);
    *data = &rest[1..];
    Ok(line)
}

fn invalid_batch() -> String {
    "git: WSL の応答を読み取れません".into()
}

fn read_frame<'a>(data: &mut &'a [u8]) -> Result<(i32, &'a [u8]), String> {
    let header = std::str::from_utf8(read_line(data)?).map_err(|_| invalid_batch())?;
    let (code, len) = header.split_once(' ').ok_or_else(invalid_batch)?;
    let code = code.parse().map_err(|_| invalid_batch())?;
    let len = len.trim().parse().map_err(|_| invalid_batch())?;
    let (frame, rest) = data.split_at_checked(len).ok_or_else(invalid_batch)?;
    *data = rest;
    Ok((code, frame))
}

fn frame_output((code, bytes): (i32, &[u8]), allow_change: bool) -> Result<&[u8], String> {
    if code == 0 || (allow_change && code == 1) {
        return Ok(bytes);
    }
    let error = String::from_utf8_lossy(bytes).trim().to_owned();
    Err(if error.is_empty() { format!("git: exit code: {code}") } else { error })
}

fn read_patch(data: &mut &[u8], path: &Path) -> Result<UntrackedPatch, String> {
    let version = String::from_utf8_lossy(read_line(data)?).into_owned();
    let result = read_patch_data(data, path)?;
    Ok(UntrackedPatch { version, result })
}

fn read_patch_data(data: &mut &[u8], path: &Path) -> Result<Result<FileDiff, String>, String> {
    let mode = read_line(data)?;
    let frame = read_frame(data)?;
    match mode {
        b"git" => Ok(frame_output(frame, true).map(|patch| parse_untracked(path.to_owned(), patch))),
        b"text" => match frame_output(frame, false) {
            Ok(mut bytes) => {
                let executable = match read_line(&mut bytes)? {
                    b"0" => false,
                    b"1" => true,
                    _ => return Err(invalid_batch()),
                };
                Ok(Ok(text_untracked_patch(path, executable, bytes)))
            }
            Err(error) => Ok(Err(error)),
        },
        _ => Err(invalid_batch()),
    }
}
fn parse_refresh(mut data: &[u8], with_diff: bool, patches: &[PatchRequest]) -> Result<Option<Refresh>, String> {
    let repo = read_frame(&mut data)?;
    let has_head = repo.0 == 0;
    let root = match frame_output(repo, true) {
        Ok(info) => {
            let info = info.strip_suffix(b"\n").unwrap_or(info);
            let root = if has_head {
                let end = info.iter().rposition(|byte| *byte == b'\n').ok_or_else(invalid_batch)?;
                &info[..end]
            } else {
                info
            };
            git_path(root)
        }
        Err(err) if err.contains("not a git repository") => return Ok(None),
        Err(err) => return Err(err),
    };
    let current = frame_output(read_frame(&mut data)?, false)?;
    let local = frame_output(read_frame(&mut data)?, false)?;
    let status = parse_porcelain(frame_output(read_frame(&mut data)?, false)?, b"");
    let branches = branch_info(root, current, local, status.len(), has_head);
    let diff = with_diff.then(|| {
        let tracked = frame_output(read_frame(&mut data)?, false)?;
        let patches = patches.iter().map(|request| {
            match read_line(&mut data)? {
                b"u" => Ok(PatchUpdate::Unchanged),
                b"i" => Ok(PatchUpdate::Invalidated),
                b"l" => Ok(PatchUpdate::Loaded(read_patch(&mut data, &request.path)?)),
                _ => Err(invalid_batch()),
            }
        }).collect::<Result<_, String>>()?;
        Ok(WorkingDiff { files: diff_files(tracked, status), watch: HashSet::new(), patches })
    });
    Ok(Some(Refresh { branches, diff, changes: None }))
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static COMMANDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn count_commands<T>(run: impl FnOnce() -> T) -> (T, usize) {
        COMMANDS.set(0);
        let result = run();
        (result, COMMANDS.get())
    }

    fn repo(name: &str) -> (tempfile::TempDir, ProjectDirectory) {
        let dir = tempfile::Builder::new().prefix(name).tempdir().unwrap();
        let project = ProjectDirectory::new(dir.path(), Location::Native).unwrap();
        git(&project, &["init", "-q", "-b", "main"]).unwrap();
        git(&project, &["config", "core.autocrlf", "false"]).unwrap();
        (dir, project)
    }

    fn commit(project: &ProjectDirectory) {
        git(project, &["add", "."]).unwrap();
        git(project, &["-c", "user.name=QA", "-c", "user.email=qa@example.invalid",
            "commit", "-qm", "fixture"]).unwrap();
    }

    #[test]
    fn file_operations_from_subdirectory_keep_index_and_unrelated_files() {
        let (_dir, root) = repo("file-actions");
        std::fs::create_dir(root.cwd.join("sub")).unwrap();
        let project = ProjectDirectory::new(&root.cwd.join("sub"), Location::Native).unwrap();
        let path = Path::new("-literal[1].txt");
        let target = root.cwd.join(path);
        std::fs::write(&target, "first\n").unwrap();
        stage_file(&project, path).unwrap();
        assert_eq!(staged_file_count(&project).unwrap(), 1);
        std::fs::write(&target, "second\n").unwrap();
        discard_file(&project, path, false).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first\n");
        std::fs::write(&target, "second\n").unwrap();
        unstage_file(&project, path).unwrap();
        assert_eq!(staged_file_count(&project).unwrap(), 0);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "second\n");
        commit(&root);
        std::fs::write(&target, "staged\n").unwrap();
        stage_file(&project, path).unwrap();
        assert!(discard_file(&project, path, false).is_err());
        assert!(discard_file(&project, path, true).is_err());
        std::fs::write(&target, "unstaged\n").unwrap();
        discard_file(&project, path, false).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "staged\n");
        unstage_file(&project, path).unwrap();
        assert_eq!(staged_file_count(&project).unwrap(), 0);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "staged\n");
        std::fs::remove_file(&target).unwrap();
        stage_file(&project, path).unwrap();
        assert!(load_scoped_diff(&project, &DiffScope::Staged).unwrap()[0].deleted);
        let new = Path::new("new[1].txt");
        let other = root.cwd.join("new1.txt");
        std::fs::write(root.cwd.join(new), "remove\n").unwrap();
        std::fs::write(&other, "keep\n").unwrap();
        assert!(discard_file(&project, Path::new("../new1.txt"), true).is_err());
        discard_file(&project, new, true).unwrap();
        assert!(!root.cwd.join(new).exists());
        assert!(other.exists());
    }

    #[test]
    fn hunk_operations_keep_other_hunk_and_missing_final_newline() {
        let (_dir, root) = repo("hunk-actions");
        git(&root, &["config", "diff.suppressBlankEmpty", "true"]).unwrap();
        let path = "a spaced 日本語.txt";
        let target = root.cwd.join(path);
        let base = (0..24).map(|number| if number == 2 { String::new() } else { format!("line {number}") })
            .collect::<Vec<_>>().join("\n");
        std::fs::write(&target, &base).unwrap();
        commit(&root);
        let changed = base.replace("line 1\n", "first change\n").replace("line 23", "last change");
        std::fs::write(&target, &changed).unwrap();
        let files = load_scoped_diff(&root, &DiffScope::Unstaged).unwrap();
        assert_eq!(files[0].hunks.len(), 2);
        stage_hunk(&root, &files[0], 1).unwrap();
        let index_text = |project| git(project, &["show", &format!(":{path}")]).unwrap();
        assert_eq!(index_text(&root), base.replace("line 23", "last change").as_bytes());
        stage_hunk(&root, &files[0], 0).unwrap();
        let staged = load_scoped_diff(&root, &DiffScope::Staged).unwrap();
        unstage_hunk(&root, &staged[0], 1).unwrap();
        let first = base.replace("line 1\n", "first change\n");
        assert_eq!(index_text(&root), first.as_bytes());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), changed);
        unstage_file(&root, Path::new(path)).unwrap();
        let unstaged = load_scoped_diff(&root, &DiffScope::Unstaged).unwrap();
        discard_hunk(&root, &unstaged[0], 1).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), first);
        assert_eq!(index_text(&root), base.as_bytes());
    }

    #[test]
    fn hunk_operations_on_added_and_deleted_files() {
        let (_dir, root) = repo("hunk-add-delete");
        let path = Path::new("new file.txt");
        let target = root.cwd.join(path);
        std::fs::write(&target, "content\n").unwrap();
        git(&root, &["add", "-N", "--", path.to_str().unwrap()]).unwrap();
        let intent = load_scoped_diff(&root, &DiffScope::Unstaged).unwrap();
        stage_hunk(&root, &intent[0], 0).unwrap();
        let added = load_scoped_diff(&root, &DiffScope::Staged).unwrap();
        assert!(build_hunk_patch(&added[0], 0).unwrap().contains("--- /dev/null"));
        unstage_hunk(&root, &added[0], 0).unwrap();
        assert_eq!(staged_file_count(&root).unwrap(), 0);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "content\n");
        commit(&root);
        std::fs::remove_file(&target).unwrap();
        let removed = load_scoped_diff(&root, &DiffScope::Unstaged).unwrap();
        assert!(build_hunk_patch(&removed[0], 0).unwrap().contains("+++ /dev/null"));
        stage_hunk(&root, &removed[0], 0).unwrap();
        assert_eq!(staged_file_count(&root).unwrap(), 1);
        let deleted = load_scoped_diff(&root, &DiffScope::Staged).unwrap();
        unstage_hunk(&root, &deleted[0], 0).unwrap();
        assert!(!target.exists());
        discard_hunk(&root, &removed[0], 0).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "content\n");
    }

    #[test]
    fn staged_context_and_commit_use_only_index_changes() {
        let (_dir, root) = repo("staged-commit");
        git(&root, &["config", "user.name", "QA"]).unwrap();
        git(&root, &["config", "user.email", "qa@example.invalid"]).unwrap();
        assert_eq!(commit_staged(&root, " ").unwrap_err(), "コミットメッセージを入力してください");
        assert_eq!(commit_staged(&root, "件名").unwrap_err(), "ステージした変更がありません");
        assert_eq!(staged_commit_context(&root).err().unwrap(), "ステージした変更がありません");
        let path = Path::new("file.txt");
        let target = root.cwd.join(path);
        std::fs::write(&target, format!("staged\n{}\n", "文".repeat(6000))).unwrap();
        stage_file(&root, path).unwrap();
        std::fs::write(&target, "unstaged\n").unwrap();
        let context = staged_commit_context(&root).unwrap();
        assert_eq!(staged_paths(&root).unwrap(), [path]);
        assert!(context.stat.contains("file.txt"));
        assert!(context.diff.contains("+staged"));
        assert!(context.diff.len() <= 16 * 1024 && context.diff.ends_with('文'));
        assert!(!context.diff.contains("unstaged"));
        let message = "差分を確認して保存\n\n- ステージした変更を追加";
        assert_eq!(commit_staged(&root, message).unwrap(), "コミットしました");
        assert_eq!(git_text(&root, &["log", "-1", "--format=%B"]).unwrap(), message);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "unstaged\n");
        assert_eq!(staged_file_count(&root).unwrap(), 0);
    }

    #[test]
    fn commit_and_push_reports_when_only_push_fails() {
        let (_dir, root) = repo("commit-push");
        git(&root, &["config", "user.name", "QA"]).unwrap();
        git(&root, &["config", "user.email", "qa@example.invalid"]).unwrap();
        let remote_dir = tempfile::tempdir().unwrap();
        let remote = ProjectDirectory::new(remote_dir.path(), Location::Native).unwrap();
        git(&remote, &["init", "--bare", "-b", "main"]).unwrap();
        git(&root, &["remote", "add", "origin", remote_dir.path().to_str().unwrap()]).unwrap();
        let path = Path::new("file.txt");
        let target = root.cwd.join(path);
        std::fs::write(&target, "first\n").unwrap();
        stage_file(&root, path).unwrap();
        assert_eq!(commit_and_push(&root, "最初のコミット").unwrap(), "コミットして push しました");
        let pushed = resolve_commit(&remote, "HEAD").unwrap();
        assert_eq!(resolve_commit(&root, "HEAD").unwrap(), pushed);
        let missing = remote_dir.path().join("missing");
        git(&root, &["remote", "set-url", "origin", missing.to_str().unwrap()]).unwrap();
        std::fs::write(&target, "second\n").unwrap();
        stage_file(&root, path).unwrap();
        let error = commit_and_push(&root, "次のコミット").unwrap_err();
        assert!(error.starts_with(COMMITTED_PUSH_FAILED), "{error}");
        assert_eq!(git_text(&root, &["log", "-1", "--format=%B"]).unwrap(), "次のコミット");
        assert_eq!(resolve_commit(&remote, "HEAD").unwrap(), pushed);
        assert_eq!(staged_file_count(&root).unwrap(), 0);
    }

    #[test]
    fn scoped_staged_and_unstaged_split_index_and_worktree() {
        let (_dir, repo) = repo("scoped-index");
        let file = repo.cwd.join("tracked.txt");
        std::fs::write(&file, "initial\n").unwrap();
        git(&repo, &["add", "--", "tracked.txt"]).unwrap();
        let unborn = load_scoped_diff(&repo, &DiffScope::Staged).unwrap();
        assert_eq!(unborn[0].hunks[0].lines[0].text, "initial");
        assert!(load_scoped_diff(&repo, &DiffScope::Unstaged).unwrap().is_empty());
        commit(&repo);

        std::fs::write(&file, "in index\n").unwrap();
        git(&repo, &["add", "--", "tracked.txt"]).unwrap();
        std::fs::write(&file, "on disk\n").unwrap();
        std::fs::write(repo.cwd.join("added.txt"), "only staged\n").unwrap();
        git(&repo, &["add", "--", "added.txt"]).unwrap();
        std::fs::write(repo.cwd.join("新規.txt"), "未追跡 match\n").unwrap();

        let staged = load_scoped_diff(&repo, &DiffScope::Staged).unwrap();
        assert_eq!(staged.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), ["added.txt", "tracked.txt"]);
        assert!(staged.iter().all(|file| !file.untracked));
        assert_eq!(search_diff_files(&staged, "IN INDEX")[0].line_number, Some(1));
        assert!(search_diff_files(&staged, "on disk").is_empty());

        let unstaged = load_scoped_diff(&repo, &DiffScope::Unstaged).unwrap();
        assert_eq!(unstaged.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), ["tracked.txt", "新規.txt"]);
        assert!(unstaged[1].untracked);
        assert_eq!(unstaged[0].hunks[0].lines.iter().map(|line| (line.mark, line.text.as_str())).collect::<Vec<_>>(),
            [('-', "in index"), ('+', "on disk")]);
        assert_eq!(search_diff_files(&unstaged, "未追跡 MATCH")[0].file_index, 1);
    }

    #[test]
    fn unstaged_skips_an_unreadable_nested_repository_and_keeps_other_changes() {
        let (_dir, repo) = repo("scoped-nested-untracked");
        std::fs::write(repo.cwd.join("tracked.txt"), "before\n").unwrap();
        commit(&repo);
        std::fs::write(repo.cwd.join("tracked.txt"), "after\n").unwrap();
        std::fs::write(repo.cwd.join("healthy.txt"), "visible\n").unwrap();
        let nested = repo.cwd.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let nested_project = ProjectDirectory::new(&nested, Location::Native).unwrap();
        git(&nested_project, &["init", "-q"]).unwrap();

        let files = load_scoped_diff(&repo, &DiffScope::Unstaged).unwrap();
        assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), ["healthy.txt", "tracked.txt"]);
        assert!(files[0].untracked);
        assert_eq!(files[1].hunks[0].lines.last().unwrap().text, "after");
    }

    #[test]
    fn scoped_staged_and_unstaged_keep_patches_aligned_during_a_merge_conflict() {
        let (_dir, repo) = repo("scoped-conflict");
        for name in ["a.txt", "m.txt", "z.txt"] {
            std::fs::write(repo.cwd.join(name), format!("{name} base\n")).unwrap();
        }
        commit(&repo);
        git(&repo, &["switch", "-qc", "topic"]).unwrap();
        std::fs::write(repo.cwd.join("m.txt"), "topic\n").unwrap();
        commit(&repo);
        git(&repo, &["switch", "-q", "main"]).unwrap();
        std::fs::write(repo.cwd.join("m.txt"), "main\n").unwrap();
        commit(&repo);
        let merge = output(&repo, &["-c", "user.name=QA", "-c", "user.email=qa@example.invalid", "merge", "topic"]).unwrap();
        assert_eq!(merge.status.code(), Some(1), "{}", String::from_utf8_lossy(&merge.stderr));
        assert!(!git(&repo, &["ls-files", "-u", "--", "m.txt"]).unwrap().is_empty());

        for name in ["a.txt", "z.txt"] {
            std::fs::write(repo.cwd.join(name), format!("{name} index\n")).unwrap();
            git(&repo, &["add", "--", name]).unwrap();
            std::fs::write(repo.cwd.join(name), format!("{name} disk\n")).unwrap();
        }
        for (scope, before, after) in [
            (DiffScope::Staged, "base", "index"),
            (DiffScope::Unstaged, "index", "disk"),
        ] {
            let files = load_scoped_diff(&repo, &scope).unwrap();
            assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), ["a.txt", "z.txt"]);
            for file in files {
                let name = file.path.display();
                assert_eq!(file.hunks.len(), 1, "{scope:?}: {name}");
                let lines = &file.hunks[0].lines;
                assert_eq!(lines.iter().map(|line| (line.mark, line.text.clone())).collect::<Vec<_>>(),
                    [('-', format!("{name} {before}")), ('+', format!("{name} {after}"))], "{scope:?}: {name}");
                assert!(file.summary.is_empty(), "{scope:?}: {name}");
            }
        }
    }

    #[test]
    fn scoped_staged_does_not_treat_a_missing_head_object_as_unborn() {
        let (_dir, repo) = repo("scoped-invalid-head");
        let git_dir = repo.cwd.join(".git");
        std::fs::write(git_dir.join("refs/heads/main"), "0000000000000000000000000000000000000001\n").unwrap();
        let error = resolve_commit(&repo, "HEAD").unwrap_err();
        assert_eq!(load_scoped_diff(&repo, &DiffScope::Staged).unwrap_err(), error);
    }

    #[test]
    fn scoped_commit_and_branch_compare_the_expected_trees() {
        let (_dir, repo) = repo("scoped-history");
        std::fs::write(repo.cwd.join("initial.txt"), "first\n").unwrap();
        commit(&repo);
        let first = load_scoped_diff(&repo, &DiffScope::Commit { sha: "HEAD".into() }).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].hunks[0].lines[0].text, "first");
        assert_eq!((first[0].added, first[0].removed), (1, 0));
        git(&repo, &["switch", "-qc", "topic"]).unwrap();
        std::fs::write(repo.cwd.join("topic.txt"), "branch change\n").unwrap();
        commit(&repo);
        let normal = load_scoped_diff(&repo, &DiffScope::Commit { sha: "HEAD".into() }).unwrap();
        assert_eq!(normal.len(), 1);
        assert_eq!(normal[0].path, Path::new("topic.txt"));
        git(&repo, &["switch", "-q", "main"]).unwrap();
        std::fs::write(repo.cwd.join("base-only.txt"), "second branch\n").unwrap();
        commit(&repo);
        git(&repo, &["switch", "-q", "topic"]).unwrap();
        let branch = load_scoped_diff(&repo, &DiffScope::Branch { base: "main".into() }).unwrap();
        assert_eq!(branch, normal);
        assert_eq!(branch_diff_counts(&repo, "main").unwrap(), (1, 1));
        for scope in [DiffScope::Commit { sha: "--help".into() }, DiffScope::Branch { base: "--all".into() }] {
            assert!(load_scoped_diff(&repo, &scope).is_err());
        }
    }

    #[test]
    fn scoped_search_returns_all_hits_in_file_hunk_line_order() {
        let first = parse_patch("first.txt".into(), false,
            "@@ -4,2 +7,2 @@\n-照合 Match\n+照合 mAtCh match\n same\n@@ -20 +23 @@\n-other\n+照合 MATCH\n");
        let second = parse_patch("second.txt".into(), true, "@@ -2 +0,0 @@\n-照合 match\n");
        let files = vec![first, second];
        let hits = search_diff_files(&files, "  照合 MaTcH ");
        assert_eq!(hits.iter().map(|hit| (hit.file_index, hit.hunk_index, hit.line_index, hit.line_number)).collect::<Vec<_>>(),
            [(0, 0, 0, Some(4)), (0, 0, 1, Some(7)), (0, 1, 1, Some(23)), (1, 0, 0, Some(2))]);
        assert_eq!(hits[1].preview, "照合 mAtCh match");
        assert_eq!(hits[3].path, Path::new("second.txt"));
        assert!(search_diff_files(&files, "   ").is_empty());
    }

    #[test]
    fn lists_counts_and_switches_local_branches_without_reverting_changes() {
        let (_dir, repo) = repo("project-git-switch");
        let path = repo.cwd.join("file.txt");
        std::fs::write(&path, "before\n").unwrap();
        commit(&repo);
        switch(&repo, "topic/test", true).unwrap();
        std::fs::write(&path, "after\n").unwrap();
        std::fs::write(repo.cwd.join("untracked"), "new\n").unwrap();

        let info = branches(&repo).unwrap().unwrap();
        assert_eq!(info.current.as_deref(), Some("topic/test"));
        assert_eq!(info.changed, 2);
        assert_eq!(info.local, ["main", "topic/test"]);
        switch(&repo, "main", false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        assert_eq!(branches(&repo).unwrap().unwrap().current.as_deref(), Some("main"));
        assert!(switch(&repo, "missing", false).is_err());
    }

    #[test]
    fn switch_stashes_conflicting_changes_and_restores_them_on_return() {
        let (_dir, repo) = repo("project-git-stash");
        git(&repo, &["config", "user.name", "QA"]).unwrap();
        git(&repo, &["config", "user.email", "qa@example.invalid"]).unwrap();
        let path = repo.cwd.join("file.txt");
        std::fs::write(&path, "before\n").unwrap();
        commit(&repo);
        switch(&repo, "topic", true).unwrap();
        std::fs::write(&path, "topic\n").unwrap();
        commit(&repo);
        switch(&repo, "main", false).unwrap();
        std::fs::write(&path, "dirty\n").unwrap();
        std::fs::write(repo.cwd.join("untracked"), "new\n").unwrap();

        switch(&repo, "topic", false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "topic\n");
        assert!(!repo.cwd.join("untracked").exists());
        switch(&repo, "main", false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "dirty\n");
        assert!(repo.cwd.join("untracked").exists());
        assert!(git(&repo, &["stash", "list"]).unwrap().is_empty());
        assert_eq!(rename_branch(&repo, "topic", "main").unwrap(), "main-1");
        assert!(!is_published(&repo, "main"));
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        assert!(is_published(&repo, "main"));
        assert!(!is_published(&repo, "main-1"));
    }

    #[test]
    fn wsl_git_argv_keeps_the_distro_cwd_and_arguments_separate() {
        let repo = ProjectDirectory::new(
            std::path::Path::new("/home/user/a folder"),
            Location::Wsl { distro: "Ubuntu".into() },
        ).unwrap();
        let command = launch(&repo, "git", &["switch", "--no-guess", "--", "topic"], HostOs::Windows).unwrap();
        assert_eq!(command.program, "wsl.exe");
        assert_eq!(&command.args[..7], ["-d", "Ubuntu", "--cd", "/home/user/a folder", "--exec", "bash", "-lc"]);
        assert_eq!(&command.args[command.args.len() - 5..], ["git", "switch", "--no-guess", "--", "topic"]);
        assert!(command.cwd.is_none());
    }

    #[test]
    fn groups_staged_unstaged_deleted_and_untracked_with_numbered_hunks() {
        let (_dir, repo) = repo("project-git-diff");
        let nested = repo.cwd.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let name = nested.join("日本 語.rs");
        std::fs::write(&name, "line 1\nold\nline 3\n").unwrap();
        std::fs::write(repo.cwd.join("delete.txt"), "gone\n").unwrap();
        commit(&repo);
        std::fs::write(&name, "line 1\nstaged\nline 3\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        std::fs::write(&name, "line 1\nfinal\nline 3\n").unwrap();
        std::fs::remove_file(repo.cwd.join("delete.txt")).unwrap();
        std::fs::write(repo.cwd.join("untracked.txt"), "new\n").unwrap();

        let root = branches(&repo).unwrap().unwrap().root;
        let diff = refresh(&repo, true, &[]).unwrap().unwrap().diff.unwrap().unwrap();
        assert_eq!(diff.files.len(), 3, "{:?}", diff.files);
        assert_eq!(diff.watch, HashSet::from([root.clone(), root.join(".git")]));
        assert!(diff.files[0].deleted);
        assert_eq!(diff.files[0].removed, 1);
        let change = &diff.files[1];
        assert_eq!(change.path, PathBuf::from("nested").join("日本 語.rs"));
        assert_eq!((change.added, change.removed), (1, 1));
        let lines = &change.hunks[0].lines;
        assert_eq!((lines[1].old, lines[1].new, lines[1].mark, lines[1].text.as_str()), (Some(2), None, '-', "old"));
        assert_eq!((lines[2].old, lines[2].new, lines[2].mark, lines[2].text.as_str()), (None, Some(2), '+', "final"));
        assert_eq!(diff.files[2].path, PathBuf::from("untracked.txt"));
        assert!(diff.files[2].untracked);
        assert!(diff.files[2].hunks.is_empty());
        assert_eq!(untracked_patch(&repo, &diff.files[2].path).result.unwrap().added, 1);
    }

    #[test]
    fn whitespace_only_changes_become_context_and_split_rows_pair_up() {
        let line = |old, new, mark, text: &str| Line { old, new, mark, text: text.into() };
        let file = FileDiff {
            path: "a.rs".into(), deleted: false, untracked: false, added: 3, removed: 2, summary: Vec::new(),
            hunks: vec![
                Hunk { header: "@@ -1,2 +1,2 @@".into(), lines: vec![
                    line(Some(1), None, '-', "  a  b"), line(None, Some(1), '+', "a b"),
                    line(Some(2), Some(2), ' ', "x"),
                ] },
                Hunk { header: "@@ -5,2 +5,3 @@".into(), lines: vec![
                    line(Some(5), None, '-', "old"), line(None, Some(5), '+', "new"),
                    line(None, Some(6), '+', "more"),
                ] },
            ],
        };
        let shown = ignore_whitespace(&file);
        assert_eq!(shown.hunks.len(), 1);
        assert_eq!((shown.added, shown.removed), (2, 1));
        assert_eq!(shown.hunks[0].header, "@@ -5,2 +5,3 @@");
        let first = ignore_whitespace(&FileDiff { hunks: vec![Hunk { header: "h".into(), lines: file.hunks[0].lines.iter().map(|l| line(l.old, l.new, l.mark, &l.text)).collect() }], ..file });
        assert!(first.hunks.is_empty());
        let rows = split_rows(&shown.hunks[0].lines);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0.unwrap().text, "old");
        assert_eq!(rows[0].1.unwrap().text, "new");
        assert!(rows[1].0.is_none());
        assert_eq!(rows[1].1.unwrap().text, "more");
    }

    #[test]
    fn unborn_git_branch_has_a_diff_for_empty_and_staged_files() {
        let (_dir, repo) = repo("project-git-unborn");
        std::fs::write(repo.cwd.join("staged.rs"), "fn test() {}\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        std::fs::write(repo.cwd.join("empty"), "").unwrap();
        let refresh = refresh(&repo, true, &[]).unwrap().unwrap();
        assert_eq!(refresh.branches.current.as_deref(), Some("main"));
        assert!(!refresh.branches.has_head);
        let diff = refresh.diff.unwrap().unwrap();
        assert_eq!(diff.files.len(), 2);
        assert_eq!(diff.files[0].added, 0);
        assert_eq!(diff.files[1].added, 1);
    }

    #[test]
    fn many_untracked_files_keep_git_calls_and_watches_bounded() {
        let (_dir, repo) = repo("project-git-many");
        let tracked = repo.cwd.join("tracked");
        std::fs::write(&tracked, "before\n").unwrap();
        commit(&repo);
        let first = PathBuf::from("first");
        std::fs::write(repo.cwd.join(&first), "new\n").unwrap();
        let (clean, clean_calls) = count_commands(|| refresh(&repo, true, &[]).unwrap().unwrap());
        let clean = clean.diff.unwrap().unwrap();
        assert_eq!(clean_calls, 4);
        assert_eq!(clean.files.len(), 1);
        assert!(clean.files[0].untracked);

        std::fs::write(&tracked, "after\n").unwrap();
        let (few, few_calls) = count_commands(|| refresh(&repo, true, &[]).unwrap().unwrap());
        let few = few.diff.unwrap().unwrap();
        for index in 0..2_280 {
            let directory = repo.cwd.join("untracked").join(index.to_string());
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("file.txt"), "new\n").unwrap();
        }
        let (many, many_calls) = count_commands(|| refresh(&repo, true, &[]).unwrap().unwrap());
        assert_eq!(many.branches.changed, 2_282);
        let many = many.diff.unwrap().unwrap();
        assert_eq!(many.files.len(), 2_282);
        assert_eq!(many.files.iter().filter(|file| file.untracked).count(), 2_281);
        assert!(many.files.iter().filter(|file| file.untracked).all(|file| file.hunks.is_empty()));
        assert!(many.patches.is_empty());
        assert_eq!(many.watch, few.watch);
        assert_eq!(many.watch.len(), 2);
        assert_eq!((few_calls, many_calls), (5, 5));

        let (loaded, calls) = count_commands(|| untracked_patch(&repo, &first));
        assert_eq!(calls, 2);
        assert_eq!(loaded.result.unwrap().added, 1);
        let mut request = PatchRequest { path: first.clone(), version: loaded.version, open: true };
        let (same, calls) = count_commands(|| refresh(&repo, true, std::slice::from_ref(&request)).unwrap().unwrap());
        assert_eq!(calls, many_calls);
        assert!(matches!(same.diff.unwrap().unwrap().patches.as_slice(), [PatchUpdate::Unchanged]));

        std::fs::write(repo.cwd.join(&first), "new\nsecond line\n").unwrap();
        request.open = false;
        let (changed, calls) = count_commands(|| refresh(&repo, true, std::slice::from_ref(&request)).unwrap().unwrap());
        assert_eq!(calls, many_calls);
        assert!(matches!(changed.diff.unwrap().unwrap().patches.as_slice(), [PatchUpdate::Invalidated]));

        request.open = true;
        let missing = PatchRequest { path: PathBuf::from("missing"), version: request.version.clone(), open: true };
        let (changed, calls) = count_commands(|| refresh(&repo, true, &[missing, request]).unwrap().unwrap());
        assert_eq!(calls, many_calls + 3);
        let diff = changed.diff.unwrap().unwrap();
        assert_eq!(diff.files.len(), 2_282);
        let [PatchUpdate::Loaded(failed), PatchUpdate::Loaded(updated)] = diff.patches.as_slice() else {
            panic!("expected two independent patch results");
        };
        assert!(failed.result.is_err());
        assert_eq!(updated.result.as_ref().unwrap().added, 2);
    }

    #[test]
    fn bulk_untracked_patches_match_git_and_share_an_attribute_lookup() {
        let (_dir, repo) = repo("project-git-untracked");
        let names = ["empty.txt", "line-endings.txt", "trailing.txt"];
        for (name, bytes) in names.into_iter().zip([b"".as_slice(), b"first\r\nsecond\n", b"last"]) {
            std::fs::write(repo.cwd.join(name), bytes).unwrap();
        }
        let original = |name: &str| {
            let mut args = vec!["--no-optional-locks", "diff", "--no-index"];
            args.extend(PATCH_OPTIONS);
            args.extend(["--", "/dev/null"]);
            let patch = project_command(&repo, "git", &args).unwrap()
                .arg(format!("./{name}")).output().unwrap();
            parse_untracked(name.into(), &stdout(patch, true).unwrap())
        };
        let (patches, calls) = count_commands(|| load_untracked_diffs(&repo, names.map(str::as_bytes), &[]));
        assert_eq!(calls, 2);
        assert_eq!(patches, names.map(original));

        std::fs::write(repo.cwd.join(".gitattributes"), "trailing.txt -diff\n").unwrap();
        let binary = untracked_patch(&repo, Path::new("trailing.txt")).result.unwrap();
        assert_eq!(binary, original("trailing.txt"));
        assert_eq!(binary.added, 0);
    }

    #[test]
    fn untracked_text_respects_big_file_threshold() {
        let (_dir, repo) = repo("project-git-big-file");
        let path = Path::new("data.txt");
        std::fs::write(repo.cwd.join(path), "hello\n").unwrap();
        assert_eq!(untracked_patch(&repo, path).result.unwrap().added, 1);
        git(&repo, &["config", "core.bigFileThreshold", "1"]).unwrap();

        let mut args = vec!["diff", "--no-index"];
        args.extend(PATCH_OPTIONS);
        args.extend(["--", "/dev/null", "./data.txt"]);
        let expected = stdout(output(&repo, &args).unwrap(), true).unwrap();
        assert!(String::from_utf8_lossy(&expected).contains("Binary files"));
        let expected = parse_untracked(path.to_owned(), &expected);
        assert_eq!(untracked_patch(&repo, path).result.unwrap(), expected);
        #[cfg(target_os = "linux")]
        {
            let data = run_batch(&repo, "patch", &[(path, "", "force")]).unwrap();
            assert_eq!(read_patch(&mut data.as_slice(), path).unwrap().result.unwrap(), expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_batch_frames_status_and_patches_in_one_launch() {
        let (dir, repo) = repo("project-git-wsl");
        let name = PathBuf::from("new\tfile\n.txt");
        std::fs::create_dir(repo.cwd.join("nested")).unwrap();
        std::fs::write(repo.cwd.join("nested/tracked"), "before\n").unwrap();
        commit(&repo);
        std::fs::write(repo.cwd.join("nested/tracked"), "after\n").unwrap();
        std::fs::write(repo.cwd.join(&name), "first\n").unwrap();
        let nested = ProjectDirectory::new(&repo.cwd.join("nested"), Location::Native).unwrap();
        let trace = dir.path().join(".git/trace.jsonl");
        let batch = |mode, requests: &[(&Path, &str, &str)], expected_git: usize| {
            let (output, launches) = count_commands(|| {
                let mut command = batch_command(if matches!(mode, "patch" | "patches") { &repo } else { &nested }, mode).unwrap();
                command.env("GIT_TRACE2_EVENT", &trace);
                batch_output(command, requests).unwrap()
            });
            assert_eq!(launches, 1);
            let calls = std::fs::read_to_string(&trace).unwrap();
            std::fs::remove_file(&trace).unwrap();
            assert_eq!(calls.lines().filter(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["event"] == "start"
            }).count(), expected_git);
            output
        };
        let branches = parse_refresh(&batch("branches", &[], 4), false, &[]).unwrap().unwrap();
        assert_eq!(branches.branches.changed, 2);
        assert!(branches.diff.is_none());
        let snapshot = parse_refresh(&batch("diff", &[], 5), true, &[]).unwrap().unwrap();
        let diff = snapshot.diff.unwrap().unwrap();
        assert_eq!(diff.files.len(), 2);
        assert_eq!(diff.files[0].removed, 1);
        assert_eq!(diff.files[1].path, name);
        assert!(diff.files[1].untracked && diff.files[1].hunks.is_empty());
        assert!(diff.watch.is_empty());

        let data = batch("patch", &[(name.as_path(), "", "force")], 2);
        let patch = read_patch(&mut data.as_slice(), &name).unwrap();
        assert_eq!(patch.result.unwrap().added, 1);
        assert!(!patch.version.is_empty());
        let data = batch("patches", &[(name.as_path(), "", "force")], 2);
        let bulk_patch = read_patch_data(&mut data.as_slice(), &name).unwrap().unwrap();
        assert_eq!(bulk_patch.added, 1);
        let flow = batch("flow", &[], 2);
        let mut frames = flow.as_slice();
        let status = frame_output(read_frame(&mut frames).unwrap(), false).unwrap();
        assert!(status.split(|byte| *byte == 0).any(|record| record == b"# branch.head main"));
        let git_dir = frame_output(read_frame(&mut frames).unwrap(), false).unwrap();
        assert_eq!(git_path(git_dir.strip_suffix(b"\n").unwrap()), repo.cwd.join(".git"));
        std::fs::write(repo.cwd.join(&name), "first\nsecond\n").unwrap();
        let missing = PathBuf::from("missing");
        let requests = [
            PatchRequest { path: missing, version: patch.version.clone(), open: true },
            PatchRequest { path: name, version: patch.version, open: true },
        ];
        let input = requests.each_ref().map(|request| (request.path.as_path(), request.version.as_str(), "open"));
        let diff = parse_refresh(&batch("diff", &input, 8), true, &requests).unwrap().unwrap().diff.unwrap().unwrap();
        assert_eq!(diff.files.len(), 2);
        let [PatchUpdate::Loaded(failed), PatchUpdate::Loaded(updated)] = diff.patches.as_slice() else {
            panic!("expected two independent patch results");
        };
        assert!(failed.result.is_err());
        assert_eq!(updated.result.as_ref().unwrap().added, 2);

        std::fs::write(repo.cwd.join("nested/tracked"), "before\n").unwrap();
        let snapshot = parse_refresh(&batch("diff", &[], 4), true, &[]).unwrap().unwrap();
        let diff = snapshot.diff.unwrap().unwrap();
        assert_eq!(diff.files.len(), 1);
        assert!(diff.files[0].untracked);
    }

    #[test]
    fn worktree_can_start_from_another_branch_without_switching_the_checkout() {
        let (_dir, repo) = repo("project-git-worktree");
        std::fs::write(repo.cwd.join("file.txt"), "main\n").unwrap();
        commit(&repo);
        switch(&repo, "base", true).unwrap();
        std::fs::write(repo.cwd.join("file.txt"), "base\n").unwrap();
        commit(&repo);
        switch(&repo, "main", false).unwrap();
        let (dir, branch) = crate::agent::delegate::prepare_worktree(
            &repo.location, &repo.cwd, "project git", None, Some("refs/heads/base"),
        ).unwrap();
        assert_ne!(branch, "base");
        assert_eq!(branches(&repo).unwrap().unwrap().current.as_deref(), Some("main"));
        assert_eq!(std::fs::read_to_string(dir.join("file.txt")).unwrap(), "base\n");
    }

    #[test]
    fn parse_diff_keeps_literal_diff_git_lines_and_merges_typechange() {
        let m_raw = concat!(
            ":100644 100644 1111111 2222222 M\0src.txt\0\0",
            "diff --git a/src.txt b/src.txt\n",
            "index 1111111..2222222 100644\n",
            "--- a/src.txt\n",
            "+++ b/src.txt\n",
            "@@ -1 +1,2 @@\n",
            " ok\n",
            "+diff --git a/fake b/fake\n",
        );
        let m_files = parse_diff(m_raw.as_bytes());
        assert_eq!(m_files.len(), 1);
        assert_eq!(m_files[0].path, PathBuf::from("src.txt"));
        assert_eq!(m_files[0].added, 1);

        let t_raw = concat!(
            ":100644 120000 1111111 2222222 T\0link.txt\0\0",
            "diff --git a/link.txt b/link.txt\n",
            "deleted file mode 100644\n",
            "index 1111111..0000000\n",
            "--- a/link.txt\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-old\n",
            "diff --git a/link.txt b/link.txt\n",
            "new file mode 120000\n",
            "index 0000000..2222222\n",
            "--- /dev/null\n",
            "+++ b/link.txt\n",
            "@@ -0,0 +1 @@\n",
            "+target\n",
        );
        let t_files = parse_diff(t_raw.as_bytes());
        assert_eq!(t_files.len(), 1);
        assert_eq!(t_files[0].path, PathBuf::from("link.txt"));
        assert_eq!(t_files[0].removed, 1);
        assert_eq!(t_files[0].added, 1);
    }
}
