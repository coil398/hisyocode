//! Git commands and working-tree patches for the active project.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Output;

use crate::agent::location::{self, CommandSpec, HostOs, LaunchSpec, Location};
use crate::project_files::{filesystem_root, git_path, parse_porcelain};
use crate::terminal::ProjectDirectory;

pub(crate) fn launch(project: &ProjectDirectory, program: &str, args: &[&str], host: HostOs) -> Result<LaunchSpec, String> {
    let spec = CommandSpec {
        program: program.into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: Some(project.cwd.to_string_lossy().into_owned()),
        env: vec![
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("LC_ALL".into(), "C".into()),
            ("GH_PROMPT_DISABLED".into(), "1".into()),
        ],
    };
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
    // Also checks that the requested distro is local when running inside WSL.
    filesystem_root(project)?;
    let launch = launch(project, program, args, HostOs::current())?;
    let mut command = crate::sys::cmd(&launch.program);
    location::apply_to_command(&launch, &mut command);
    command.output().map_err(|err| err.to_string())
}

fn stdout(output: Output, change_is_success: bool) -> Result<Vec<u8>, String> {
    if output.status.success() || (change_is_success && output.status.code() == Some(1)) {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(if stderr.is_empty() { format!("git: {}", output.status) } else { stderr })
}

pub(crate) fn git(project: &ProjectDirectory, args: &[&str]) -> Result<Vec<u8>, String> {
    stdout(output(project, args)?, false)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Branches {
    pub current: Option<String>,
    pub local: Vec<String>,
    pub changed: usize,
    pub has_head: bool,
    pub root: PathBuf,
}

pub fn branches(project: &ProjectDirectory) -> Result<Option<Branches>, String> {
    let root = match git(project, &["rev-parse", "--show-toplevel"]) {
        Ok(root) => git_path(root.strip_suffix(b"\n").unwrap_or(&root)),
        Err(err) if err.contains("not a git repository") => return Ok(None),
        Err(err) => return Err(err),
    };
    let repo = ProjectDirectory::new(&root, project.location.clone())?;
    let current = String::from_utf8_lossy(&git(&repo, &["branch", "--show-current"])?).trim().to_owned();
    let local = String::from_utf8_lossy(&git(&repo, &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads/"])?)
        .lines().map(str::to_owned).collect();
    let changed = parse_porcelain(&git(&repo, &["status", "--porcelain", "-z", "-uall"])?, b"").len();
    let has_head = output(&repo, &["rev-parse", "--verify", "--quiet", "HEAD"])?.status.success();
    Ok(Some(Branches { current: (!current.is_empty()).then_some(current), local, changed, has_head, root }))
}

pub fn switch(project: &ProjectDirectory, name: &str, create: bool) -> Result<(), String> {
    let started = std::time::Instant::now();
    let result = if create {
        git(project, &["switch", "-c", name])
    } else {
        git(project, &["switch", "--no-guess", "--", name])
    };
    crate::dlog::kv("project_git.switch", &[
        ("branch", name), ("create", &create.to_string()),
        ("ok", &result.is_ok().to_string()), ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    result.map(drop)
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub path: PathBuf,
    pub deleted: bool,
    pub added: usize,
    pub removed: usize,
    pub hunks: Vec<Hunk>,
    pub summary: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<Line>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Line {
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub mark: char,
    pub text: String,
}

fn parse_patch(path: PathBuf, deleted: bool, patch: &str) -> FileDiff {
    let mut file = FileDiff { path, deleted, added: 0, removed: 0, hunks: Vec::new(), summary: Vec::new() };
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
        } else if ["Binary files ", "old mode ", "new mode ", "rename from ", "rename to "]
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
                starts.push(offset);
            }
        }
        offset += line.len();
    }
    if starts.is_empty() {
        return Vec::new();
    }
    let mut blocks = Vec::with_capacity(starts.len());
    for i in 0..starts.len() {
        let start = starts[i] + "diff --git ".len();
        let end = starts.get(i + 1).copied().unwrap_or(patch.len());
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

pub struct WorkingDiff {
    pub files: Vec<FileDiff>,
    pub watch: HashSet<PathBuf>,
}

pub fn working_diff(project: &ProjectDirectory, branches: &Branches) -> Result<WorkingDiff, String> {
    let repo = ProjectDirectory::new(&branches.root, project.location.clone())?;
    let root = filesystem_root(&repo)?;
    let empty;
    let head = if branches.has_head {
        "HEAD"
    } else {
        empty = String::from_utf8_lossy(&git(&repo, &["hash-object", "-t", "tree", "--stdin"])?).trim().to_owned();
        &empty
    };
    let options = ["--no-ext-diff", "--no-textconv", "--no-color", "--no-indent-heuristic"];
    let mut args = vec!["diff", "--raw", "-z", "--patch", "--find-renames", "--ignore-submodules=none"];
    args.extend(options);
    args.extend([head, "--", "."]);
    let mut files = parse_diff(&git(&repo, &args)?);
    let paths = git(&repo, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
    let untracked = git(&repo, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    for name in untracked.split(|byte| *byte == 0).filter(|name| !name.is_empty()) {
        let path = git_path(name);
        let label = format!("./{}", path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"));
        let mut args = vec!["diff", "--no-index"];
        args.extend(options);
        args.extend(["--", "/dev/null", &label]);
        let patch = stdout(output(&repo, &args)?, true)?;
        files.push(parse_patch(path, false, &String::from_utf8_lossy(&patch)));
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut watch = HashSet::from([root.clone()]);
    for path in paths.split(|byte| *byte == 0).filter(|name| !name.is_empty()) {
        for parent in git_path(path).ancestors().skip(1) {
            let full = root.join(parent);
            if watch.contains(&full) {
                break;
            }
            if full.is_dir() {
                watch.insert(full);
            }
        }
    }
    let git_dir = git(&repo, &["rev-parse", "--absolute-git-dir"])?;
    let mut git_dir = git_path(git_dir.strip_suffix(b"\n").unwrap_or(&git_dir));
    if let Ok(path) = ProjectDirectory::new(&git_dir, repo.location.clone())
        .and_then(|project| filesystem_root(&project))
    {
        git_dir = path;
    }
    watch.insert(git_dir);
    Ok(WorkingDiff { files, watch })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> ProjectDirectory {
        let cwd = std::env::temp_dir().join(name);
        std::fs::create_dir(&cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        git(&project, &["init", "-q", "-b", "main"]).unwrap();
        project
    }

    fn commit(project: &ProjectDirectory) {
        git(project, &["add", "."]).unwrap();
        git(project, &["-c", "user.name=QA", "-c", "user.email=qa@example.invalid",
            "commit", "-qm", "fixture"]).unwrap();
    }

    #[test]
    fn lists_counts_and_switches_local_branches_without_reverting_changes() {
        let repo = repo("project-git-switch");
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
        let repo = repo("project-git-diff");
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

        let info = branches(&repo).unwrap().unwrap();
        let diff = working_diff(&repo, &info).unwrap();
        assert_eq!(diff.files.len(), 3, "{:?}", diff.files);
        assert!(diff.watch.contains(&nested));
        assert!(diff.files[0].deleted);
        assert_eq!(diff.files[0].removed, 1);
        let change = &diff.files[1];
        assert_eq!(change.path, PathBuf::from("nested").join("日本 語.rs"));
        assert_eq!((change.added, change.removed), (1, 1));
        let lines = &change.hunks[0].lines;
        assert_eq!((lines[1].old, lines[1].new, lines[1].mark, lines[1].text.as_str()), (Some(2), None, '-', "old"));
        assert_eq!((lines[2].old, lines[2].new, lines[2].mark, lines[2].text.as_str()), (None, Some(2), '+', "final"));
        assert_eq!(diff.files[2].path, PathBuf::from("untracked.txt"));
        assert_eq!(diff.files[2].added, 1);
    }

    #[test]
    fn unborn_git_branch_has_a_diff_for_empty_and_staged_files() {
        let repo = repo("project-git-unborn");
        std::fs::write(repo.cwd.join("staged.rs"), "fn test() {}\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        std::fs::write(repo.cwd.join("empty"), "").unwrap();
        let info = branches(&repo).unwrap().unwrap();
        assert_eq!(info.current.as_deref(), Some("main"));
        assert!(!info.has_head);
        let diff = working_diff(&repo, &info).unwrap();
        assert_eq!(diff.files.len(), 2);
        assert_eq!(diff.files[0].added, 0);
        assert_eq!(diff.files[1].added, 1);
    }

    #[test]
    fn worktree_can_start_from_another_branch_without_switching_the_checkout() {
        let repo = repo("project-git-worktree");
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
