fn stack_pull(number: u64, head: &str, base: &str, fork: bool) -> Pull {
    serde_json::from_value(serde_json::json!({
        "number": number, "title": format!("PR {number}"), "headRefName": head, "baseRefName": base,
        "url": format!("https://github.com/o/r/pull/{number}"), "isCrossRepository": fork,
        "statusCheckRollup": [], "state": "OPEN",
    })).unwrap()
}

#[test]
fn build_stacks_orders_chains_and_branches() {
    let root = stack_pull(1, "one", "main", false);
    let child = stack_pull(2, "two", "one", false);
    let chain = build_stacks(&[stack_pull(3, "three", "two", false), child.clone(), root.clone()]);
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].root_base, "main");
    let order = |stack: &PrStack| stack.nodes.iter()
        .map(|node| (node.pr.number, node.depth, node.parent_number)).collect::<Vec<_>>();
    assert_eq!(order(&chain[0]), [(1, 0, None), (2, 1, Some(1)), (3, 2, Some(2))]);
    let branches = build_stacks(&[stack_pull(3, "three", "one", false), child, root]);
    assert_eq!(branches.len(), 1);
    assert_eq!(order(&branches[0]), [(1, 0, None), (2, 1, Some(1)), (3, 1, Some(1))]);
}

#[test]
fn build_stacks_excludes_cycles_singletons_and_forks() {
    let stacks = build_stacks(&[
        stack_pull(1, "one", "two", false),
        stack_pull(2, "two", "one", false),
        stack_pull(3, "three", "two", false),
        stack_pull(4, "four", "main", false),
        stack_pull(5, "five", "four", true),
        stack_pull(6, "six", "five", false),
        stack_pull(7, "seven", "main", false),
        stack_pull(8, "eight", "seven", false),
    ]);
    assert_eq!(stacks.len(), 1);
    assert_eq!(stacks[0].nodes.iter().map(|node| node.pr.number).collect::<Vec<_>>(), [7, 8]);
}

struct RebaseFixture {
    _directory: tempfile::TempDir,
    project: ProjectDirectory,
    nodes: Vec<StackRebaseTarget>,
}

impl RebaseFixture {
    fn new(conflict: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let project = ProjectDirectory::new(directory.path(), Default::default()).unwrap();
        let git = |args: &[&str]| git_line(&project, args).unwrap();
        git(&["init", "-b", "main", "work"]);
        git(&["init", "--bare", "remote.git"]);
        let project = ProjectDirectory::new(&directory.path().join("work"), Default::default()).unwrap();
        let git = |args: &[&str]| git_line(&project, args).unwrap();
        git(&["config", "user.email", "test@example.org"]);
        git(&["config", "user.name", "Stack test"]);
        git(&["remote", "add", "origin", "../remote.git"]);
        let commit = |file: &str, content: &str, message: &str| {
            fs::write(project.cwd.join(file), content).unwrap();
            git(&["add", "--", file]);
            git(&["commit", "-m", message]);
        };
        commit("shared", "initial\n", "main before stack");
        git(&["checkout", "-b", "feat-1"]);
        commit("parent", "parent\n", "parent PR");
        git(&["checkout", "-b", "feat-2"]);
        if conflict {
            commit("shared", "child change\n", "child PR");
            git(&["checkout", "-b", "feat-3"]);
            commit("third", "third\n", "third PR");
        } else {
            commit("child", "child\n", "child PR");
        }
        git(&["checkout", "main"]);
        git(&["push", "--all", "origin"]);
        commit("shared", "main change\n", "main after stack");
        git(&["push", "origin", "main"]);
        git(&["checkout", "-b", "work-in-progress"]);

        let mut nodes = vec![
            StackRebaseTarget { number: 1, title: "Parent".into(), head: "feat-1".into(), base: "main".into(), parent_base: None, expected_head_sha: String::new() },
            StackRebaseTarget { number: 2, title: "Child".into(), head: "feat-2".into(), base: "feat-1".into(), parent_base: Some("main".into()), expected_head_sha: String::new() },
        ];
        if conflict {
            nodes.push(StackRebaseTarget { number: 3, title: "Third".into(), head: "feat-3".into(),
                base: "feat-2".into(), parent_base: Some("feat-1".into()), expected_head_sha: String::new() });
        }
        Self { _directory: directory, project, nodes }
    }

