use super::*;
use crate::session::{AgentKind, ModelSelection, Session, TokenUsage, Turn, TurnStatus};
use std::fs;
use std::path::{Path, PathBuf};

mod restore;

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
    sh(repo, &["config", "core.autocrlf", "false"]);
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
    let stats = numstat(tmp.path(), &turn0, &turn1);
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
    sh(repo, &["config", "core.autocrlf", "false"]);
    fs::write(repo.join("a.txt"), "base").unwrap();
    fs::write(repo.join("deleted.txt"), "remove me").unwrap();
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
    fs::remove_file(repo.join("deleted.txt")).unwrap();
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
    assert!(git(repo, &["cat-file", "-e", &format!("{}:deleted.txt", ckpt.commit)]).is_err());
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
fn checkpoint_snapshots_non_cone_sparse_checkout_and_keeps_skipped_paths() {
    let repo = Tmp::new("sparse-checkout");
    sh(repo.path(), &["init", "-b", "main"]);
    sh(repo.path(), &["config", "core.autocrlf", "false"]);
    fs::create_dir_all(repo.path().join("in")).unwrap();
    fs::create_dir_all(repo.path().join("out")).unwrap();
    fs::write(repo.path().join("in/a.txt"), "base\n").unwrap();
    fs::write(repo.path().join("out/b.txt"), "outside\n").unwrap();
    sh(repo.path(), &["add", "."]);
    sh(repo.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "init"]);
    sh(repo.path(), &["config", "core.sparseCheckout", "true"]);
    sh(repo.path(), &["config", "core.sparseCheckoutCone", "false"]);
    fs::create_dir_all(repo.path().join(".git/info")).unwrap();
    fs::write(repo.path().join(".git/info/sparse-checkout"), "/in/\n").unwrap();
    sh(repo.path(), &["read-tree", "-mu", "HEAD"]);
    assert!(!repo.path().join("out/b.txt").exists());
    assert!(sh(repo.path(), &["ls-files", "-t", "out/b.txt"]).starts_with("S "));
    fs::write(repo.path().join("in/a.txt"), "changed\n").unwrap();

    let checkpoint = save(repo.path(), &SessionId("sparse".into()), 0).unwrap();

    assert_eq!(sh(repo.path(), &["show", &format!("{}:in/a.txt", checkpoint.commit)]), "changed");
    assert_eq!(sh(repo.path(), &["show", &format!("{}:out/b.txt", checkpoint.commit)]), "outside");
}

#[test]
fn checkpoint_keeps_cached_removed_ignored_file_from_head() {
    let repo = repo_on_main("cached-removed-ignored");
    fs::write(repo.path().join("ignored.txt"), "tracked\n").unwrap();
    sh(repo.path(), &["add", "ignored.txt"]);
    sh(repo.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "add ignored file"]);
    fs::write(repo.path().join(".gitignore"), "ignored.txt\n").unwrap();
    sh(repo.path(), &["add", ".gitignore"]);
    sh(repo.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "ignore file"]);
    sh(repo.path(), &["rm", "--cached", "ignored.txt"]);

    let checkpoint = save(repo.path(), &SessionId("cached-removed".into()), 0).unwrap();

    assert_eq!(sh(repo.path(), &["show", &format!("{}:ignored.txt", checkpoint.commit)]), "tracked");
}

