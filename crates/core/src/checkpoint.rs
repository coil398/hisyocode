//! チェックポイントは hidden ref だけを書く。HEAD・ブランチ・index・worktree は動かさない。

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::agent::location::Location;
use crate::session::{CheckpointRef, GitContext, Session, SessionId};
use crate::terminal::ProjectDirectory;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStat {
    pub path: PathBuf,
    pub additions: u64,
    pub deletions: u64,
}

/// `refs/hisyocode/checkpoints/<session>/<turn>`。session は ref の1セグメントに収める。
pub fn ref_name(session: &SessionId, turn: u32) -> String {
    format!(
        "refs/hisyocode/checkpoints/{}/{}",
        sanitize_segment(&session.0),
        turn
    )
}

pub fn save(repo: &Path, session: &SessionId, turn: u32) -> Result<CheckpointRef, String> {
    save_at(
        repo,
        ref_name(session, turn),
        format!("hisyocode checkpoint {turn}"),
    )
}

/// 履歴からターン番号を求めるのは linked worktree のときだけ。
pub fn save_for_turn_if_worktree(
    cwd: &Path, location: &Location, session: &SessionId, turn: impl FnOnce() -> Result<u32, String>,
) {
    let root = filesystem_cwd(cwd, Some(location));
    if is_linked_worktree(&root) {
        if let Err(error) = turn().and_then(|index| save(&root, session, index)) {
            crate::dlog::err("checkpoint.turn.save", &format!("thread={} {error}", session.0));
        }
    }
}

fn filesystem_cwd<'a>(cwd: &'a Path, location: Option<&Location>) -> Cow<'a, Path> {
    location.and_then(|loc| ProjectDirectory::new(cwd, loc.clone()).ok())
        .and_then(|project| crate::project_files::filesystem_root(&project).ok())
        .map_or(Cow::Borrowed(cwd), Cow::Owned)
}

pub fn save_turn_end(
    repo: &Path,
    session: &SessionId,
    turn: u32,
    started_at: u64,
    baseline: &CheckpointRef,
) -> Result<(), String> {
    let reference = phone_turn_ref(session, turn, started_at);
    save_at(
        repo,
        format!("{reference}-end"),
        format!("hisyocode turn {turn} end"),
    )?;
    git(
        repo,
        &[
            "update-ref",
            &format!("{reference}-start"),
            &baseline.commit,
        ],
    )?;
    Ok(())
}

pub fn turn_patch(
    repo: &Path,
    session: &SessionId,
    turn: u32,
    started_at: u64,
    path: Option<&Path>,
) -> Result<Option<Vec<crate::project_git::FileDiff>>, String> {
    let reference = phone_turn_ref(session, turn, started_at);
    let start = format!("{reference}-start");
    let end = format!("{reference}-end");
    let (Ok(from), Ok(to)) = (
        git(repo, &["rev-parse", "--verify", "--quiet", &start]),
        git(repo, &["rev-parse", "--verify", "--quiet", &end]),
    ) else {
        return Ok(None);
    };
    let project = crate::terminal::ProjectDirectory::new(repo, Default::default())?;
    crate::project_git::commit_diff(&project, &from, &to, path).map(Some)
}