    fn git(&self, args: &[&str]) -> String {
        git_line(&self.project, args).unwrap()
    }
}

#[test]
fn rebase_stack_pushes_the_parent_then_only_the_child_commits() {
    let repo = RebaseFixture::new(false);
    let original = repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert_eq!(report.steps.iter().map(|step| &step.status).collect::<Vec<_>>(),
        [&StackStepStatus::Rebased, &StackStepStatus::Rebased]);
    assert_eq!(repo.git(&["branch", "--show-current"]), "work-in-progress");
    assert_eq!(repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]), original);
    assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-2"]), "child PR\nparent PR");
    assert_eq!(repo.git(&["rev-parse", "origin/feat-2^"]), repo.git(&["rev-parse", "origin/feat-1"]));
    assert_eq!(repo.git(&["rev-parse", "origin/feat-1^"]), repo.git(&["rev-parse", "origin/main"]));
    let heads = repo.git(&["ls-remote", "--heads", "origin"]);
    for &name in &["feat-1", "feat-2"] {
        assert!(heads.contains(&format!("{}\trefs/heads/{name}", repo.git(&["rev-parse", &format!("origin/{name}")]))));
    }
    assert_eq!(repo.git(&["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
    assert!(repo.git(&["status", "--porcelain"]).is_empty());
}

#[test]
fn rebase_stack_aborts_child_conflict_and_keeps_detached_head() {
    let repo = RebaseFixture::new(true);
    repo.git(&["checkout", "--detach"]);
    let original = repo.git(&["rev-parse", "HEAD"]);
    let child = repo.git(&["ls-remote", "--heads", "origin", "feat-2", "feat-3"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert_eq!(report.steps[0].status, StackStepStatus::Rebased);
    assert!(matches!(&report.steps[1].status, StackStepStatus::Conflict { files, .. } if files == &["shared"]));
    assert_eq!(report.steps[2].status, StackStepStatus::Skipped("前の PR で競合したため中止しました".into()));
    assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-2", "feat-3"]), child);
    assert_eq!(repo.git(&["rev-parse", "origin/feat-1^"]), repo.git(&["rev-parse", "origin/main"]));
    assert_eq!(repo.git(&["rev-parse", "HEAD"]), original);
    assert!(repo.git(&["branch", "--show-current"]).is_empty());
    assert_eq!(repo.git(&["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
    assert!(repo.git(&["status", "--porcelain"]).is_empty());
}

#[test]
fn rebase_stack_keeps_dirty_worktree_and_in_progress_merge() {
    let repo = RebaseFixture::new(false);
    let original = repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]);
    fs::write(repo.project.cwd.join("shared"), "staged\n").unwrap();
    repo.git(&["add", "--", "shared"]);
    fs::write(repo.project.cwd.join("shared"), "unstaged\n").unwrap();
    let git_dir = repo.git(&["rev-parse", "--absolute-git-dir"]);
    let merge_head = Path::new(&git_dir).join("MERGE_HEAD");
    let merging = format!("{}\n", repo.git(&["rev-parse", "feat-1"]));
    fs::write(&merge_head, &merging).unwrap();

    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
    assert_eq!(repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]), original);
    assert_eq!(repo.git(&["branch", "--show-current"]), "work-in-progress");
    assert_eq!(repo.git(&["show", ":shared"]), "staged");
    assert_eq!(fs::read_to_string(repo.project.cwd.join("shared")).unwrap(), "unstaged\n");
    assert_eq!(fs::read_to_string(merge_head).unwrap(), merging);
}

#[test]
fn rebase_stack_can_repeat_until_local_branch_has_unpushed_commits() {
    let repo = RebaseFixture::new(false);
    let local = repo.git(&["rev-parse", "feat-1", "feat-2"]);
    let first = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(first.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{first:?}");
    repo.git(&["checkout", "main"]);
    repo.git(&["commit", "--allow-empty", "-m", "main after first rebase"]);
    repo.git(&["push", "origin", "main"]);
    let second = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(second.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{second:?}");
    assert_eq!(repo.git(&["rev-parse", "feat-1", "feat-2"]), local);
    assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-2"]), "child PR\nparent PR");

    let remote = repo.git(&["ls-remote", "--heads", "origin"]);
    repo.git(&["checkout", "feat-1"]);
    repo.git(&["commit", "--allow-empty", "-m", "local work"]);
    let local_head = repo.git(&["rev-parse", "HEAD"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert_eq!(report.steps[0].status, StackStepStatus::Failed("ローカルに未送信のコミットがあります".into()));
    assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
    assert_eq!(repo.git(&["rev-parse", "HEAD"]), local_head);
    assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), remote);
}

#[test]
fn rebase_stack_uses_the_child_fork_after_parent_review_commits() {
    let repo = RebaseFixture::new(false);
    repo.git(&["checkout", "feat-1"]);
    fs::write(repo.project.cwd.join("review"), "review change\n").unwrap();
    repo.git(&["add", "--", "review"]);
    repo.git(&["commit", "-m", "parent review"]);
    repo.git(&["push", "origin", "feat-1"]);
    repo.git(&["checkout", "main"]);
    repo.git(&["commit", "--allow-empty", "-m", "main after review"]);
    repo.git(&["push", "origin", "main"]);

    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
    assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-1"]), "parent review\nparent PR");
    assert_eq!(repo.git(&["log", "--format=%s", "origin/feat-1..origin/feat-2"]), "child PR");
    assert_eq!(repo.git(&["rev-parse", "origin/feat-2^"]), repo.git(&["rev-parse", "origin/feat-1"]));
}

#[test]
fn rebase_stack_stops_before_replaying_a_rolled_back_parent_commit() {
    let repo = RebaseFixture::new(false);
    repo.git(&["checkout", "feat-1"]);
    fs::write(repo.project.cwd.join("withdrawn"), "withdrawn change\n").unwrap();
    repo.git(&["add", "--", "withdrawn"]);
    repo.git(&["commit", "-m", "withdrawn parent change"]);
    repo.git(&["push", "origin", "feat-1"]);
    repo.git(&["checkout", "feat-2"]);
    repo.git(&["rebase", "feat-1"]);
    repo.git(&["push", "--force", "origin", "feat-2"]);
    repo.git(&["branch", "-f", "feat-1", "feat-1^"]);
    repo.git(&["push", "--force", "origin", "feat-1"]);
    repo.git(&["checkout", "main"]);
    repo.git(&["commit", "--allow-empty", "-m", "main after rollback"]);
    repo.git(&["push", "origin", "main"]);

    let child = repo.git(&["ls-remote", "--heads", "origin", "feat-2"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert_eq!(report.steps[0].status, StackStepStatus::Rebased);
    assert_eq!(report.steps[1].status, StackStepStatus::Failed(
        "親ブランチが巻き戻されているため分岐点を確認できませんでした".into()));
    assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-1"]), "parent PR");
    assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-2"]), child);
}

#[test]
fn rebase_stack_stops_when_rewritten_parent_cannot_identify_child_fork() {
    for rewrite_in_run in [true, false] {
        let repo = RebaseFixture::new(false);
        repo.git(&["checkout", "--detach", "feat-1"]);
        if !rewrite_in_run {
            repo.git(&["rebase", "main"]);
        }
        repo.git(&["commit", "--amend", "-m", "amended parent"]);
        repo.git(&["push", "--force", "origin", "HEAD:refs/heads/feat-1"]);
        // With the old tip unavailable, there is no trustworthy cut point for the child.
        repo.git(&["reflog", "expire", "--expire=all", "refs/remotes/origin/feat-1"]);
        repo.git(&["branch", "-f", "feat-1", "HEAD"]);
        let child = repo.git(&["ls-remote", "--heads", "origin", "feat-2"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert_eq!(report.steps[0].status,
            if rewrite_in_run { StackStepStatus::Rebased } else { StackStepStatus::UpToDate });
        assert_eq!(report.steps[1].status, StackStepStatus::Failed(
            "親ブランチの履歴が書き換わっているため分岐点を確認できませんでした".into()));
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-2"]), child);
    }
}

#[test]
fn rebase_stack_stops_before_flattening_merge_commits() {
    let repo = RebaseFixture::new(false);
    repo.git(&["checkout", "-b", "side", "feat-1^"]);
    fs::write(repo.project.cwd.join("side"), "side\n").unwrap();
    repo.git(&["add", "--", "side"]);
    repo.git(&["commit", "-m", "side change"]);
    repo.git(&["checkout", "feat-1"]);
    repo.git(&["merge", "--no-ff", "--no-edit", "side"]);
    repo.git(&["push", "origin", "feat-1"]);
    let remote = repo.git(&["ls-remote", "--heads", "origin"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert_eq!(report.steps[0].status, StackStepStatus::Failed("マージコミットを含むため自動でリベースできませんでした".into()));
    assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
    assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), remote);
}

#[test]
fn rebase_stack_fetch_keeps_local_tags_and_unrelated_refs() {
    let repo = RebaseFixture::new(false);
    repo.git(&["config", "fetch.prune", "true"]);
    repo.git(&["config", "fetch.pruneTags", "true"]);
    repo.git(&["tag", "local-only"]);
    repo.git(&["update-ref", "refs/remotes/origin/unrelated", "HEAD"]);
    let refs = repo.git(&["rev-parse", "refs/tags/local-only", "refs/remotes/origin/unrelated"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
    assert_eq!(repo.git(&["rev-parse", "refs/tags/local-only", "refs/remotes/origin/unrelated"]), refs);
}

#[test]
fn rebase_stack_does_not_push_local_annotated_tags() {
    let repo = RebaseFixture::new(false);
    repo.git(&["config", "push.followTags", "true"]);
    repo.git(&["tag", "-a", "local-only", "-m", "local tag", "main"]);
    let tag = repo.git(&["rev-parse", "refs/tags/local-only"]);

    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
    assert!(repo.git(&["ls-remote", "--tags", "origin"]).is_empty());
    assert_eq!(repo.git(&["rev-parse", "refs/tags/local-only"]), tag);
}

#[test]
fn rebase_stack_rejects_invalid_refs_push_destinations_and_fetched_head() {
    let mut repo = RebaseFixture::new(false);
    let mut invalid = repo.nodes.clone();
    invalid[0].head = "../bad".into();
    assert!(rebase_stack_in(&repo.project, &invalid, None).unwrap_err().contains("ブランチ名"));

    let remote = repo.git(&["ls-remote", "--heads", "origin"]);
    repo.git(&["remote", "set-url", "--push", "origin", "git@github.com:other/repo.git"]);
    assert!(rebase_stack_in(&repo.project, &repo.nodes, Some("github.com/o/r")).unwrap_err().contains("一致しません"));
    repo.git(&["remote", "set-url", "--add", "--push", "origin", "../remote.git"]);
    assert!(rebase_stack_in(&repo.project, &repo.nodes, None).unwrap_err().contains("1つに特定できませんでした"));
    repo.git(&["config", "--unset-all", "remote.origin.pushurl"]);

    repo.nodes[0].expected_head_sha = repo.git(&["rev-parse", "main"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert_eq!(report.steps[0].status, StackStepStatus::Failed("PR の HEAD が変わりました".into()));
    assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), remote);
}

#[cfg(unix)]
#[test]
fn rebase_stack_lease_preserves_a_remote_update_during_rebase() {
    use std::os::unix::fs::PermissionsExt;

    let repo = RebaseFixture::new(false);
    let main = repo.git(&["rev-parse", "main"]);
    let hooks = repo.project.cwd.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-rebase");
    fs::write(&hook, format!(r#"#!/bin/sh
common=$(git rev-parse --path-format=absolute --git-common-dir) || exit 1
git --git-dir="$common/../../remote.git" update-ref refs/heads/feat-1 {main}
"#)).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    repo.git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);

    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(matches!(&report.steps[0].status, StackStepStatus::Failed(message) if message.contains("stale info")));
    assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
    assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-1"]), format!("{main}\trefs/heads/feat-1"));
    assert_eq!(repo.git(&["branch", "--show-current"]), "work-in-progress");
}

#[test]
fn rebase_stack_reports_up_to_date_when_base_is_already_an_ancestor() {
    let repo = RebaseFixture::new(false);
    repo.git(&["push", "--force", "origin", "feat-1:refs/heads/main"]);
    let previous = repo.git(&["ls-remote", "--heads", "origin"]);
    let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
    assert!(report.steps.iter().all(|step| step.status == StackStepStatus::UpToDate));
    assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), previous);
}

#[cfg(unix)]
#[test]
fn merge_stack_retargets_children_then_stops_on_conflict_or_checks() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "HISYOCODE_TEST_STACK_MERGE_MODE";
    if let Ok(mode) = std::env::var(CHILD) {
        let cwd = std::env::current_dir().unwrap();
        let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
        let mut nodes = vec![
            StackMergeTarget { number: 1, title: "Parent".into(), head: "feat-1".into(), base: "main".into(), expected_head_sha: "parent-oid".into() },
            StackMergeTarget { number: 2, title: "Child".into(), head: "feat-2".into(), base: "feat-1".into(), expected_head_sha: "old-child-oid".into() },
        ];
        if matches!(mode.as_str(), "conflict" | "failed" | "pending") {
            nodes.push(StackMergeTarget { number: 3, title: "Third".into(),
                head: "feat-3".into(), base: "feat-2".into(), expected_head_sha: "third-oid".into() });
        }
        let report = merge_stack_in(&project, &nodes, MergeMethod::Squash, mode == "strip", Some("github.com/o/r"));
        let parent_error = match mode.as_str() {
            "changed" => Some("PR の HEAD が変わりました"),
            "queued" => Some("マージキューに入ったか、完了を確認できませんでした"),
            "unverified" => Some("マージ要求は送信しましたが、完了を確認できませんでした"),
            "wrong-result-base" => Some("想定と異なるベース（`other`）へマージされました"),
            "wrong-result-head" => Some("確認した HEAD と異なるコミットがマージされました"),
            "closed-result" => Some("クローズされています（現在のベース: `other`）"),
            "already-other-base" => Some("予定と異なる状態でマージされています（ベース: `other`）"),
            "already-other-head" => Some("予定と異なる状態でマージされています（ベース: `main`）"),
            _ => None,
        };
        if let Some(error) = parent_error {
            assert_eq!(report.steps[0].status, StackStepStatus::Failed(error.into()));
            assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
            assert!(!cwd.join("retargeted").exists());
            assert_eq!(cwd.join("merged-1").exists(),
                matches!(mode.as_str(), "queued" | "unverified" | "wrong-result-base" | "wrong-result-head" | "closed-result"));
            assert!(!cwd.join("unexpected").exists());
            return;
        }
        assert_eq!(report.steps[0].status,
            if mode == "already" { StackStepStatus::AlreadyMerged } else { StackStepStatus::Merged });
        let partial = |message| StackStepStatus::Failed(format!("ベースを `main` に変更しました。{message}"));
        let child_status = match mode.as_str() {
            "ok" | "already" | "retry" | "strip" => StackStepStatus::Merged,
            "conflict" => StackStepStatus::Conflict {
                files: Vec::new(),
                message: "ベースを `main` に変更しました。ベースブランチと競合しています".into(),
            },
            "failed" => partial("失敗したチェックがあります"),
            "pending" => partial("チェックが実行中です"),
            "unknown" => partial("マージ可能か確認できませんでした"),
            "blocked" | "behind" => partial("ブランチ保護やチェックの条件を満たしていません"),
            "edit-head-changed" => partial("PR の HEAD が変わりました"),
            "child-changed" => StackStepStatus::Failed("PR の HEAD が変わりました".into()),
            "child-closed" => StackStepStatus::Failed("クローズされています（現在のベース: `feat-1`）".into()),
            _ => panic!("unknown fixture"),
        };
        assert_eq!(report.steps[1].status, child_status, "{report:?}");
        assert_eq!(cwd.join("retargeted").exists(), !matches!(mode.as_str(), "child-changed" | "child-closed"));
        assert_eq!(cwd.join("merged-2").exists(), child_status == StackStepStatus::Merged);
        if mode == "retry" {
            assert!(cwd.join("recalculated").exists());
        }
        if mode == "unknown" {
            assert_eq!(fs::read_to_string(cwd.join("retries")).unwrap().lines().count(), 4);
        }
        if nodes.len() == 3 {
            assert!(matches!(report.steps[2].status, StackStepStatus::Skipped(_)));
            assert!(!cwd.join("merged-2").exists());
        }
        assert!(!cwd.join("unexpected").exists());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("gh");
    fs::write(&fake, r#"#!/bin/sh
mode="$HISYOCODE_TEST_STACK_MERGE_MODE"
case "$*" in *" --repo github.com/o/r") ;; *) exit 20 ;; esac
state=OPEN
checks='[]'
mergeable=MERGEABLE
merge_status=CLEAN
case "$2:$3" in
  view:1)
    base=main; head=parent-oid
    case "$mode" in
      changed) head=new-parent-oid ;;
      already) state=MERGED ;;
      already-other-base) state=MERGED; base=other ;;
      already-other-head) state=MERGED; head=new-parent-oid ;;
    esac
    if [ -f merged-1 ]; then
      case "$mode" in
        queued) ;;
        unverified) exit 1 ;;
        wrong-result-base) state=MERGED; base=other ;;
        wrong-result-head) state=MERGED; head=new-parent-oid ;;
        closed-result) state=CLOSED; base=other ;;
        *) state=MERGED ;;
      esac
    fi ;;
  view:2)
    base=feat-1; head=old-child-oid
    case "$mode" in
      child-changed) head=new-child-oid ;;
      child-closed) state=CLOSED ;;
    esac
    if [ -f retargeted ]; then
      base=main
      case "$mode" in
        conflict) merge_status=DIRTY ;;
        failed) checks='[{"name":"CI","status":"COMPLETED","conclusion":"FAILURE"}]' ;;
        pending) checks='[{"name":"CI","status":"IN_PROGRESS"}]' ;;
        blocked) merge_status=BLOCKED ;;
        behind) merge_status=BEHIND ;;
        edit-head-changed) head=new-child-oid ;;
        retry)
          if [ ! -f recalculated ]; then merge_status=UNKNOWN; touch recalculated; fi ;;
        unknown) mergeable=UNKNOWN; echo view >> retries ;;
      esac
    fi
    if [ -f merged-2 ]; then state=MERGED; fi ;;
  merge:1|merge:2)
    if [ "$3" = 1 ]; then head=parent-oid; else head=old-child-oid; fi
    [ "$4 $5 $6" = "--squash --match-head-commit $head" ] || exit 21
    if [ "$mode" = strip ]; then [ "$7 $8" = "--body Keep this" ] || exit 21; fi
    touch "merged-$3"; exit ;;
  edit:2) [ "$4 $5" = "--base main" ] || exit 21; touch retargeted; exit ;;
  *) touch unexpected; exit 22 ;;