#[test]
fn temp_index_path_has_no_verbatim_prefix() {
    let tmp = Tmp::new("verbatim");
    let repo = tmp.path();
    sh(repo, &["init", "-b", "main"]);
    sh(repo, &["config", "core.autocrlf", "false"]);
    let index = TempIndex::create(repo).unwrap();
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
    sh(repo, &["config", "core.autocrlf", "false"]);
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

fn assert_turn_tree_matches_worktree(repo: &Path) -> String {
    let head = head_commit(repo);
    let turn = turn_worktree_tree(repo, head.as_deref()).unwrap();
    let baseline = worktree_tree(repo, head.as_deref(), false).unwrap();
    assert_eq!(turn, baseline);
    turn
}

#[test]
fn turn_checkpoint_refreshes_and_removes_carried_untracked_files() {
    let repo = repo_on_main("turn-untracked-refresh");
    fs::write(repo.path().join("changing.txt"), "first\n").unwrap();
    fs::write(repo.path().join("removed.txt"), "remove\n").unwrap();
    assert_turn_tree_matches_worktree(repo.path());

    fs::write(repo.path().join("changing.txt"), "second content\n").unwrap();
    fs::remove_file(repo.path().join("removed.txt")).unwrap();
    fs::write(repo.path().join("added.txt"), "new\n").unwrap();
    let tree = assert_turn_tree_matches_worktree(repo.path());

    assert_eq!(sh(repo.path(), &["show", &format!("{tree}:changing.txt")]), "second content");
    assert_eq!(sh(repo.path(), &["show", &format!("{tree}:added.txt")]), "new");
    assert!(git(repo.path(), &["cat-file", "-e", &format!("{tree}:removed.txt")]).is_err());
}

#[test]
fn turn_checkpoint_rechecks_untracked_file_rewritten_with_same_size_and_mtime() {
    let repo = repo_on_main("turn-untracked-racy");
    let head = head_commit(repo.path());
    fs::write(repo.path().join("f.txt"), "aaaa\n").unwrap();
    turn_worktree_tree(repo.path(), head.as_deref()).unwrap();

    let qraw = sh(repo.path(), &["rev-parse", "--path-format=absolute", "--git-path", "hisyocode-untracked-index"]);
    let q = git_filesystem_path(repo.path(), &qraw);
    let q_modified = fs::metadata(&q).unwrap().modified().unwrap();
    fs::write(repo.path().join("f.txt"), "bbbb\n").unwrap();
    fs::File::options().write(true).open(repo.path().join("f.txt")).unwrap()
        .set_modified(q_modified).unwrap();

    let tree = turn_worktree_tree(repo.path(), head.as_deref()).unwrap();
    let baseline = worktree_tree(repo.path(), head.as_deref(), false).unwrap();
    assert_eq!(tree, baseline);
    assert_eq!(sh(repo.path(), &["show", &format!("{tree}:f.txt")]), "bbbb");
}

#[test]
fn turn_checkpoint_drops_carried_file_after_it_becomes_ignored() {
    let repo = repo_on_main("turn-untracked-becomes-ignored");
    fs::write(repo.path().join("later-ignored.txt"), "private\n").unwrap();
    assert_turn_tree_matches_worktree(repo.path());

    fs::write(repo.path().join(".gitignore"), "later-ignored.txt\n").unwrap();
    let tree = assert_turn_tree_matches_worktree(repo.path());

    assert!(git(repo.path(), &["cat-file", "-e", &format!("{tree}:later-ignored.txt")]).is_err());
    assert_eq!(sh(repo.path(), &["show", &format!("{tree}:.gitignore")]), "later-ignored.txt");
}

#[test]
fn turn_checkpoint_keeps_force_added_ignored_file() {
    let repo = repo_on_main("turn-force-added-ignored");
    fs::write(repo.path().join(".gitignore"), "secret.txt\n").unwrap();
    fs::write(repo.path().join("secret.txt"), "tracked despite ignore\n").unwrap();
    sh(repo.path(), &["add", ".gitignore"]);
    sh(repo.path(), &["add", "-f", "secret.txt"]);

    let tree = assert_turn_tree_matches_worktree(repo.path());

    assert_eq!(sh(repo.path(), &["show", &format!("{tree}:secret.txt")]), "tracked despite ignore");
}

#[test]
fn turn_checkpoint_updates_submodule_gitlink_to_head_ignoring_dirty_child() {
    let parent = repo_on_main("turn-submodule-parent");
    let child = repo_on_main("turn-submodule-child");
    sh(parent.path(), &["-c", "protocol.file.allow=always", "submodule", "add", &child.path().to_string_lossy(), "child"]);
    sh(parent.path(), &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "add submodule"]);
    let submodule = parent.path().join("child");
    fs::write(submodule.join("a.txt"), "advanced\n").unwrap();
    sh(&submodule, &["add", "a.txt"]);
    sh(&submodule, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "advance child"]);
    let new_head = sh(&submodule, &["rev-parse", "HEAD"]);
    fs::write(submodule.join("a.txt"), "dirty after commit\n").unwrap();

    let tree = assert_turn_tree_matches_worktree(parent.path());

    assert_eq!(sh(parent.path(), &["ls-tree", &tree, "child"]), format!("160000 commit {new_head}\tchild"));
}

