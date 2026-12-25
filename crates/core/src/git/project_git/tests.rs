use super::*;
#[cfg(target_os = "linux")]
use super::refresh::{
    batch_command, batch_output, frame_output, parse_refresh, read_frame, read_patch, read_patch_data, run_batch,
};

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