esac
commits=
case "$5" in
  *,commits) commits=',"commits":[{"messageHeadline":"PR","messageBody":"Keep this\n\nCo-Authored-By: Claude <noreply@anthropic.com>"}]' ;;
  commits) touch unexpected; exit 22 ;;
esac
printf '{"number":%s,"title":"PR","url":"","state":"%s","headRefOid":"%s","headRefName":"feat-%s","baseRefName":"%s","mergeable":"%s","mergeStateStatus":"%s","statusCheckRollup":%s,"isCrossRepository":false%s}\n' "$3" "$state" "$head" "$3" "$base" "$mergeable" "$merge_status" "$checks" "$commits"
"#).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    for mode in [
        "ok", "already", "conflict", "failed", "pending", "changed", "queued", "strip", "unverified",
        "wrong-result-base", "wrong-result-head", "closed-result", "already-other-base", "already-other-head", "child-changed", "child-closed",
        "edit-head-changed", "retry", "unknown", "blocked", "behind",
    ] {
        let project = dir.path().join(mode);
        fs::create_dir(&project).unwrap();
        let output = crate::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", concat!(module_path!(), "::merge_stack_retargets_children_then_stops_on_conflict_or_checks").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
            .env(CHILD, mode).env("HISYOCODE_GH", &fake).current_dir(project).output().unwrap();
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{mode}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }
}

