use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

struct Tmp(PathBuf);
impl Tmp {
    fn new(_name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("hwt-{n}-{}", std::process::id()));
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
    git(path, &["config", "core.autocrlf", "false"]).unwrap();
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

fn archive_repo(home: &Path) -> PathBuf {
    let repo = home.join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    repo
}

#[test]
fn archives_and_restores_worktree_changes_without_ignored_files() {
    let tmp = Tmp::new("worktree-archive");
    let home = &tmp.0;
    let repo = archive_repo(home);
    fs::write(repo.join(".gitignore"), "local.env\nignored_dir/\n").unwrap();
    git(&repo, &["add", ".gitignore"]).unwrap();
    git(&repo, &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "-m", "ignore local files"]).unwrap();
    fs::write(repo.join(".worktreeinclude"), "local.env\n").unwrap();
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    let head = git(&path, &["rev-parse", "HEAD"]).unwrap();
    fs::write(path.join("a.txt"), "modified\n").unwrap();
    fs::write(path.join("new file.txt"), "untracked\n").unwrap();
    fs::write(path.join("local.env"), "worktree-only\n").unwrap();
    fs::create_dir(path.join("ignored_dir")).unwrap();
    fs::write(path.join("ignored_dir/build.bin"), "ignored\n").unwrap();
    let id = "codex/archive/a";
    let record = archive_worktree(home, id, &path, &Location::Native, 123).unwrap().unwrap();
    let reference = record.snapshot_ref.as_deref().unwrap();
    assert!(reference.starts_with("refs/hisyocode/worktree-archive/"));
    assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), record.snapshot_commit.as_deref().unwrap());
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(record.changed_files, ["a.txt", "new file.txt"]);
    assert_eq!(git(&repo, &["ls-tree", "-r", "--name-only", reference]).unwrap(), ".gitignore\na.txt\nnew file.txt");
    assert_eq!(load_archived_worktree(home, id), Some(record.clone()));
    assert_eq!(list_archived_worktrees(home), [record.clone()]);
    assert!(!path.exists());
    let diff_path = write_archived_worktree_diff(home, &record).unwrap();
    let diff = fs::read_to_string(&diff_path).unwrap();
    assert!(diff.contains("+modified") && diff.contains("+untracked"));
    assert!(!diff.contains("local.env") && !diff.contains("ignored_dir"));

    fs::write(repo.join("local.env"), "from main repo\n").unwrap();
    let restored = restore_archived_worktree(home, id).unwrap();
    assert_eq!(restored.path, normalized_path(&path));
    assert!(!restored.detached_at_archived_head);
    assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), "topic");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(git(&path, &["diff", "--cached"]).unwrap(), "");
    assert!(git(&path, &["status", "--short"]).unwrap().contains("?? \"new file.txt\""));
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "modified\n");
    assert_eq!(fs::read_to_string(path.join("new file.txt")).unwrap(), "untracked\n");
    assert_eq!(fs::read_to_string(path.join("local.env")).unwrap(), "from main repo\n");
    assert!(!path.join("ignored_dir").exists());
    assert!(!diff_path.exists());
    assert!(load_archived_worktree(home, id).is_none());
    assert!(git(&repo, &["show-ref", "--verify", reference]).is_err());
}

#[test]
fn worktree_archive_does_not_replace_existing_snapshot() {
    let tmp = Tmp::new("worktree-archive-existing");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    fs::write(path.join("a.txt"), "first change").unwrap();
    let snapshot = crate::git::checkpoint::save_worktree_archive(&path, &archive_key("thread")).unwrap();
    fs::write(path.join("a.txt"), "second change").unwrap();
    assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err(), "すでに保管したスナップショットがあります");
    assert_eq!(git(&repo, &["rev-parse", &snapshot.git_ref]).unwrap(), snapshot.commit);
    assert_eq!(git(&repo, &["show", &format!("{}:a.txt", snapshot.commit)]).unwrap(), "first change");
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "second change");
    assert!(list_archived_worktrees(home).is_empty());
}

