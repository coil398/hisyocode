use super::*;

#[test]
fn checkpoint_multi_repo_preview_restore_and_independent_failures() {
    let main = repo_on_main("multi-main");
    let extra = repo_on_main("multi-extra");
    let worktree = main.path().join("linked");
    sh(main.path(), &["worktree", "add", "-b", "multi", &worktree.to_string_lossy()]);
    let paths = [worktree.clone(), extra.path().to_owned()];
    let targets = [
        RepoTarget { repo: worktree.clone(), label: "main".into() },
        RepoTarget { repo: extra.path().into(), label: "extra".into() },
    ];
    let session = test_session(Some(worktree.clone()), vec![completed(0), completed(1)]);
    fs::write(worktree.join("a.txt"), "baseline main\n").unwrap();
    fs::write(extra.path().join("a.txt"), "baseline extra\n").unwrap();
    let git_state = || paths.each_ref().map(|repo| [
        sh(repo, &["rev-parse", "HEAD"]),
        sh(repo, &["symbolic-ref", "HEAD"]),
        sh(repo, &["ls-files", "--stage"]),
        sh(repo, &["diff", "--no-ext-diff"]),
    ]);
    let before = git_state();
    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
    save_for_turn_repos(&paths[..1], &Location::Native, &session.id, || Ok(1));
    assert_eq!(git_state(), before);

    fs::write(worktree.join("a.txt"), "changed main\nsecond line\n").unwrap();
    fs::write(extra.path().join("a.txt"), "changed extra\n").unwrap();
    let changed = git_state();
    let expected = [
        DiffStat { path: "a.txt".into(), additions: 1, deletions: 2 },
        DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 },
    ];
    let preview = preview_restore_repos(&session, &targets, 0);
    for (row, stat) in preview.iter().zip(&expected) {
        assert_eq!(&row.status, &RepoRestoreStatus::Ready { stats: vec![stat.clone()] });
    }
    assert_eq!(git_state(), changed);
    let missing = preview_restore_repos(&session, &targets, 1);
    assert!(matches!(missing[0].status, RepoRestoreStatus::Ready { .. }));
    assert!(matches!(&missing[1].status, RepoRestoreStatus::Unavailable(reason) if reason.contains("記録がありません")));
    assert_eq!(checkpoint_turns_for_repos(&session, &targets), [0, 1].into_iter().collect());

    let outcomes = restore_previewed_repos(&session, &preview, false);
    for (outcome, stat) in outcomes.iter().zip(&expected) {
        assert_eq!(outcome.result, Ok(vec![stat.clone()]));
    }
    assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "baseline main\n");
    assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "baseline extra\n");

    fs::write(worktree.join("a.txt"), "after preview main\n").unwrap();
    fs::write(extra.path().join("a.txt"), "after preview extra\n").unwrap();
    let index = sh(&worktree, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
    fs::write(format!("{index}.lock"), "").unwrap();
    let outcomes = restore_previewed_repos(&session, &preview, false);
    assert!(outcomes[0].result.is_err());
    assert!(outcomes[1].result.is_ok());
    assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "after preview main\n");
    assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "baseline extra\n");
}

