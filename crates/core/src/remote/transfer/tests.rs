use super::*;

#[test]
fn joins_worktree_paths_in_the_destination_location() {
    let wsl = Location::Wsl { distro: "Ubuntu".into() };
    let base = Path::new("/home/user/tree");
    assert_eq!(join_location_path(base, "", &wsl).as_os_str(), "/home/user/tree");
    assert_eq!(
        join_location_path(base, r"packages\new-app", &wsl).as_os_str(),
        "/home/user/tree/packages/new-app"
    );
    let native = Path::new("tree");
    assert_eq!(join_location_path(native, "", &Location::Native), native);
    assert_eq!(
        join_location_path(native, "sub", &Location::Native),
        native.join("sub")
    );
}

#[test]
fn keeps_the_temporary_index_path_in_wsl_format() {
    let wsl = Location::Wsl { distro: "Ubuntu".into() };
    let parent = Path::new("/home/user/repo/.git/worktrees/task");
    let temp = join_location_path(parent, ".tmpTest", &wsl);
    assert_eq!(
        join_location_path(&temp, "index", &wsl).as_os_str(),
        "/home/user/repo/.git/worktrees/task/.tmpTest/index"
    );
}

fn repository(parent: &Path, name: &str) -> ProjectDirectory {
    let root = parent.join(name);
    fs::create_dir(&root).unwrap();
    let repo = ProjectDirectory::new(&root, Location::Native).unwrap();
    git_ok(&repo, &["init", "-b", "main"]);
    git_ok(&repo, &["config", "core.autocrlf", "false"]);
    git_ok(&repo, &["config", "core.hooksPath", ".git/hooks"]);
    git_ok(&repo, &["config", "commit.gpgsign", "false"]);
    git_ok(&repo, &["config", "user.name", "Test"]);
    git_ok(&repo, &["config", "user.email", "test@example.invalid"]);
    repo
}

fn git_ok(repo: &ProjectDirectory, args: &[&str]) -> Vec<u8> {
    git(repo, args).unwrap_or_else(|error| panic!("git {args:?}: {error}"))
}

fn baseline(repo: &ProjectDirectory, bytes: &[u8]) {
    fs::write(repo.cwd.join("tracked"), bytes).unwrap();
    git_ok(repo, &["add", "tracked"]);
    git_ok(repo, &["commit", "-m", "initial"]);
}

#[test]
fn transfers_binary_index_and_worktree_changes_from_a_subfolder() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    for repo in [&source, &target] {
        baseline(repo, b"original\0");
    }
    fs::write(source.cwd.join("tracked"), b"staged\0").unwrap();
    git_ok(&source, &["add", "tracked"]);
    fs::write(source.cwd.join("tracked"), b"later\0").unwrap();
    fs::create_dir(source.cwd.join("sub")).unwrap();
    let new = source.cwd.join("sub/new");
    fs::write(&new, b"new\0").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let sub = ProjectDirectory::new(&source.cwd.join("sub"), Location::Native).unwrap();
    let changes = capture_working_tree_changes(&sub).unwrap().unwrap();
    assert_eq!(changes.base_branch.as_deref(), Some("main"));
    assert!(changes.base_head.is_some());
    assert_eq!(changes.tracked_files, ["tracked"]);
    assert_eq!(changes.total_files(), 2);
    let report = apply_working_tree_changes(&target, &changes).unwrap();
    assert_eq!(
        report,
        ApplyChangesReport {
            applied_tracked: 1,
            applied_untracked: 1,
            used_three_way: false,
            resolved_cwd: None,
        }
    );
    for repo in [&source, &target] {
        assert_eq!(fs::read(repo.cwd.join("tracked")).unwrap(), b"later\0");
        assert_eq!(fs::read(repo.cwd.join("sub/new")).unwrap(), b"new\0");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_ne!(
                fs::metadata(repo.cwd.join("sub/new"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0
            );
        }
    }
    assert_eq!(git_ok(&source, &["show", ":tracked"]), b"staged\0");
    assert_eq!(git_ok(&target, &["show", ":tracked"]), b"staged\0");
}

