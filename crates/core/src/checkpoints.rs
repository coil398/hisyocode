//! 完了ターンの checkpoint 索引。セッションはログから再構築するので、このファイルが正本。

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::checkpoint::{self, DiffStat};
use crate::session::{CheckpointRef, Session, TurnStatus};
use crate::threads::ThreadKey;

const CORRUPT: &str = "corrupt checkpoints file";
const IO: &str = "checkpoints file";
const DAY_MS: u64 = 86_400_000;

/// 仮
pub const KEEP_DAYS: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointIndex {
    pub version: u32,
    #[serde(default)]
    pub entries: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub repo: PathBuf,
    pub git_ref: String,
    pub commit: String,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SweepReport {
    pub captured: u32,
    pub skipped: u32,
    pub failed: u32,
}

impl Default for CheckpointIndex {
    fn default() -> Self {
        Self {
            version: 1,
            entries: BTreeMap::new(),
        }
    }
}

impl CheckpointIndex {
    /// ファイルが無いときは空。壊れているときは上書きしない。
    pub fn load(base: &Path) -> Result<Self, &'static str> {
        let path = checkpoints_path(base);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(CORRUPT),
        };
        let store: Self = serde_json::from_str(&raw).map_err(|_| CORRUPT)?;
        if store.version != 1 {
            return Err(CORRUPT);
        }
        Ok(store)
    }

    pub fn save(&self, base: &Path) -> Result<(), &'static str> {
        let path = checkpoints_path(base);
        let Some(dir) = path.parent() else {
            return Err(IO);
        };
        ensure_dir(dir)?;
        let mut body = serde_json::to_vec_pretty(&self).map_err(|_| IO)?;
        body.push(b'\n');
        save_atomic(dir, &path, &body)
    }
}

pub fn sweep(base: &Path, sessions: &[Session], now: u64) -> Result<SweepReport, &'static str> {
    let mut index = CheckpointIndex::load(base)?;
    let mut report = SweepReport::default();
    for session in sessions {
        match sweep_one(&mut index, session, now) {
            SweepOne::Captured => report.captured = report.captured.saturating_add(1),
            SweepOne::Skipped => report.skipped = report.skipped.saturating_add(1),
            SweepOne::Failed => report.failed = report.failed.saturating_add(1),
            SweepOne::Silent => {}
        }
    }
    if report.captured > 0 {
        index.save(base)?;
    }
    Ok(report)
}

enum SweepOne {
    Captured,
    Skipped,
    Failed,
    Silent,
}

fn sweep_one(index: &mut CheckpointIndex, session: &Session, now: u64) -> SweepOne {
    let Some(cwd) = session.cwd.as_deref() else {
        return SweepOne::Silent;
    };
    let Some(ctx) = checkpoint::git_context(cwd) else {
        return SweepOne::Silent;
    };
    let Some(repo) = ctx.worktree else {
        return SweepOne::Silent;
    };
    let Some(turn) = session.turns.last() else {
        return SweepOne::Silent;
    };
    match &turn.status {
        TurnStatus::Completed | TurnStatus::Interrupted | TurnStatus::Failed(_) => {}
        TurnStatus::Running | TurnStatus::WaitingApproval | TurnStatus::Unknown => {
            return SweepOne::Skipped;
        }
    }
    let key = entry_key(session, turn.index);
    if index.entries.contains_key(&key) {
        return SweepOne::Skipped;
    }
    match checkpoint::save(&repo, &session.id, turn.index) {
        Ok(ckpt) => {
            index.entries.insert(
                key,
                Entry {
                    repo,
                    git_ref: ckpt.git_ref,
                    commit: ckpt.commit,
                    at: now,
                },
            );
            SweepOne::Captured
        }
        Err(_) => SweepOne::Failed,
    }
}

pub fn turn_diff(base: &Path, session: &Session, turn: u32) -> Result<Vec<DiffStat>, String> {
    let index = CheckpointIndex::load(base).map_err(str::to_string)?;
    let thread = ThreadKey::of(session).0;
    let key = format!("{thread}#{turn}");
    let entry = index
        .entries
        .get(&key)
        .ok_or_else(|| "no checkpoint".to_string())?;
    let from = match previous_commit(&index, &thread, turn) {
        Some(commit) => commit,
        None => match parent_commit(&entry.repo, &entry.commit) {
            Some(commit) => commit,
            None => empty_tree(&entry.repo)?,
        },
    };
    diff_commits(&entry.repo, &from, &entry.commit)
}

