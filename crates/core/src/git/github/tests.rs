use super::*;
use crate::agent::location::Location;
use std::path::PathBuf;

const ISSUE_LIST: &[u8] = include_bytes!("../../../tests/fixtures/github/cli-issue-list.json");
const ISSUE_VIEW: &[u8] = include_bytes!("../../../tests/fixtures/github/cli-issue-view.json");
const PR_LIST: &[u8] = include_bytes!("../../../tests/fixtures/github/cli-pr-list.json");
const PR_VIEW: &[u8] = include_bytes!("../../../tests/fixtures/github/cli-pr-view.json");
const RUN_LIST: &[u8] = include_bytes!("../../../tests/fixtures/github/hisyocode-run-list.json");
const RUN_VIEW: &[u8] = include_bytes!("../../../tests/fixtures/github/hisyocode-run-view.json");

fn pull_with_auto_merge() -> PullDetail {
    serde_json::from_str(r#"{
          "number":42,"title":"CI","headRefName":"fix","isCrossRepository":false,"url":"",
          "state":"OPEN","body":"","comments":[],"reviews":[],
          "autoMergeRequest":{"mergeMethod":"SQUASH","enabledAt":"2026-01-02T00:00:00Z","enabledBy":{"login":"octocat"}},
          "mergeStateStatus":"BEHIND","mergeable":"CONFLICTING","mergedAt":null,
          "isDraft":true,"reviewDecision":"REVIEW_REQUIRED","statusCheckRollup":[
            {"name":"build","status":"COMPLETED","conclusion":"FAILURE"},
            {"name":"test","status":"IN_PROGRESS"}
          ]
        }"#).unwrap()
}

#[test]
fn auto_merge_deserializes_and_lists_every_waiting_condition() {
    let mut detail = pull_with_auto_merge();
    let request = detail.pull.auto_merge.as_ref().unwrap();
    assert_eq!(request.merge_method, "SQUASH");
    assert_eq!(request.enabled_at.as_deref(), Some("2026-01-02T00:00:00Z"));
    assert_eq!(request.enabled_by.as_ref().unwrap().login, "octocat");
    assert_eq!(detail.pull.merge_state_status, "BEHIND");
    assert_eq!(detail.pull.mergeable, "CONFLICTING");
    assert!(detail.pull.merged_at.is_none());

    let status = detail.auto_merge_status().unwrap();
    assert_eq!(status.method_label, "スカッシュ");
    assert_eq!(status.state, AutoMergeState::Waiting);
    assert_eq!(status.conditions, [
        "ドラフトのまま", "失敗したチェック 1 件", "実行中のチェック 1 件",
        "承認がまだありません", "競合があります", "ベースブランチより古いです",
    ]);

    detail.pull.is_draft = false;
    detail.pull.checks.clear();
    detail.pull.mergeable = "MERGEABLE".into();
    detail.pull.merge_state_status = "DIRTY".into();
    detail.pull.review_decision = Some("CHANGES_REQUESTED".into());
    assert_eq!(detail.auto_merge_status().unwrap().conditions, ["変更を依頼されています", "競合があります"]);
    detail.pull.review_decision = None;
    detail.pull.merge_state_status = "BLOCKED".into();
    assert_eq!(detail.auto_merge_status().unwrap().conditions, ["保護ルールの条件を満たしていません"]);
    detail.pull.merge_state_status = "CLEAN".into();
    assert_eq!(detail.auto_merge_status().unwrap().conditions, ["マージの実行を待っています"]);
}