#[test]
fn transfers_index_changes_even_when_the_worktree_matches_head() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    for repo in [&source, &target] {
        baseline(repo, b"original\n");
    }
    fs::write(source.cwd.join("tracked"), b"staged\n").unwrap();
    git_ok(&source, &["add", "tracked"]);
    fs::write(source.cwd.join("tracked"), b"original\n").unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    apply_working_tree_changes(&target, &changes).unwrap();
    assert_eq!(git_ok(&target, &["show", ":tracked"]), b"staged\n");
    assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"original\n");
    assert_eq!(
        apply_working_tree_changes(&target, &changes).unwrap(),
        ApplyChangesReport::default()
    );
}

#[test]
fn applies_worktree_subfolder_and_uses_root_for_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    baseline(&source, b"original");
    fs::create_dir_all(source.cwd.join("packages/app")).unwrap();
    fs::write(source.cwd.join("packages/app/readme"), b"app").unwrap();
    git_ok(&source, &["add", "packages"]);
    git_ok(&source, &["commit", "-m", "app"]);
    let sub =
        ProjectDirectory::new(&source.cwd.join("packages/app"), Location::Native).unwrap();
    let tree =
        create_worktree(temp.path(), &sub, "transfer", Some("task".into()), None).unwrap();
    assert_eq!(tree.cwd, tree.worktree_root.join("packages/app"));
    assert!(tree.cwd.join("readme").is_file());
    assert!(cleanup_worktree(temp.path(), None, &sub, &tree.cwd, None).is_err());
    cleanup_worktree(
        temp.path(),
        None,
        &sub,
        &tree.worktree_root,
        Some(&tree.branch),
    )
    .unwrap();
    assert!(!tree.worktree_root.exists());
}

#[test]
fn handles_an_unborn_repository_without_mutating_its_index() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    assert!(capture_working_tree_changes(&source)
        .unwrap()
        .unwrap()
        .is_empty());
    fs::write(source.cwd.join("tracked"), b"staged").unwrap();
    git_ok(&source, &["add", "tracked"]);
    fs::write(source.cwd.join("tracked"), b"unstaged").unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    assert_eq!(changes.base_head, None);
    assert_eq!(
        apply_working_tree_changes(&target, &changes)
            .unwrap()
            .applied_tracked,
        1
    );
    assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"unstaged");
    assert_eq!(git_ok(&source, &["show", ":tracked"]), b"staged");
}

#[test]
fn rolls_back_tracked_changes_on_untracked_collision() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    for repo in [&source, &target] {
        baseline(repo, b"original\n");
    }
    fs::write(source.cwd.join("tracked"), "staged\n").unwrap();
    git_ok(&source, &["add", "tracked"]);
    fs::write(source.cwd.join("tracked"), "unstaged\n").unwrap();
    fs::create_dir(source.cwd.join("a-new-dir")).unwrap();
    fs::write(source.cwd.join("a-new-dir/new"), "new").unwrap();
    fs::write(source.cwd.join("conflict"), "source").unwrap();
    fs::write(target.cwd.join("conflict"), "target").unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    let error = apply_working_tree_changes(&target, &changes).unwrap_err();
    assert!(error.contains("同名"), "{error}");
    assert_eq!(
        fs::read(target.cwd.join("tracked")).unwrap(),
        b"original\n",
        "{error}"
    );
    assert_eq!(git_ok(&target, &["show", ":tracked"]), b"original\n");
    assert_eq!(fs::read(target.cwd.join("conflict")).unwrap(), b"target");
    assert!(!target.cwd.join("a-new-dir").exists());
    let mut broken = changes.clone();
    broken.unstaged_patch_base64 = STANDARD.encode(b"invalid unstaged patch");
    assert!(apply_working_tree_changes(&target, &broken).is_err());
    assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"original\n");
    assert_eq!(git_ok(&target, &["show", ":tracked"]), b"original\n");
    fs::write(target.cwd.join("conflict"), "source").unwrap();
    assert_eq!(
        apply_working_tree_changes(&target, &changes)
            .unwrap()
            .applied_untracked,
        1
    );
}