#[test]
fn worktree_archive_remove_failure_keeps_restorable_snapshot() {
    let tmp = Tmp::new("worktree-archive-locked");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    let path_arg = path.to_str().unwrap();
    fs::write(path.join("missing.txt"), "recover me").unwrap();
    let error = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
        git(&repo, &["worktree", "lock", path_arg]).unwrap();
        true
    }).unwrap_err();
    assert!(error.contains("locked"), "{error}");
    let record = load_archived_worktree(home, "thread").unwrap();
    let reference = record.snapshot_ref.as_deref().unwrap();
    let snapshot = record.snapshot_commit.as_deref().unwrap();
    assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), snapshot);
    assert!(archive_worktree(home, "thread", &path, &Location::Native, 1).is_err());
    assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), snapshot);
    git(&repo, &["worktree", "unlock", path_arg]).unwrap();
    fs::remove_file(path.join("missing.txt")).unwrap();
    assert_eq!(restore_archived_worktree(home, "thread").unwrap().path, normalized_path(&path));
    assert_eq!(fs::read_to_string(path.join("missing.txt")).unwrap(), "recover me");
}

#[test]
fn worktree_restore_uses_archived_head_when_branch_advances() {
    let tmp = Tmp::new("worktree-restore-advanced");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    fs::write(path.join("a.txt"), "archived change\n").unwrap();
    let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
    git(&repo, &["switch", "topic"]).unwrap();
    fs::write(repo.join("later.txt"), "new commit\n").unwrap();
    git(&repo, &["add", "later.txt"]).unwrap();
    git(&repo, &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "-m", "advance branch"]).unwrap();
    let tip = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    git(&repo, &["switch", "main"]).unwrap();

    // 同じブランチ名でも先端が違う既存 worktree へは復元しない。
    git(&repo, &["worktree", "add", "--", path.to_str().unwrap(), "topic"]).unwrap();
    assert!(restore_archived_worktree(home, "thread").is_err());
    assert_eq!(git(&path, &["status", "--short"]).unwrap(), "");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), tip);
    remove_managed(&home.join(".hisyocode"), &path).unwrap();

    let restored = restore_archived_worktree(home, "thread").unwrap();
    assert!(restored.detached_at_archived_head);
    assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), "");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), record.head_commit.unwrap());
    assert_eq!(git(&path, &["status", "--short"]).unwrap(), "M a.txt");
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "archived change\n");
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/topic"]).unwrap(), tip);
}

#[test]
fn worktree_restore_retries_cleanup_after_snapshot_is_applied() {
    let tmp = Tmp::new("worktree-restore-retry");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    fs::write(path.join("new.txt"), "archived change").unwrap();
    let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
    let reference = record.snapshot_ref.as_deref().unwrap();
    let diff = archived_worktree_diff_path(home, "thread");
    fs::create_dir(&diff).unwrap();
    assert!(restore_archived_worktree(home, "thread").is_err());
    assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "archived change");
    assert_eq!(load_archived_worktree(home, "thread"), Some(record.clone()));
    fs::remove_dir(&diff).unwrap();
    write_archived_worktree_diff(home, &record).unwrap();
    fs::write(path.join("new.txt"), "independent change").unwrap();
    assert_eq!(restore_archived_worktree(home, "thread").unwrap_err(), "復元先の worktree に変更があります");
    assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "independent change");
    fs::write(path.join("new.txt"), "archived change").unwrap();
    assert_eq!(restore_archived_worktree(home, "thread").unwrap().path, normalized_path(&path));
    assert!(load_archived_worktree(home, "thread").is_none());
    assert!(git(&repo, &["rev-parse", "--verify", reference]).is_err());
    assert!(!diff.exists());
}

#[test]
fn worktree_archive_restores_changes_only_in_the_index() {
    let tmp = Tmp::new("archive-index");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    let head = git(&path, &["rev-parse", "HEAD"]).unwrap();
    fs::write(path.join("a.txt"), "only staged").unwrap();
    git(&path, &["add", "a.txt"]).unwrap();
    fs::write(path.join("a.txt"), "one").unwrap();
    let status = git(&path, &["status", "--porcelain"]).unwrap();
    let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
    let staged = record.staged_commit.as_deref().unwrap();
    let snapshot = record.snapshot_commit.as_deref().unwrap();
    assert_eq!(git(&repo, &["rev-parse", &format!("{snapshot}^")]).unwrap(), staged);
    assert!(record.had_changes);
    assert_eq!(record.changed_files, ["a.txt"]);
    let diff = fs::read_to_string(write_archived_worktree_diff(home, &record).unwrap()).unwrap();
    assert!(diff.contains("+only staged") && diff.contains("+one"));

    restore_archived_worktree(home, "thread").unwrap();
    assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), status);
    assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "only staged");
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "one");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), "topic");
}

