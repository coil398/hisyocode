//! 作業フォルダの同期（pull・push）、競合・リベース途中の片づけ、コミット履歴、cherry-pick・revert、blame。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::location::{HostOs, Location};
use crate::project_files::git_path;
use crate::project_git::{self, git, FileDiff};
use crate::terminal::ProjectDirectory;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

impl Operation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "マージ",
            Self::Rebase => "リベース",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowState {
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub operation: Option<Operation>,
    pub conflicts: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Pull,
    Sync,
    Continue,
    Abort,
    CherryPick { sha: String },
    Revert { sha: String },
    KeepDefaultFresh,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<String>,
    pub author: String,
    pub time: i64,
    pub refs: Vec<String>,
    pub subject: String,
    pub graph: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameLine {
    pub sha: String,
    pub author: String,
    pub time: i64,
    pub summary: String,
}

impl BlameLine {
    pub fn committed(&self) -> bool {
        self.sha.bytes().any(|byte| byte != b'0')
    }
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn host_path(project: &ProjectDirectory, linux: &Path) -> Result<PathBuf, String> {
    if let Location::Wsl { distro } = &project.location {
        if HostOs::current() == HostOs::Windows {
            return crate::agent::location::wsl_unc(&linux.to_string_lossy(), distro)
                .map(PathBuf::from)
                .map_err(|error| error.to_string());
        }
    }
    Ok(linux.to_path_buf())
}

fn git_dir(project: &ProjectDirectory) -> Result<PathBuf, String> {
    let dir = git(project, &["rev-parse", "--absolute-git-dir"])?;
    host_path(project, &git_path(dir.strip_suffix(b"\n").unwrap_or(&dir)))
}

fn operation_in(dir: &Path) -> Option<Operation> {
    if dir.join("rebase-merge").exists() || dir.join("rebase-apply").exists() {
        Some(Operation::Rebase)
    } else if dir.join("MERGE_HEAD").exists() {
        Some(Operation::Merge)
    } else if dir.join("CHERRY_PICK_HEAD").exists() {
        Some(Operation::CherryPick)
    } else if dir.join("REVERT_HEAD").exists() {
        Some(Operation::Revert)
    } else {
        None
    }
}

/// `git status --porcelain=v2 --branch -z` の出力から追跡先・先行遅れ・競合ファイルを読む。
fn parse_status(bytes: &[u8]) -> FlowState {
    let mut state = FlowState::default();
    for record in bytes.split(|byte| *byte == 0).filter(|record| !record.is_empty()) {
        let line = String::from_utf8_lossy(record);
        if let Some(upstream) = line.strip_prefix("# branch.upstream ") {
            state.upstream = Some(upstream.to_owned());
        } else if let Some(counts) = line.strip_prefix("# branch.ab ") {
            let mut words = counts.split_ascii_whitespace();
            let number = |word: Option<&str>, sign: char| {
                word.and_then(|word| word.strip_prefix(sign)).and_then(|n| n.parse().ok()).unwrap_or(0)
            };
            state.ahead = number(words.next(), '+');
            state.behind = number(words.next(), '-');
        } else if line.starts_with("u ") {
            if let Some(path) = line.splitn(11, ' ').nth(10) {
                state.conflicts.push(PathBuf::from(path));
            }
        }
    }
    state
}

pub fn state(project: &ProjectDirectory) -> Result<FlowState, String> {
    let status = git(project, &["status", "--porcelain=v2", "--branch", "-z", "-uno"])?;
    let mut state = parse_status(&status);
    state.operation = operation_in(&git_dir(project)?);
    if state.operation.is_none() {
        state.conflicts.clear();
    }
    Ok(state)
}

fn short_error(error: String) -> String {
    let conflict = error.contains("CONFLICT") || error.contains("Automatic merge failed")
        || error.contains("could not apply") || error.contains("conflicts");
    if conflict {
        return "競合があります。ファイルを確認してください".into();
    }
    error.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("git が失敗しました").trim().to_owned()
}

fn pull(project: &ProjectDirectory) -> Result<String, String> {
    let state = state(project)?;
    if state.operation.is_some() {
        return Err("途中の操作があります".into());
    }
    if state.upstream.is_none() {
        return Err("追跡先がありません".into());
    }
    let out = git(project, &["pull", "--no-rebase", "--no-edit", "--autostash"])
        .map(text).map_err(short_error)?;
    Ok(if out.contains("Already up to date") { "最新です" } else { "取り込みました" }.into())
}

fn push(project: &ProjectDirectory) -> Result<(), String> {
    if state(project)?.upstream.is_some() {
        git(project, &["push"])
    } else {
        git(project, &["push", "-u", "origin", "HEAD"])
    }
    .map(drop)
    .map_err(short_error)
}

fn sync(project: &ProjectDirectory) -> Result<String, String> {
    if state(project)?.upstream.is_none() {
        return push(project).map(|()| "送信しました".into());
    }
    let pulled = pull(project)?;
    push(project)?;
    Ok(if pulled == "最新です" { "同期しました".into() } else { pulled })
}

fn default_branch(project: &ProjectDirectory) -> Option<String> {
    let head = git(project, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).ok().map(text)?;
    head.strip_prefix("origin/").map(str::to_owned)
}

/// ブランチを取り出している作業フォルダ。
fn checkout_of(project: &ProjectDirectory, branch: &str) -> Result<Option<PathBuf>, String> {
    let raw = text(git(project, &["worktree", "list", "--porcelain"])?);
    Ok(worktree_of(&raw, branch))
}

fn worktree_of(raw: &str, branch: &str) -> Option<PathBuf> {
    let wanted = format!("branch refs/heads/{branch}");
    raw.split("\n\n").find(|block| block.lines().any(|line| line == wanted)).and_then(|block| {
        block.lines().find_map(|line| line.strip_prefix("worktree ")).map(PathBuf::from)
    })
}

fn keep_default_fresh(project: &ProjectDirectory) -> Result<String, String> {
    let default = default_branch(project).ok_or("既定ブランチがありません")?;
    git(project, &["fetch", "--prune", "origin"]).map_err(short_error)?;
    let current = text(git(project, &["branch", "--show-current"])?);
    if current == default {
        let state = state(project)?;
        let clean = text(git(project, &["status", "--porcelain", "-uno"])?).is_empty();
        if state.operation.is_none() && clean && state.behind > 0 && state.ahead == 0 {
            git(project, &["merge", "--ff-only", "@{u}"]).map_err(short_error)?;
            return Ok("最新にしました".into());
        }
        return Ok(String::new());
    }
    // 別の作業フォルダに取り出されているときは、そこが clean で早送りできるときだけ進む。
    if let Some(dir) = checkout_of(project, &default)? {
        let dir = dir.to_string_lossy().into_owned();
        let clean = text(git(project, &["-C", &dir, "status", "--porcelain", "-uno"])?).is_empty();
        let merging = git(project, &["-C", &dir, "rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok();
        let behind = git(project, &["-C", &dir, "rev-list", "--count", "HEAD..@{u}"]).map(text).unwrap_or_default();
        if clean && !merging && !matches!(behind.as_str(), "" | "0") && git(project, &["-C", &dir, "merge", "--ff-only", "@{u}"]).is_ok() {
            return Ok("最新にしました".into());
        }
        return Ok(String::new());
    }
    // 取り出していないブランチは、早送りできるときだけ進む。
    let spec = format!("{default}:{default}");
    git(project, &["fetch", "origin", &spec]).map_err(short_error)?;
    Ok(String::new())
}

fn valid_sha(sha: &str) -> bool {
    (7..=40).contains(&sha.len()) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_merge(project: &ProjectDirectory, sha: &str) -> Result<bool, String> {
    Ok(text(git(project, &["rev-list", "--parents", "-n", "1", sha])?).split_whitespace().count() > 2)
}

const NO_EDITOR: [&str; 2] = ["-c", "core.editor=true"];

fn operation_args(operation: Operation, verb: &'static str) -> Vec<&'static str> {
    let command = match operation {
        Operation::Merge => "merge",
        Operation::Rebase => "rebase",
        Operation::CherryPick => "cherry-pick",
        Operation::Revert => "revert",
    };
    NO_EDITOR.into_iter().chain([command, verb]).collect()
}

fn has_markers(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|bytes| {
        String::from_utf8_lossy(&bytes).lines().any(|line| {
            line.starts_with("<<<<<<< ") || line.starts_with(">>>>>>> ")
        })
    })
}

fn continue_operation(project: &ProjectDirectory) -> Result<String, String> {
    let state = state(project)?;
    let operation = state.operation.ok_or("途中の操作がありません")?;
    let top = git(project, &["rev-parse", "--show-toplevel"])?;
    let top = host_path(project, &git_path(top.strip_suffix(b"\n").unwrap_or(&top)))?;
    let remaining: Vec<_> = state.conflicts.iter()
        .filter(|path| has_markers(&top.join(path)))
        .map(|path| path.display().to_string()).collect();
    if !remaining.is_empty() {
        return Err(format!("競合が残っています: {}", remaining.join("、")));
    }
    for path in &state.conflicts {
        git(project, &["add", "--", &path.to_string_lossy()])?;
    }
    let args = operation_args(operation, "--continue");
    match git(project, &args) {
        Ok(_) => Ok("続行しました".into()),
        Err(error) => {
            let again = self::state(project)?;
            if again.operation.is_some() && !again.conflicts.is_empty() {
                Err("競合があります。ファイルを確認してください".into())
            } else {
                Err(short_error(error))
            }
        }
    }
}

pub fn run(project: &ProjectDirectory, action: &Action) -> Result<String, String> {
    let started = std::time::Instant::now();
    let result = match action {
        Action::Pull => pull(project),
        Action::Sync => sync(project),
        Action::Continue => continue_operation(project),
        Action::Abort => {
            let operation = state(project)?.operation.ok_or("途中の操作がありません")?;
            git(project, &operation_args(operation, "--abort")).map(|_| "中止しました".into()).map_err(short_error)
        }
        Action::CherryPick { sha } | Action::Revert { sha } => {
            if !valid_sha(sha) {
                return Err("コミットを確認してください".into());
            }
            let revert = matches!(action, Action::Revert { .. });
            let mut args = vec![if revert { "revert" } else { "cherry-pick" }];
            if revert {
                args.push("--no-edit");
            }
            if is_merge(project, sha)? {
                args.extend(["-m", "1"]);
            }
            args.push(sha);
            git(project, &args)
                .map(|_| if revert { "取り消しました" } else { "取り込みました" }.into())
                .map_err(short_error)
        }
        Action::KeepDefaultFresh => keep_default_fresh(project),
    };
    crate::dlog::kv("git_flow.run", &[
        ("action", match action {
            Action::Pull => "pull",
            Action::Sync => "sync",
            Action::Continue => "continue",
            Action::Abort => "abort",
            Action::CherryPick { .. } => "cherry-pick",
            Action::Revert { .. } => "revert",
            Action::KeepDefaultFresh => "keep-default-fresh",
        }),
        ("ok", &result.is_ok().to_string()),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    result
}

const FIELD: char = '\u{1f}';
const RECORD: char = '\u{1e}';

fn parse_log(raw: &str) -> Vec<Commit> {
    raw.split(RECORD).filter_map(|record| {
        let record = record.trim_start_matches('\n');
        let mut fields = record.split(FIELD);
        let sha = fields.next().filter(|sha| !sha.is_empty())?.to_owned();
        let parents = fields.next()?.split_ascii_whitespace().map(str::to_owned).collect();
        let author = fields.next()?.to_owned();
        let time = fields.next()?.parse().ok()?;
        let refs = fields.next()?.split(", ").filter(|name| !name.is_empty())
            .map(|name| name.strip_prefix("HEAD -> ").unwrap_or(name).to_owned()).collect();
        let subject = fields.next()?.to_owned();
        Some(Commit { sha, parents, author, time, refs, subject, graph: String::new() })
    }).collect()
}

/// 表示順のコミットにレーンを割り当て、`●` と `│` の並びを `graph` に入れる。
fn draw_graph(commits: &mut [Commit]) {
    let mut lanes: Vec<Option<String>> = Vec::new();
    for commit in commits {
        let node = lanes.iter().position(|lane| lane.as_deref() == Some(&commit.sha)).unwrap_or_else(|| {
            lanes.iter().position(Option::is_none).unwrap_or_else(|| {
                lanes.push(None);
                lanes.len() - 1
            })
        });
        let cells: Vec<&str> = lanes.iter().enumerate().map(|(index, lane)| {
            if index == node { "●" } else if lane.is_some() { "│" } else { " " }
        }).collect();
        commit.graph = cells.join(" ");
        for (index, lane) in lanes.iter_mut().enumerate() {
            if index != node && lane.as_deref() == Some(&commit.sha) {
                *lane = None;
            }
        }
        lanes[node] = commit.parents.first().cloned();
        for parent in commit.parents.iter().skip(1) {
            if lanes.iter().any(|lane| lane.as_deref() == Some(parent)) {
                continue;
            }
            match lanes.iter().position(Option::is_none) {
                Some(free) => lanes[free] = Some(parent.clone()),
                None => lanes.push(Some(parent.clone())),
            }
        }
        while lanes.last().is_some_and(Option::is_none) {
            lanes.pop();
        }
    }
}

pub fn log(project: &ProjectDirectory, limit: usize) -> Result<Vec<Commit>, String> {
    let limit = limit.to_string();
    let format = format!("--format=%H{FIELD}%P{FIELD}%an{FIELD}%at{FIELD}%D{FIELD}%s{RECORD}");
    let out = git(project, &[
        "log", "--topo-order", "--decorate=short", "--branches", "--tags", "HEAD", "-n", &limit, &format,
    ]);
    let out = match out {
        Ok(out) => out,
        // コミットのないリポジトリ。
        Err(error) if error.contains("does not have any commits") || error.contains("bad default revision") => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut commits = parse_log(&String::from_utf8_lossy(&out));
    draw_graph(&mut commits);
    Ok(commits)
}

pub fn commit_files(project: &ProjectDirectory, sha: &str) -> Result<Vec<FileDiff>, String> {
    if !valid_sha(sha) {
        return Err("コミットを確認してください".into());
    }
    let parent = format!("{sha}^");
    let from = match git(project, &["rev-parse", "--verify", "--quiet", &parent]) {
        Ok(from) if !from.is_empty() => text(from),
        _ => text(git(project, &["hash-object", "-t", "tree", "--stdin"])?),
    };
    project_git::commit_diff(project, &from, sha, None)
}

fn parse_blame(raw: &str) -> Vec<BlameLine> {
    let mut known: HashMap<String, BlameLine> = HashMap::new();
    let mut lines = Vec::new();
    let mut current: Option<String> = None;
    for line in raw.lines() {
        if line.starts_with('\t') {
            if let Some(info) = current.take().and_then(|sha| known.get(&sha)) {
                lines.push(info.clone());
            }
            continue;
        }
        let mut words = line.split(' ');
        let first = words.next().unwrap_or_default();
        if first.len() == 40 && first.bytes().all(|byte| byte.is_ascii_hexdigit()) && words.next().is_some() {
            known.entry(first.to_owned()).or_insert_with(|| BlameLine {
                sha: first.to_owned(), author: String::new(), time: 0, summary: String::new(),
            });
            current = Some(first.to_owned());
        } else if let Some(sha) = &current {
            let Some(info) = known.get_mut(sha) else { continue };
            if let Some(value) = line.strip_prefix("author ") {
                info.author = value.to_owned();
            } else if let Some(value) = line.strip_prefix("author-time ") {
                info.time = value.parse().unwrap_or(0);
            } else if let Some(value) = line.strip_prefix("summary ") {
                info.summary = value.to_owned();
            }
        }
    }
    lines
}

/// `path` はリポジトリ直下からの相対パス。行ごとの作者・日時・コミットを返す。
pub fn blame(project: &ProjectDirectory, path: &Path) -> Result<Vec<BlameLine>, String> {
    let relative = path.to_string_lossy().replace('\\', "/");
    let out = git(project, &["blame", "--porcelain", "--", &relative])?;
    Ok(parse_blame(&String::from_utf8_lossy(&out)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn finds_the_worktree_holding_a_branch() {
        let raw = "worktree /repo\nHEAD aaa\nbranch refs/heads/main\n\nworktree /repo/wt\nHEAD bbb\nbranch refs/heads/hisyocode/x";
        assert_eq!(worktree_of(raw, "main"), Some(PathBuf::from("/repo")));
        assert_eq!(worktree_of(raw, "dev"), None);
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git").current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn repo() -> (tempfile::TempDir, ProjectDirectory) {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["config", "user.name", "t"]);
        run_git(dir.path(), &["config", "user.email", "t@example.com"]);
        let project = ProjectDirectory::new(dir.path(), Location::Native).unwrap();
        (dir, project)
    }

    fn commit(dir: &Path, file: &str, body: &str, message: &str) {
        std::fs::write(dir.join(file), body).unwrap();
        run_git(dir, &["add", file]);
        run_git(dir, &["commit", "-q", "-m", message]);
    }

    #[test]
    fn default_branch_held_by_another_worktree_is_reported_only_when_it_moves() {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin.git");
        std::fs::create_dir(&origin).unwrap();
        run_git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        let main = root.path().join("main");
        run_git(root.path(), &["clone", "-q", origin.to_str().unwrap(), "main"]);
        commit(&main, "a.txt", "1\n", "first");
        run_git(&main, &["push", "-q", "-u", "origin", "main"]);
        run_git(&main, &["remote", "set-head", "origin", "main"]);
        let work = root.path().join("work");
        run_git(&main, &["worktree", "add", "-q", "-b", "topic", work.to_str().unwrap()]);
        let project = ProjectDirectory::new(&work, Location::Native).unwrap();
        assert_eq!(keep_default_fresh(&project).unwrap(), "");

        let other = root.path().join("other");
        run_git(root.path(), &["clone", "-q", origin.to_str().unwrap(), "other"]);
        commit(&other, "a.txt", "2\n", "second");
        run_git(&other, &["push", "-q", "origin", "main"]);
        assert_eq!(keep_default_fresh(&project).unwrap(), "最新にしました");
        assert_eq!(keep_default_fresh(&project).unwrap(), "");
    }

    #[test]
    fn status_parse_reads_counts_and_conflicts() {
        let raw = b"# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -3\0u UU N... 100644 100644 100644 100644 a b c dir/a file.txt\0";
        let state = parse_status(raw);
        assert_eq!(state.upstream.as_deref(), Some("origin/main"));
        assert_eq!((state.ahead, state.behind), (2, 3));
        assert_eq!(state.conflicts, vec![PathBuf::from("dir/a file.txt")]);
    }

    #[test]
    fn graph_places_merges_on_lanes() {
        let commit = |sha: &str, parents: &[&str]| Commit {
            sha: sha.into(), parents: parents.iter().map(|p| (*p).into()).collect(),
            author: String::new(), time: 0, refs: Vec::new(), subject: String::new(), graph: String::new(),
        };
        let mut commits = vec![commit("m", &["a", "b"]), commit("a", &["r"]), commit("b", &["r"]), commit("r", &[])];
        draw_graph(&mut commits);
        let graphs: Vec<_> = commits.iter().map(|c| c.graph.as_str()).collect();
        assert_eq!(graphs, ["●", "● │", "│ ●", "● │"]);
    }

    #[test]
    fn log_lists_commits_with_refs() {
        let (dir, project) = repo();
        commit(dir.path(), "a.txt", "1\n", "first");
        commit(dir.path(), "a.txt", "2\n", "second");
        run_git(dir.path(), &["tag", "v1"]);
        let commits = log(&project, 50).unwrap();
        assert_eq!(commits.iter().map(|c| c.subject.as_str()).collect::<Vec<_>>(), ["second", "first"]);
        assert!(commits[0].refs.iter().any(|name| name == "main"));
        assert!(commits[0].refs.iter().any(|name| name == "tag: v1"));
        let files = commit_files(&project, &commits[1].sha[..8]).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].added, 1);
    }

    #[test]
    fn cherry_pick_and_revert_apply() {
        let (dir, project) = repo();
        commit(dir.path(), "a.txt", "1\n", "first");
        run_git(dir.path(), &["switch", "-q", "-c", "topic"]);
        commit(dir.path(), "b.txt", "b\n", "add b");
        let sha = log(&project, 1).unwrap().remove(0).sha;
        run_git(dir.path(), &["switch", "-q", "main"]);
        assert_eq!(run(&project, &Action::CherryPick { sha: sha.clone() }).unwrap(), "取り込みました");
        assert!(dir.path().join("b.txt").exists());
        let picked = log(&project, 1).unwrap().remove(0).sha;
        assert_eq!(run(&project, &Action::Revert { sha: picked }).unwrap(), "取り消しました");
        assert!(!dir.path().join("b.txt").exists());
        assert!(run(&project, &Action::Revert { sha: "zz".into() }).is_err());
    }

    #[test]
    fn conflicting_cherry_pick_can_be_continued_or_aborted() {
        let (dir, project) = repo();
        run_git(dir.path(), &["config", "core.autocrlf", "false"]);
        commit(dir.path(), "a.txt", "base\n", "base");
        run_git(dir.path(), &["switch", "-q", "-c", "topic"]);
        commit(dir.path(), "a.txt", "topic\n", "topic edit");
        let sha = log(&project, 1).unwrap().remove(0).sha;
        run_git(dir.path(), &["switch", "-q", "main"]);
        commit(dir.path(), "a.txt", "main\n", "main edit");
        let error = run(&project, &Action::CherryPick { sha: sha.clone() }).unwrap_err();
        assert!(error.contains("競合"), "{error}");
        let state = state(&project).unwrap();
        assert_eq!(state.operation, Some(Operation::CherryPick));
        assert_eq!(state.conflicts, vec![PathBuf::from("a.txt")]);
        let error = run(&project, &Action::Continue).unwrap_err();
        assert!(error.contains("競合が残っています"), "{error}");
        std::fs::write(dir.path().join("a.txt"), "resolved\n").unwrap();
        assert_eq!(run(&project, &Action::Continue).unwrap(), "続行しました");
        assert_eq!(state_after(&project), None);

        run_git(dir.path(), &["switch", "-q", "topic"]);
        run_git(dir.path(), &["switch", "-q", "-c", "other"]);
        commit(dir.path(), "a.txt", "other\n", "other edit");
        let error = run(&project, &Action::CherryPick { sha }).unwrap_err();
        assert!(error.contains("競合"), "{error}");
        assert_eq!(run(&project, &Action::Abort).unwrap(), "中止しました");
        assert_eq!(state_after(&project), None);
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "other\n");
    }

    fn state_after(project: &ProjectDirectory) -> Option<Operation> {
        state(project).unwrap().operation
    }

    #[test]
    fn pull_and_sync_follow_the_upstream() {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin.git");
        run_git(root.path(), &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        let one = root.path().join("one");
        run_git(root.path(), &["clone", "-q", origin.to_str().unwrap(), one.to_str().unwrap()]);
        commit(&one, "a.txt", "1\n", "first");
        run_git(&one, &["push", "-q", "-u", "origin", "main"]);
        let two = root.path().join("two");
        run_git(root.path(), &["clone", "-q", origin.to_str().unwrap(), two.to_str().unwrap()]);
        commit(&two, "b.txt", "2\n", "second");
        run_git(&two, &["push", "-q"]);
        let project = ProjectDirectory::new(&one, Location::Native).unwrap();
        run_git(&one, &["fetch", "-q"]);
        let before = state(&project).unwrap();
        assert_eq!((before.ahead, before.behind), (0, 1));
        assert_eq!(run(&project, &Action::Pull).unwrap(), "取り込みました");
        assert_eq!(run(&project, &Action::Pull).unwrap(), "最新です");
        commit(&one, "c.txt", "3\n", "third");
        assert_eq!(state(&project).unwrap().ahead, 1);
        run(&project, &Action::Sync).unwrap();
        run_git(&two, &["pull", "-q"]);
        assert!(two.join("c.txt").exists());
    }

    #[test]
    fn blame_reports_author_and_commit_per_line() {
        let (dir, project) = repo();
        commit(dir.path(), "a.txt", "one\ntwo\n", "first");
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let lines = blame(&project, Path::new("a.txt")).unwrap();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].committed());
        assert_eq!(lines[0].author, "t");
        assert_eq!(lines[0].summary, "first");
        assert!(!lines[2].committed());
    }
}