#[test]
fn applies_a_clean_three_way_and_leaves_conflicts_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let merged = repository(temp.path(), "merged");
    let conflict = repository(temp.path(), "conflict");
    for repo in [&source, &merged, &conflict] {
        baseline(repo, b"a\nb\nc\nd\ne\n");
    }
    fs::write(source.cwd.join("tracked"), "a\nfrom source\nc\nd\ne\n").unwrap();
    fs::write(source.cwd.join("new"), "new").unwrap();
    fs::write(merged.cwd.join("tracked"), "a\nb\nc\nfrom target\ne\n").unwrap();
    fs::write(conflict.cwd.join("tracked"), "a\nfrom target\nc\nd\ne\n").unwrap();
    git_ok(&merged, &["add", "tracked"]);
    git_ok(&conflict, &["add", "tracked"]);
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    let report = apply_working_tree_changes(&merged, &changes).unwrap();
    assert_eq!(
        git_ok(&merged, &["show", ":tracked"]),
        b"a\nb\nc\nfrom target\ne\n"
    );
    assert!(report.used_three_way);
    assert_eq!(
        fs::read(merged.cwd.join("tracked")).unwrap(),
        b"a\nfrom source\nc\nfrom target\ne\n"
    );
    git_ok(&merged, &["checkout", "--", "tracked"]);
    fs::write(merged.cwd.join("new"), "collision").unwrap();
    assert!(apply_working_tree_changes(&merged, &changes)
        .unwrap_err()
        .contains("同名"));
    assert_eq!(
        fs::read(merged.cwd.join("tracked")).unwrap(),
        b"a\nb\nc\nfrom target\ne\n"
    );
    assert_eq!(
        git_ok(&merged, &["show", ":tracked"]),
        b"a\nb\nc\nfrom target\ne\n"
    );
    assert!(apply_working_tree_changes(&conflict, &changes).is_err());
    assert!(!conflict.cwd.join("new").exists());
    assert_eq!(
        fs::read(conflict.cwd.join("tracked")).unwrap(),
        b"a\nfrom target\nc\nd\ne\n"
    );
    assert!(git_ok(&conflict, &["ls-files", "-u"]).is_empty());
}

#[test]
fn rejects_empty_unstaged_merge_when_only_the_index_matches() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    for repo in [&source, &target] {
        baseline(repo, b"base\n");
        fs::write(repo.cwd.join("tracked"), b"transferred\n").unwrap();
    }
    git_ok(&target, &["add", "tracked"]);
    fs::write(target.cwd.join("tracked"), b"local edit\n").unwrap();

    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    let patch = STANDARD.decode(&changes.unstaged_patch_base64).unwrap();
    assert!(three_way_patch(&target, &patch).unwrap().is_empty());
    assert!(apply_working_tree_changes(&target, &changes).unwrap_err().contains("競合"));
    assert_eq!(git_ok(&target, &["show", ":tracked"]), b"transferred\n");
    assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"local edit\n");
}

#[test]
fn resolves_the_worktree_subfolder_created_by_transferred_changes() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repository(temp.path(), "source");
    baseline(&repo, b"base\n");
    let subfolder = repo.cwd.join("packages/new-app");
    fs::create_dir_all(&subfolder).unwrap();
    fs::write(subfolder.join("file"), "new").unwrap();
    let source = ProjectDirectory::new(&subfolder, Location::Native).unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    let tree = create_worktree(temp.path(), &source, "transfer", Some("task".into()), None).unwrap();
    assert_eq!(tree.relative_subdir.as_deref(), Some("packages/new-app"));
    assert_eq!(tree.cwd, tree.worktree_root);
    let target = ProjectDirectory::new(&tree.worktree_root, Location::Native).unwrap();

    let report = apply_changes_with_subdir(&target, &changes, tree.relative_subdir.as_deref()).unwrap();
    let new_cwd = tree.worktree_root.join("packages/new-app");
    assert_eq!(report.resolved_cwd.as_deref(), Some(new_cwd.as_path()));
    assert_eq!(fs::read(new_cwd.join("file")).unwrap(), b"new");
    cleanup_worktree(temp.path(), None, &source, &tree.worktree_root, Some("task")).unwrap();
}