#[test]
fn turn_checkpoint_records_untracked_nested_repository_as_gitlink() {
    let repo = repo_on_main("turn-nested-repo-parent");
    let nested = repo.path().join("nested");
    fs::create_dir_all(&nested).unwrap();
    sh(&nested, &["init", "-b", "main"]);
    sh(&nested, &["config", "core.autocrlf", "false"]);
    fs::write(nested.join("file.txt"), "nested\n").unwrap();
    sh(&nested, &["add", "file.txt"]);
    sh(&nested, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "nested"]);
    let nested_head = sh(&nested, &["rev-parse", "HEAD"]);

    let tree = assert_turn_tree_matches_worktree(repo.path());

    assert_eq!(sh(repo.path(), &["ls-tree", &tree, "nested"]), format!("160000 commit {nested_head}\tnested"));
}

#[cfg(unix)]
#[test]
fn shell_turn_checkpoint_preserves_index_and_carry_semantics() {
    use std::os::unix::fs::PermissionsExt;
    let repo = repo_on_main("shell-checkpoint");
    let root = repo.path();
    let id = SessionId("shell".into());
    let reference = ref_name(&id, 0);
    let save = || save_turn_ref_in_shell(root, &Location::Native, "", &reference, "shell checkpoint", None);

    let restored = "フォルダ/space [file]\tline\n.txt";
    fs::create_dir(root.join("フォルダ")).unwrap();
    fs::write(root.join(restored), "original").unwrap();
    sh(root, &["add", "--", restored]);
    sh(root, &["commit", "-qm", "track file"]);
    sh(root, &["rm", "--cached", "--", restored]);
    fs::write(root.join(".git/info/exclude"), "フォルダ/\n").unwrap();
    fs::write(root.join(restored), "working copy").unwrap();

    let nested = root.join("nested repo");
    let missing = root.join("missing repo");
    for child in [&nested, &missing] {
        fs::create_dir(child).unwrap();
        sh(child, &["init", "-q"]);
        sh(child, &["commit", "--allow-empty", "-qm", "initial"]);
    }
    sh(root, &["add", "--", "missing repo"]);
    fs::remove_dir_all(missing).unwrap();
    let untracked = root.join("日本語 [file]\t\n.txt");
    sh(root, &["config", "core.trustctime", "false"]);
    fs::write(&untracked, "aaaa").unwrap();
    let racy_mtime = fs::metadata(&untracked).unwrap().modified().unwrap();
    fs::write(root.join("disappear.txt"), "removed").unwrap();
    fs::write(root.join("ignore-later.txt"), "ignored later").unwrap();

    let actual_index = root.join(".git/index");
    let before_index = fs::read(&actual_index).unwrap();
    let (commit, head, tree, reused) = save().unwrap().expect("python3 is required for this test");
    assert!(!reused);
    assert_eq!(head, head_commit(root));
    assert_eq!(sh(root, &["rev-parse", &reference]), commit);
    assert_eq!(sh(root, &["show", &format!("{commit}:{restored}")]), "working copy");
    assert!(git(root, &["cat-file", "-e", &format!("{commit}:missing repo")]).is_err());
    let nested_head = sh(&nested, &["rev-parse", "HEAD"]);
    assert_eq!(sh(root, &["ls-tree", &tree, "nested repo"]), format!("160000 commit {nested_head}\tnested repo"));
    assert_eq!(fs::read(&actual_index).unwrap(), before_index);

    let carry = root.join(".git/hisyocode-untracked-index");
    fs::File::options().write(true).open(&carry).unwrap().set_modified(racy_mtime).unwrap();
    fs::write(&untracked, "bbbb").unwrap();
    fs::File::options().write(true).open(&untracked).unwrap().set_modified(racy_mtime).unwrap();
    fs::remove_file(root.join("disappear.txt")).unwrap();
    fs::write(root.join(".gitignore"), "ignore-later.txt\n").unwrap();
    sh(root, &["add", "--", "nested repo"]);
    sh(&nested, &["commit", "--allow-empty", "-qm", "advanced"]);
    let nested_head = sh(&nested, &["rev-parse", "HEAD"]);
    let (commit, head, tree, _) = save().unwrap().unwrap();
    assert_eq!(sh(root, &["show", &format!("{commit}:{}", untracked.file_name().unwrap().to_str().unwrap())]), "bbbb");
    for path in ["ignore-later.txt", "disappear.txt"] {
        assert!(git(root, &["cat-file", "-e", &format!("{commit}:{path}")]).is_err());
    }
    assert_eq!(sh(root, &["ls-tree", &tree, "nested repo"]), format!("160000 commit {nested_head}\tnested repo"));

    let cache = (Instant::now(), head, tree);
    let reused_ref = ref_name(&id, 1);
    let (_, _, reused_tree, reused) = save_turn_ref_in_shell(
        root, &Location::Native, "", &reused_ref, "cached", Some(&cache),
    ).unwrap().unwrap();
    assert!(reused);
    assert_eq!(reused_tree, cache.2);

    let carry_before_failure = fs::read(&carry).unwrap();
    fs::write(&untracked, "changed before failure").unwrap();
    sh(root, &["config", "core.hooksPath", ".git/hooks"]);
    let hook = root.join(".git/hooks/reference-transaction");
    fs::write(&hook, r#"#!/bin/sh
if [ "$1" = prepared ]; then
    read -r old new ref
    case "$new" in *[!0]*) exit 1 ;; esac
fi
"#).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(save().is_err());
    assert!(git(root, &["rev-parse", "--verify", &reference]).is_err());
    assert_eq!(fs::read(&carry).unwrap(), carry_before_failure);
    assert!(fs::read_dir(root.join(".git")).unwrap().all(|entry| {
        !entry.unwrap().file_name().to_string_lossy().starts_with("hisyocode-checkpoint-")
    }));
}