#[test]
fn worktree_archive_restores_both_versions_of_force_added_ignored_file() {
    let tmp = Tmp::new("archive-force-added");
    let home = &tmp.0;
    let repo = archive_repo(home);
    fs::write(repo.join(".git/info/exclude"), "ignored.txt\n").unwrap();
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    fs::write(path.join("ignored.txt"), "staged").unwrap();
    git(&path, &["add", "-f", "ignored.txt"]).unwrap();
    fs::write(path.join("ignored.txt"), "worktree").unwrap();
    archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
    restore_archived_worktree(home, "thread").unwrap();
    assert_eq!(git(&path, &["show", ":ignored.txt"]).unwrap(), "staged");
    assert_eq!(fs::read_to_string(path.join("ignored.txt")).unwrap(), "worktree");
}

#[test]
fn worktree_archive_rolls_back_when_protection_changes_after_snapshot() {
    for edit_index in [false, true] {
        let tmp = Tmp::new("archive-edit");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("a.txt"), "snapshot").unwrap();
        let result = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
            if edit_index {
                git(&path, &["add", "a.txt"]).unwrap();
            } else {
                fs::write(path.join("a.txt"), "new edit").unwrap();
            }
            false
        }).unwrap();
        assert!(result.is_none());
        if edit_index {
            assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "snapshot");
        } else {
            assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "new edit");
        }
        assert!(list_archived_worktrees(home).is_empty());
        assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
    }
}

#[test]
fn worktree_archive_cancels_when_files_or_index_change_after_snapshot() {
    for edit_index in [false, true] {
        let tmp = Tmp::new("archive-change-during-check");
        let home = &tmp.0;
        let repo = archive_repo(home);
        let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
        fs::write(path.join("a.txt"), "snapshot").unwrap();
        let result = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
            if edit_index {
                fs::write(path.join("a.txt"), "index edit").unwrap();
                git(&path, &["add", "a.txt"]).unwrap();
            } else {
                fs::write(path.join("a.txt"), "worktree edit").unwrap();
            }
            true
        }).unwrap_err();
        assert_eq!(result, "保管中に worktree の変更を検出したため、削除を中止しました");
        assert!(path.exists());
        if edit_index { assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "index edit"); }
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), if edit_index { "index edit" } else { "worktree edit" });
        assert!(load_archived_worktree(home, "thread").is_none());
        assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
    }
}

#[test]
fn worktree_archive_refuses_repository_inside_ignored_directory() {
    let tmp = Tmp::new("archive-ignored-repo");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    fs::write(path.join(".gitignore"), "ignored_sub/\n").unwrap();
    let nested = path.join("ignored_sub");
    fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "--bare"]).unwrap();
    assert!(git(&path, &["check-ignore", "ignored_sub"]).is_ok());
    let error = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err();
    assert_eq!(error, "入れ子の Git リポジトリがあるため保管を中止しました");
    assert!(nested.join("HEAD").is_file());
    assert!(nested.join("objects").is_dir());
    assert!(list_archived_worktrees(home).is_empty());
    assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
}

#[test]
fn worktree_archive_refuses_during_merge_even_after_conflict_resolution() {
    let tmp = Tmp::new("archive-merge-operation");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    git(&path, &["checkout", "-b", "merge-source"]).unwrap();
    fs::write(path.join("a.txt"), "source").unwrap();
    git(&path, &["add", "a.txt"]).unwrap();
    git(&path, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "source"]).unwrap();
    git(&path, &["checkout", "topic"]).unwrap();
    fs::write(path.join("a.txt"), "target").unwrap();
    git(&path, &["add", "a.txt"]).unwrap();
    git(&path, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "target"]).unwrap();
    assert!(git(&path, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "merge", "--no-ff", "--no-commit", "merge-source"]).is_err());
    assert!(path.join(".git").is_file());
    let merge_head = PathBuf::from(git(&path, &["rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"]).unwrap());
    assert!(merge_head.exists());
    fs::write(path.join("a.txt"), "resolved").unwrap();
    git(&path, &["add", "a.txt"]).unwrap();

    assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err(), "Git の操作途中のため保管を中止しました");
    assert!(merge_head.exists());
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "resolved");
    assert!(list_archived_worktrees(home).is_empty());
}