#[test]
fn same_working_tree_resolves_subfolders_but_distinguishes_linked_worktrees() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    baseline(&source, b"original");
    let sub = source.cwd.join("sub");
    fs::create_dir(&sub).unwrap();
    let sub = ProjectDirectory::new(&sub, Location::Native).unwrap();
    let tree =
        create_worktree(temp.path(), &source, "transfer", Some("other".into()), None).unwrap();
    let target = ProjectDirectory::new(&tree.worktree_root, Location::Native).unwrap();
    assert!(same_working_tree(&source, &sub).unwrap());
    assert!(same_working_tree(&sub, &source).unwrap());
    assert!(!same_working_tree(&sub, &target).unwrap());
}

#[test]
#[cfg(unix)]
fn untracked_symlinks_and_nested_repositories_are_skipped() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    baseline(&source, b"original");
    fs::write(source.cwd.join("tracked"), b"modified").unwrap();
    fs::write(source.cwd.join("new"), b"new").unwrap();
    std::os::unix::fs::symlink("tracked", source.cwd.join("link")).unwrap();
    let nested = repository(&source.cwd, "nested");
    baseline(&nested, b"nested");

    let summary = summarize_working_tree_changes(&source).unwrap().unwrap();
    let captured = capture_working_tree_changes(&source).unwrap().unwrap();
    assert_eq!(summary.skipped_entries, ["link", "nested/"]);
    assert_eq!(captured.skipped_entries, summary.skipped_entries);
    assert_eq!(captured.tracked_files, ["tracked"]);
    assert_eq!(captured.untracked_files[0].path, "new");
    assert_eq!((summary.tracked_count, summary.untracked_count), (1, 1));
    assert_eq!(summary.base_branch, captured.base_branch);
    assert_eq!(summary.base_head, captured.base_head);
}

#[test]
fn summary_counts_files_over_the_capture_limit() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repository(temp.path(), "source");
    baseline(&repo, b"original");
    fs::write(repo.cwd.join("tracked"), b"modified").unwrap();
    fs::File::create(repo.cwd.join("large"))
        .unwrap()
        .set_len(MAX_TRANSFER_BYTES as u64 + 1)
        .unwrap();
    let summary = summarize_working_tree_changes(&repo).unwrap().unwrap();
    assert_eq!((summary.tracked_count, summary.untracked_count), (1, 1));
    assert_eq!(summary.base_branch.as_deref(), Some("main"));
    assert_eq!(
        summary.base_head.as_deref(),
        Some(git_string(&repo, &["rev-parse", "HEAD"]).unwrap().as_str())
    );
    assert_eq!(capture_working_tree_changes(&repo).unwrap_err(), TOO_LARGE);
}

#[test]
fn rejects_oversize_git_stdout_and_json_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repository(temp.path(), "source");
    baseline(&repo, b"original\n");
    fs::write(repo.cwd.join("tracked"), vec![b'x'; MAX_TRANSFER_BYTES + 1]).unwrap();
    assert_eq!(capture_working_tree_changes(&repo).unwrap_err(), TOO_LARGE);
    fs::write(repo.cwd.join("tracked"), b"original\n").unwrap();
    let mut changes = capture_working_tree_changes(&repo).unwrap().unwrap();
    changes
        .skipped_entries
        .push("\"".repeat(MAX_TRANSFER_JSON_BYTES / 2));
    assert!(changes
        .check_json_size()
        .unwrap_err()
        .contains(JSON_TOO_LARGE));
}

#[test]
fn applying_the_same_patch_again_preserves_whitespace_and_untracked_files() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    for repo in [&source, &target] {
        baseline(repo, b"original\n");
    }
    git_ok(&source, &["config", "color.ui", "always"]);
    git_ok(&target, &["config", "apply.whitespace", "fix"]);
    fs::write(source.cwd.join("tracked"), b"changed  \n").unwrap();
    fs::write(source.cwd.join("new"), b"new").unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    assert_eq!(
        apply_working_tree_changes(&target, &changes)
            .unwrap()
            .applied_tracked,
        1
    );
    assert_eq!(
        apply_working_tree_changes(&target, &changes).unwrap(),
        ApplyChangesReport::default()
    );
    assert_eq!(
        fs::read(target.cwd.join("tracked")).unwrap(),
        b"changed  \n"
    );
    assert_eq!(fs::read(target.cwd.join("new")).unwrap(), b"new");
}