#[cfg(unix)]
#[test]
fn shell_turn_checkpoint_supports_unborn_head() {
    let repo = Tmp::new("shell-unborn");
    sh(repo.path(), &["init", "-q"]);
    let reference = ref_name(&SessionId("unborn".into()), 0);
    let (_, head, _, _) = save_turn_ref_in_shell(
        repo.path(), &Location::Native, "", &reference, "unborn", None,
    ).unwrap().expect("python3 is required for this test");
    assert!(head.is_none());
    assert!(sh(repo.path(), &["ls-tree", &reference]).is_empty());
    assert_eq!(sh(repo.path(), &["rev-list", "--count", &reference]), "1");
}

#[cfg(unix)]
fn install_checkpoint_gate(repo: &Path) {
    use std::os::unix::fs::PermissionsExt;

    sh(repo, &["config", "core.hooksPath", ".git/hooks"]);
    let hook = repo.join(".git/hooks/reference-transaction");
    fs::write(&hook, r#"#!/bin/sh
[ "$1" = prepared ] || exit 0
read -r old new ref
case "$new" in
    *[!0]*) phase=save ;;
    *) phase=cleanup ;;
esac
touch ".git/checkpoint-entered-$phase"
for i in $(seq 400); do
    [ -f ".git/checkpoint-release-$phase" ] && exit 0
    sleep 0.025
done
exit 1
"#).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn checkpoint_gate_entered(repo: &Path, phase: &str) -> bool {
    repo.join(format!(".git/checkpoint-entered-{phase}")).exists()
}

#[cfg(unix)]
fn release_checkpoint_gate(repo: &Path, phase: &str) {
    fs::write(repo.join(format!(".git/checkpoint-release-{phase}")), "").unwrap();
}