#[test]
fn auto_merge_distinguishes_merged_closed_and_untracked_pulls() {
    let mut detail = pull_with_auto_merge();
    detail.pull.state = "MERGED".into();
    assert_eq!(detail.auto_merge_status().unwrap().state, AutoMergeState::Merged);
    assert!(detail.auto_merge_status().unwrap().conditions.is_empty());
    detail.pull.state = "CLOSED".into();
    assert_eq!(detail.auto_merge_status().unwrap().state, AutoMergeState::Closed);
    assert!(detail.auto_merge_status().unwrap().conditions.is_empty());
    detail.pull.merged_at = serde_json::from_str(r#""2026-01-03T00:00:00Z""#).unwrap();
    assert_eq!(detail.auto_merge_status().unwrap().state, AutoMergeState::Merged);
    detail.pull.auto_merge = None;
    assert!(detail.auto_merge_status().is_none());
}

#[test]
fn parses_action_job_and_run_ids() {
    let url = "https://github.com/o/r/actions/runs/12345/job/67890?pr=42#step:1:1";
    assert_eq!((actions_run_id(url), actions_job_id(url)), (Some(12345), Some(67890)));
    assert_eq!(actions_job_id("/actions/runs/17/jobs/99"), Some(99));
    assert_eq!(actions_job_id("/jobs/765"), Some(765));
    assert_eq!(actions_job_id("/actions/runs/17/attempts/2"), None);
    assert_eq!(actions_job_id("/actions/runs/no/job/3"), None);
    assert_eq!(actions_job_id("/actions/runs/3"), None);
    assert_eq!(actions_run_id("/jobs/765"), None);
    assert_eq!(actions_run_id("https://example.org/ci?redirect=/actions/runs/42"), None);
}

#[test]
fn formats_selected_ci_checks_reviews_and_failed_jobs() {
    let checks = [
        SelectedCheckFix { name: "build".into(), url: Some("https://example.org/check/1".into()), log_tail: Some("失敗".into()) },
        SelectedCheckFix { name: "external".into(), url: None, log_tail: None },
    ];
    let reviews = [
        SelectedReviewFix { author: "octocat".into(), path: Some("src/lib.rs".into()), line: Some(12), body: "境界を確認".into() },
        SelectedReviewFix { author: "hubot".into(), path: None, line: None, body: "説明を追加".into() },
    ];
    assert!(format_ci_and_review_fix_prompt(42, "CI", &[], &[]).is_none());
    let check_prompt = format_ci_and_review_fix_prompt(42, "CI", &checks, &[]).unwrap();
    assert!(check_prompt.starts_with("PR #42「CI」の失敗したチェックを修正してください。"));
    assert!(check_prompt.contains("https://example.org/check/1"));
    assert!(check_prompt.contains("```text\n失敗\n```"));
    assert!(check_prompt.contains("external"));
    assert_eq!(check_prompt.matches("失敗ログ末尾").count(), 1);
    let review_prompt = format_ci_and_review_fix_prompt(42, "CI", &[], &reviews).unwrap();
    assert!(review_prompt.starts_with("PR #42「CI」のレビューの指摘を修正してください。"));
    assert!(review_prompt.contains("octocat · src/lib.rs:12\n境界を確認"));
    assert!(review_prompt.contains("hubot\n説明を追加"));
    let both = format_ci_and_review_fix_prompt(42, "CI", &checks, &reviews).unwrap();
    assert!(both.starts_with("PR #42「CI」の失敗したチェックと指摘を修正してください。"));
    assert!(both.contains(&check_prompt[check_prompt.find("\n\n").unwrap()..]));
    assert!(both.contains(&review_prompt[review_prompt.find("\n\n").unwrap()..]));
    let job = format_failed_job_prompt("CI", 99, "linux", Some("失敗\n```"));
    assert!(job.contains("Actions「CI」（実行 #99）の失敗したジョブ「linux」"));
    assert!(job.contains("````text\n失敗\n```\n````"));
    assert!(!format_failed_job_prompt("CI", 99, "linux", None).contains("失敗ログ末尾"));
}

#[cfg(unix)]
#[test]
fn fetches_failed_job_logs_with_fallback_and_skips_external_ci() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "HISYOCODE_TEST_FAILED_JOB_PROJECT";
    if let Some(cwd) = std::env::var_os(CHILD) {
        let repo = Repository {
            project: ProjectDirectory::new(std::path::Path::new(&cwd), Default::default()).unwrap(),
            host: GitHost::GitHub, slug: "github.com/o/r".into(), branch: None,
        };
        let check = |url: &str| Check {
            name: "build".into(), state: CheckState::Failed, url: Some(url.into()), run_id: actions_run_id(url),
        };
        assert_eq!(failed_check_log(&repo, &check("https://github.com/o/r/actions/runs/12/job/80")).as_deref(), Some("job failure"));
        assert_eq!(failed_check_log(&repo, &check("https://github.com/o/r/actions/runs/12/jobs/81")).as_deref(), Some("full job log"));
        assert_eq!(failed_check_log(&repo, &check("https://github.com/o/r/actions/runs/12")).as_deref(), Some("run failure"));
        assert_eq!(failed_check_log(&repo, &check("https://example.org/o/r/actions/runs/12/job/80")), None);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("gh");
    std::fs::write(&fake, r#"#!/bin/sh
[ "$PWD" = "$HISYOCODE_TEST_FAILED_JOB_PROJECT" ] || exit 20
case "$*" in
  'run view --job 80 --log-failed --repo github.com/o/r') printf 'job failure
' ;;
  'run view --job 81 --log-failed --repo github.com/o/r') exit 1 ;;
  'run view --job 81 --log --repo github.com/o/r') printf 'full job log