#[test]
fn squash_body_drops_only_ai_coauthors() {
    let message = "本文\n\nCo-Authored-By: Claude Sonnet <noreply@anthropic.com>\nCo-authored-by: Hanako <hanako@example.com>\nCo-authored-by: copilot[bot] <x[bot]@users.noreply.github.com>\nCo-authored-by: Claude Tanaka <claude@example.com>";
    assert_eq!(strip_ai_coauthors(message), "本文\n\nCo-authored-by: Hanako <hanako@example.com>\nCo-authored-by: Claude Tanaka <claude@example.com>");
    let raw = r#"{"commits":[{"messageHeadline":"直す","messageBody":"Co-Authored-By: Claude <noreply@anthropic.com>"},{"messageHeadline":"足す","messageBody":"詳細"}]}"#;
    assert_eq!(squash_body(&pr_commits(raw).unwrap()).as_deref(), Some("* 直す\n\n* 足す\n\n詳細"));
    let single = r#"{"commits":[{"messageHeadline":"直す","messageBody":"詳細\n\nCo-Authored-By: Claude <noreply@anthropic.com>"}]}"#;
    assert_eq!(squash_body(&pr_commits(single).unwrap()).as_deref(), Some("詳細"));
    let plain = r#"{"commits":[{"messageHeadline":"直す","messageBody":"詳細"}]}"#;
    assert_eq!(squash_body(&pr_commits(plain).unwrap()), None);
}