#[cfg(unix)]
fn wait_for_checkpoint_test(mut ready: impl FnMut() -> bool) -> bool {
    use std::time::Duration;

    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[cfg(unix)]
#[test]
fn background_checkpoint_returns_and_discard_cancels_pending_saves() {
    use std::sync::mpsc;
    use std::time::Duration;

    let home = tempfile::tempdir().unwrap();
    let main = repo_on_main("background-main");
    let extra = repo_on_main("background-extra");
    let mut session = test_session(None, Vec::new());
    session.id = SessionId("background-cancel".into());
    let reference = ref_name(&session.id, 0);
    let repos = vec![main.path().to_owned(), extra.path().to_owned()];
    save_for_turn_repos_background_in(home.path(), &repos[..1], &Location::Native, &session.id, || {
        panic!("a lone main checkout does not evaluate the turn")
    });

    install_checkpoint_gate(extra.path());

    std::thread::scope(|scope| {
        let (returned, done) = mpsc::channel();
        let home = home.path();
        let repos = &repos;
        let id = &session.id;
        scope.spawn(move || {
            save_for_turn_repos_background_in(home, repos, &Location::Native, id, || Ok(0));
            returned.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(5)).expect("enqueue returned before Git was released");
    });
    assert!(wait_for_checkpoint_test(|| checkpoint_gate_entered(extra.path(), "save")));
    assert!(git(extra.path(), &["rev-parse", "--verify", &reference]).is_err());

    for _ in 0..2 {
        save_for_turn_repos_background_in(home.path(), &repos, &Location::Native, &session.id, || Ok(1));
    }
    let count_pending = || BACKGROUND_SAVES.0.lock().unwrap().pending.iter()
        .filter(|job| job.home == home.path() && job.session == session.id && job.turn == 1).count();
    assert_eq!(count_pending(), 1);
    discard_turn_checkpoints_in(home.path(), &session, &[], 1).unwrap();
    assert_eq!(count_pending(), 0);

    release_checkpoint_gate(extra.path(), "save");
    wait_for_background_saves();
    assert_eq!(sh(extra.path(), &["show", &format!("{reference}:a.txt")]), "one");
    let cancelled_ref = ref_name(&session.id, 1);
    assert!(git(extra.path(), &["rev-parse", "--verify", &cancelled_ref]).is_err());
}

#[cfg(unix)]
#[test]
fn background_checkpoint_waits_for_cancelled_active_save_cleanup() {
    use std::sync::mpsc;
    use std::time::Duration;

    let home = tempfile::tempdir().unwrap();
    let main = repo_on_main("active-cancel-main");
    let extra = repo_on_main("active-cancel-extra");
    let mut session = test_session(None, Vec::new());
    session.id = SessionId("active-cancel".into());
    let repos = [main.path().to_owned(), extra.path().to_owned()];
    let reference = ref_name(&session.id, 0);
    install_checkpoint_gate(extra.path());

    save_for_turn_repos_background_in(home.path(), &repos, &Location::Native, &session.id, || Ok(0));
    assert!(wait_for_checkpoint_test(|| checkpoint_gate_entered(extra.path(), "save")));
    discard_turn_checkpoints_in(home.path(), &session, &[], 0).unwrap();
    release_checkpoint_gate(extra.path(), "save");
    let cleanup_started = wait_for_checkpoint_test(|| checkpoint_gate_entered(extra.path(), "cleanup"));

    std::thread::scope(|scope| {
        let (finished, done) = mpsc::channel();
        scope.spawn(move || {
            wait_for_background_saves();
            finished.send(()).unwrap();
        });
        let while_cleanup_is_blocked = done.recv_timeout(Duration::from_millis(100));
        let ref_during_cleanup = git(extra.path(), &["rev-parse", "--verify", &reference]);
        release_checkpoint_gate(extra.path(), "cleanup");
        assert!(cleanup_started, "cancelled save never reached ref deletion");
        assert_eq!(while_cleanup_is_blocked, Err(mpsc::RecvTimeoutError::Timeout));
        assert!(ref_during_cleanup.is_ok());
        done.recv_timeout(Duration::from_secs(5)).expect("wait returned after ref deletion");
    });
    assert!(git(extra.path(), &["rev-parse", "--verify", &reference]).is_err());
}

#[cfg(unix)]
#[test]
fn background_checkpoint_saves_another_session_while_first_is_blocked() {
    let home = tempfile::tempdir().unwrap();
    let main = repo_on_main("parallel-main");
    let slow = repo_on_main("parallel-slow");
    let fast = repo_on_main("parallel-fast");
    let first = SessionId("parallel-first".into());
    let second = SessionId("parallel-second".into());
    install_checkpoint_gate(slow.path());

    let first_repos = [main.path().to_owned(), slow.path().to_owned()];
    save_for_turn_repos_background_in(home.path(), &first_repos, &Location::Native, &first, || Ok(0));
    assert!(wait_for_checkpoint_test(|| checkpoint_gate_entered(slow.path(), "save")));

    let second_repos = [main.path().to_owned(), fast.path().to_owned()];
    save_for_turn_repos_background_in(home.path(), &second_repos, &Location::Native, &second, || Ok(0));
    let first_ref = ref_name(&first, 0);
    let second_ref = ref_name(&second, 0);
    let second_finished = wait_for_checkpoint_test(|| git(fast.path(), &["rev-parse", "--verify", &second_ref]).is_ok());
    let first_still_blocked = git(slow.path(), &["rev-parse", "--verify", &first_ref]).is_err();
    release_checkpoint_gate(slow.path(), "save");
    wait_for_background_saves();

    assert!(second_finished && first_still_blocked, "the second session must save before releasing the first");
    assert_eq!(sh(fast.path(), &["show", &format!("{second_ref}:a.txt")]), "one");
    assert_eq!(sh(slow.path(), &["show", &format!("{first_ref}:a.txt")]), "one");
}

#[test]
fn checkpoint_archive_counts_commits_from_remote_refs_without_upstream() {
    let repo = repo_on_main("archive-commits");
    let home = tempfile::tempdir().unwrap();
    sh(repo.path(), &["checkout", "-b", "alternate"]);
    sh(repo.path(), &["commit", "--allow-empty", "-m", "alternate base"]);
    let worktree = crate::git::worktrees::create_worktree(repo.path(), "topic", &home.path().join(".hisyocode")).unwrap();
    assert!(ArchiveGitStatus::inspect(&worktree).commits_unknown);
    let remote = home.path().join("remote.git");
    sh(repo.path(), &["init", "--bare", remote.to_str().unwrap()]);
    sh(&remote, &["config", "core.autocrlf", "false"]);
    sh(repo.path(), &["remote", "add", "origin", remote.to_str().unwrap()]);
    sh(repo.path(), &["push", "origin", "alternate:main"]);
    assert!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]).is_empty());
    sh(&worktree, &["commit", "--allow-empty", "-m", "local one"]);
    sh(&worktree, &["commit", "--allow-empty", "-m", "local two"]);
    assert_eq!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]), ["未プッシュのコミット 2 件"]);
    sh(&worktree, &["push", "origin", "HEAD:topic"]);
    assert!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]).is_empty());
    sh(&worktree, &["branch", "--set-upstream-to=origin/topic"]);
    sh(&worktree, &["commit", "--allow-empty", "-m", "local three"]);
    std::fs::write(worktree.join("dirty"), "working").unwrap();
    assert_eq!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]), ["未コミットの変更 1 件", "未プッシュのコミット 1 件"]);
    sh(&worktree, &["push", "origin", "HEAD:main"]);
    sh(&worktree, &["push", "origin", "--delete", "topic"]);
    assert_eq!(ArchiveGitStatus::warnings([ArchiveGitStatus::inspect(&worktree)]), ["未コミットの変更 1 件"]);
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
        goal: None,
        context_updated_at: None,
        compacting_since: None,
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
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    }
}