#[test]
fn checkpoint_multi_repo_keeps_shared_worktree_refs_separate() {
    let main = repo_on_main("multi-shared");
    let worktree = main.path().join("linked");
    sh(main.path(), &["worktree", "add", "-b", "multi", &worktree.to_string_lossy()]);
    let nested = worktree.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(worktree.join("a.txt"), "linked baseline\n").unwrap();
    fs::write(main.path().join("a.txt"), "main baseline\n").unwrap();
    let paths = [worktree.clone(), nested.clone(), main.path().to_owned()];
    let targets: Vec<_> = paths.iter().enumerate().map(|(i, repo)| RepoTarget { repo: repo.clone(), label: i.to_string() }).collect();
    let session = test_session(Some(worktree.clone()), vec![completed(0)]);
    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
    assert_eq!(sh(&worktree, &["show", &format!("{}:a.txt", ref_name(&session.id, 0))]), "linked baseline");
    assert_eq!(sh(main.path(), &["show", &format!("{}:a.txt", repo_ref_name(&session.id, 0, true))]), "main baseline");
    let preview = preview_restore_repos(&session, &targets, 0);
    let expected = RepoRestoreStatus::Ready { stats: vec![DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 }] };
    assert_eq!(preview[0].status, expected);
    assert!(matches!(preview[1].status, RepoRestoreStatus::Unavailable(_)));
    assert_eq!(preview[2].status, RepoRestoreStatus::Ready { stats: vec![
        DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 },
        DiffStat { path: "linked".into(), additions: 1, deletions: 0 },
    ] });
}

#[test]
fn checkpoint_multi_repo_can_restore_only_the_recorded_extra() {
    let main = repo_on_main("multi-unlinked");
    let extra = repo_on_main("multi-extra-only");
    let paths = [main.path().to_owned(), extra.path().to_owned()];
    let targets: Vec<_> = paths.iter().enumerate().map(|(i, repo)| RepoTarget { repo: repo.clone(), label: i.to_string() }).collect();
    let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
    assert!(git(main.path(), &["rev-parse", "--verify", &ref_name(&session.id, 0)]).is_err());
    let before = fs::read_to_string(extra.path().join("a.txt")).unwrap();
    fs::write(main.path().join("a.txt"), "main change\n").unwrap();
    fs::write(extra.path().join("a.txt"), "extra change\n").unwrap();
    let preview = preview_restore_repos(&session, &targets, 0);
    assert!(matches!(preview[0].status, RepoRestoreStatus::Unavailable(_)));
    assert!(matches!(preview[1].status, RepoRestoreStatus::Ready { .. }));
    assert!(matches!(preview_restore_repos(&session, &targets[1..], 0)[0].status, RepoRestoreStatus::Unavailable(_)));
    assert_eq!(restore_previewed_repos(&session, &preview, false).len(), 1);
    assert_eq!(fs::read_to_string(main.path().join("a.txt")).unwrap(), "main change\n");
    assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), before);
}

#[test]
fn checkpoint_restore_detects_index_only_changes_and_backs_up_staged_content() {
    let tmp = repo_on_main("restore-index");
    let worktree = tmp.path().join("linked");
    sh(tmp.path(), &["worktree", "add", "-b", "restore-index", &worktree.to_string_lossy()]);
    let path = worktree.join("a.txt");
    let session = test_session(Some(worktree.clone()), vec![completed(0)]);
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    fs::write(&path, "staged\n").unwrap();
    sh(&worktree, &["add", "a.txt"]);
    fs::write(&path, "staged plus unstaged\n").unwrap();
    sh(&worktree, &["restore", "--source=HEAD", "--worktree", "--", "a.txt"]);

    let stats = [DiffStat { path: "a.txt".into(), additions: 1, deletions: 1 }];
    assert_eq!(preview_restore(&session, 0), stats);
    let targets = [RepoTarget { repo: worktree.clone(), label: "linked".into() }];
    let preview = preview_restore_repos(&session, &targets, 0);
    assert_eq!(preview[0].status, RepoRestoreStatus::Ready { stats: stats.to_vec() });
    restore(&session, 0).unwrap();
    let safety = safety_ref(&worktree, &session);
    let tag = safety.rsplit_once("/safety-").unwrap().1;
    let safety_index = format!("refs/hisyocode/safety-index/{}/{tag}", session.id.0);
    assert_eq!(sh(&worktree, &["show", &format!("{safety_index}:a.txt")]), "staged");
    assert_eq!(sh(&worktree, &["show", ":a.txt"]), "one");
    assert_eq!(fs::read_to_string(path).unwrap(), "one");
}