#[test]
fn keeps_the_untracked_copy_of_a_deleted_index_entry_on_apply_and_retry() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    for repo in [&source, &target] {
        baseline(repo, b"original\n");
        fs::write(repo.cwd.join("cached [entry]"), b"index\0").unwrap();
        fs::write(repo.cwd.join("unchanged"), b"unchanged\n").unwrap();
        git_ok(repo, &["add", "cached [entry]", "unchanged"]);
        git_ok(repo, &["commit", "-m", "cached entry"]);
    }
    git_ok(
        &source,
        &["rm", "--cached", "--", "cached [entry]", "unchanged"],
    );
    fs::write(source.cwd.join("cached [entry]"), b"replacement\0").unwrap();
    fs::write(source.cwd.join("tracked"), b"changed\n").unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    assert_eq!(
        changes.tracked_files,
        ["cached [entry]", "tracked", "unchanged"]
    );
    assert_eq!(changes.untracked_files[0].path, "cached [entry]");
    assert_eq!(
        apply_working_tree_changes(&target, &changes)
            .unwrap()
            .applied_untracked,
        2
    );
    assert_eq!(
        apply_working_tree_changes(&target, &changes).unwrap(),
        ApplyChangesReport::default()
    );
    assert_eq!(
        fs::read(target.cwd.join("cached [entry]")).unwrap(),
        b"replacement\0"
    );
    assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"changed\n");
    assert_eq!(
        fs::read(target.cwd.join("unchanged")).unwrap(),
        b"unchanged\n"
    );
}

#[test]
fn cleanup_removes_only_the_branch_created_for_this_transfer() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    baseline(&source, b"original");
    git_ok(&source, &["branch", "existing"]);
    for (branch, created) in [("new", true), ("existing", false)] {
        let tree = create_worktree(temp.path(), &source, "transfer", Some(branch.into()), None)
            .unwrap();
        assert!(tree.created);
        assert_eq!(tree.branch_created, created);
        if created {
            let reuse =
                create_worktree(temp.path(), &source, "transfer", Some(branch.into()), None)
                    .unwrap();
            assert!(!reuse.created && !reuse.branch_created);
            assert!(cleanup_worktree(
                temp.path(),
                None,
                &source,
                &tree.worktree_root,
                Some("main")
            )
            .is_err());
            assert!(tree.worktree_root.is_dir());
        }
        cleanup_worktree(
            temp.path(),
            None,
            &source,
            &tree.worktree_root,
            tree.branch_created.then_some(branch),
        )
        .unwrap();
        assert!(!tree.worktree_root.exists());
        assert_eq!(
            !git_ok(&source, &["branch", "--list", branch]).is_empty(),
            !created
        );
    }
}

#[test]
fn cleanup_refuses_a_recreated_worktree_at_the_same_path() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    baseline(&source, b"base\n");
    let tree = create_worktree(temp.path(), &source, "transfer", Some("task".into()), None).unwrap();
    let original = temp.path().join("original");
    let git_file = fs::read_to_string(tree.worktree_root.join(".git")).unwrap();
    fs::rename(&tree.worktree_root, &original).unwrap();
    git_ok(&source, &["worktree", "prune", "--expire", "now"]);
    git_ok(&source, &["worktree", "add", tree.worktree_root.to_str().unwrap(), "task"]);
    assert_eq!(fs::read_to_string(tree.worktree_root.join(".git")).unwrap(), git_file);
    fs::write(tree.worktree_root.join("keep"), "local changes").unwrap();

    let cleanup = || cleanup_worktree(temp.path(), None, &source, &tree.worktree_root, Some("task"));
    assert!(cleanup().unwrap_err().contains("異なる worktree"));
    assert!(cleanup().unwrap_err().contains("今回作成した worktree"));
    assert_eq!(fs::read(tree.worktree_root.join("keep")).unwrap(), b"local changes");
    assert!(!git_ok(&source, &["branch", "--list", "task"]).is_empty());
}