/// 会話の作業ツリー 1 つだけを対象にした、本番と同じ確認と復元。
fn own_repo(session: &Session) -> [RepoTarget; 1] {
    [RepoTarget { repo: session.cwd.clone().unwrap(), label: "main".into() }]
}

fn preview_restore(session: &Session, turn: u32) -> Vec<DiffStat> {
    match preview_restore_repos(session, &own_repo(session), turn).remove(0).status {
        RepoRestoreStatus::Ready { stats } => stats,
        RepoRestoreStatus::Unavailable(reason) => panic!("{reason}"),
    }
}

fn restore(session: &Session, turn: u32) -> Result<Vec<DiffStat>, String> {
    restore_previewed_repos(session, &preview_restore_repos(session, &own_repo(session), turn), true).remove(0).result
}

fn safety_ref(repo: &Path, session: &Session) -> String {
    let prefix = format!("refs/hisyocode/checkpoints/{}/", session.id.0);
    let refs = sh(repo, &["for-each-ref", "--format=%(refname)", &prefix]);
    let safety: Vec<_> = refs.lines().filter(|name| name.contains("/safety-")).collect();
    assert_eq!(safety.len(), 1, "{refs}");
    safety[0].to_owned()
}

fn numstat(repo: &Path, from: &CheckpointRef, to: &CheckpointRef) -> Vec<DiffStat> {
    parse_numstat(&sh(repo, &["diff", "--numstat", &from.commit, &to.commit])).unwrap()
}