' ;;
  'run view 12 --log-failed --repo github.com/o/r') printf 'run failure
' ;;
  *) exit 21 ;;
esac
"#).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", concat!(module_path!(), "::fetches_failed_job_logs_with_fallback_and_skips_external_ci").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
        .env(CHILD, dir.path()).env("HISYOCODE_GH", fake)
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
}

#[test]
fn stack_query_reads_head_and_conflict_with_legacy_defaults() {
    let query = Query::Pulls(PullFilter::Stack);
    let args = query.args();
    assert_eq!(&args[..4], ["pr", "list", "--state", "open"]);
    let fields = args.last().unwrap().split(',').collect::<Vec<_>>();
    assert!(["headRefOid", "mergeable", "mergeStateStatus", "statusCheckRollup"]
        .into_iter().all(|field| fields.contains(&field)));
    let Data::Pulls(plain) = parse(&query, PR_LIST).unwrap() else { panic!("missing PR list") };
    assert_eq!(plain[0].head_ref_oid, "");
    assert!(!plain[0].has_conflict());
    let Data::Pulls(stacked) = parse(&query, br#"[{
            "number": 42, "title": "Child", "headRefName": "two", "baseRefName": "one", "url": "",
            "isCrossRepository": false, "statusCheckRollup": [], "headRefOid": "abc",
            "mergeable": "MERGEABLE", "mergeStateStatus": "DIRTY"
        }]"#).unwrap() else { panic!("missing PR list") };
    assert_eq!(stacked[0].head_ref_oid, "abc");
    assert!(stacked[0].has_conflict());
}

#[test]
fn pull_filters_build_gh_list_arguments() {
    for (filter, flags) in [
        (PullFilter::Open, &[][..]),
        (PullFilter::ReviewRequested, &["--search", "review-requested:@me"][..]),
        (PullFilter::Mine, &["--author", "@me"][..]),
    ] {
        let mut expected = vec!["pr", "list", "--state", "open", "--limit", "30"];
        expected.extend_from_slice(flags);
        expected.extend(["--json", PR_FIELDS]);
        assert_eq!(Query::Pulls(filter).args(), expected);
    }
}

#[test]
fn pull_edit_rejects_empty_edits_and_invalid_names() {
    assert_eq!(pull_edit_args(7, &PullEdit::default()).unwrap_err(), "変更を入力してください");
    for name in ["", " ", "-", " --repo", "-reviewer"] {
        let name = || vec![name.to_owned()];
        for edit in [
            PullEdit { add_reviewers: name(), ..Default::default() },
            PullEdit { remove_reviewers: name(), ..Default::default() },
            PullEdit { add_labels: name(), ..Default::default() },
            PullEdit { remove_labels: name(), ..Default::default() },
        ] {
            assert!(pull_edit_args(7, &edit).is_err());
        }
    }
}