#[test]
fn cleanup_invalidates_the_record_if_the_git_file_changes() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    baseline(&source, b"base\n");
    let tree = create_worktree(temp.path(), &source, "transfer", Some("task".into()), None).unwrap();
    let dot_git = tree.worktree_root.join(".git");
    let original = fs::read(&dot_git).unwrap();
    fs::write(&dot_git, "gitdir: different\n").unwrap();

    let cleanup = || cleanup_worktree(temp.path(), None, &source, &tree.worktree_root, Some("task"));
    assert!(cleanup().unwrap_err().contains("異なる worktree"));
    fs::write(&dot_git, original).unwrap();
    assert!(cleanup().unwrap_err().contains("今回作成した worktree"));
    assert!(tree.worktree_root.is_dir());
}

#[test]
fn rejects_oversized_json_even_without_file_changes() {
    let temp = tempfile::tempdir().unwrap();
    let target = repository(temp.path(), "target");
    let changes = WorkingTreeChanges {
        staged_patch_base64: String::new(),
        unstaged_patch_base64: String::new(),
        tracked_files: vec!["x".repeat(MAX_TRANSFER_JSON_BYTES)],
        untracked_files: vec![],
        skipped_entries: vec![],
        base_branch: None,
        base_head: None,
    };
    assert!(changes.is_empty());
    assert!(apply_working_tree_changes(&target, &changes).unwrap_err().contains(JSON_TOO_LARGE));
}

#[cfg(unix)]
#[test]
fn rejects_an_existing_untracked_file_with_different_execute_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    for repo in [&source, &target] {
        baseline(repo, b"base\n");
        fs::write(repo.cwd.join("script"), "contents").unwrap();
    }
    fs::set_permissions(source.cwd.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    let script = target.cwd.join("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    assert!(apply_working_tree_changes(&target, &changes).unwrap_err().contains("同名"));
    assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0);

    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(apply_working_tree_changes(&target, &changes).unwrap().applied_untracked, 0);
}

#[test]
fn rejects_traversal_and_payload_over_the_byte_limit() {
    let temp = tempfile::tempdir().unwrap();
    let target = repository(temp.path(), "target");
    fs::write(target.cwd.join("large"), vec![0; MAX_TRANSFER_BYTES + 1]).unwrap();
    assert_eq!(
        capture_working_tree_changes(&target).unwrap_err(),
        TOO_LARGE
    );
    let mut changes = WorkingTreeChanges {
        staged_patch_base64: String::new(),
        unstaged_patch_base64: String::new(),
        tracked_files: vec![],
        untracked_files: vec![TransferFile {
            path: String::new(),
            bytes_base64: "YQ==".into(),
            executable: false,
        }],
        skipped_entries: vec![],
        base_branch: None,
        base_head: None,
    };
    for path in [
        "../outside",
        "nested/../outside",
        ".git/config",
        "/outside",
        "nested/.git/config",
    ] {
        changes.untracked_files[0].path = path.into();
        assert!(
            apply_working_tree_changes(&target, &changes).is_err(),
            "{path}"
        );
    }
    changes.untracked_files[0].path = "safe".into();
    changes.untracked_files[0].bytes_base64 = STANDARD.encode(vec![0; MAX_TRANSFER_BYTES + 1]);
    assert_eq!(
        apply_working_tree_changes(&target, &changes).unwrap_err(),
        TOO_LARGE
    );
    assert!(!target.cwd.join("safe").exists());
}

#[test]
#[cfg(unix)]
fn rejects_a_symlink_in_the_destination_path() {
    let temp = tempfile::tempdir().unwrap();
    let source = repository(temp.path(), "source");
    let target = repository(temp.path(), "target");
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(source.cwd.join("nested")).unwrap();
    fs::write(source.cwd.join("nested/new"), "new").unwrap();
    std::os::unix::fs::symlink(&outside, target.cwd.join("nested")).unwrap();
    let changes = capture_working_tree_changes(&source).unwrap().unwrap();
    assert!(apply_working_tree_changes(&target, &changes).is_err());
    assert!(!outside.join("new").exists());
}