pub fn prune(base: &Path, now: u64, keep_days: u32) -> Result<u32, &'static str> {
    let mut index = CheckpointIndex::load(base)?;
    let keep_ms = u64::from(keep_days).saturating_mul(DAY_MS);
    let stale: Vec<String> = index
        .entries
        .iter()
        .filter(|(_, entry)| now.saturating_sub(entry.at) >= keep_ms)
        .map(|(key, _)| key.clone())
        .collect();
    let mut removed = 0u32;
    for key in stale {
        let Some(entry) = index.entries.remove(&key) else {
            continue;
        };
        if entry.repo.exists() {
            let _ = checkpoint::delete(&entry.repo, &entry.git_ref);
        }
        removed = removed.saturating_add(1);
    }
    if removed > 0 {
        index.save(base)?;
    }
    Ok(removed)
}

fn entry_key(session: &Session, turn: u32) -> String {
    format!("{}#{turn}", ThreadKey::of(session).0)
}

fn previous_commit(index: &CheckpointIndex, thread: &str, turn: u32) -> Option<String> {
    index
        .entries
        .iter()
        .filter_map(|(key, entry)| {
            let (other, n) = split_key(key)?;
            (other == thread && n < turn).then_some((n, entry.commit.clone()))
        })
        .max_by_key(|(n, _)| *n)
        .map(|(_, commit)| commit)
}

fn split_key(key: &str) -> Option<(&str, u32)> {
    let (thread, turn) = key.rsplit_once('#')?;
    let turn = turn.parse().ok()?;
    Some((thread, turn))
}

fn diff_commits(repo: &Path, from: &str, to: &str) -> Result<Vec<DiffStat>, String> {
    checkpoint::diff(
        repo,
        &CheckpointRef {
            git_ref: String::new(),
            commit: from.to_string(),
        },
        &CheckpointRef {
            git_ref: String::new(),
            commit: to.to_string(),
        },
    )
    .map_err(|_| "git failed".to_string())
}

fn parent_commit(repo: &Path, commit: &str) -> Option<String> {
    let spec = format!("{commit}^");
    let output = crate::sys::cmd("git")
        .args(["rev-parse", "--verify", "--quiet", &spec])
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn empty_tree(repo: &Path) -> Result<String, String> {
    let output = crate::sys::cmd("git")
        .args(["hash-object", "-t", "tree", "--stdin"])
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|_| "git failed".to_string())?;
    if !output.status.success() {
        return Err("git failed".to_string());
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        Err("git failed".to_string())
    } else {
        Ok(sha)
    }
}

fn checkpoints_path(base: &Path) -> PathBuf {
    base.join(".hisyocode").join("checkpoints.json")
}

fn ensure_dir(dir: &Path) -> Result<(), &'static str> {
    if dir.exists() && !dir.is_dir() {
        return Err(IO);
    }
    fs::create_dir_all(dir).map_err(|_| IO)?;
    if !dir.is_dir() {
        return Err(IO);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|_| IO)?;
    }
    Ok(())
}

fn open_private(path: &Path) -> Result<File, &'static str> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(|_| IO)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| IO)?;
    }
    Ok(file)
}

#[cfg(unix)]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(|_| IO)
}

#[cfg(not(unix))]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(|_| IO)
}