fn dirty_worktree(repo: &Path) {
    fs::write(repo.join("a.txt"), "unstaged").unwrap();
    fs::write(repo.join("b.txt"), "fresh").unwrap();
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
    assert_eq!(parse_porcelain_z(b" M src/lib.rs\0?? new.txt\0R  new-name.txt\0old.txt\0"), changes);
    assert!(parse_porcelain_z(b"").is_empty());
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
    let stats = numstat(repo, &from, &to);
    let blob = stats
        .iter()
        .find(|s| s.path == Path::new("blob.bin"))
        .expect("binary entry missing");
    assert_eq!((blob.additions, blob.deletions), (0, 0));
}

#[test]
fn quick_worktree_check_skips_main_repo_and_detects_linked_worktree() {
    let tmp = repo_on_main("quick-worktree");
    let main = tmp.path();
    let sub = main.join("sub/dir");
    fs::create_dir_all(&sub).unwrap();
    let worktree = main.join("linked");
    sh(main, &["worktree", "add", "-b", "quick-wt", &worktree.to_string_lossy()]);
    let worktree_sub = worktree.join("nested/dir");
    fs::create_dir_all(&worktree_sub).unwrap();
    let outside = tempfile::tempdir().unwrap();

    assert!(quick_has_no_linked_worktree(main));
    assert!(quick_has_no_linked_worktree(&sub));
    assert!(quick_has_no_linked_worktree(outside.path()));
    assert!(!quick_has_no_linked_worktree(&worktree));
    assert!(!quick_has_no_linked_worktree(&worktree_sub));
    assert!(!quick_has_no_linked_worktree(Path::new("relative/path")));

    let session = test_session(Some(main.to_owned()), vec![completed(0)]);
    save_for_turn_repos_in(tmp.path(), &[sub], &Location::Native, &session.id, || {
        panic!("non-worktree single repo should not compute turn number");
    });

    save_for_turn_repos_in(tmp.path(), &[worktree.clone()], &Location::Native, &session.id, || Ok(0));
    let first_ref = repo_ref_name(&session.id, 0, false);
    assert!(git(&worktree, &["rev-parse", "--verify", &first_ref]).is_ok());

    // Overwrite existing ref on failure should delete stale ref.
    let info = inspect_repo(&worktree).unwrap().unwrap();
    let blocker = info.git_dir.join("hisyocode-untracked-index");
    let _ = fs::remove_file(&blocker);
    fs::create_dir_all(&blocker).unwrap();
    assert!(save_turn_ref_for_turn(&info.root, &info.git_dir, first_ref.clone(), "retry".into()).is_err());
    fs::remove_dir_all(&blocker).unwrap();
    assert!(git(&worktree, &["rev-parse", "--verify", &first_ref]).is_err());
}