#[test]
fn worktree_archive_refuses_during_sequencer_operation() {
    let tmp = Tmp::new("archive-sequencer-operation");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    let sequencer = PathBuf::from(git(&path, &["rev-parse", "--path-format=absolute", "--git-path", "sequencer/todo"]).unwrap());
    fs::create_dir_all(sequencer.parent().unwrap()).unwrap();
    fs::write(&sequencer, "pick deadbeef commit\n").unwrap();
    assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap_err(), "Git の操作途中のため保管を中止しました");
    assert!(sequencer.is_file());
    assert!(list_archived_worktrees(home).is_empty());
    assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
}

#[test]
fn worktree_restore_retains_archive_when_includes_fail_and_allows_retry() {
    let tmp = Tmp::new("restore-includes-retry");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    fs::write(path.join("a.txt"), "staged change").unwrap();
    git(&path, &["add", "a.txt"]).unwrap();
    fs::write(path.join("a.txt"), "unstaged change").unwrap();
    let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
    let reference = record.snapshot_ref.as_deref().unwrap();
    let include = worktree_include_path(&repo);
    fs::create_dir(&include).unwrap();
    assert!(restore_archived_worktree(home, "thread").is_err());
    assert_eq!(load_archived_worktree(home, "thread"), Some(record.clone()));
    assert_eq!(git(&repo, &["rev-parse", reference]).unwrap(), record.snapshot_commit.as_deref().unwrap());
    assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "staged change");
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "unstaged change");

    fs::remove_dir(&include).unwrap();
    fs::write(&include, "example.env\n").unwrap();
    fs::write(repo.join("example.env"), "copy me").unwrap();
    restore_archived_worktree(home, "thread").unwrap();
    assert_eq!(fs::read_to_string(path.join("example.env")).unwrap(), "copy me");
    assert_eq!(git(&path, &["show", ":a.txt"]).unwrap(), "staged change");
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "unstaged change");
    assert!(load_archived_worktree(home, "thread").is_none());
    assert!(git(&repo, &["rev-parse", "--verify", reference]).is_err());
}

#[test]
fn worktree_restore_retries_includes_without_an_archived_head() {
    let tmp = Tmp::new("restore-unborn-retry");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    git(&path, &["update-ref", "-d", "HEAD"]).unwrap();
    git(&path, &["read-tree", "--empty"]).unwrap();
    fs::remove_file(path.join("a.txt")).unwrap();
    fs::write(path.join("new.txt"), "staged").unwrap();
    git(&path, &["add", "new.txt"]).unwrap();
    fs::write(path.join("new.txt"), "worktree").unwrap();
    let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
    assert!(record.head_commit.is_none());
    let include = worktree_include_path(&repo);
    fs::create_dir(&include).unwrap();
    assert!(restore_archived_worktree(home, "thread").is_err());
    assert_eq!(load_archived_worktree(home, "thread"), Some(record));
    fs::remove_dir(&include).unwrap();
    restore_archived_worktree(home, "thread").unwrap();
    assert_eq!(git(&path, &["show", ":new.txt"]).unwrap(), "staged");
    assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "worktree");
}

#[test]
fn worktree_restore_retries_unborn_archive_after_fallback_branch_collision() {
    let tmp = Tmp::new("restore-unborn-fallback-retry");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    git(&path, &["update-ref", "-d", "HEAD"]).unwrap();
    git(&path, &["read-tree", "--empty"]).unwrap();
    fs::remove_file(path.join("a.txt")).unwrap();
    fs::write(path.join("new.txt"), "unborn contents").unwrap();
    git(&path, &["add", "new.txt"]).unwrap();
    archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();

    git(&repo, &["switch", "-c", "topic"]).unwrap();
    fs::write(repo.join("later.txt"), "collision commit").unwrap();
    git(&repo, &["add", "later.txt"]).unwrap();
    git(&repo, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "collision"]).unwrap();
    let include = worktree_include_path(&repo);
    fs::create_dir(&include).unwrap();
    assert!(restore_archived_worktree(home, "thread").is_err());
    assert!(path.exists());
    assert!(load_archived_worktree(home, "thread").is_some());
    fs::remove_dir(&include).unwrap();
    restore_archived_worktree(home, "thread").unwrap();
    assert_eq!(git(&path, &["branch", "--show-current"]).unwrap(), format!("hisyocode-restore-{}", archive_key("thread")));
    assert_eq!(git(&path, &["show", ":new.txt"]).unwrap(), "unborn contents");
}