fn save_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    let tmp = dir.join(tmp_name());
    let result = (|| {
        let mut file = open_private(&tmp)?;
        file.write_all(bytes).map_err(|_| IO)?;
        file.sync_all().map_err(|_| IO)?;
        drop(file);
        publish(&tmp, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn tmp_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(".checkpoints.json.{}.{n}.tmp", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AgentKind, ErrorClass, ModelSelection, SessionId, TokenUsage, Turn, TurnStatus,
    };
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
                "hisyocode-ckpts-{name}-{n}-{nanos}-{}",
                std::process::id()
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
        let missing = repo.join("no-gitconfig");
        let output = crate::sys::cmd("git")
            .args(["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost"])
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", &missing)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "hisyocode")
            .env("GIT_AUTHOR_EMAIL", "hisyocode@localhost")
            .env("GIT_COMMITTER_NAME", "hisyocode")
            .env("GIT_COMMITTER_EMAIL", "hisyocode@localhost")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn git_ok(repo: &Path, args: &[&str]) -> bool {
        let missing = repo.join("no-gitconfig");
        crate::sys::cmd("git")
            .args(["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost"])
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", &missing)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "hisyocode")
            .env("GIT_AUTHOR_EMAIL", "hisyocode@localhost")
            .env("GIT_COMMITTER_NAME", "hisyocode")
            .env("GIT_COMMITTER_EMAIL", "hisyocode@localhost")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    fn repo_on_main(name: &str) -> Tmp {
        let tmp = Tmp::new(name);
        let repo = tmp.path();
        sh(repo, &["init", "-b", "main"]);
        fs::write(repo.join("a.txt"), "one").unwrap();
        sh(repo, &["add", "a.txt"]);
        sh(repo, &["commit", "-m", "init"]);
        tmp
    }

    fn test_session(id: &str, cwd: Option<PathBuf>, turns: Vec<Turn>) -> Session {
        Session {
            id: SessionId(id.into()),
            agent: AgentKind::Codex,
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
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: None,
        }
    }

    fn turn(index: u32, status: TurnStatus) -> Turn {
        Turn {
            index,
            status,
            started_at: None,
            completed_at: None,
            items: Vec::new(),
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        }
    }

    fn completed(index: u32) -> Turn {
        turn(index, TurnStatus::Completed)
    }

    fn index_path(base: &Path) -> PathBuf {
        base.join(".hisyocode").join("checkpoints.json")
    }

    #[test]
    fn sweep_captures_last_completed_turn_once_and_is_idempotent() {
        let base = Tmp::new("idemp-base");
        let repo = repo_on_main("idemp-repo");
        let session = test_session(
            "s1",
            Some(repo.path().to_path_buf()),
            vec![completed(0), completed(2)],
        );
        let first = sweep(base.path(), &[session.clone()], 10).unwrap();
        assert_eq!(first.captured, 1);
        assert_eq!(first.failed, 0);
        let loaded = CheckpointIndex::load(base.path()).unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert!(loaded.entries.contains_key("codex/s1#2"));
        assert!(!loaded.entries.contains_key("codex/s1#0"));
        let git_ref = loaded.entries["codex/s1#2"].git_ref.clone();
        let commit = loaded.entries["codex/s1#2"].commit.clone();
        assert_eq!(sh(repo.path(), &["rev-parse", "--verify", &git_ref]), commit);

        let second = sweep(base.path(), &[session], 20).unwrap();
        assert_eq!(second.captured, 0);
        assert_eq!(second.failed, 0);
        let loaded = CheckpointIndex::load(base.path()).unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries["codex/s1#2"].commit, commit);
        assert_eq!(loaded.entries["codex/s1#2"].at, 10);
    }

    #[test]
    fn sweep_skips_running() {
        let base = Tmp::new("run-base");
        let repo = repo_on_main("run-repo");
        let session = test_session(
            "s1",
            Some(repo.path().to_path_buf()),
            vec![completed(0), turn(1, TurnStatus::Running)],
        );
        let report = sweep(base.path(), &[session], 10).unwrap();
        assert_eq!(report.captured, 0);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.failed, 0);
        assert!(!index_path(base.path()).exists());
        assert!(sh(repo.path(), &["for-each-ref", "refs/hisyocode"]).is_empty());
    }

    #[test]
    fn sweep_does_not_backfill_older_turns() {
        let base = Tmp::new("old-base");
        let repo = repo_on_main("old-repo");
        let session = test_session(
            "s1",
            Some(repo.path().to_path_buf()),
            vec![completed(0), completed(1)],
        );
        let report = sweep(base.path(), &[session.clone()], 10).unwrap();
        assert_eq!(report.captured, 1);
        let loaded = CheckpointIndex::load(base.path()).unwrap();
        assert!(loaded.entries.contains_key("codex/s1#1"));
        assert!(!loaded.entries.contains_key("codex/s1#0"));
        assert_eq!(
            turn_diff(base.path(), &session, 0).unwrap_err(),
            "no checkpoint"
        );
    }

    #[test]
    fn sweep_skips_session_without_cwd_or_outside_git() {
        let base = Tmp::new("skip-base");
        let outside = Tmp::new("skip-outside");
        let no_cwd = test_session("s1", None, vec![completed(0)]);
        let no_git = test_session(
            "s2",
            Some(outside.path().to_path_buf()),
            vec![completed(0)],
        );
        let report = sweep(base.path(), &[no_cwd, no_git], 10).unwrap();
        assert_eq!(report, SweepReport::default());
        assert!(!index_path(base.path()).exists());
    }

    #[test]
    fn turn_diff_between_two_captured_turns() {
        let base = Tmp::new("diff-base");
        let repo = repo_on_main("diff-repo");
        let first = test_session("s1", Some(repo.path().to_path_buf()), vec![completed(0)]);
        sweep(base.path(), &[first], 10).unwrap();

        fs::write(repo.path().join("a.txt"), "two\nthree").unwrap();
        fs::write(repo.path().join("b.txt"), "beta\n").unwrap();
        let second = test_session(
            "s1",
            Some(repo.path().to_path_buf()),
            vec![completed(0), completed(1)],
        );
        sweep(base.path(), &[second.clone()], 20).unwrap();

        let stats = turn_diff(base.path(), &second, 1).unwrap();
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

    #[test]
    fn turn_diff_first_turn_vs_its_parent() {
        let base = Tmp::new("parent-base");
        let repo = repo_on_main("parent-repo");
        let session = test_session("s1", Some(repo.path().to_path_buf()), vec![completed(0)]);
        sweep(base.path(), &[session.clone()], 10).unwrap();
        let stats = turn_diff(base.path(), &session, 0).unwrap();
        assert!(
            stats.is_empty(),
            "clean capture must diff against HEAD, not the empty tree: {stats:?}"
        );

        fs::write(repo.path().join("a.txt"), "two").unwrap();
        let dirty = test_session("s2", Some(repo.path().to_path_buf()), vec![completed(0)]);
        sweep(base.path(), &[dirty.clone()], 11).unwrap();
        let stats = turn_diff(base.path(), &dirty, 0).unwrap();
        assert_eq!(
            stats,
            vec![DiffStat {
                path: PathBuf::from("a.txt"),
                additions: 1,
                deletions: 1,
            }]
        );
    }

    #[test]
    fn turn_diff_missing_checkpoint() {
        let base = Tmp::new("miss-base");
        let session = test_session("s1", None, vec![completed(0)]);
        assert_eq!(
            turn_diff(base.path(), &session, 0).unwrap_err(),
            "no checkpoint"
        );
    }

    #[test]
    fn prune_removes_old_entries_and_deletes_the_ref() {
        let base = Tmp::new("prune-base");
        let repo = repo_on_main("prune-repo");
        let first = test_session("s1", Some(repo.path().to_path_buf()), vec![completed(0)]);
        sweep(base.path(), &[first], 1_000).unwrap();
        fs::write(repo.path().join("a.txt"), "later").unwrap();
        let second = test_session(
            "s1",
            Some(repo.path().to_path_buf()),
            vec![completed(0), completed(1)],
        );
        let now = 1_000 + 31 * DAY_MS;
        sweep(base.path(), &[second], now).unwrap();
        let loaded = CheckpointIndex::load(base.path()).unwrap();
        let old_ref = loaded.entries["codex/s1#0"].git_ref.clone();
        let new_ref = loaded.entries["codex/s1#1"].git_ref.clone();
        assert!(git_ok(repo.path(), &["show-ref", "--verify", &old_ref]));
        assert!(git_ok(repo.path(), &["show-ref", "--verify", &new_ref]));

        let removed = prune(base.path(), now, KEEP_DAYS).unwrap();
        assert_eq!(removed, 1);
        let loaded = CheckpointIndex::load(base.path()).unwrap();
        assert!(!loaded.entries.contains_key("codex/s1#0"));
        assert!(loaded.entries.contains_key("codex/s1#1"));
        assert!(!git_ok(repo.path(), &["show-ref", "--verify", &old_ref]));
        assert!(git_ok(repo.path(), &["show-ref", "--verify", &new_ref]));
    }

    #[test]
    fn corrupt_index_is_not_overwritten() {
        let base = Tmp::new("corrupt-base");
        let repo = repo_on_main("corrupt-repo");
        fs::create_dir_all(base.path().join(".hisyocode")).unwrap();
        let path = index_path(base.path());
        for body in [
            b"{".as_slice(),
            b"",
            b"{\"version\":2,\"entries\":{}}",
            &[0xff, 0xfe][..],
        ] {
            fs::write(&path, body).unwrap();
            let session = test_session("s1", Some(repo.path().to_path_buf()), vec![completed(0)]);
            assert_eq!(sweep(base.path(), &[session], 10).unwrap_err(), CORRUPT);
            assert_eq!(fs::read(&path).unwrap(), body);
            assert_eq!(
                CheckpointIndex::load(base.path()).unwrap_err(),
                "corrupt checkpoints file"
            );
            assert_eq!(fs::read(&path).unwrap(), body);
        }
    }

    #[cfg(unix)]
    #[test]
    fn index_file_mode_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = Tmp::new("mode-base");
        let repo = repo_on_main("mode-repo");
        let session = test_session("s1", Some(repo.path().to_path_buf()), vec![completed(0)]);
        sweep(base.path(), &[session], 10).unwrap();
        let file_mode = fs::metadata(index_path(base.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let dir_mode = fs::metadata(base.path().join(".hisyocode"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn sweep_leaves_head_branch_and_index() {
        let base = Tmp::new("head-base");
        let repo = repo_on_main("head-repo");
        fs::write(repo.path().join("a.txt"), "unstaged").unwrap();
        fs::write(repo.path().join("b.txt"), "fresh").unwrap();
        let head = sh(repo.path(), &["rev-parse", "HEAD"]);
        let branch = sh(repo.path(), &["rev-parse", "--abbrev-ref", "HEAD"]);
        let porcelain = sh(repo.path(), &["status", "--porcelain"]);
        let index = fs::read(repo.path().join(".git/index")).unwrap();
        let session = test_session("s1", Some(repo.path().to_path_buf()), vec![completed(0)]);
        let report = sweep(base.path(), &[session], 10).unwrap();
        assert_eq!(report.captured, 1);
        assert_eq!(sh(repo.path(), &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(repo.path(), &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
        assert_eq!(sh(repo.path(), &["status", "--porcelain"]), porcelain);
        assert_eq!(fs::read(repo.path().join(".git/index")).unwrap(), index);
    }

    #[test]
    fn prune_drops_entries_whose_repo_is_gone() {
        let base = Tmp::new("gone-base");
        let repo = repo_on_main("gone-repo");
        let session = test_session("s1", Some(repo.path().to_path_buf()), vec![completed(0)]);
        sweep(base.path(), &[session], 1).unwrap();
        drop(repo);
        let removed = prune(base.path(), 1 + 31 * DAY_MS, KEEP_DAYS).unwrap();
        assert_eq!(removed, 1);
        let loaded = CheckpointIndex::load(base.path()).unwrap();
        assert!(loaded.entries.is_empty());
    }

    #[test]
    fn sweep_captures_interrupted_and_failed() {
        let base = Tmp::new("end-base");
        let repo_a = repo_on_main("end-a");
        let repo_b = repo_on_main("end-b");
        let interrupted = test_session(
            "ia",
            Some(repo_a.path().to_path_buf()),
            vec![turn(3, TurnStatus::Interrupted)],
        );
        let failed = test_session(
            "fb",
            Some(repo_b.path().to_path_buf()),
            vec![turn(4, TurnStatus::Failed(ErrorClass::Unknown))],
        );
        let report = sweep(base.path(), &[interrupted, failed], 10).unwrap();
        assert_eq!(report.captured, 2);
        let loaded = CheckpointIndex::load(base.path()).unwrap();
        assert!(loaded.entries.contains_key("codex/ia#3"));
        assert!(loaded.entries.contains_key("codex/fb#4"));
    }
}