#[test]
fn checkpoint_restore_backs_up_an_empty_index_in_an_unborn_repo() {
    let main = repo_on_main("restore-unborn-main");
    let extra = Tmp::new("restore-unborn-extra");
    sh(extra.path(), &["init", "-b", "main"]);
    sh(extra.path(), &["config", "core.autocrlf", "false"]);
    let paths = [main.path().to_owned(), extra.path().to_owned()];
    let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
        RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
    let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
    fs::write(extra.path().join("a.txt"), "baseline\n").unwrap();
    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
    fs::write(extra.path().join("a.txt"), "changed\n").unwrap();

    let preview = preview_restore_repos(&session, &targets, 0);
    let result = restore_previewed_repos(&session, &preview, false);
    assert!(result[0].result.is_ok(), "{result:?}");
    let index_ref = sh(extra.path(), &["for-each-ref", "--format=%(refname)", "refs/hisyocode/safety-index"]);
    assert!(!index_ref.is_empty());
    assert!(sh(extra.path(), &["ls-tree", &index_ref]).is_empty());
    assert_eq!(sh(extra.path(), &["show", ":a.txt"]), "baseline");
    assert!(head_commit(extra.path()).is_none());
}

#[test]
fn checkpoint_restore_rejects_merge_conflicts_in_an_extra_repo() {
    let main = repo_on_main("restore-merge-main");
    let extra = repo_on_main("restore-merge-extra");
    let paths = [main.path().to_owned(), extra.path().to_owned()];
    let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
        RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
    let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
    let ready = preview_restore_repos(&session, &targets, 0);
    assert!(matches!(ready[1].status, RepoRestoreStatus::Ready { .. }));
    sh(extra.path(), &["switch", "-c", "other"]);
    fs::write(extra.path().join("a.txt"), "other\n").unwrap();
    sh(extra.path(), &["commit", "-am", "other"]);
    sh(extra.path(), &["switch", "main"]);
    fs::write(extra.path().join("a.txt"), "main\n").unwrap();
    sh(extra.path(), &["commit", "-am", "main"]);
    assert!(git(extra.path(), &["merge", "other"]).is_err());
    let worktree = fs::read(extra.path().join("a.txt")).unwrap();
    let staged = sh(extra.path(), &["ls-files", "--stage"]);
    let refs = sh(extra.path(), &["for-each-ref", "refs/hisyocode"]);

    let reason = "Git 操作の途中のため戻せません";
    let preview = preview_restore_repos(&session, &targets, 0);
    assert_eq!(preview[1].status, RepoRestoreStatus::Unavailable(reason.into()));
    assert!(preview[1].blocking);
    let outcomes = restore_previewed_repos(&session, &ready, false);
    assert_eq!(outcomes[0].result, Err(reason.into()));
    assert_eq!(fs::read(extra.path().join("a.txt")).unwrap(), worktree);
    assert_eq!(sh(extra.path(), &["ls-files", "--stage"]), staged);
    assert_eq!(sh(extra.path(), &["for-each-ref", "refs/hisyocode"]), refs);
}

#[test]
fn checkpoint_restore_ignores_a_leftover_rebase_head() {
    let main = repo_on_main("restore-rebase-head-main");
    let extra = repo_on_main("restore-rebase-head-extra");
    let paths = [main.path().to_owned(), extra.path().to_owned()];
    let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
        RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
    let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
    let head = sh(extra.path(), &["rev-parse", "HEAD"]);
    fs::write(extra.path().join(".git").join("REBASE_HEAD"), format!("{head}\n")).unwrap();
    fs::write(extra.path().join("a.txt"), "changed\n").unwrap();
    let preview = preview_restore_repos(&session, &targets, 0);
    assert!(matches!(preview[1].status, RepoRestoreStatus::Ready { .. }));
    let outcomes = restore_previewed_repos(&session, &preview, false);
    assert!(outcomes.iter().all(|outcome| outcome.result.is_ok()));
    assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "one");
}