#[test]
fn worktree_restore_keeps_untracked_files_untracked_without_initial_commit() {
    let tmp = Tmp::new("restore-unborn-untracked");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    git(&path, &["update-ref", "-d", "HEAD"]).unwrap();
    git(&path, &["read-tree", "--empty"]).unwrap();
    fs::remove_file(path.join("a.txt")).unwrap();
    fs::write(path.join("new.txt"), "untracked").unwrap();
    let record = archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap().unwrap();
    assert!(record.head_commit.is_none());
    let include = worktree_include_path(&repo);
    fs::create_dir(&include).unwrap();
    assert!(restore_archived_worktree(home, "thread").is_err());
    assert_eq!(load_archived_worktree(home, "thread"), Some(record));
    assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), "?? new.txt");
    assert_eq!(fs::read_to_string(path.join("new.txt")).unwrap(), "untracked");
    assert_eq!(git(&path, &["symbolic-ref", "--short", "HEAD"]).unwrap(), "topic");
    fs::remove_dir(&include).unwrap();
    fs::write(&include, "").unwrap();
    restore_archived_worktree(home, "thread").unwrap();
    assert!(load_archived_worktree(home, "thread").is_none());
    assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), "?? new.txt");
}

#[cfg(unix)]
#[test]
fn worktree_includes_reject_destination_symlink_outside_worktree() {
    use std::os::unix::fs::symlink;

    let tmp = Tmp::new("include-destination");
    let home = &tmp.0;
    let repo = archive_repo(home);
    let dest = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    let outside = home.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, dest.join("config")).unwrap();
    fs::create_dir_all(repo.join("config/nested")).unwrap();
    fs::write(repo.join("config/nested/settings"), "private").unwrap();
    fs::write(worktree_include_path(&repo), "config/\n").unwrap();
    let error = copy_worktree_includes(&repo, &dest).unwrap_err();
    assert!(error.contains("worktree の外"));
    assert!(!outside.join("nested").exists());
}