fn phone_turn_ref(session: &SessionId, turn: u32, started_at: u64) -> String {
    format!("{}-phone-{started_at}", ref_name(session, turn))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnDiffRange {
    pub turn: u32,
    pub label: String,
    pub from_commit: String,
    pub to_commit: Option<String>,
}

pub fn turn_diff_label(turn: &crate::session::Turn) -> String {
    let text = turn.items.iter().find_map(|item| match item {
        crate::session::TurnItem::UserMessage { text } => text.trim().lines().next(),
        _ => None,
    }).unwrap_or_default();
    let end = text.char_indices().nth(60).map_or(text.len(), |(index, _)| index);
    format!("#{} {}{}", turn.index + 1, &text[..end], if end < text.len() { "…" } else { "" }).trim_end().into()
}

pub fn turn_diff_ranges(session: &Session) -> Vec<TurnDiffRange> {
    let prefix = format!("refs/hisyocode/checkpoints/{}/", sanitize_segment(&session.id.0));
    let refs = session.cwd.as_ref()
        .and_then(|cwd| ProjectDirectory::new(cwd, session.location.clone().unwrap_or_default()).ok())
        .and_then(|project| crate::project_git::git(&project, &["for-each-ref", "--format=%(refname) %(objectname)", &prefix]).ok())
        .unwrap_or_default();
    let refs = String::from_utf8_lossy(&refs);
    let commits: std::collections::HashMap<_, _> = refs.lines().filter_map(|line| line.split_once(' ')).collect();
    let mut ranges: Vec<_> = session.turns.iter().filter_map(|turn| {
        let standard = ref_name(&session.id, turn.index);
        let phone = turn.started_at.map(|at| phone_turn_ref(&session.id, turn.index, at));
        let phone_commit = |suffix| phone.as_ref().and_then(|name| commits.get(format!("{name}-{suffix}").as_str()).copied());
        let from = phone_commit("start")
            .or_else(|| commits.get(standard.as_str()).copied())
            .or_else(|| turn.checkpoint.as_ref().map(|checkpoint| checkpoint.commit.as_str()))?;
        Some(TurnDiffRange {
            turn: turn.index, label: turn_diff_label(turn), from_commit: from.into(),
            to_commit: phone_commit("end").map(str::to_owned),
        })
    }).collect();
    for index in 1..ranges.len() {
        let next = &ranges[index];
        let to = ranges[index - 1].to_commit.clone().unwrap_or_else(|| next.from_commit.clone());
        ranges[index - 1].to_commit = Some(to);
    }
    ranges
}

pub fn diff_from_commit_to_working(
    project: &ProjectDirectory, from_commit: &str,
) -> Result<Vec<crate::project_git::FileDiff>, String> {
    use crate::project_git;
    let repo = project_git::repo_directory(project)?;
    let from = project_git::resolve_commit(&repo, from_commit)?;
    project_git::diff_from_commit_to_working(&repo, &from)
}

/// ログから再構築したターンに、送信前のファイル記録を載せる。
pub fn load_turn_baselines(session: &mut Session) {
    let Some(cwd) = session.cwd.as_deref() else { return; };
    if !session.turns.iter().any(|turn| turn.checkpoint.is_none()) {
        return;
    }
    let cwd = filesystem_cwd(cwd, session.location.as_ref());
    let prefix = format!("refs/hisyocode/checkpoints/{}/", sanitize_segment(&session.id.0));
    let Ok(refs) = git(&cwd, &["for-each-ref", "--format=%(refname) %(objectname)", &prefix]) else { return; };
    let commits: std::collections::HashMap<_, _> = refs.lines().filter_map(|line| line.split_once(' ')).collect();
    for turn in session.turns.iter_mut().filter(|turn| turn.checkpoint.is_none()) {
        let standard = ref_name(&session.id, turn.index);
        let phone = turn.started_at.map(|at| format!("{}-phone-{at}-start", standard));
        turn.checkpoint = [standard].into_iter().chain(phone).find_map(|git_ref| {
            let commit = (*commits.get(git_ref.as_str())?).into();
            Some(CheckpointRef { git_ref, commit })
        });
    }
}

fn save_at(repo: &Path, git_ref: String, message: String) -> Result<CheckpointRef, String> {
    let parent = head_commit(repo);
    let tree = worktree_tree(repo, parent.as_deref(), false)?;
    let commit = commit_tree(repo, &tree, parent.as_deref(), &message)?;
    git(repo, &["update-ref", &git_ref, &commit])?;
    Ok(CheckpointRef { git_ref, commit })
}

fn commit_tree(repo: &Path, tree: &str, parent: Option<&str>, message: &str) -> Result<String, String> {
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
    let index = TempIndex::create(repo);
    if let Some(head) = head {
        git_index(repo, &index.path, &["read-tree", head])?;
    }
    if archive {
        // 強制追加された無視ファイルも、一時インデックスでは追跡対象にする。
        let args = ["ls-files", "--stage", "--cached", "--ignored", "--exclude-standard", "-z"];
        let entries = git_output(&args, git_command(repo, &args, None).output())?;
        if !entries.is_empty() {
            use std::io::Write;
            use std::process::Stdio;

            let args = ["update-index", "-z", "--index-info"];
            let mut child = git_command(repo, &args, Some(&index.path))
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
                .spawn().map_err(|err| err.to_string())?;
            let written = child.stdin.take().unwrap().write_all(&entries);
            git_output(&args, child.wait_with_output())?;
            written.map_err(|err| err.to_string())?;
        }
    }
    git_index(repo, &index.path, &["add", "-A"])?;
    if archive {
        let entries = git_index(repo, &index.path, &["ls-files", "--stage"])?;
        if entries.lines().any(|entry| entry.starts_with("160000 ")) {
            return Err("サブモジュールや入れ子の Git リポジトリを含む worktree は保管できません".into());
        }
    }
    git_index(repo, &index.path, &["write-tree"])
}

const WORKTREE_ARCHIVE_PREFIX: &str = "refs/hisyocode/worktree-archive/";
const ARCHIVE_EXISTS: &str = "すでに保管したスナップショットがあります";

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
        None => git_index(repo, &TempIndex::create(repo).path, &["write-tree"])?,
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
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let git_ref = format!(
        "refs/hisyocode/checkpoints/{}/safety-{millis}-{n}",
        sanitize_segment(&session.0)
    );
    save_at(repo, git_ref, format!("hisyocode safety {millis}-{n}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub safety: CheckpointRef,
    pub restored: CheckpointRef,
}

/// linked worktree（`git-dir` と `git-common-dir` が違う）なら true。
pub fn is_linked_worktree(cwd: &Path) -> bool {
    let git_dir = git(cwd, &["rev-parse", "--git-dir"]).ok();
    let common = git(cwd, &["rev-parse", "--git-common-dir"]).ok();
    match (git_dir, common) {
        (Some(git_dir), Some(common)) => {
            normalize_git_path(cwd, &git_dir) != normalize_git_path(cwd, &common)
        }
        _ => false,
    }
}

fn normalize_git_path(cwd: &Path, raw: &str) -> String {
    let raw_path = Path::new(raw);
    let path = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        cwd.join(raw_path)
    };
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let text = strip_verbatim(canonical).to_string_lossy().replace("\\", "/");
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

/// ファイルを指定ターンのチェックポイントに戻す。linked worktree のスレッドだけ。
/// HEAD とブランチは動かさない。復元前に安全用チェックポイントを取る。
/// 既存の `save` は worktree を触らない。こちらは index と worktree を書き換える。
pub fn restore_files(session: &mut Session, turn: u32) -> Result<RestoreReport, String> {
    let (restored, ctx, root) = restore_target(session, turn)?;
    let restored = restored.clone();
    let safety = save_safety(&root, &session.id)?;
    git(
        &root,
        &[
            "restore",
            "--source",
            &restored.commit,
            "--worktree",
            "--staged",
            "--",
            ":",
        ],
    )?;
    // チェックポイントに無い未追跡ファイルを除く。ignored は残す（-x は付けない）。
    git(&root, &["clean", "-fd"])?;
    session.git = Some(ctx);
    Ok(RestoreReport { safety, restored })
}

/// 現在の作業コピーから、指定ターンに戻すと変わるファイルを調べる。
pub fn preview_restore_files(session: &Session, turn: u32) -> Result<Vec<DiffStat>, String> {
    let (restored, _, root) = restore_target(session, turn)?;
    let current = worktree_tree(&root, head_commit(&root).as_deref(), false)?;
    diff_trees(&root, &current, &restored.commit)
}

fn restore_target(session: &Session, turn: u32) -> Result<(&CheckpointRef, GitContext, PathBuf), String> {
    let restored = session
        .turns
        .iter()
        .find(|item| item.index == turn)
        .and_then(|item| item.checkpoint.as_ref())
        .ok_or_else(|| format!("turn {turn} has no checkpoint"))?;
    let cwd = session
        .cwd
        .as_deref()
        .ok_or_else(|| "session has no cwd".to_string())?;
    let cwd = filesystem_cwd(cwd, session.location.as_ref());
    if !is_linked_worktree(&cwd) {
        return Err("file restore is only allowed on a worktree thread".into());
    }
    let ctx = git_context(&cwd).ok_or_else(|| "cwd is not a git work tree".to_string())?;
    let root = ctx
        .worktree
        .clone()
        .ok_or_else(|| "git work tree has no root".to_string())?;
    Ok((restored, ctx, root))
}

pub fn delete(repo: &Path, git_ref: &str) -> Result<(), String> {
    if !git_ref.starts_with("refs/hisyocode/checkpoints/") {
        return Err("ref is not a hisyocode checkpoint".into());
    }
    git(repo, &["update-ref", "-d", git_ref])?;
    Ok(())
}

pub fn diff(repo: &Path, from: &CheckpointRef, to: &CheckpointRef) -> Result<Vec<DiffStat>, String> {
    diff_trees(repo, &from.commit, &to.commit)
}

fn diff_trees(repo: &Path, from: &str, to: &str) -> Result<Vec<DiffStat>, String> {
    let text = git(repo, &["-c", "core.quotepath=false", "diff", "--numstat", from, to])?;
    let mut stats = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let additions = parts.next().unwrap_or("");
        let deletions = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        if path.is_empty() {
            return Err(format!("numstat: {line}"));
        }
        let additions = if additions == "-" {
            0
        } else {
            additions
                .parse()
                .map_err(|_| format!("numstat additions: {line}"))?
        };
        let deletions = if deletions == "-" {
            0
        } else {
            deletions
                .parse()
                .map_err(|_| format!("numstat deletions: {line}"))?
        };
        stats.push(DiffStat {
            path: PathBuf::from(path),
            additions,
            deletions,
        });
    }
    Ok(stats)
}

/// `turn` に checkpoint を載せ、`session.git` をその work tree にする。
/// cwd が無い、work tree の外、または turn が無いときは Err で session はそのまま。
pub fn attach(session: &mut Session, turn: u32) -> Result<CheckpointRef, String> {
    if !session.turns.iter().any(|item| item.index == turn) {
        return Err(format!("turn {turn} not in session"));
    }
    let ctx = match session.cwd.as_deref() {
        Some(cwd) => git_context(cwd).ok_or_else(|| "cwd is not a git work tree".to_string())?,
        None => return Err("session has no cwd".to_string()),
    };
    let root = ctx
        .worktree
        .clone()
        .ok_or_else(|| "git work tree has no root".to_string())?;
    let checkpoint = save(&root, &session.id, turn)?;
    if let Some(item) = session.turns.iter_mut().find(|item| item.index == turn) {
        item.checkpoint = Some(checkpoint.clone());
    }
    session.git = Some(ctx);
    Ok(checkpoint)
}

/// cwd の work tree を読む。ref・HEAD・index は更新しない。work tree の外なら None。
pub fn git_context(cwd: &Path) -> Option<GitContext> {
    let top = git(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    if top.is_empty() {
        return None;
    }
    let branch = match git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(name) if !name.is_empty() && name != "HEAD" => Some(name),
        _ => None,
    };
    Some(GitContext {
        branch,
        worktree: Some(PathBuf::from(top)),
    })
}

/// `/`、空白、`..` と、ref に置けない文字を `_` にする。
fn sanitize_segment(raw: &str) -> String {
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

fn head_commit(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .filter(|sha| !sha.is_empty())
}

struct TempIndex {
    path: PathBuf,
}

impl TempIndex {
    fn create(repo: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("hisyocode-index-{}-{n}", std::process::id());
        let git_dir = repo.join(".git");
        let path = match std::fs::canonicalize(&git_dir) {
            Ok(dir) if dir.is_dir() => dir.join(name),
            _ => std::env::temp_dir().join(name),
        };
        // Windows の canonicalize は \\?\ を付けるが、git の GIT_INDEX_FILE はそれを受け付けない。
        Self {
            path: strip_verbatim(path),
        }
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

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_at(repo, args, None)
}

fn git_index(repo: &Path, index: &Path, args: &[&str]) -> Result<String, String> {
    git_at(repo, args, Some(index))
}

fn git_at(repo: &Path, args: &[&str], index: Option<&Path>) -> Result<String, String> {
    let output = git_output(args, git_command(repo, args, index).output())?;
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

fn git_command(repo: &Path, args: &[&str], index: Option<&Path>) -> std::process::Command {
    let mut command = crate::sys::cmd("git");
    command
        .arg("-c")
        .arg("user.name=hisyocode")
        .arg("-c")
        .arg("user.email=hisyocode@localhost")
        .args(args)
        .current_dir(repo)
        .env("GIT_AUTHOR_NAME", "hisyocode")
        .env("GIT_AUTHOR_EMAIL", "hisyocode@localhost")
        .env("GIT_COMMITTER_NAME", "hisyocode")
        .env("GIT_COMMITTER_EMAIL", "hisyocode@localhost")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", strip_verbatim(index.to_path_buf()));
    }
    command
}

fn git_output(args: &[&str], output: std::io::Result<std::process::Output>) -> Result<Vec<u8>, String> {
    let output = output.map_err(|err| format!("git: {err}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let name = args.first().copied().unwrap_or("git");
        return Err(format!("git {name}: {}", err.trim()));
    }
    Ok(output.stdout)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingChange {
    pub path: String,
    pub status: String,
}

/// `git status --porcelain`。リポジトリを変更しない。失敗時は空。
pub fn working_changes(cwd: &Path) -> Vec<WorkingChange> {
    match git(cwd, &["status", "--porcelain", "-uall"]) {
        Ok(text) => parse_porcelain(&text),
        Err(_) => Vec::new(),
    }
}

pub fn parse_porcelain(text: &str) -> Vec<WorkingChange> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.len() < 3 {
            continue;
        }
        let status = line[..2].trim().to_string();
        let rest = line[2..].trim();
        let path = rest
            .split_once(" -> ")
            .map(|(_, after)| after)
            .unwrap_or(rest)
            .to_string();
        if status.is_empty() || path.is_empty() {
            continue;
        }
        out.push(WorkingChange { path, status });
    }
    out
}

/// `@{upstream}...HEAD` の (behind, ahead)。upstream が無いときは None。
pub fn ahead_behind(cwd: &Path) -> Option<(u64, u64)> {
    let text = git(cwd, &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"]).ok()?;
    parse_ahead_behind(&text)
}

pub fn parse_ahead_behind(text: &str) -> Option<(u64, u64)> {
    let mut parts = text.split_whitespace();
    let behind = parts.next()?.parse().ok()?;
    let ahead = parts.next()?.parse().ok()?;
    Some((behind, ahead))
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AgentKind, ModelSelection, Session, TokenUsage, Turn, TurnStatus};
    use std::fs;
    use std::path::{Path, PathBuf};

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hisyocode-ckpt-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sh(repo: &Path, args: &[&str]) -> String {
        let output = crate::sys::cmd("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "hisyocode")
            .env("GIT_AUTHOR_EMAIL", "hisyocode@localhost")
            .env("GIT_COMMITTER_NAME", "hisyocode")
            .env("GIT_COMMITTER_EMAIL", "hisyocode@localhost")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// 初期コミット `a.txt` = "one"。turn 0 のあと `a.txt` = "two\nthree" と `b.txt` = "beta\n"。
    fn two_turns() -> (Tmp, String, CheckpointRef, CheckpointRef) {
        let tmp = Tmp::new("turns");
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        fs::write(repo.join("a.txt"), "one").unwrap();
        sh(repo, &["add", "a.txt"]);
        sh(
            repo,
            &[
                "-c",
                "user.name=hisyocode",
                "-c",
                "user.email=hisyocode@localhost",
                "commit",
                "-m",
                "init",
            ],
        );
        let head = sh(repo, &["rev-parse", "HEAD"]);
        let session = SessionId("s1".into());
        let turn0 = save(repo, &session, 0).unwrap();
        fs::write(repo.join("a.txt"), "two\nthree").unwrap();
        fs::write(repo.join("b.txt"), "beta\n").unwrap();
        let turn1 = save(repo, &session, 1).unwrap();
        (tmp, head, turn0, turn1)
    }

    #[test]
    fn checkpoint_worktree_archive_rejects_existing_ref() {
        let (tmp, _, _, _) = two_turns();
        let repo = tmp.path();
        let snapshot = save_worktree_archive(repo, "thread").unwrap();
        fs::write(repo.join("a.txt"), "later change").unwrap();
        assert_eq!(save_worktree_archive(repo, "thread").unwrap_err(), ARCHIVE_EXISTS);
        assert_eq!(sh(repo, &["rev-parse", "--verify", &snapshot.git_ref]), snapshot.commit);
        assert_eq!(sh(repo, &["show", &format!("{}:a.txt", snapshot.commit)]), "two\nthree");
    }

    #[test]
    fn checkpoint_writes_hidden_ref_without_moving_head() {
        let dirty = ref_name(&SessionId("a/b .. c".into()), 3);
        assert_eq!(dirty, "refs/hisyocode/checkpoints/a_b____c/3");
        assert!(!dirty.contains(".."));
        assert!(!dirty.contains(' '));

        let (tmp, head, turn0, turn1) = two_turns();
        let repo = tmp.path();
        let session = SessionId("s1".into());
        assert_eq!(turn0.git_ref, ref_name(&session, 0));
        assert_eq!(turn1.git_ref, ref_name(&session, 1));
        assert_ne!(turn0.commit, turn1.commit);
        assert_eq!(sh(repo, &["rev-parse", "--verify", &turn0.git_ref]), turn0.commit);
        assert_eq!(sh(repo, &["rev-parse", "--verify", &turn1.git_ref]), turn1.commit);
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(repo, &["rev-parse", &format!("{}^", turn0.commit)]), head);
        assert_eq!(sh(repo, &["rev-parse", &format!("{}^", turn1.commit)]), head);
        assert_eq!(fs::read(repo.join("a.txt")).unwrap(), b"two\nthree");
        assert_eq!(fs::read(repo.join("b.txt")).unwrap(), b"beta\n");
    }

    #[test]
    fn checkpoint_numstat_between_turns() {
        let (tmp, _, turn0, turn1) = two_turns();
        let stats = diff(tmp.path(), &turn0, &turn1).unwrap();
        assert_eq!(
            stats,
            vec![
                DiffStat {
                    path: PathBuf::from("a.txt"),
                    additions: 2,
                    deletions: 1,
                },
                DiffStat {
                    path: PathBuf::from("b.txt"),
                    additions: 1,
                    deletions: 0,
                },
            ]
        );
    }

    /// `bytes` を一時 index にして write-tree する。実 index は更新しない。
    fn write_tree_of(repo: &Path, bytes: &[u8]) -> String {
        let path = repo.join(".git").join(format!("index-probe-{}", std::process::id()));
        fs::write(&path, bytes).unwrap();
        let output = crate::sys::cmd("git")
            .args(["write-tree"])
            .current_dir(repo)
            .env("GIT_INDEX_FILE", &path)
            .output()
            .unwrap();
        let _ = fs::remove_file(&path);
        let mut lock = path.into_os_string();
        lock.push(".lock");
        let _ = fs::remove_file(lock);
        assert!(
            output.status.success(),
            "write-tree: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn save_snapshots_worktree_and_leaves_the_index() {
        let tmp = Tmp::new("index");
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        fs::write(repo.join("a.txt"), "base").unwrap();
        fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
        sh(repo, &["add", "a.txt", ".gitignore"]);
        sh(
            repo,
            &[
                "-c",
                "user.name=hisyocode",
                "-c",
                "user.email=hisyocode@localhost",
                "commit",
                "-m",
                "init",
            ],
        );
        fs::write(repo.join("a.txt"), "staged").unwrap();
        sh(repo, &["add", "a.txt"]);
        fs::write(repo.join("a.txt"), "unstaged").unwrap();
        fs::write(repo.join("b.txt"), "fresh").unwrap();
        fs::write(repo.join("ignored.txt"), "secret").unwrap();

        let index_path = repo.join(".git/index");
        let stage_before = sh(repo, &["ls-files", "--stage"]);
        let head_before = sh(repo, &["rev-parse", "HEAD"]);
        let bytes_before = fs::read(&index_path).unwrap();
        let tree_before = write_tree_of(repo, &bytes_before);

        let ckpt = save(repo, &SessionId("s1".into()), 1).unwrap();

        assert_eq!(fs::read(&index_path).unwrap(), bytes_before);
        assert_eq!(sh(repo, &["ls-files", "--stage"]), stage_before);
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(sh(repo, &["write-tree"]), tree_before);
        assert_eq!(sh(repo, &["show", ":a.txt"]), "staged");
        assert_eq!(
            sh(repo, &["rev-parse", &format!("{}^", ckpt.commit)]),
            head_before
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:a.txt", ckpt.commit)]),
            "unstaged"
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:b.txt", ckpt.commit)]),
            "fresh"
        );
        let names = sh(repo, &["ls-tree", "-r", "--name-only", &ckpt.commit]);
        assert!(names.lines().any(|line| line == "a.txt"));
        assert!(names.lines().any(|line| line == "b.txt"));
        assert!(!names.lines().any(|line| line == "ignored.txt"));
        assert_eq!(fs::read(repo.join("a.txt")).unwrap(), b"unstaged");
        assert_eq!(fs::read(repo.join("ignored.txt")).unwrap(), b"secret");
        let leftover = fs::read_dir(repo.join(".git")).unwrap().flatten().any(|ent| {
            ent.file_name()
                .to_string_lossy()
                .starts_with("hisyocode-index-")
        });
        assert!(!leftover);
    }


    #[test]
    fn temp_index_path_has_no_verbatim_prefix() {
        let tmp = Tmp::new("verbatim");
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        let index = TempIndex::create(repo);
        let displayed = index.path.to_string_lossy();
        assert!(
            !displayed.starts_with(r"\\?\"),
            "GIT_INDEX_FILE must not be verbatim: {displayed}"
        );
        assert!(index.path.is_absolute());
    }

    #[cfg(windows)]
    #[test]
    fn strip_verbatim_removes_extended_prefix() {
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\C:\tmp\hisyocode-index-1-0")),
            PathBuf::from(r"C:\tmp\hisyocode-index-1-0")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(
                r"\\?\UNC\server\share\repo\.git\hisyocode-index-1-0"
            )),
            PathBuf::from(r"\\server\share\repo\.git\hisyocode-index-1-0")
        );
        let already = PathBuf::from(r"C:\tmp\index");
        assert_eq!(strip_verbatim(already.clone()), already);
    }

    fn repo_on_main(name: &str) -> Tmp {
        let tmp = Tmp::new(name);
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        fs::write(repo.join("a.txt"), "one").unwrap();
        sh(repo, &["add", "a.txt"]);
        sh(
            repo,
            &[
                "-c",
                "user.name=hisyocode",
                "-c",
                "user.email=hisyocode@localhost",
                "commit",
                "-m",
                "init",
            ],
        );
        tmp
    }

    fn assert_same_worktree(ctx: &GitContext, root: &Path) {
        let worktree = ctx.worktree.as_deref().expect("worktree");
        assert_eq!(
            fs::canonicalize(worktree).unwrap(),
            fs::canonicalize(root).unwrap()
        );
    }

    #[test]
    fn git_context_on_main() {
        let tmp = repo_on_main("ctx-main");
        let ctx = git_context(tmp.path()).expect("context");
        assert_eq!(ctx.branch.as_deref(), Some("main"));
        assert_same_worktree(&ctx, tmp.path());
    }

    #[test]
    fn git_context_from_subdirectory() {
        let tmp = repo_on_main("ctx-sub");
        let sub = tmp.path().join("nested");
        fs::create_dir(&sub).unwrap();
        let ctx = git_context(&sub).expect("context");
        assert_eq!(ctx.branch.as_deref(), Some("main"));
        assert_same_worktree(&ctx, tmp.path());
    }

    #[test]
    fn git_context_outside_a_work_tree() {
        let tmp = Tmp::new("ctx-none");
        assert_eq!(git_context(tmp.path()), None);
    }

    #[test]
    fn git_context_detached_head() {
        let tmp = repo_on_main("ctx-detach");
        sh(tmp.path(), &["checkout", "--detach", "HEAD"]);
        let ctx = git_context(tmp.path()).expect("context");
        assert_eq!(ctx.branch, None);
        assert_same_worktree(&ctx, tmp.path());
    }

    fn test_session(cwd: Option<PathBuf>, turns: Vec<Turn>) -> Session {
        Session {
            id: SessionId("s1".into()),
            agent: AgentKind::Other("test".into()),
            title: None,
            title_from_provider: false,
            cwd,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns,
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            context_updated_at: None,
            started_at: None,
            updated_at: None,
        }
    }

    fn completed(index: u32) -> Turn {
        Turn {
            index,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: Vec::new(),
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            checkpoint: None,
        }
    }

    fn dirty_worktree(repo: &Path) {
        fs::write(repo.join("a.txt"), "unstaged").unwrap();
        fs::write(repo.join("b.txt"), "fresh").unwrap();
    }

    #[test]
    fn attach_records_the_worktree_on_the_turn() {
        let tmp = repo_on_main("attach-root");
        let repo = tmp.path();
        dirty_worktree(repo);
        let head = sh(repo, &["rev-parse", "HEAD"]);
        let branch = sh(repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let index = fs::read(repo.join(".git/index")).unwrap();

        let mut session = test_session(Some(repo.to_path_buf()), vec![completed(0), completed(4)]);
        let ckpt = attach(&mut session, 4).unwrap();

        assert!(session.turns[0].checkpoint.is_none());
        let stored = session.turns[1].checkpoint.clone().expect("checkpoint");
        assert_eq!(stored, ckpt);
        assert_eq!(stored.git_ref, ref_name(&session.id, session.turns[1].index));
        assert_eq!(
            sh(repo, &["rev-parse", "--verify", &stored.git_ref]),
            stored.commit
        );
        let git = session.git.as_ref().expect("git");
        assert_eq!(git.branch.as_deref(), Some("main"));
        assert_same_worktree(git, repo);
        assert_eq!(
            sh(repo, &["show", &format!("{}:a.txt", stored.commit)]),
            "unstaged"
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:b.txt", stored.commit)]),
            "fresh"
        );
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(repo, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
    }

    #[test]
    fn attach_from_subdirectory_snapshots_the_worktree_root() {
        let tmp = repo_on_main("attach-sub");
        let repo = tmp.path();
        dirty_worktree(repo);
        let sub = repo.join("nested");
        fs::create_dir(&sub).unwrap();
        let head = sh(repo, &["rev-parse", "HEAD"]);
        let index = fs::read(repo.join(".git/index")).unwrap();

        let mut session = test_session(Some(sub), vec![completed(1)]);
        let ckpt = attach(&mut session, 1).unwrap();

        assert_eq!(ckpt.git_ref, ref_name(&session.id, 1));
        let git = session.git.as_ref().expect("git");
        assert_eq!(git.branch.as_deref(), Some("main"));
        assert_same_worktree(git, repo);
        assert_eq!(
            sh(repo, &["show", &format!("{}:a.txt", ckpt.commit)]),
            "unstaged"
        );
        assert_eq!(
            sh(repo, &["show", &format!("{}:b.txt", ckpt.commit)]),
            "fresh"
        );
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
    }

    #[test]
    fn attach_rejects_a_cwd_outside_a_work_tree() {
        let mut missing = test_session(None, vec![completed(0)]);
        let before = missing.clone();
        assert!(attach(&mut missing, 0).is_err());
        assert_eq!(missing, before);

        let repo = repo_on_main("attach-elsewhere");
        let outside = Tmp::new("attach-outside");
        let mut session = test_session(Some(outside.path().to_path_buf()), vec![completed(0)]);
        let before = session.clone();
        assert!(attach(&mut session, 0).is_err());
        assert_eq!(session, before);
        assert!(session.git.is_none());
        assert!(session.turns[0].checkpoint.is_none());
        assert!(sh(repo.path(), &["for-each-ref", "refs/hisyocode"]).is_empty());
    }

    #[test]
    fn attach_rejects_an_unknown_turn_without_writing_a_ref() {
        let tmp = repo_on_main("attach-unknown");
        let repo = tmp.path();
        fs::write(repo.join("a.txt"), "dirty").unwrap();
        let mut session = test_session(Some(repo.to_path_buf()), vec![completed(0), completed(2)]);
        let before = session.clone();
        assert!(attach(&mut session, 1).is_err());
        assert_eq!(session, before);
        assert!(sh(repo, &["for-each-ref", "refs/hisyocode"]).is_empty());
    }

    #[test]
    fn restore_files_rejects_the_main_work_tree() {
        let tmp = repo_on_main("restore-main");
        let repo = tmp.path();
        dirty_worktree(repo);
        let mut session = test_session(Some(repo.to_path_buf()), vec![completed(0)]);
        attach(&mut session, 0).unwrap();
        assert!(!is_linked_worktree(repo));
        let err = restore_files(&mut session, 0).unwrap_err();
        assert_eq!(err, "file restore is only allowed on a worktree thread");
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "unstaged");
    }

    #[test]
    fn restore_files_on_a_linked_worktree_keeps_head_and_takes_safety() {
        let tmp = repo_on_main("restore-wt-main");
        let repo = tmp.path();
        let wt = repo.join("linked");
        sh(
            repo,
            &["worktree", "add", "-b", "feat", &wt.to_string_lossy()],
        );
        assert!(!is_linked_worktree(repo));
        assert!(is_linked_worktree(&wt));
        fs::write(wt.join("a.txt"), "snap").unwrap();
        let mut session = test_session(Some(wt.clone()), vec![completed(0)]);
        let snap = attach(&mut session, 0).unwrap();
        fs::write(wt.join("a.txt"), "dirty").unwrap();
        fs::write(wt.join("extra.txt"), "new").unwrap();
        let head = sh(&wt, &["rev-parse", "HEAD"]);
        let branch = sh(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let report = restore_files(&mut session, 0).unwrap();
        assert_eq!(report.restored, snap);
        assert_eq!(fs::read_to_string(wt.join("a.txt")).unwrap(), "snap");
        assert!(!wt.join("extra.txt").exists());
        assert_eq!(sh(&wt, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
        assert_eq!(
            sh(&wt, &["show", &format!("{}:a.txt", report.safety.commit)]),
            "dirty"
        );
        assert_eq!(
            sh(&wt, &["show", &format!("{}:extra.txt", report.safety.commit)]),
            "new"
        );
    }

    #[test]
    fn restore_files_requires_a_checkpoint_on_the_turn() {
        let tmp = repo_on_main("restore-none");
        let wt = tmp.path().join("linked");
        sh(
            tmp.path(),
            &["worktree", "add", "-b", "feat", &wt.to_string_lossy()],
        );
        let mut session = test_session(Some(wt), vec![completed(0)]);
        let err = restore_files(&mut session, 0).unwrap_err();
        assert_eq!(err, "turn 0 has no checkpoint");
    }

    #[test]
    fn checkpoint_restore_preview_reads_dirty_worktree_without_changes() {
        let tmp = repo_on_main("preview-worktree");
        let wt = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
        let mut session = test_session(Some(wt.clone()), vec![completed(0)]);
        fs::write(wt.join("a.txt"), "checkpoint\n").unwrap();
        attach(&mut session, 0).unwrap();
        fs::write(wt.join("a.txt"), "staged\n").unwrap();
        sh(&wt, &["add", "a.txt"]);
        fs::write(wt.join("a.txt"), "dirty\nsecond line\n").unwrap();
        fs::write(wt.join("untracked.txt"), "new\n").unwrap();
        let index = sh(&wt, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
        let index_before = fs::read(&index).unwrap();
        let head = sh(&wt, &["rev-parse", "HEAD"]);
        let refs = sh(&wt, &["show-ref"]);
        let branch = sh(&wt, &["symbolic-ref", "HEAD"]);

        assert_eq!(preview_restore_files(&session, 0).unwrap(), [
            DiffStat { path: "a.txt".into(), additions: 1, deletions: 2 },
            DiffStat { path: "untracked.txt".into(), additions: 0, deletions: 1 },
        ]);
        assert_eq!(fs::read_to_string(wt.join("a.txt")).unwrap(), "dirty\nsecond line\n");
        assert_eq!(fs::read_to_string(wt.join("untracked.txt")).unwrap(), "new\n");
        assert_eq!(fs::read(index).unwrap(), index_before);
        assert_eq!(sh(&wt, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(&wt, &["symbolic-ref", "HEAD"]), branch);
        assert_eq!(sh(&wt, &["show-ref"]), refs);
    }

    #[test]
    fn checkpoint_restore_preview_requires_a_checkpoint_and_linked_worktree() {
        let tmp = repo_on_main("preview-unavailable");
        let mut session = test_session(Some(tmp.path().to_owned()), vec![completed(0)]);
        assert_eq!(preview_restore_files(&session, 0).unwrap_err(), "turn 0 has no checkpoint");
        attach(&mut session, 0).unwrap();
        assert_eq!(preview_restore_files(&session, 0).unwrap_err(), "file restore is only allowed on a worktree thread");
    }

    #[test]
    fn checkpoint_turn_ranges_pair_standard_and_phone_refs_and_include_live_changes() {
        let tmp = repo_on_main("turn-ranges");
        let repo = tmp.path();
        let mut session = test_session(Some(repo.to_owned()), (0..4).map(completed).collect());
        session.turns[0].items.push(crate::session::TurnItem::UserMessage { text: "最初の依頼\n詳細".into() });
        session.turns[2].started_at = Some(22);
        let first = save(repo, &session.id, 0).unwrap();
        fs::write(repo.join("a.txt"), "phone baseline\n").unwrap();
        let phone_start = save_safety(repo, &session.id).unwrap();
        fs::write(repo.join("a.txt"), "phone end\n").unwrap();
        save_turn_end(repo, &session.id, 2, 22, &phone_start).unwrap();
        fs::write(repo.join("a.txt"), "last baseline\n").unwrap();
        let last = save(repo, &session.id, 3).unwrap();
        let ranges = turn_diff_ranges(&session);
        assert_eq!(ranges.iter().map(|range| range.turn).collect::<Vec<_>>(), [0, 2, 3]);
        assert_eq!(ranges[0].label, "#1 最初の依頼");
        assert_eq!(ranges[0].from_commit, first.commit);
        assert_eq!(ranges[0].to_commit.as_deref(), Some(phone_start.commit.as_str()));
        assert_eq!(ranges[1].from_commit, phone_start.commit);
        let phone_end = sh(repo, &["rev-parse", &format!("{}-end", phone_turn_ref(&session.id, 2, 22))]);
        assert_eq!(ranges[1].to_commit, Some(phone_end));
        assert_eq!((ranges[2].from_commit.as_str(), &ranges[2].to_commit), (last.commit.as_str(), &None));

        fs::write(repo.join("a.txt"), "staged\n").unwrap();
        sh(repo, &["add", "--", "a.txt"]);
        fs::write(repo.join("a.txt"), "live\n").unwrap();
        fs::write(repo.join("untracked.txt"), "live untracked\n").unwrap();
        fs::write(repo.join(".git/info/exclude"), "ignored.txt\n").unwrap();
        fs::write(repo.join("ignored.txt"), "ignored\n").unwrap();
        let index = fs::read(repo.join(".git/index")).unwrap();
        let head = sh(repo, &["rev-parse", "HEAD"]);
        fn git_entries(root: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut entries = Vec::new();
            for entry in fs::read_dir(root).unwrap() {
                let path = entry.unwrap().path();
                entries.push(path.strip_prefix(root).unwrap().to_owned());
                if path.is_dir() { entries.extend(git_entries(&path).into_iter().map(|child| path.strip_prefix(root).unwrap().join(child))); }
            }
            entries.sort();
            entries
        }
        let git_entries_before = git_entries(&repo.join(".git"));
        let project = ProjectDirectory::new(repo, Location::Native).unwrap();
        let files = diff_from_commit_to_working(&project, &ranges[2].from_commit).unwrap();
        assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), ["a.txt", "untracked.txt"]);
        assert_eq!(files[0].hunks[0].lines[1].text, "live");
        assert_eq!(files[1].hunks[0].lines[0].text, "live untracked");
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
        assert_eq!(git_entries(&repo.join(".git")), git_entries_before);
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn checkpoint_loads_the_start_ref_for_the_logged_turn() {
        let tmp = repo_on_main("preview-baseline");
        let repo = tmp.path();
        let mut session = test_session(Some(repo.to_owned()), vec![completed(0), completed(1)]);
        let baseline = save_safety(repo, &session.id).unwrap();
        fs::write(repo.join("a.txt"), "after").unwrap();
        save_turn_end(repo, &session.id, 0, 10, &baseline).unwrap();
        save_turn_end(repo, &session.id, 1, 20, &baseline).unwrap();
        session.turns[0].started_at = Some(10);
        session.turns[1].started_at = Some(30);

        load_turn_baselines(&mut session);

        let checkpoint = session.turns[0].checkpoint.as_ref().unwrap();
        assert!(checkpoint.git_ref.ends_with("-start"));
        assert_eq!(checkpoint.commit, baseline.commit);
        assert!(session.turns[1].checkpoint.is_none());
    }

    #[test]
    fn checkpoint_loads_standard_refs_without_turn_timestamps() {
        let tmp = repo_on_main("standard-baseline");
        let wt = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
        let mut turn = completed(0);
        turn.started_at = None;
        let mut session = test_session(Some(wt.clone()), vec![turn]);
        save_for_turn_if_worktree(tmp.path(), &Location::Native, &session.id, || {
            panic!("main worktree should not record a turn")
        });
        assert!(sh(tmp.path(), &["for-each-ref", "refs/hisyocode"]).is_empty());
        save_for_turn_if_worktree(&wt, &Location::Native, &session.id, || Ok(0));
        load_turn_baselines(&mut session);
        assert_eq!(session.turns[0].checkpoint.as_ref().unwrap().git_ref, ref_name(&session.id, 0));
    }

    #[test]
    fn checkpoint_restore_preview_preserves_japanese_file_names() {
        let tmp = repo_on_main("preview-japanese");
        let wt = tmp.path().join("linked");
        sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
        sh(&wt, &["config", "core.quotepath", "true"]);
        let mut session = test_session(Some(wt.clone()), vec![completed(0)]);
        fs::write(wt.join("日本語.txt"), "checkpoint\n").unwrap();
        attach(&mut session, 0).unwrap();
        fs::write(wt.join("日本語.txt"), "changed\n").unwrap();
        assert_eq!(preview_restore_files(&session, 0).unwrap(), [
            DiffStat { path: PathBuf::from("日本語.txt"), additions: 1, deletions: 1 },
        ]);
    }

    #[test]
    fn porcelain_and_ahead_behind_parsers() {
        let changes = parse_porcelain(" M src/lib.rs\n?? new.txt\nR  old.txt -> new-name.txt\n");
        assert_eq!(
            changes,
            vec![
                WorkingChange { path: "src/lib.rs".into(), status: "M".into() },
                WorkingChange { path: "new.txt".into(), status: "??".into() },
                WorkingChange { path: "new-name.txt".into(), status: "R".into() },
            ]
        );
        assert_eq!(parse_ahead_behind("3\t1"), Some((3, 1)));
        assert_eq!(parse_ahead_behind("bad"), None);
        assert!(parse_porcelain("").is_empty());
    }

    #[test]
    fn working_changes_reads_dirty_tree_without_moving_head() {
        let tmp = repo_on_main("status");
        let repo = tmp.path();
        let head = sh(repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("dirty.txt"), "x").unwrap();
        let changes = working_changes(repo);
        assert!(
            changes.iter().any(|c| c.path == "dirty.txt"),
            "{changes:?}"
        );
        assert_eq!(sh(repo, &["rev-parse", "HEAD"]), head);
        assert!(ahead_behind(repo).is_none());
    }

    #[test]
    fn diff_handles_binary_numstat_without_error() {
        let tmp = repo_on_main("binary-diff");
        let repo = tmp.path();
        let sid = SessionId("bin-s1".into());
        let from = save(repo, &sid, 0).unwrap();
        fs::write(repo.join("blob.bin"), [0u8, 1, 2, 0, 255]).unwrap();
        let to = save(repo, &sid, 1).unwrap();
        let stats = diff(repo, &from, &to).unwrap();
        let blob = stats
            .iter()
            .find(|s| s.path == Path::new("blob.bin"))
            .expect("binary entry missing");
        assert_eq!((blob.additions, blob.deletions), (0, 0));
    }
}