#[cfg(unix)]
#[test]
fn checkpoint_restore_uses_the_previewed_root_and_commit_after_aliases_change() {
    use std::os::unix::fs::symlink;
    let main = repo_on_main("restore-pin-main");
    let extra = repo_on_main("restore-pin-extra");
    let other = repo_on_main("restore-pin-other");
    let sub = extra.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let alias = main.path().join("alias");
    symlink(&sub, &alias).unwrap();
    let paths = [main.path().to_owned(), alias.clone()];
    let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
        RepoTarget { repo: alias.clone(), label: "alias".into() }];
    let session = test_session(Some(paths[0].clone()), vec![completed(0)]);
    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(0));
    let preview = preview_restore_repos(&session, &targets, 0);
    assert_eq!(preview[1].repo_root, fs::canonicalize(extra.path()).unwrap());
    assert!(preview[1].label.starts_with(&extra.path().file_name().unwrap().to_string_lossy().into_owned()));
    let pinned = preview[1].commit.as_deref().unwrap();

    fs::write(extra.path().join("a.txt"), "new extra\n").unwrap();
    let new = save(extra.path(), &session.id, 0).unwrap();
    assert_ne!(new.commit, pinned);
    fs::write(other.path().join("a.txt"), "new other\n").unwrap();
    save(other.path(), &session.id, 0).unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(other.path(), &alias).unwrap();

    assert!(restore_previewed_repos(&session, &preview, false)[0].result.is_ok());
    assert_eq!(fs::read_to_string(extra.path().join("a.txt")).unwrap(), "one");
    assert_eq!(fs::read_to_string(other.path().join("a.txt")).unwrap(), "new other\n");
}

#[test]
fn checkpoint_discards_rewound_turn_refs_and_clears_a_reused_ref_on_save_failure() {
    let tmp = repo_on_main("discard-reused");
    let worktree = tmp.path().join("linked");
    sh(tmp.path(), &["worktree", "add", "-b", "discard-reused", &worktree.to_string_lossy()]);
    let paths = [tmp.path().to_owned(), worktree.clone()];
    let targets = [RepoTarget { repo: paths[0].clone(), label: "main".into() },
        RepoTarget { repo: paths[1].clone(), label: "linked".into() }];
    let session = test_session(Some(paths[0].clone()), vec![completed(0), completed(1), completed(2)]);
    let kept = save(tmp.path(), &session.id, 0).unwrap();
    save(tmp.path(), &session.id, 1).unwrap();
    save_turn_end(tmp.path(), &session.id, 2, 22, &kept).unwrap();
    for turn in 0..3 {
        save_for_turn_repos_in(tmp.path(), &paths, &Location::Native, &session.id, || Ok(turn));
    }
    discard_turn_checkpoints_in(tmp.path(), &session, &targets, 1).unwrap();
    assert_eq!(sh(tmp.path(), &["for-each-ref", "--format=%(refname)", "refs/hisyocode"]), kept.git_ref);
    assert_eq!(sh(&worktree, &["for-each-ref", "--format=%(refname)", "refs/worktree"]),
        repo_ref_name(&session.id, 0, true));

    save_for_turn_repos(&paths, &Location::Native, &session.id, || Ok(1));
    let old = repo_ref_name(&session.id, 1, true);
    assert!(git(&worktree, &["rev-parse", "--verify", &old]).is_ok());
    let broken = worktree.join("nested");
    sh(&worktree, &["init", broken.to_str().unwrap()]);
    sh(&broken, &["config", "core.autocrlf", "false"]);
    // A nested repository without a checked-out commit makes git add -A fail.
    assert!(save_turn_ref(&worktree, old.clone(), "new turn".into()).is_err());
    fs::remove_dir_all(broken).unwrap();
    assert!(git(&worktree, &["rev-parse", "--verify", &old]).is_err());
    assert!(matches!(&preview_restore_repos(&session, &targets, 1)[1].status,
        RepoRestoreStatus::Unavailable(reason) if reason.contains("記録がありません")));
}