use super::*;
use std::fs;

fn tmp() -> std::path::PathBuf {
    tempfile::Builder::new().prefix("hisyocode-pr-").tempdir().unwrap().keep()
}

#[test]
fn empty_title_is_refused() {
    let dir = tmp();
    let project = crate::terminal::ProjectDirectory::new(&dir, Default::default()).unwrap();
    assert_eq!(create_in(&project, "", "body", &CreateOptions::default()).unwrap_err(), "タイトルを入力してください");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn missing_dir_is_refused_for_review_and_merge() {
    let missing = Path::new("/tmp/example-missing-hisyocode-pr-review");
    assert_eq!(
        review(missing, ReviewAction::Approve, "").unwrap_err(),
        "フォルダがありません"
    );
    assert_eq!(ReviewAction::parse("不明").unwrap_err(), "レビュー操作がありません");
}

#[test]
fn comment_review_requires_body() {
    let dir = tmp();
    assert_eq!(
        review(&dir, ReviewAction::Comment, "  ").unwrap_err(),
        "コメントを入力してください"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn auto_merge_commands_use_the_project_and_report_gh_errors() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "HISYOCODE_TEST_AUTO_MERGE_PROJECT";
    if let Some(cwd) = std::env::var_os(CHILD) {
        let project = crate::terminal::ProjectDirectory::new(Path::new(&cwd), Default::default()).unwrap();
        for method in [MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase] {
            assert_eq!(change_auto_merge_in(&project, 42, Some(method), None).unwrap(), format!("enabled {}", method.flag()));
        }
        assert_eq!(change_auto_merge_in(&project, 42, None, None).unwrap(), "自動マージを解除しました");
        assert_eq!(change_auto_merge_in(&project, 42, Some(MergeMethod::Merge), Some("github.com/o/r")).unwrap(), "enabled --merge");
        assert_eq!(change_auto_merge_in(&project, 42, None, Some("github.com/o/r")).unwrap(), "自動マージを解除しました");
        assert_eq!(change_auto_merge_in(&project, 43, Some(MergeMethod::Merge), None).unwrap_err(), "permission denied");
        assert_eq!(change_auto_merge_in(&project, 43, None, None).unwrap_err(), "自動マージを解除できませんでした");
        return;
    }
    let dir = tmp();
    let fake = dir.join("gh");
    fs::write(&fake, r#"#!/bin/sh
[ "$PWD" = "$HISYOCODE_TEST_AUTO_MERGE_PROJECT" ] || exit 20
case "$*" in
  'pr merge 42 --auto --merge'|'pr merge 42 --auto --squash'|'pr merge 42 --auto --rebase'|'pr merge 42 --auto --merge --repo github.com/o/r')
    printf 'enabled %s
' "$5" ;;
  'pr merge 42 --disable-auto'|'pr merge 42 --disable-auto --repo github.com/o/r') exit 0 ;;
  'pr merge 43 --auto --merge') printf 'permission denied
' >&2; exit 1 ;;
  'pr merge 43 --disable-auto') exit 1 ;;
  *) printf 'unexpected args: %s