#[cfg(unix)]
#[test]
fn pull_edit_passes_all_changes_to_gh() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "HISYOCODE_TEST_PULL_EDIT_PROJECT";
    if let Some(cwd) = std::env::var_os(CHILD) {
        let repo = Repository {
            project: ProjectDirectory::new(std::path::Path::new(&cwd), Default::default()).unwrap(),
            host: GitHost::GitHub, slug: "github.com/o/r".into(), branch: None,
        };
        edit_pull(&repo, 7, &PullEdit {
            add_reviewers: vec!["alice".into(), "o/team".into()],
            remove_reviewers: vec!["bob".into()],
            add_labels: vec!["needs review".into()],
            remove_labels: vec!["old".into()],
        }).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("gh");
    std::fs::write(&fake, r#"#!/bin/sh
[ "$PWD" = "$HISYOCODE_TEST_PULL_EDIT_PROJECT" ] &&
[ "$#" -eq 13 ] &&
[ "$1:$2:$3" = 'pr:edit:7' ] &&
[ "$4:$5:$6:$7" = '--add-reviewer:alice,o/team:--remove-reviewer:bob' ] &&
[ "$8:$9:${10}:${11}" = '--add-label:needs review:--remove-label:old' ] &&
[ "${12}:${13}" = '--repo:github.com/o/r' ]
"#).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", concat!(module_path!(), "::pull_edit_passes_all_changes_to_gh").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
        .env(CHILD, dir.path()).env("HISYOCODE_GH", fake)
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
}

#[test]
fn fix_log_tail_keeps_the_end_on_a_utf8_boundary() {
    let log = format!("old {}\n\x1b[31m失敗\x1b[0m", "あ".repeat(2000));
    let tail = fix_log_tail(log.as_bytes()).unwrap();
    assert!(tail.len() <= 4096);
    assert!(tail.starts_with('あ'));
    assert!(tail.ends_with("\n失敗"));
    assert!(!tail.contains('\x1b'));
    assert!(fix_log_tail(b"  ").is_none());
}

#[test]
fn review_payload_carries_line_comments_and_rejects_empty_reviews() {
    let comment = LineComment {
        path: "src/a.rs".into(),
        line: 12,
        side: crate::git::pr_diff::Side::Right,
        body: "ここは分けたい".into(),
    };
    let payload = review_payload(ReviewEvent::RequestChanges, "全体", &[comment]).unwrap();
    assert_eq!(payload["event"], "REQUEST_CHANGES");
    assert_eq!(payload["comments"][0]["line"], 12);
    assert_eq!(payload["comments"][0]["side"], "RIGHT");
    assert!(review_payload(ReviewEvent::Comment, " ", &[]).is_err());
    assert!(review_payload(ReviewEvent::Approve, "", &[]).is_ok());
}

#[test]
fn comment_reaction_id_prefers_rest_node_id_and_ignores_numeric_ids() {
    let rest: Comment = serde_json::from_str(r#"{"id":5,"node_id":"PRRC_x","body":"b","user":null}"#).unwrap();
    assert_eq!(rest.reaction_id(), Some("PRRC_x"));
    let view: Comment = serde_json::from_str(r#"{"id":"IC_y","body":"b","author":null}"#).unwrap();
    assert_eq!(view.reaction_id(), Some("IC_y"));
    let plain: Comment = serde_json::from_str(r#"{"id":7,"body":"b","author":null}"#).unwrap();
    assert_eq!(plain.reaction_id(), None);
}

#[test]
fn project_board_groups_items_by_status_columns() {
    let view = r#"{"id":"PVT_1","number":3,"title":"Roadmap","url":"u"}"#;
    let fields = r#"{"fields":[{"id":"F0","name":"Title","type":"ProjectV2Field"},{"id":"F1","name":"Status","type":"ProjectV2SingleSelectField","options":[{"id":"o1","name":"Todo"},{"id":"o2","name":"Done"}]}],"totalCount":2}"#;
    let items = r#"{"items":[{"id":"I1","title":"直す","status":"Todo","content":{"type":"Issue","number":9,"url":"https://github.com/example-repo/app/issues/9","repository":"example-repo/app","title":"直す"}},{"id":"I2","title":"メモ","content":{"type":"DraftIssue"}}],"totalCount":2}"#;
    let board = parse_board(view.as_bytes(), fields.as_bytes(), items.as_bytes()).unwrap();
    assert_eq!((board.id.as_str(), board.status_field.as_deref()), ("PVT_1", Some("F1")));
    assert_eq!(board.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["Todo", "Done"]);
    assert_eq!(board.items[0].number, Some(9));
    assert_eq!(board.items[1].status, None);
    assert_eq!(parse_projects(r#"{"projects":[{"number":3,"title":"Roadmap"}],"totalCount":1}"#.as_bytes()).unwrap().len(), 1);
}

#[test]
fn issue_edits_become_gh_arguments() {
    let args = |edit| issue_edit_args(7, &edit).unwrap();
    assert_eq!(args(IssueEdit::Close), ["issue", "close", "7"]);
    assert_eq!(args(IssueEdit::Reopen), ["issue", "reopen", "7"]);
    assert_eq!(
        args(IssueEdit::Comment("確認しました".into())),
        ["issue", "comment", "7", "--body", "確認しました"]
    );
    let (add, remove) = split_changes("bug, -wontfix, +help, good first issue");
    assert_eq!(
        (add.as_slice(), remove.as_slice()),
        (&["bug".to_owned(), "help".to_owned(), "good first issue".to_owned()][..], &["wontfix".to_owned()][..])
    );
    assert_eq!(
        args(IssueEdit::Labels { add, remove }),
        ["issue", "edit", "7", "--add-label", "bug,help,good first issue", "--remove-label", "wontfix"]
    );
    assert_eq!(
        args(IssueEdit::Assignees { add: vec!["@me".into()], remove: Vec::new() }),
        ["issue", "edit", "7", "--add-assignee", "@me"]
    );
    assert!(issue_edit_args(7, &IssueEdit::Comment("  ".into())).is_err());
    assert!(issue_edit_args(7, &IssueEdit::Labels { add: Vec::new(), remove: Vec::new() }).is_err());
}

#[test]
fn parses_issue_list_and_view() {
    let query = Query::Issues(IssueFilter::Open, String::new());
    let Data::Issues(empty) = parse(
        &query,
        include_bytes!("../../../tests/fixtures/github/hisyocode-issue-list.json"),
    )
    .unwrap() else {
        panic!("expected issues")
    };
    assert!(empty.is_empty());
    let Data::Issues(issues) = parse(&query, ISSUE_LIST).unwrap() else {
        panic!("expected issues")
    };
    let issue = &issues[0];
    assert_eq!(issue.number, 15179);
    assert!(issue.author.is_some());
    assert!(!issue.labels.is_empty());
    assert!(issue.updated_at.ends_with('Z'));
    assert_eq!(issue.state, "OPEN");
    assert!(!issue.url.is_empty());
    let Data::Issue(view) = parse(&Query::Issue(15179), ISSUE_VIEW).unwrap() else {
        panic!("expected issue")
    };
    assert_eq!(issue.url, view.url);
    assert_eq!(view.title, issue.title);
    assert!(!view.body.is_empty());
    assert_eq!(view.comments.len(), 2);
    assert_eq!(view.state, "");
    assert!(view.author.is_none());
    assert_eq!(view.updated_at, "");
    assert!(view.labels.is_empty());
    assert!(view.comments[0].author.is_some());
}

#[test]
fn parses_issue_and_pull_links() {
    assert_eq!(
        parse_link("https://github.com/coil398/hisyocode/issues/12"),
        Some(("github.com/coil398/hisyocode".into(), Query::Issue(12)))
    );
    assert_eq!(
        parse_link("https://github.com/coil398/hisyocode/pull/7#issuecomment-1"),
        Some(("github.com/coil398/hisyocode".into(), Query::Pull(7)))
    );
    assert!(parse_link("https://github.com/coil398/hisyocode").is_none());
    assert!(parse_link("https://github.com/coil398/hisyocode/pull/7/files").is_none());
    assert!(parse_link("https://example.com/a/b/issues/1").is_none());
    assert!(parse_link("https://github.com/a/b/issues/x").is_none());
}

#[test]
fn parses_pr_list_and_view_and_does_not_pin_an_unrelated_fork() {
    let Data::Pulls(empty) = parse(
        &Query::Pulls(PullFilter::Open),
        include_bytes!("../../../tests/fixtures/github/hisyocode-pr-list.json"),
    )
    .unwrap() else {
        panic!("expected pulls")
    };
    assert!(empty.is_empty());
    let Data::Pulls(pulls) = parse(&Query::Pulls(PullFilter::Open), PR_LIST).unwrap() else {
        panic!("expected pulls")
    };
    let pr = &pulls[0];
    assert_eq!(pr.number, 15183);
    assert!(pr.is_cross_repository);
    assert!(!pr.is_branch(&pr.head_ref_name));
    assert!(!pr.is_draft);
    assert_eq!(pr.updated_at, "");
    assert_eq!(pr.additions, 0);
    assert_eq!(pr.deletions, 0);
    assert_eq!(pr.changed_files, 0);
    assert_eq!(pr.base_ref_name, "");
    assert_eq!(pr.state, "");
    assert_eq!(
        pr.check_counts(),
        CheckCounts {
            passed: 2,
            failed: 0,
            pending: 0,
            skipped: 5
        }
    );
    assert_eq!(pr.checks_state(), CheckState::Passed);
    let Data::Pull(detail) = parse(&Query::Pull(15183), PR_VIEW).unwrap() else {
        panic!("expected pull")
    };
    assert_eq!(detail.pull.number, pr.number);
    assert_eq!(detail.pull.changed_files, 4);
    assert_eq!(
        detail.pull.review_decision.as_deref(),
        Some("REVIEW_REQUIRED")
    );
    assert!(!detail.body.is_empty());
    assert_eq!(detail.reviews.len(), 1);
    assert_eq!(detail.comments.len(), 1);
}

#[test]
fn parses_pull_detail_timeline_fields_and_defaults_legacy_json() {
    let json = serde_json::json!({
        "number": 7,
        "title": "PR title",
        "headRefName": "feature",
        "headRefOid": "deadbeef",
        "author": {"login": "author"},
        "reviewDecision": "APPROVED",
        "statusCheckRollup": [],
        "url": "https://github.com/org/repo/pull/7",
        "isCrossRepository": false,
        "body": "PR body",
        "comments": [{"body": "Nice", "reactionGroups": [{"content": "THUMBS_UP", "users": {"totalCount": 3}}]}],
        "reviews": [],
        "createdAt": "2026-12-01T10:00:00Z",
        "labels": [{"name": "bug"}],
        "reviewRequests": [
            {"__typename": "User", "login": "alice"},
            {"__typename": "Team", "name": "core", "slug": "core"}
        ],
        "latestReviews": [{"author": {"login": "bob"}, "state": "APPROVED"}],
        "commits": [{
            "oid": "abc123",
            "messageHeadline": "Fix the thing",
            "committedDate": "2026-12-01T09:00:00Z",
            "authors": [{"login": "carol", "name": "Carol", "email": "carol@example.com"}]
        }]
    });
    let Data::Pull(detail) = parse(&Query::Pull(7), &serde_json::to_vec(&json).unwrap()).unwrap() else {
        panic!("expected pull")
    };
    assert_eq!(detail.pull.number, 7);
    assert_eq!(detail.pull.head_ref_oid, "deadbeef");
    assert_eq!(detail.comments[0].reaction_groups[0].content, "THUMBS_UP");
    assert_eq!(detail.comments[0].reaction_groups[0].users.total_count, 3);
    assert_eq!(detail.created_at, "2026-12-01T10:00:00Z");
    assert_eq!(detail.labels[0].name, "bug");
    assert_eq!(detail.review_requests[0].login, "alice");
    assert_eq!(detail.review_requests[1].login, "core");
    assert_eq!(detail.latest_reviews[0].state, "APPROVED");
    assert_eq!(detail.latest_reviews[0].author.as_ref().unwrap().login, "bob");
    assert_eq!(detail.commits[0].oid, "abc123");
    assert_eq!(detail.commits[0].message_headline, "Fix the thing");
    assert_eq!(detail.commits[0].committed_date, "2026-12-01T09:00:00Z");
    assert_eq!(detail.commits[0].authors[0].login, "carol");

    let legacy = serde_json::json!({
        "number": 8,
        "title": "Old PR",
        "headRefName": "main",
        "author": null,
        "reviewDecision": null,
        "statusCheckRollup": [],
        "url": "https://github.com/org/repo/pull/8",
        "isCrossRepository": false,
        "body": "",
        "comments": [],
        "reviews": []
    });
    let Data::Pull(detail) = parse(&Query::Pull(8), &serde_json::to_vec(&legacy).unwrap()).unwrap() else {
        panic!("expected pull")
    };
    assert_eq!(detail.created_at, "");
    assert_eq!(detail.pull.head_ref_oid, "");
    assert!(detail.comments.is_empty());
    assert!(detail.labels.is_empty());
    assert!(detail.review_requests.is_empty());
    assert!(detail.latest_reviews.is_empty());
    assert!(detail.commits.is_empty());
}

#[test]
fn reaction_api_mapping_covers_supported_reactions() {
    assert_eq!(Reaction::ALL.map(Reaction::emoji), ["👍", "❤️", "🎉", "👀"]);
    assert_eq!(Reaction::from_api("THUMBS_UP"), Some(Reaction::ThumbsUp));
    assert_eq!(Reaction::from_api("HEART"), Some(Reaction::Heart));
    assert_eq!(Reaction::from_api("HOORAY"), Some(Reaction::Hooray));
    assert_eq!(Reaction::from_api("EYES"), Some(Reaction::Eyes));
    assert_eq!(Reaction::from_api("THUMBS_DOWN"), None);
}

#[test]
fn legacy_issue_and_pull_fields_default_and_check_counts_distinguish_states() {
    let issue: IssueDetail =
        serde_json::from_str(r#"{"number":1,"title":"x","url":"u","body":"","comments":[]}"#)
            .unwrap();
    assert_eq!(issue.state, "");
    assert!(issue.author.is_none());
    assert!(issue.labels.is_empty());
    let pull: Pull = serde_json::from_str(r#"{"number":1,"title":"x","headRefName":"b","author":null,"reviewDecision":null,"statusCheckRollup":[{"__typename":"CheckRun","name":"a","status":"COMPLETED","conclusion":"SUCCESS"},{"__typename":"CheckRun","name":"b","status":"COMPLETED","conclusion":"FAILURE"},{"__typename":"CheckRun","name":"c","status":"IN_PROGRESS","conclusion":null},{"__typename":"CheckRun","name":"d","status":"COMPLETED","conclusion":"SKIPPED"}],"url":"u","isCrossRepository":false}"#).unwrap();
    assert!(!pull.is_draft);
    assert_eq!(pull.updated_at, "");
    assert_eq!(pull.check_counts().total(), 4);
    assert_eq!(pull.check_counts().failed, 1);
    assert_eq!(
        pull.check_counts(),
        CheckCounts {
            passed: 1,
            failed: 1,
            pending: 1,
            skipped: 1
        }
    );

    let pull: Pull = serde_json::from_str(r#"{"number":2,"title":"y","headRefName":"topic","author":null,"reviewDecision":null,"statusCheckRollup":[],"url":"u","isCrossRepository":false,"isDraft":true,"updatedAt":"2026-11-30T07:30:00Z","additions":12,"deletions":4,"changedFiles":3,"baseRefName":"main","state":"OPEN"}"#).unwrap();
    assert!(pull.is_draft);
    assert_eq!(pull.updated_at, "2026-11-30T07:30:00Z");
    assert_eq!(
        (pull.additions, pull.deletions, pull.changed_files),
        (12, 4, 3)
    );
    assert_eq!(pull.base_ref_name, "main");
    assert_eq!(pull.state, "OPEN");

    let issue: IssueDetail = serde_json::from_str(r#"{"number":9,"title":"z","url":"u","body":"","comments":[],"state":"CLOSED","author":{"login":"alice"},"updatedAt":"2026-11-30T07:30:00Z","labels":[{"name":"bug"}]}"#).unwrap();
    assert_eq!(issue.state, "CLOSED");
    assert_eq!(
        issue.author.as_ref().map(|author| author.login.as_str()),
        Some("alice")
    );
    assert_eq!(issue.updated_at, "2026-11-30T07:30:00Z");
    assert_eq!(issue.labels[0].name, "bug");
}

#[test]
fn parses_run_list_and_job_ids() {
    let Data::Runs(runs) = parse(&Query::Runs(None), RUN_LIST).unwrap() else {
        panic!("expected runs")
    };
    let run = &runs[0];
    assert_eq!(run.database_id, 46157369353);
    assert!(run.failed());
    assert_eq!(run.elapsed_seconds(0), Some(569));
    assert!(!runs[1].failed());
    let Data::Run(view, None) = parse(&Query::Run(run.database_id), RUN_VIEW).unwrap() else {
        panic!("expected run")
    };
    assert_eq!(view.run.database_id, run.database_id);
    assert_eq!(view.jobs[0].database_id, 141016888026);
    assert_eq!(view.jobs[1].database_id, 141016888236);
    assert_eq!(
        Query::JobLog(view.jobs[1].database_id).args(),
        ["run", "view", "--job", "141016888236", "--log"],
    );
    assert!(view.jobs.iter().any(|job| {
        job.conclusion == "failure" && job.steps.iter().any(|step| step.conclusion == "failure")
    }));
    let lines = (1..=100).map(|n| format!("line {n}\n")).collect::<String>();
    let tail = log_tail(lines.as_bytes());
    assert_eq!(tail.lines().count(), 80);
    assert!(tail.starts_with("line 21\n"));
    assert!(tail.ends_with("line 100"));
    assert_eq!(log_tail(b"\x1b[31merror\x1b[0m\n"), "error");
}

#[test]
fn job_log_keeps_all_lines_and_strips_ansi_codes() {
    let long_line = "出力".repeat(5_000);
    let text = format!(
        "\x1b[31mfirst\x1b[0m\r\n\n{long_line}\n{}",
        "step\n".repeat(100)
    );
    let Data::JobLog(lines) = parse(&Query::JobLog(42), text.as_bytes()).unwrap() else {
        panic!("expected job log");
    };
    assert_eq!(lines.len(), 103);
    assert_eq!(&lines[..3], &["first", "", &long_line]);
    assert_eq!(lines.last().unwrap(), "step");
    assert!(log_lines(b"").is_empty());
}

#[test]
fn constructs_native_and_wsl_commands_without_interpolating_search() {
    let mut repo = Repository {
        project: ProjectDirectory {
            cwd: PathBuf::from("/work with spaces"),
            location: Location::Native,
        },
        slug: "github.com/coil398/hisyocode".into(),
        host: GitHost::GitHub,
        branch: None,
    };
    let query = Query::Issues(IssueFilter::Assigned, "$(stuff) label:bug".into());
    let native = gh_launch(&repo, "gh", query.args(), HostOs::Unix).unwrap();
    assert_eq!(native.program, "gh");
    assert_eq!(native.cwd.as_deref(), Some(repo.project.cwd.as_path()));
    assert_eq!(
        native.args,
        [
            "issue",
            "list",
            "--state",
            "open",
            "--limit",
            "30",
            "--json",
            ISSUE_FIELDS,
            "--assignee=@me",
            "--search=$(stuff) label:bug",
            "--repo",
            "github.com/coil398/hisyocode"
        ]
    );
    assert!(native
        .env
        .contains(&("GH_PROMPT_DISABLED".into(), "1".into())));
    repo.project.location = Location::Wsl {
        distro: "Ubuntu".into(),
    };
    let wsl = gh_launch(&repo, "gh", query.args(), HostOs::Windows).unwrap();
    assert_eq!(wsl.program, "wsl.exe");
    assert_eq!(wsl.cwd, None);
    assert_eq!(
        wsl.args[..8],
        [
            "-d",
            "Ubuntu",
            "--cd",
            "/work with spaces",
            "--exec",
            "bash",
            "-lc",
            r#"exec "$0" "$@""#
        ]
    );
    assert!(wsl
        .args
        .ends_with(&[vec!["gh".into()], native.args].concat()));
}

#[test]
fn identifies_github_origin_without_exposing_url_credentials() {
    for origin in [
        "git@github.com:Coil398/hisyocode.git",
        "ssh://git@github.com:22/coil398/hisyocode.git",
        "https://user:example-secret@github.com/coil398/hisyocode",
        "ssh://git@ssh.github.com:443/coil398/hisyocode.git",
    ] {
        assert_eq!(
            origin_repository(origin, |_| false),
            Some((GitHost::GitHub, "github.com/coil398/hisyocode".into()))
        );
    }
    assert!(
        origin_repository("git@github.com.example.net:coil398/hisyocode.git", |_| {
            false
        })
        .is_none()
    );
    assert!(
        origin_repository("https://github.com/coil398/hisyocode/extra", |_| false).is_none()
    );
}

#[test]
fn ignores_local_origin_paths_with_git_hosts_and_colons() {
    for origin in [
        "/tmp/github.com:owner/repo",
        "dir/user@github.com:owner/repo",
    ] {
        assert!(origin_repository(origin, |_| false).is_none(), "{origin}");
    }
}

#[test]
fn identifies_gitea_forgejo_and_bitbucket_origins() {
    assert_eq!(
        origin_repository("https://gitea.example.com/org/app.git", |_| false),
        Some((GitHost::Gitea, "gitea.example.com/org/app".into()))
    );
    assert_eq!(
        origin_repository("git@codeberg.org:user/app.git", |_| false),
        Some((GitHost::Forgejo, "codeberg.org/user/app".into()))
    );
    assert_eq!(
        origin_repository("git@bitbucket.org:team/app.git", |_| false),
        Some((GitHost::Bitbucket, "bitbucket.org/team/app".into()))
    );
    assert!(origin_repository("https://bitbucket.org/team/app/extra", |_| false).is_none());
}

#[test]
fn identifies_gitlab_origin_with_nested_namespace_and_web_port() {
    for origin in [
        "https://user:example-secret@gitlab.example.com/Org/Sub/App.git",
        "ssh://git@gitlab.example.com:2222/Org/Sub/App.git",
        "git@gitlab.example.com:Org/Sub/App.git",
    ] {
        assert_eq!(
            origin_repository(origin, |_| false),
            Some((GitHost::GitLab, "gitlab.example.com/Org/Sub/App".into()))
        );
    }
    assert_eq!(
        origin_repository("https://gitlab.example.com:8443/group/app", |_| false),
        Some((GitHost::GitLab, "gitlab.example.com:8443/group/app".into()))
    );
    assert!(origin_repository("https://gitlab.com/group/../app", |_| false).is_none());
    assert_eq!(
        origin_repository("ssh://git@salsa.debian.org/Org/Team/App.git", |host| host
            == "salsa.debian.org"),
        Some((GitHost::GitLab, "salsa.debian.org/Org/Team/App".into()))
    );
}

#[test]
fn worktree_start_resolves_commits_and_issue_base() {
    let dir = tempfile::Builder::new().prefix("worktree-start").tempdir().unwrap();
    let project = ProjectDirectory::new(dir.path(), Location::Native).unwrap();
    let git = |args: &[&str]| project_git::git(&project, args).unwrap();
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.path().join("a"), "a").unwrap();
    git(&["add", "."]);
    git(&["-c", "user.name=QA", "-c", "user.email=qa@example.invalid", "commit", "-qm", "first"]);
    let head = String::from_utf8(git(&["rev-parse", "HEAD"])).unwrap();
    assert_eq!(resolve_start(&project, &head[..8]).unwrap(), head[..8]);
    assert!(resolve_start(&project, "origin/missing").is_err());
    assert!(resolve_start(&project, "--output=x").is_err());
    let repo = Repository { project, host: GitHost::GitHub, slug: "github.com/example-repo/app".into(), branch: None };
    let start = worktree_start(&repo, &WorktreeSource::Issue { number: 7 }).unwrap();
    assert_eq!(start, WorktreeStart { base: "main".into(), branch: "issue-7".into() });
    let named = worktree_branch_start(&repo.project, "coil/eng-12: 直す").unwrap();
    assert_eq!(named.branch, "coil/eng-12");
}