#[test]
fn worktree_archive_keeps_files_when_protection_changes_after_snapshot() {
    let tmp = Tmp::new("worktree-archive-protected");
    let home = &tmp.0;
    let repo = home.join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    let path = create_worktree(&repo, "topic", &home.join(".hisyocode")).unwrap();
    fs::write(path.join("unfinished.txt"), "keep").unwrap();
    let records = archive_worktree_if(home, "thread", &path, &Location::Native, 0, || {
        assert!(!git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
        false
    }).unwrap();
    assert!(records.is_none());
    assert_eq!(fs::read_to_string(path.join("unfinished.txt")).unwrap(), "keep");
    assert!(list_archived_worktrees(home).is_empty());
    assert!(git(&repo, &["for-each-ref", "refs/hisyocode/worktree-archive"]).unwrap().is_empty());
}

#[test]
fn archive_leaves_unmanaged_and_nonlinked_repositories_alone() {
    let tmp = Tmp::new("worktree-unmanaged");
    let home = &tmp.0;
    for path in [home.join("external"), home.join(".hisyocode/worktrees/repo/standalone")] {
        fs::create_dir_all(&path).unwrap();
        init_repo(&path);
        assert_eq!(archive_worktree(home, "thread", &path, &Location::Native, 0).unwrap(), None);
        assert!(path.join("a.txt").is_file());
    }
    assert!(list_archived_worktrees(home).is_empty());
}

#[test]
fn cleanup_ranks_old_worktrees_after_excluding_shared_protected_paths() {
    let tmp = Tmp::new("worktree-candidates");
    let base = tmp.0.join(".hisyocode");
    let day = 86_400_000;
    let make = |id: &str, path: &str, day_number, eligible, protected| WorktreeCandidate {
        thread_id: id.into(), worktree_path: base.join("worktrees/repo").join(path),
        location: Location::Native, last_activity_ms: day_number * day, eligible, protected,
    };
    let candidates = [
        make("running", "running", 1, true, true),
        make("shared-running", "running", 2, true, false),
        make("pin", "pin", 1, true, true),
        make("shared-pin", "pin", 2, true, false),
        make("selected", "selected", 1, true, true),
        make("active", "active", 1, false, false),
        make("shared-active", "active", 2, true, false),
        make("fresh", "fresh", 10, true, false),
        make("older-duplicate", "fresh", 1, true, false),
        make("over-count", "over-count", 9, true, false),
        make("over-age", "over-age", 3, true, false),
        make("unmanaged", "too/deep", 1, true, false),
    ];
    let ids = |max_kept, max_age_days| select_worktrees_to_archive(&candidates, WorktreeCleanupPrefs {
        archive_on_thread_archive: false, max_kept, max_age_days,
    }, 10 * day, &base).into_iter().map(|c| c.thread_id).collect::<Vec<_>>();
    assert_eq!(ids(0, 7), ["over-age"]);
    assert_eq!(ids(1, 0), ["over-count", "over-age"]);
    assert_eq!(ids(1, 7), ["over-count", "over-age"]);
    assert!(ids(0, 0).is_empty());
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
    let first = crate::project::project_actions::add(&repo, "first", "sh", vec!["-c".into(), "echo first >> order".into()]).unwrap();
    crate::project::project_actions::set_when(&repo, &first.id, Some("worktree")).unwrap();
    let second = crate::project::project_actions::add(&repo, "second", "sh", vec!["-c".into(), "echo second >> order".into()]).unwrap();
    crate::project::project_actions::set_when(&repo, &second.id, Some("worktree")).unwrap();
    let source = crate::terminal::ProjectDirectory::new(&repo, crate::agent::location::Location::Native).unwrap();
    let worktree = crate::terminal::ProjectDirectory::new(&dest, crate::agent::location::Location::Native).unwrap();
    run_worktree_setup(&tmp.0, &source, &worktree).unwrap();
    assert!(!dest.join("order").exists());
    crate::project::project_actions::set_permission(&tmp.0, &source, true).unwrap();
    run_worktree_setup(&tmp.0, &source, &worktree).unwrap();
    assert_eq!(fs::read_to_string(dest.join("order")).unwrap(), "first\nsecond\n");
}

#[test]
fn setup_failure_keeps_command_output_and_saved_log_and_stops_later_actions() {
    let tmp = Tmp::new("setup-failure");
    let repo = tmp.0.join("repo"); let dest = tmp.0.join("dest");
    fs::create_dir_all(&repo).unwrap(); fs::create_dir_all(&dest).unwrap(); init_repo(&repo);
    for (label, command) in [("fail", "echo out; echo err >&2; exit 7"), ("later", "touch later")] {
        let action = crate::project::project_actions::add(&repo, label, "sh", vec!["-c".into(), command.into()]).unwrap();
        crate::project::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
    }
    let source = crate::terminal::ProjectDirectory::new(&repo, crate::agent::location::Location::Native).unwrap();
    let worktree = crate::terminal::ProjectDirectory::new(&dest, crate::agent::location::Location::Native).unwrap();
    crate::project::project_actions::set_permission(&tmp.0, &source, true).unwrap();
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
    let action = crate::project::project_actions::add(&repo, "fail", "sh", vec!["-c".into(), "head -c 6000 /dev/zero | tr '\\0' x; printf ROOT_CAUSE_MARKER; exit 9".into()]).unwrap();
    crate::project::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
    let source = crate::terminal::ProjectDirectory::new(&repo, crate::agent::location::Location::Native).unwrap();
    let worktree = crate::terminal::ProjectDirectory::new(&dest, crate::agent::location::Location::Native).unwrap();
    crate::project::project_actions::set_permission(&tmp.0, &source, true).unwrap();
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
    let (path, created, branch_created) = create_worktree_from_checked(&repo, "feature", &base.0, None).unwrap();
    assert!(created);
    fs::write(path.join("keep.txt"), "keep").unwrap();
    let (reused, created, reused_branch_created) = create_worktree_from_checked(&repo, "feature", &base.0, None).unwrap();
    assert_eq!(path, reused);
    assert!(branch_created && !reused_branch_created);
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