#[test]
fn checkpoint_discards_refs_in_a_removed_extra_repo() {
    let home = tempfile::tempdir().unwrap();
    let main = repo_on_main("discard-removed-main");
    let extra = repo_on_main("discard-removed-extra");
    let worktree = main.path().join("linked");
    sh(main.path(), &["worktree", "add", "-b", "discard-removed", &worktree.to_string_lossy()]);
    let paths = [worktree.clone(), extra.path().to_owned()];
    let targets = [RepoTarget { repo: worktree.clone(), label: "main".into() },
        RepoTarget { repo: paths[1].clone(), label: "extra".into() }];
    let session = test_session(Some(worktree.clone()), vec![completed(0), completed(1)]);
    for turn in 0..=1 {
        save_for_turn_repos_in(home.path(), &paths, &Location::Native, &session.id, || Ok(turn));
    }
    let removed_ref = repo_ref_name(&session.id, 1, false);
    assert!(git(&worktree, &["rev-parse", "--verify", &removed_ref]).is_ok());
    fs::remove_dir_all(extra.path()).unwrap();
    discard_turn_checkpoints_in(home.path(), &session, &targets, 1).unwrap();
    assert!(git(&worktree, &["rev-parse", "--verify", &removed_ref]).is_err());
}

#[test]
fn checkpoint_restore_backs_up_latest_edit_of_force_added_ignored_file() {
    let repo = repo_on_main("restore-force-added");
    let worktree = repo.path().join("linked");
    sh(repo.path(), &["worktree", "add", "-b", "restore-force-added", &worktree.to_string_lossy()]);
    let session = test_session(Some(worktree.clone()), vec![completed(0)]);
    fs::write(worktree.join(".gitignore"), "ignored.txt\n").unwrap();
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    let path = worktree.join("ignored.txt");
    fs::write(&path, "staged\n").unwrap();
    sh(&worktree, &["add", "-f", "ignored.txt"]);
    fs::write(&path, "latest\nedit\n").unwrap();

    assert!(preview_restore(&session, 0).contains(&DiffStat {
        path: "ignored.txt".into(), additions: 0, deletions: 2,
    }));
    restore(&session, 0).unwrap();
    assert!(!path.exists());
    assert_eq!(sh(&worktree, &["show", &format!("{}:ignored.txt", safety_ref(&worktree, &session))]), "latest\nedit");
}

#[test]
fn checkpoint_restore_preserves_files_ignored_before_rolling_back_gitignore() {
    let repo = repo_on_main("restore-ignored-before");
    let worktree = repo.path().join("linked");
    sh(repo.path(), &["worktree", "add", "-b", "restore-ignored-before", &worktree.to_string_lossy()]);
    let session = test_session(Some(worktree.clone()), vec![completed(0), completed(1)]);
    fs::write(worktree.join(".gitignore"), "# original\n").unwrap();
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    fs::write(worktree.join(".gitignore"), ".env\n").unwrap();
    fs::write(worktree.join(".env"), "KEEP=value\n").unwrap();
    save(session.cwd.as_deref().unwrap(), &session.id, 1).unwrap();
    fs::create_dir(worktree.join("new")).unwrap();
    fs::write(worktree.join("new/untracked"), "recoverable\n").unwrap();

    restore(&session, 0).unwrap();
    assert_eq!(fs::read_to_string(worktree.join(".env")).unwrap(), "KEEP=value\n");
    assert_eq!(fs::read_to_string(worktree.join(".gitignore")).unwrap(), "# original\n");
    assert!(!worktree.join("new").exists());
    assert_eq!(sh(&worktree, &["show", &format!("{}:new/untracked", safety_ref(&worktree, &session))]), "recoverable");
}