' "$*" >&2; exit 21 ;;
esac
"#).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let output = crate::sys::cmd(std::env::current_exe().unwrap())
        .args(["--exact", concat!(module_path!(), "::auto_merge_commands_use_the_project_and_report_gh_errors").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
        .env(CHILD, &dir).env("HISYOCODE_GH", fake)
        .output().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[test]
fn merge_args_put_optional_number_before_flags() {
    assert_eq!(
        merge_args(Some(42), MergeMethod::Squash, "abc"),
        ["pr", "merge", "42", "--squash", "--match-head-commit", "abc"]
    );
    assert_eq!(
        merge_args(None, MergeMethod::Merge, "def"),
        ["pr", "merge", "--merge", "--match-head-commit", "def"]
    );
}

#[test]
fn stack_chains_follow_base_to_head() {
    let raw = r#"[{"number":12,"title":"base change","baseRefName":"main","headRefName":"feat/a","url":"https://example.invalid/12","state":"OPEN"},
{"number":15,"title":"mid","baseRefName":"feat/a","headRefName":"feat/b","url":"https://example.invalid/15","state":"OPEN"},
{"number":3,"title":"other","baseRefName":"main","headRefName":"feat/c","url":"https://example.invalid/3","state":"OPEN"}]"#;
    let stacks = parse_stack(raw).unwrap();
    assert_eq!(stacks.len(), 2);
    assert_eq!(stacks[0][0].number, 3);
    assert_eq!(stacks[1].iter().map(|p| p.number).collect::<Vec<_>>(), vec![12, 15]);
    let text = format_stack(&stacks);
    assert!(text.contains("#12 base change → main"));
    assert!(text.contains("#15 mid → feat/a"));
    assert!(text.contains("#3 other → main"));
}

#[test]
fn parses_status_counts_and_run_ids() {
    let raw = r#"{"number":12,"title":"CI","url":"u","state":"OPEN","headRefOid":"abc","headRefName":"fix","baseRefName":"main","reviewDecision":"APPROVED","statusCheckRollup":[{"__typename":"CheckRun","name":"cargo (ubuntu)","status":"COMPLETED","conclusion":"SUCCESS","detailsUrl":"https://github.com/o/r/actions/runs/123/job/1"},{"__typename":"CheckRun","name":"build","status":"IN_PROGRESS","conclusion":null,"detailsUrl":"https://github.com/o/r/actions/runs/456/job/2"},{"__typename":"CheckRun","name":"guard","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://github.com/o/r/actions/runs/123/job/3"},{"__typename":"StatusContext","context":"deploy","state":"PENDING","targetUrl":"https://example.invalid"}]}"#;
    let parsed = parse_status(raw).unwrap();
    assert_eq!(parsed.checks.iter().map(|c| c.state).collect::<Vec<_>>(), vec![CheckState::Passed, CheckState::Pending, CheckState::Failed, CheckState::Pending]);
    assert_eq!(parsed.checks[0].run_id, Some(123));
    assert_eq!(parsed.summary(), "PR #12 CI\n通った 1 / 実行中 2 / 落ちた 1\n落ちた: guard\nレビュー: 承認");
    assert_eq!(crate::git::github::actions_run_id("https://github.com/o/r/actions/runs/8/job/4"), Some(8));
}

#[test]
fn keeps_only_unresolved_review_threads() {
    let raw = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[{"id":"T1","isResolved":false,"path":"src/a.rs","line":7,"comments":{"nodes":[{"author":{"login":"alice"},"body":"直してください"}]}},{"id":"T2","isResolved":true,"path":"b","line":1,"comments":{"nodes":[]}}]}}}}}"#;
    let threads = parse_review_threads(raw).unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].id, "T1");
    assert_eq!(threads[0].comments[0], ("alice".into(), "直してください".into()));
}