#[test]
fn checkpoint_restore_preserves_ignored_directory_where_the_target_has_a_file() {
    let repo = repo_on_main("restore-ignored-collision");
    let worktree = repo.path().join("linked");
    sh(repo.path(), &["worktree", "add", "-b", "restore-ignored-collision", &worktree.to_string_lossy()]);
    let session = test_session(Some(worktree.clone()), vec![completed(0)]);
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    sh(&worktree, &["rm", "a.txt"]);
    fs::write(worktree.join(".gitignore"), "a.txt\n").unwrap();
    fs::create_dir(worktree.join("a.txt")).unwrap();
    let ignored = worktree.join("a.txt/private");
    fs::write(&ignored, "private\n").unwrap();

    let error = restore(&session, 0).unwrap_err();
    assert!(error.contains("復元先が重なる"), "{error}");
    assert_eq!(fs::read_to_string(ignored).unwrap(), "private\n");
    assert_eq!(fs::read_to_string(worktree.join(".gitignore")).unwrap(), "a.txt\n");
}

#[test]
fn checkpoint_restore_preflights_ignored_collisions_for_all_repos() {
    let main = repo_on_main("restore-preflight-main");
    let worktree = main.path().join("linked");
    sh(main.path(), &["worktree", "add", "-b", "restore-preflight", &worktree.to_string_lossy()]);
    let extra = repo_on_main("restore-preflight-extra");
    let paths = [worktree.clone(), extra.path().to_owned()];
    let targets: Vec<_> = paths.iter().enumerate().map(|(i, repo)| RepoTarget { repo: repo.clone(), label: i.to_string() }).collect();
    let session = test_session(Some(worktree.clone()), vec![completed(0)]);
    let home = tempfile::tempdir().unwrap();
    save_for_turn_repos_in(home.path(), &paths, &Location::Native, &session.id, || Ok(0));
    fs::write(worktree.join("a.txt"), "changed main\n").unwrap();
    fs::write(extra.path().join("a.txt"), "changed extra\n").unwrap();
    let preview = preview_restore_repos(&session, &targets, 0);
    assert!(matches!(preview[0].status, RepoRestoreStatus::Ready { .. }));
    assert!(matches!(preview[1].status, RepoRestoreStatus::Ready { .. }));
    fs::write(extra.path().join(".gitignore"), "a.txt\n").unwrap();
    sh(extra.path(), &["update-index", "--force-remove", "a.txt"]);
    fs::write(extra.path().join("a.txt"), "private\n").unwrap();
    let before_main = fs::read_to_string(worktree.join("a.txt")).unwrap();
    let result = restore_previewed_repos(&session, &preview, true);
    assert!(result.iter().any(|row| row.result.is_err()));
    assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "changed main\n");
    assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), before_main);
}

#[test]
fn checkpoint_restore_detects_ignorecase_collision() {
    let repo = repo_on_main("restore-ignorecase");
    let worktree = repo.path().join("linked");
    sh(repo.path(), &["worktree", "add", "-b", "restore-ignorecase", &worktree.to_string_lossy()]);
    let session = test_session(Some(worktree.clone()), vec![completed(0)]);
    fs::write(worktree.join(".env"), "saved\n").unwrap();
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    sh(&worktree, &["config", "core.ignorecase", "true"]);
    fs::write(worktree.join(".gitignore"), ".ENV\n").unwrap();
    fs::remove_file(worktree.join(".env")).unwrap();
    fs::write(worktree.join(".ENV"), "private\n").unwrap();
    let error = restore(&session, 0).unwrap_err();
    assert!(error.contains("復元先が重なる"), "{error}");
    assert_eq!(fs::read_to_string(worktree.join(".ENV")).unwrap(), "private\n");
}

#[test]
fn restore_files_rejects_the_main_work_tree() {
    let tmp = repo_on_main("restore-main");
    let repo = tmp.path();
    dirty_worktree(repo);
    let session = test_session(Some(repo.to_path_buf()), vec![completed(0)]);
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    assert!(!is_linked_worktree(repo));
    let preview = preview_restore_repos(&session, &own_repo(&session), 0);
    assert_eq!(preview[0].status, RepoRestoreStatus::Unavailable("ファイルを戻せるのは worktree の会話だけです".into()));
    assert!(restore_previewed_repos(&session, &preview, true).is_empty());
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
    let session = test_session(Some(wt.clone()), vec![completed(0)]);
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    fs::write(wt.join("a.txt"), "dirty").unwrap();
    fs::write(wt.join("extra.txt"), "new").unwrap();
    let head = sh(&wt, &["rev-parse", "HEAD"]);
    let branch = sh(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]);
    restore(&session, 0).unwrap();
    assert_eq!(fs::read_to_string(wt.join("a.txt")).unwrap(), "snap");
    assert!(!wt.join("extra.txt").exists());
    assert_eq!(sh(&wt, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
    assert_eq!(
        sh(&wt, &["show", &format!("{}:a.txt", safety_ref(&wt, &session))]),
        "dirty"
    );
    assert_eq!(
        sh(&wt, &["show", &format!("{}:extra.txt", safety_ref(&wt, &session))]),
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
    let session = test_session(Some(wt), vec![completed(0)]);
    let preview = preview_restore_repos(&session, &own_repo(&session), 0);
    assert_eq!(preview[0].status, RepoRestoreStatus::Unavailable("この発言にはファイルの記録がありません".into()));
}

#[test]
fn checkpoint_restore_preview_reads_dirty_worktree_without_changes() {
    let tmp = repo_on_main("preview-worktree");
    let wt = tmp.path().join("linked");
    sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
    let session = test_session(Some(wt.clone()), vec![completed(0)]);
    fs::write(wt.join("a.txt"), "checkpoint\n").unwrap();
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    fs::write(wt.join("a.txt"), "staged\n").unwrap();
    sh(&wt, &["add", "a.txt"]);
    fs::write(wt.join("a.txt"), "dirty\nsecond line\n").unwrap();
    fs::write(wt.join("untracked.txt"), "new\n").unwrap();
    let index = sh(&wt, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
    let index_before = fs::read(&index).unwrap();
    let head = sh(&wt, &["rev-parse", "HEAD"]);
    let refs = sh(&wt, &["show-ref"]);
    let branch = sh(&wt, &["symbolic-ref", "HEAD"]);

    assert_eq!(preview_restore(&session, 0), [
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
    let project = ProjectDirectory::new(repo, Location::Native).unwrap();
    let ranges = turn_diff_ranges_for(&session, &project);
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
    save_for_turn_repos(&[tmp.path().to_owned()], &Location::Native, &session.id, || {
        panic!("main worktree should not record a turn")
    });
    assert!(sh(tmp.path(), &["for-each-ref", "refs/hisyocode"]).is_empty());
    save_for_turn_repos(&[wt.clone()], &Location::Native, &session.id, || Ok(0));
    load_turn_baselines(&mut session);
    assert_eq!(session.turns[0].checkpoint.as_ref().unwrap().git_ref, ref_name(&session.id, 0));
}

#[test]
fn checkpoint_restore_preview_preserves_japanese_file_names() {
    let tmp = repo_on_main("preview-japanese");
    let wt = tmp.path().join("linked");
    sh(tmp.path(), &["worktree", "add", "-b", "feat", &wt.to_string_lossy()]);
    sh(&wt, &["config", "core.quotepath", "true"]);
    let session = test_session(Some(wt.clone()), vec![completed(0)]);
    fs::write(wt.join("日本語.txt"), "checkpoint\n").unwrap();
    save(session.cwd.as_deref().unwrap(), &session.id, 0).unwrap();
    fs::write(wt.join("日本語.txt"), "changed\n").unwrap();
    assert_eq!(preview_restore(&session, 0), [
        DiffStat { path: PathBuf::from("日本語.txt"), additions: 1, deletions: 1 },
    ]);
}
