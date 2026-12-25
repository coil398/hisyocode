use super::*;

fn ci_fix_detail() -> github::PullDetail {
    let mut detail: github::PullDetail = serde_json::from_str(r#"{
          "number":42,"title":"CI を直す","headRefName":"main","isCrossRepository":false,
          "url":"https://github.com/example/project/pull/42","body":"","state":"OPEN",
          "statusCheckRollup":[
            {"name":"成功チェック","status":"COMPLETED","conclusion":"SUCCESS"},
            {"name":"ビルド失敗","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://example.org/ci"},
            {"name":"選ばない失敗","status":"COMPLETED","conclusion":"FAILURE"}
          ],
          "comments":[{"body":"普通のコメント"}],
          "reviews":[{"id":"review-1","author":{"login":"reviewer"},"body":"全体の指摘"},{"body":" "}]
        }"#).unwrap();
    detail.inline = Some(Ok(vec![Comment {
        rest_node_id: Some("inline-1".into()),
        author: Some(github::User { login: "reviewer".into() }),
        path: Some("src/lib.rs".into()), line: Some(12), body: "行の指摘".into(),
        ..Default::default()
    }]));
    detail
}

fn seed_ci_fix_panel(root: &mut RootView, detail: github::PullDetail) -> Repository {
    let project = root.github_project().unwrap();
    let repo = Repository {
        project: project.clone(),
        host: GitHost::GitHub,
        slug: "github.com/example/project".into(),
        branch: Some("main".into()),
    };
    root.github.source = Some(project.clone());
    root.github.fallback = root.terminal_project().ok().filter(|workspace| workspace != &project);
    root.github.repository.data = Some(repo.clone());
    root.github.discovery.busy = true;
    let number = detail.pull.number;
    let cache = root.github.cache.entry(RepoKey::from(&repo)).or_default();
    for (query, data) in [(Query::Pull(number), Some(Data::Pull(detail))), (Query::Pulls(PullFilter::Open), None), (Query::BranchPull("main".into()), None)] {
        cache.insert(query, Cached { data, refresh: Refresh { busy: true, ..Default::default() }, ..Default::default() });
    }
    root.show_panel_tab(PanelTab::Pull);
    root.github.detail = Some(Query::Pull(number));
    repo
}

fn pull_panel_test_root(cwd: &std::path::Path) -> RootView {
    let mut session = super::super::tests::session("pull-thread", "PR", hisyocode_core::session::TurnStatus::Completed);
    session.cwd = Some(cwd.to_owned());
    let mut root = RootView::with_sessions(vec![session]);
    root.list.select(0);
    root
}

#[gpui::test]
fn a_failed_read_keeps_the_open_pull_and_its_draft(cx: &mut gpui::TestAppContext) {
    let cwd = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = pull_panel_test_root(cwd.path());
        seed_ci_fix_panel(&mut root, ci_fix_detail());
        root.github.compose = Some(Compose::PullLabels(42));
        root.github.set_draft("compose", "書きかけ".into());
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    view.update(cx, |root, _| {
        let repo = root.github.repo().unwrap().clone();
        assert!(root.github.accept_repository(Err("失敗".into())));
        assert!(!root.github.accept_repository(Err("失敗".into())));
        assert_eq!(root.github.repo(), Some(&repo));
        assert_eq!(root.github.detail, Some(Query::Pull(42)));
        assert_eq!(root.github.compose, Some(Compose::PullLabels(42)));
        assert_eq!(root.github.draft("compose"), "書きかけ");
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("github-repository-error").is_some());
    view.update(cx, |root, cx| {
        // 読み直しを始めただけでは、前の失敗の表示を消さない。
        let (repo, query) = (root.github.repo().unwrap().clone(), Query::Pull(42));
        let cached = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap().get_mut(&query).unwrap();
        cached.refresh = Refresh::default();
        cached.error = Some("失敗".into());
        root.fetch_github(&repo, query.clone(), cx.background_executor().now(), true, cx);
        let cached = root.github.cached(&query).unwrap();
        assert!(cached.refresh.busy);
        assert_eq!(cached.error.as_deref(), Some("失敗"));

        assert!(root.github.accept_repository(Ok(repo.clone())));
        assert_eq!(root.github.draft("compose"), "書きかけ");
        root.github.accept_repository(Ok(Repository { slug: "github.com/example/other".into(), ..repo }));
        assert!(root.github.detail.is_none() && root.github.compose.is_none());
    });
}

#[gpui::test]
fn github_pull_filter_switches_lists_without_leaking_the_branch_pr(cx: &mut gpui::TestAppContext) {
    let cwd = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = pull_panel_test_root(cwd.path());
        let repo = seed_ci_fix_panel(&mut root, ci_fix_detail());
        root.github.detail = None;
        let cache = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap();
        let cached_pull = |number: u64, branch: &str| {
            let mut pr = ci_fix_detail().pull;
            pr.number = number;
            pr.head_ref_name = branch.into();
            Cached {
                refresh: Refresh { busy: true, ..Default::default() },
                data: Some(Data::Pulls(vec![pr])),
                ..Default::default()
            }
        };
        cache.insert(Query::BranchPull("main".into()), cached_pull(42, "main"));
        for (index, (filter, _)) in PULL_FILTERS.into_iter().enumerate() {
            cache.insert(Query::Pulls(filter), cached_pull(50 + index as u64, "topic"));
        }
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    for (filter, selector, row) in [
        (PullFilter::Open, "github-pull-filter-Open", "github-pr-50"),
        (PullFilter::ReviewRequested, "github-pull-filter-ReviewRequested", "github-pr-51"),
        (PullFilter::Mine, "github-pull-filter-Mine", "github-pr-52"),
        (PullFilter::Open, "github-pull-filter-Open", "github-pr-50"),
    ] {
        let button = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(button, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            let query = root.github.list_query(PanelTab::Pull);
            assert_eq!(query, Query::Pulls(filter));
            assert_eq!(root.github.shown.as_ref(), Some(&query));
            let Some(Data::Pulls(pulls)) = root.github.cached(&query).unwrap().data.as_ref() else {
                panic!("missing pull list");
            };
            let pinned = root.github.pinned_pull(root.github.repo().unwrap(), pulls);
            assert_eq!(pinned.map(|pr| pr.number), (filter == PullFilter::Open).then_some(42));
        });
        assert!(cx.debug_bounds(row).is_some(), "{row}");
    }
}

#[gpui::test]
fn github_stack_filter_renders_dependency_order_and_conflict(cx: &mut gpui::TestAppContext) {
    let cwd = tempfile::tempdir().unwrap();
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut root = pull_panel_test_root(cwd.path());
        seed_stack_panel(&mut root);
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let filter = cx.debug_bounds("github-pull-filter-Stack").unwrap().center();
    cx.simulate_click(filter, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let parent = cx.debug_bounds("github-stack-pr-10").unwrap().origin;
    let child = cx.debug_bounds("github-stack-pr-11").unwrap().origin;
    let grandchild = cx.debug_bounds("github-stack-pr-12").unwrap().origin;
    assert!(parent.y < child.y && child.y < grandchild.y);
    assert!(parent.x < child.x && child.x < grandchild.x);
    assert!(cx.debug_bounds("github-stack-checks-11").is_some());
    assert!(cx.debug_bounds("github-stack-conflict-11").is_some());
    assert!(cx.debug_bounds("github-stack-conflict-10").is_none());
}

#[gpui::test]
fn github_stack_confirms_order_and_keeps_conflict_results_after_switch(cx: &mut gpui::TestAppContext) {
    let cwd = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let session = |id: &str| {
            let mut session = super::super::tests::session(id, "PR", hisyocode_core::session::TurnStatus::Completed);
            session.cwd = Some(cwd.path().to_owned());
            session
        };
        let mut root = RootView::with_sessions(vec![session("first"), session("second")]);
        root.list.select(0);
        seed_stack_panel(&mut root);
        root.github.pull_filter = PullFilter::Stack;
        root.github.shown = Some(Query::Pulls(PullFilter::Stack));
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let point = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}")).center();
        cx.simulate_click(point, gpui::Modifiers::default());
    };
    let assert_confirm = |root: &mut RootView, command, detail: &str| {
        let pending = root.pending_confirm.as_ref().unwrap();
        assert_eq!(pending.command, command);
        assert!(pending.detail.contains("github.com/example/project"));
        assert!(pending.detail.contains("1. #10 Parent\n2. #11 Child\n3. #12 Grandchild"));
        assert!(pending.detail.contains(detail));
        root.handle_key("enter").unwrap();
        assert!(root.pending_confirm.is_some());
        assert!(root.github.stack_jobs.is_empty());
    };

    draw(cx);
    click(cx, "github-stack-rebase-10");
    view.update(cx, |root, _| {
        assert_confirm(root, STACK_REBASE_CONFIRM, "--force-with-lease");
        let current = root.displayed_key().unwrap();
        let other = root.list.sessions.iter().map(super::super::ThreadKey::of).find(|key| *key != current).unwrap();
        root.select_key(&other);
        assert!(root.pending_confirm.is_none());
        assert!(root.github.stack_confirm.is_none());
    });
    draw(cx);

    click(cx, "github-stack-method-10-Squash");
    draw(cx);
    click(cx, "github-stack-merge-10");
    view.update(cx, |root, _| assert_confirm(root, STACK_MERGE_CONFIRM, "スカッシュ"));
    draw(cx);
    click(cx, "confirm-no");
    draw(cx);
    click(cx, "github-stack-rebase-10");
    draw(cx);
    click(cx, "confirm-yes");
    draw(cx);
    assert!(cx.debug_bounds("github-stack-busy").is_some());
    view.update(cx, |root, cx| {
        let request = root.github.stack_jobs.pop().unwrap();
        let key = RepoKey::from(&request.repo);
        assert!(root.github.stack_busy.contains_key(&key));
        root.github.stack_confirm = Some(StackRequest {
            repo: request.repo.clone(), stack: request.stack.clone(),
            command: request.command, revision: request.revision,
        });
        assert_eq!(root.confirm_github_stack(), Err("このリポジトリのスタック操作を実行中です".into()));
        assert!(root.github.stack_jobs.is_empty());
        let current = root.displayed_key().unwrap();
        let other = root.list.sessions.iter().map(super::super::ThreadKey::of).find(|key| *key != current).unwrap();
        root.select_key(&other);
        assert!(root.github.stack_busy.contains_key(&key));
        let steps = request.stack.nodes.iter().zip([
            StackStepStatus::Rebased,
            StackStepStatus::Conflict { files: vec!["src/conflict.rs".into()], message: "ベースブランチと競合しています".into() },
            StackStepStatus::Skipped("前の PR で競合したため中止しました".into()),
        ]).map(|(node, status)| pr_open::StackStepOutcome {
            number: node.pr.number, title: node.pr.title.clone(), status,
        }).collect();
        root.finish_github_stack(request, Ok(StackRunReport { action: StackAction::Rebase, steps, cleanup_error: None }));
        assert!(!root.github.stack_busy.contains_key(&key));
        assert!(root.last_error.as_ref().unwrap().contains("PR #11  競合で停止しました"));
        assert!(root.github.cache[&key][&Query::Pulls(PullFilter::Stack)].refresh.started.is_none());
        assert!(root.github.cache[&key][&Query::Pull(11)].refresh.started.is_none());
        cx.notify();
    });
    draw(cx);
    for selector in ["github-stack-result-10", "github-stack-result-11", "github-stack-result-12", "github-stack-conflict-file-11-0"] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }

    // Completed or retargeted PRs can disappear from a refreshed open list.
    view.update(cx, |root, cx| {
        let key = RepoKey::from(root.github.repo().unwrap());
        root.github.cache.get_mut(&key).unwrap().get_mut(&Query::Pulls(PullFilter::Stack)).unwrap()
            .data = Some(Data::Pulls(Vec::new()));
        cx.notify();
    });
    draw(cx);
    // GPUI retains old debug bounds, so look for the newly rendered history card.
    assert!(cx.debug_bounds("github-stack-history-10").is_some());
    assert!(cx.debug_bounds("github-stack-result-11").is_some());
}

fn seed_stack_panel(root: &mut RootView) {
    let repo = seed_ci_fix_panel(root, ci_fix_detail());
    root.github.detail = None;
    let pull = |number, title: &str, head: &str, base: &str| {
        let mut pr = ci_fix_detail().pull;
        pr.number = number;
        pr.title = title.into();
        pr.head_ref_name = head.into();
        pr.base_ref_name = base.into();
        pr.head_ref_oid = format!("sha-{number}");
        pr
    };
    let mut child = pull(11, "Child", "child", "parent");
    child.merge_state_status = "DIRTY".into();
    child.is_draft = true;
    let cache = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap();
    cache.insert(Query::Pulls(PullFilter::Stack), Cached {
        refresh: Refresh { started: Some(Instant::now()), busy: true },
        data: Some(Data::Pulls(vec![pull(12, "Grandchild", "grandchild", "child"), child,
            pull(10, "Parent", "parent", "main")])),
        ..Default::default()
    });
    cache.insert(Query::Pull(11), Cached {
        refresh: Refresh { started: Some(Instant::now()), busy: true },
        ..Default::default()
    });
}

#[gpui::test]
fn github_pull_thread_opens_main_checkout_with_excerpt(cx: &mut gpui::TestAppContext) {
    let cwd = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").current_dir(cwd.path()).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    git(&["init", "-qb", "main"]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-q", "--allow-empty", "-m", "initial"]);
    git(&["worktree", "add", "-qb", "topic", "linked"]);
    let linked = cwd.path().join("linked");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = pull_panel_test_root(&linked);
        let mut detail = ci_fix_detail();
        detail.pull.head_ref_name = "topic".into();
        detail.body = format!("{}末尾", "あ".repeat(1200));
        seed_ci_fix_panel(&mut root, detail);
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let button = cx.debug_bounds("github-pr-thread").unwrap().center();
    cx.simulate_click(button, gpui::Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert!(root.last_error.is_none(), "{:?}", root.last_error);
        assert!(root.new_thread.open);
        assert_eq!(std::fs::canonicalize(&root.new_thread.cwd).unwrap(), std::fs::canonicalize(cwd.path()).unwrap());
        assert_eq!(root.new_thread.worktree, Some(false));
        assert!(root.composer.draft.starts_with("PR #42 CI を直す\nhttps://github.com/example/project/pull/42\nブランチ: topic\n\n"));
        assert!(root.composer.draft.ends_with(&format!("{}…", "あ".repeat(1200))));
    });
    let worktrees = git(&["worktree", "list", "--porcelain"]);
    assert_eq!(String::from_utf8_lossy(&worktrees).lines().filter(|line| line.starts_with("worktree ")).count(), 2);
}

#[gpui::test]
fn github_pull_edit_keeps_cache_and_protects_a_newer_form(cx: &mut gpui::TestAppContext) {
    let cwd = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut root = pull_panel_test_root(cwd.path());
        let repo = seed_ci_fix_panel(&mut root, ci_fix_detail());
        let now = cx.background_executor().now();
        let cache = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap();
        cache.get_mut(&Query::Pull(42)).unwrap().refresh.started = Some(now);
        for (filter, _) in PULL_FILTERS {
            cache.insert(Query::Pulls(filter), Cached {
                refresh: Refresh { started: Some(now), busy: true },
                data: Some(Data::Pulls(vec![ci_fix_detail().pull])),
                ..Default::default()
            });
        }
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let button = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(button, gpui::Modifiers::default());
        cx.run_until_parked();
    };
    click(cx, "github-pr-reviewers");
    cx.simulate_input("alice, -bob");
    let reviewer_revision = view.read_with(cx, |root, _| {
        assert_eq!(root.github.compose, Some(Compose::PullReviewers(42)));
        assert_eq!(root.github.draft("compose"), "alice, -bob");
        root.github_compose_revision()
    });
    click(cx, "github-pr-labels");
    cx.simulate_input("bug, -old");
    view.update(cx, |root, cx| {
        let key = (RepoKey::from(root.github.repo().unwrap()), 42);
        root.finish_pull_edit(key.clone(), reviewer_revision, "alice, -bob", "レビュアーを更新しました", Ok(()));
        assert_eq!(root.github.compose, Some(Compose::PullLabels(42)));
        assert_eq!(root.github.draft("compose"), "bug, -old");
        for query in PULL_FILTERS.map(|(filter, _)| Query::Pulls(filter)).into_iter().chain([Query::Pull(42)]) {
            let cached = root.github.cached(&query).unwrap();
            assert!(cached.refresh.started.is_none());
            assert!(cached.data.is_some());
        }
        let revision = root.github_compose_revision();
        root.finish_pull_edit(key.clone(), revision, "bug, -old", "ラベルを更新しました", Err("保存できませんでした".into()));
        assert_eq!(root.last_error.as_deref(), Some("保存できませんでした"));
        assert_eq!(root.github.draft("compose"), "bug, -old");
        root.finish_pull_edit(key, revision, "bug, -old", "ラベルを更新しました", Ok(()));
        assert!(root.last_error.is_none());
        assert_eq!(root.fill.status.as_deref(), Some("ラベルを更新しました"));
        assert_eq!(root.focus, Focus::Composer);
        assert!(root.github.compose.is_none());
        root.github.compose = Some(Compose::PullReviewers(42));
        root.github.set_draft("compose", "lucy".into());
        let stale_revision = root.github_compose_revision();
        root.show_github_detail(Query::PullDiff(42), cx);
        root.github.compose = Some(Compose::PullLabels(43));
        root.github.set_draft("compose", "new screen draft".into());
        root.finish_pull_edit((RepoKey::from(root.github.repo().unwrap()), 42), stale_revision, "lucy", "更新しました", Err("画面移動後の保存失敗".into()));
        assert_eq!(root.last_error.as_deref(), Some("画面移動後の保存失敗"));
        assert_eq!(root.github.draft("compose"), "new screen draft");
        root.github.clear_compose();
        root.github.compose = Some(Compose::PullLabels(42));
        root.github.set_draft("compose", "ready".into());
        root.reset_github_fix_owner();
        assert!(root.github.compose.is_none());
        assert!(root.github.draft("compose").is_empty());
    });
}

#[gpui::test]
fn selected_ci_and_review_fixes_insert_send_and_discard_after_thread_switch(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
    use hisyocode_core::session::{AgentKind, TurnStatus};
    let cwd = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(cwd.path().to_owned());
        root.live = super::super::LivePanel::fake(FakeScript::new("github-ci-fix"));
        root.live.cwd = cwd.path().display().to_string();
        let id = root.live.start().unwrap();
        let mut first = super::super::tests::session(&id.0, "CI 修正", TurnStatus::Completed);
        first.cwd = Some(cwd.path().to_owned());
        first.agent = AgentKind::Other("fake".into());
        let mut second = super::super::tests::session("other", "別の会話", TurnStatus::Completed);
        second.cwd = first.cwd.clone();
        root.list = super::super::SessionList::new(vec![first, second]);
        root.list.select(0);
        root.composer.set_draft("既存の下書き");
        seed_ci_fix_panel(&mut root, ci_fix_detail());
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    let click = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let point = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}")).center();
        cx.simulate_click(point, gpui::Modifiers::default());
        cx.run_until_parked();
    };
    click(cx, "github-check-select-0");
    click(cx, "github-review-select-1");
    click(cx, "github-review-select-3");
    click(cx, "github-fix-insert");
    let prompt = view.read_with(cx, |root, _| {
        let text = root.composer.draft.strip_prefix("既存の下書き\n\n").unwrap();
        for expected in ["PR #42", "ビルド失敗", "https://example.org/ci", "全体の指摘", "src/lib.rs:12", "行の指摘"] {
            assert!(text.contains(expected), "{text}");
        }
        for omitted in ["選ばない失敗", "成功チェック", "普通のコメント"] {
            assert!(!text.contains(omitted), "{text}");
        }
        assert_eq!(root.focus, Focus::Composer);
        text.to_owned()
    });
    let (sent, received) = std::sync::mpsc::channel();
    let (supervisor, subscription, thread) = view.read_with(cx, |root, _| {
        let supervisor = root.live.supervisor_handle().unwrap();
        let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                sent.send((event.thread_id.0.clone(), text.clone())).unwrap();
            }
        }));
        (supervisor, subscription, root.list.selected_session().unwrap().id.0.clone())
    });
    view.update(cx, |root, _| {
        let key = root.selected_key().unwrap();
        root.turn_options.insert(key, hisyocode_core::agent::TurnOptions {
            model: Some("unsupported".into()), ..Default::default()
        });
    });
    click(cx, "github-fix-send");
    view.update(cx, |root, _| {
        assert!(root.last_error.is_some());
        assert_eq!(root.github.fix_selection.values().next().unwrap().checks.len(), 1);
        assert!(received.try_recv().is_err());
        root.turn_options.clear();
    });
    click(cx, "github-fix-send");
    assert_eq!(received.recv_timeout(Duration::from_secs(4)).unwrap(), (thread, prompt.clone()));
    view.update(cx, |root, cx| {
        assert_eq!(root.composer.draft, format!("既存の下書き\n\n{prompt}"));
        let repo = root.github.repo().unwrap().clone();
        let key = (RepoKey::from(&repo), 42);
        let selection = root.github.fix_selection.get_mut(&key).unwrap();
        assert!(selection.checks.is_empty() && selection.reviews.is_empty());
        selection.reviews.insert("id:review-1".into());
        root.start_pull_fix(key, false, cx);
        assert!(root.github.fix_busy);
        let other = root.list.sessions.iter().find(|session| session.id.0 == "other").unwrap();
        root.select_key(&super::super::ThreadKey::of(other));
        root.composer.set_draft("別の下書き");
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "別の下書き");
        assert!(!root.github.fix_busy);
    });
    assert!(received.try_recv().is_err());
    supervisor.unsubscribe(subscription);
}

#[gpui::test]
fn auto_merge_pending_confirmation_and_result_follow_pr_state(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::TurnStatus;
    let cwd = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let session = |id: &str| {
            let mut row = super::super::tests::session(id, "PR", TurnStatus::Completed);
            row.cwd = Some(cwd.path().to_owned());
            row
        };
        let mut root = RootView::with_sessions(vec![session("first"), session("second")]);
        root.list.select(0);
        seed_ci_fix_panel(&mut root, ci_fix_detail());
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let enable = cx.debug_bounds("github-auto-merge-enable").unwrap().center();
    cx.simulate_click(enable, gpui::Modifiers::default());
    view.update(cx, |root, _| {
        assert_eq!(root.pending_confirm.as_ref().unwrap().command, AUTO_MERGE_CONFIRM);
        root.handle_key("enter").unwrap();
        assert!(root.pending_confirm.is_some());
        assert!(!root.remote_busy);
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let cancel = cx.debug_bounds("confirm-no").unwrap().center();
    cx.simulate_click(cancel, gpui::Modifiers::default());
    assert!(view.read_with(cx, |root, _| root.pending_confirm.is_none()));
    cx.simulate_click(enable, gpui::Modifiers::default());
    view.update(cx, |root, _| {
        assert!(root.pending_confirm.is_some());
        let current = root.displayed_key().unwrap();
        let other = root.list.sessions.iter().map(super::super::ThreadKey::of).find(|key| *key != current).unwrap();
        root.select_key(&other);
        assert!(root.pending_confirm.is_none());
        let key = (RepoKey::from(root.github.repo().unwrap()), 42);
        let mut detail = ci_fix_detail();
        detail.pull.auto_merge = Some(github::AutoMergeRequest {
            merge_method: "SQUASH".into(), enabled_at: None, enabled_by: None,
        });
        let repo_key = RepoKey::from(root.github.repo().unwrap());
        assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, false), None);
        assert!(!root.github.auto_merge_tracked.contains_key(&key));
        assert!(root.github.auto_merge_watching(&repo_key).is_empty());
        assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, true), None);
        assert_eq!(root.github.auto_merge_watching(&repo_key), [42]);
        let waiting = root.github.auto_merge_status(&key, &detail).unwrap();
        assert_eq!(waiting.state, AutoMergeState::Waiting);
        assert_eq!(waiting.conditions, ["失敗したチェック 2 件"]);
        detail.pull.auto_merge = None;
        detail.pull.state = "MERGED".into();
        assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, true), Some("PR #42 を自動マージでマージしました".into()));
        assert!(root.github.auto_merge_watching(&repo_key).is_empty());
        assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, true), None);
        let merged = root.github.auto_merge_status(&key, &detail).unwrap();
        assert_eq!((merged.method_label.as_str(), merged.state), ("スカッシュ", AutoMergeState::Merged));

        let configured_key = (repo_key.clone(), 43);
        root.github.track_auto_merge(configured_key.clone(), "リベース".into());
        assert_eq!(root.github.auto_merge_watching(&repo_key), [43]);
        let mut closed = ci_fix_detail().pull;
        closed.number = 43;
        closed.state = "CLOSED".into();
        assert_eq!(root.github.observe_auto_merge(configured_key, &closed, false), Some("PR #43 は自動マージ前にクローズされました".into()));
        assert!(root.github.auto_merge_watching(&repo_key).is_empty());
    });
}

#[test]
fn activity_sorts_created_comment_and_commit_by_time() {
    let detail = github::PullDetail {
        pull: Pull {
            number: 1, title: "PR".into(), head_ref_name: "main".into(), head_ref_oid: String::new(), author: None,
            review_decision: None, checks: Vec::new(), url: String::new(),
            is_cross_repository: false, is_draft: false, updated_at: String::new(),
            additions: 0, deletions: 0, changed_files: 0, base_ref_name: String::new(), state: String::new(),
            auto_merge: None, merge_state_status: String::new(), mergeable: String::new(), merged_at: None,
        },
        body: String::new(),
        comments: vec![Comment { created_at: Some("2026-01-01T12:00:00Z".into()), ..Default::default() }],
        reviews: Vec::new(),
        created_at: "2026-01-01T00:00:00Z".into(),
        labels: Vec::new(), review_requests: Vec::new(), latest_reviews: Vec::new(),
        commits: vec![github::Commit { committed_date: "2026-01-02T00:00:00Z".into(), ..Default::default() }],
        inline: None,
    };
    let items = activity(&detail);
    assert!(matches!(items[0], Activity::Created));
    assert!(matches!(items[1], Activity::Comment(_, _)));
    assert!(matches!(items[2], Activity::Commit(_)));
}

#[test]
fn pull_number_in_repo_matches_github_and_gitlab_merge_requests() {
    let project = ProjectDirectory {
        cwd: std::path::PathBuf::from("/project"),
        location: Location::Native,
    };
    let github_repo = Repository {
        project: project.clone(),
        host: GitHost::GitHub,
        slug: "github.com/coil398/hisyocode".into(),
        branch: None,
    };
    assert_eq!(
        pull_number_in_repo(
            &github_repo,
            "https://github.com/coil398/hisyocode/pull/20"
        ),
        Some(20)
    );
    assert_eq!(
        pull_number_in_repo(
            &github_repo,
            "https://GitHub.com/Coil398/Hisyocode/pull/20/files#diff"
        ),
        Some(20)
    );
    assert_eq!(
        pull_number_in_repo(
            &github_repo,
            "https://github.com/coil398/hisyocode/pull/20?x=1"
        ),
        Some(20)
    );
    assert_eq!(
        pull_number_in_repo(&github_repo, "https://github.com/other/repo/pull/20"),
        None
    );
    assert_eq!(
        pull_number_in_repo(
            &github_repo,
            "https://github.com/coil398/hisyocode/issues/20"
        ),
        None
    );
    assert_eq!(
        pull_number_in_repo(
            &github_repo,
            "https://github.com/coil398/hisyocode/pull/20abc"
        ),
        None
    );
    let gitlab_repo = Repository {
        project,
        host: GitHost::GitLab,
        slug: "gitlab.com/g/p".into(),
        branch: None,
    };
    assert_eq!(
        pull_number_in_repo(
            &gitlab_repo,
            "https://gitlab.com/g/p/-/merge_requests/7"
        ),
        Some(7)
    );
}

#[gpui::test]
fn actions_confirmation_can_be_cancelled_with_a_click(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        let repo = Repository {
            project: ProjectDirectory {
                cwd: std::path::PathBuf::from("/project"),
                location: Location::Native,
            },
            host: GitHost::GitHub,
            slug: "github.com/coil398/hisyocode".into(),
            branch: Some("main".into()),
        };
        root.new_thread.open = true;
        root.ask_github_rerun(repo, 42, "ci");
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let cancel = cx.debug_bounds("confirm-no").unwrap().center();
    cx.simulate_click(cancel, gpui::Modifiers::default());
    assert!(view.read_with(cx, |root, _| root.pending_confirm.is_none()));
}

#[test]
fn markdown_hides_issue_template_instructions_and_keeps_fenced_code() {
    let text = "<!-- template\ncomment -->\n# Body\n```html\n<!-- code example -->\n```";
    assert_eq!(visible_markdown(text), "Body\n<!-- code example -->");
}

#[test]
fn github_markdown_converts_html_blocks_and_inline_html() {
    let source = "Bumps [astral-sh/setup-uv](https://github.com/astral-sh/setup-uv) from 10.3.0 to 10.4.0.\n\n<details>\n<summary>Release notes</summary>\n<p><em>Sourced from <a href=\"https://github.com/astral-sh/setup-uv/releases\">astral-sh/setup-uv's releases</a>.</em></p>\n<blockquote>\n<h2>v10.4.0 New input <code>require-checksums</code></h2>\n<h2>Bug fixes</h2>\n<ul>\n<li>fix: resolve partial PEP 440 specifiers <a href=\"https://redirect.github.com/astral-sh/setup-uv/issues/1128\">#1128</a></li>\n</ul>\n</blockquote>\n</details>\n\n- ordinary Markdown list";
    let markdown = html_to_markdown(source);
    let document = crate::transcript::markdown::parse(&markdown);

    for tag in ["<details>", "<p>", "<h2>", "<li>", "<a href", "<code>"] {
        assert!(!document.plain.contains(tag), "unexpected {tag} in plain text");
    }
    for text in ["v10.4.0", "Bug fixes", "require-checksums", "#1128"] {
        assert!(document.plain.contains(text), "missing {text} in plain text");
    }
    fn contains_heading(blocks: &[crate::transcript::markdown::Block], title: &str) -> bool {
        blocks.iter().any(|block| match block {
            crate::transcript::markdown::Block::Text { heading, lines } => {
                *heading > 0 && lines.iter().any(|line| line.text.contains(title))
            }
            crate::transcript::markdown::Block::Quote(blocks) => contains_heading(blocks, title),
            crate::transcript::markdown::Block::List(items) => items
                .iter()
                .any(|item| contains_heading(&item.blocks, title)),
            _ => false,
        })
    }
    fn contains_list(blocks: &[crate::transcript::markdown::Block]) -> bool {
        blocks.iter().any(|block| match block {
            crate::transcript::markdown::Block::List(_) => true,
            crate::transcript::markdown::Block::Quote(blocks) => contains_list(blocks),
            _ => false,
        })
    }
    assert!(contains_heading(&document.blocks, "Bug fixes"));
    assert!(contains_list(&document.blocks));

    for break_tag in ["<br>", "<br/>", "<br />", "<BR>"] {
        let inline = crate::transcript::markdown::parse(&html_to_markdown(&format!(
            "a{break_tag}b"
        )));
        assert!(
            inline.plain.contains("a\nb"),
            "expected hard break for {break_tag}: {:?}",
            inline.plain
        );
    }
    let inline = crate::transcript::markdown::parse(&html_to_markdown(
        "<img src=\"https://example.com/x.png\" alt=\"shot\">",
    ));
    assert!(contains_image(&inline.blocks));

    fn contains_image(blocks: &[crate::transcript::markdown::Block]) -> bool {
        blocks.iter().any(|block| match block {
            crate::transcript::markdown::Block::Images(images) => !images.is_empty(),
            crate::transcript::markdown::Block::Quote(blocks) => contains_image(blocks),
            crate::transcript::markdown::Block::List(items) => items
                .iter()
                .any(|item| contains_image(&item.blocks)),
            _ => false,
        })
    }

    let code = "`<div>`\n\n```html\n<div>literal</div>\n```";
    assert_eq!(html_to_markdown(code), code);
}

#[test]
fn line_highlights_are_ordered_disjoint_and_on_character_boundaries() {
    let doc = crate::transcript::markdown::parse("**[`foo`](https://example.com)**");
    let crate::transcript::markdown::Block::Text { lines, .. } = &doc.blocks[0] else {
        panic!("expected text block");
    };
    let line = &lines[0];
    let highlights = line_highlights(line, Theme::DARK);
    assert!(!highlights.is_empty());
    for (index, (range, _)) in highlights.iter().enumerate() {
        assert!(line.text.is_char_boundary(range.start));
        assert!(line.text.is_char_boundary(range.end));
        if index > 0 {
            assert!(highlights[index - 1].0.end <= range.start);
        }
    }
}

#[test]
fn relative_times_have_a_readable_label_and_full_tooltip() {
    let now = github::timestamp_ms("2026-11-30T08:30:00Z").unwrap();
    let (label, tip) = relative_time_label("2026-11-30T07:30:57Z", now).unwrap();
    assert_eq!(label, "59 分前");
    assert_eq!(tip, "2026-11-30 07:30:57 UTC");
    assert_eq!(
        relative_time_label("2026-11-30T07:29:57Z", now).unwrap().0,
        "1 時間前"
    );
    assert!(relative_time_label(" ", now).is_none());
    assert_eq!(
        relative_time_label("unparseable", now).unwrap(),
        ("unparseable".into(), "unparseable".into())
    );
}

#[test]
fn github_panel_uses_theme_tokens_and_has_no_decorative_border_or_text_glyphs() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let sources: Vec<_> = crate::test_sources::production(&src).into_iter()
        .filter(|source| source.path.strip_prefix(&src).unwrap().to_string_lossy().contains("github_panel"))
        .collect();
    assert!(!sources.is_empty());
    for banned in [
        [".", "border_l", "("].concat(),
        [".", "border_l_1", "("].concat(),
        [".", "border_l_2", "("].concat(),
        [".", "border_l_4", "("].concat(),
        ["linear_", "gradient"].concat(),
        [".", "shadow", "_"].concat(),
        ["rgb(", "0x"].concat(),
        "\u{2713}".to_owned(),
        "\u{2717}".to_owned(),
        "\u{2022}".to_owned(),
    ] {
        for source in &sources {
            assert!(!source.text.contains(&banned), "unexpected {banned} in {}", source.path.display());
        }
    }
}

#[test]
fn refresh_runs_immediately_on_open_then_on_sixty_second_boundary() {
    let start = Instant::now();
    let mut clock = start;
    let mut refresh = Refresh::default();
    assert!(refresh.begin(clock, REFRESH_INTERVAL, false));
    assert!(!refresh.begin(clock, REFRESH_INTERVAL, true));
    refresh.busy = false;
    clock += Duration::from_secs(59);
    assert!(!refresh.begin(clock, REFRESH_INTERVAL, false));
    clock += Duration::from_secs(1);
    assert!(refresh.begin(clock, REFRESH_INTERVAL, false));
    refresh.busy = false;
    clock += Duration::from_secs(1);
    assert!(refresh.begin(clock, REFRESH_INTERVAL, true));
}

#[test]
fn cache_evicts_oldest_completed_queries_and_preserves_running_requests() {
    let now = Instant::now();
    let mut panel = GithubPanel::default();
    let key = RepoKey {
        slug: "github.com/test/project".into(),
        distro: None,
    };
    for i in 0..=CACHE_ENTRIES {
        panel.cache.entry(key.clone()).or_default().insert(
            Query::Issue(i as u64),
            Cached {
                refresh: Refresh {
                    busy: i == 0,
                    ..Refresh::default()
                },
                used: Some(now + Duration::from_secs(i as u64)),
                ..Cached::default()
            },
        );
    }
    assert_eq!(panel.trim_cache(CACHE_ENTRIES), 1);
    let queries = &panel.cache[&key];
    assert_eq!(queries.len(), CACHE_ENTRIES);
    assert!(queries.contains_key(&Query::Issue(0)));
    assert!(!queries.contains_key(&Query::Issue(1)));
    assert!(queries.contains_key(&Query::Issue(CACHE_ENTRIES as u64)));
}

#[gpui::test]
fn github_list_and_detail_views_render_cleanly_at_narrow_and_wide_widths(
    cx: &mut gpui::TestAppContext,
) {
    use hisyocode_core::sys::now_ms;
    use hisyocode_core::session::TurnStatus;

    fn sample_pr() -> Pull {
        Pull {
            number: 18,
            head_ref_oid: "0123456789abcdef".into(),
            title: "右クリック対応".into(),
            head_ref_name: "main".into(),
            author: Some(github::User {
                login: "bob".into(),
            }),
            review_decision: Some("CHANGES_REQUESTED".into()),
            checks: vec![
                hisyocode_core::git::pr_open::Check {
                    name: "success".into(),
                    state: CheckState::Passed,
                    url: None,
                    run_id: None,
                },
                hisyocode_core::git::pr_open::Check {
                    name: "failure".into(),
                    state: CheckState::Failed,
                    url: None,
                    run_id: None,
                },
            ],
            url: "https://github.com/coil398/hisyocode/pull/18".into(),
            is_cross_repository: false,
            is_draft: true,
            updated_at: "2026-11-29T10:00:00Z".into(),
            additions: 12,
            deletions: 4,
            changed_files: 2,
            base_ref_name: "main".into(),
            state: "OPEN".into(),
            auto_merge: None, merge_state_status: String::new(), mergeable: String::new(), merged_at: None,
        }
    }

    fn sample_comment(body: &str, path: Option<&str>) -> Comment {
        Comment {
            author: Some(github::User {
                login: "reviewer".into(),
            }),
            body: body.into(),
            created_at: Some("2026-11-29T10:00:00Z".into()),
            path: path.map(str::to_owned),
            line: path.map(|_| 18),
            ..Default::default()
        }
    }

    let dir = std::env::temp_dir().join("hisyocode-gh-link-test");
    let draw =
        |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session =
            crate::root::tests::session("gh-1", "GitHub 連携", TurnStatus::Completed);
        session.cwd = Some(dir.clone());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        let project = root.github_project().unwrap();
        let repo = Repository {
            project: project.clone(),
            host: GitHost::GitHub,
            slug: "github.com/coil398/hisyocode".into(),
            branch: Some("main".into()),
        };
        root.github.source = Some(project.clone());
        root.github.fallback = root.terminal_project().ok().filter(|w| w != &project);
        // Keep the injected repository and rows available throughout the UI interactions.
        root.github.discovery.busy = true;
        root.github.repository.data = Some(repo.clone());
        root.github.tab = Some(PanelTab::Issue);
        root.github.shown = Some(Query::Issues(IssueFilter::Open, String::new()));
        let key = RepoKey::from(&repo);
        let cache = root.github.cache.entry(key).or_default();
        cache.insert(
            Query::Issues(IssueFilter::Open, String::new()),
            Cached {
                refresh: Refresh {
                    busy: true,
                    ..Refresh::default()
                },
                data: Some(Data::Issues(vec![github::Issue {
                    number: 42,
                    title: "リンクをドラッグする".into(),
                    labels: vec![github::Label { name: "bug".into() }],
                    author: Some(github::User {
                        login: "alice".into(),
                    }),
                    updated_at: "2026-11-29T10:00:00Z".into(),
                    url: "https://github.com/coil398/hisyocode/issues/42".into(),
                    state: "OPEN".into(),
                }])),
                error: None,
                used: None,
            },
        );
        cache.insert(
            Query::Pulls(PullFilter::Open),
            Cached {
                refresh: Refresh {
                    busy: true,
                    ..Refresh::default()
                },
                data: Some(Data::Pulls(vec![sample_pr()])),
                error: None,
                used: None,
            },
        );
        cache.insert(
            Query::BranchPull("main".into()),
            Cached {
                refresh: Refresh {
                    busy: true,
                    ..Refresh::default()
                },
                data: Some(Data::Pulls(vec![sample_pr()])),
                error: None,
                used: None,
            },
        );
        root.sidebar.now_ms = now_ms();
        root.show_panel_tab(PanelTab::Issue);
        root
    });
    for width in [360., 1400.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
        draw(cx);
        assert!(cx.debug_bounds("github-issue-42").is_some());
    }

    let right_click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let pos = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_event(MouseDownEvent {
            position: pos,
            button: MouseButton::Right,
            click_count: 1,
            ..Default::default()
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position: pos,
            button: MouseButton::Right,
            click_count: 1,
            ..Default::default()
        });
        draw(cx);
    };

    right_click(cx, "github-issue-42");
    for selector in [
        "text-context-menu",
        "link-menu-open",
        "link-menu-copy",
        "link-menu-copy-ref",
        "link-menu-insert",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }

    let copy_ref = cx.debug_bounds("link-menu-copy-ref").unwrap().center();
    cx.simulate_click(copy_ref, gpui::Modifiers::default());
    draw(cx);
    cx.update(|_, cx| {
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("#42")
        );
    });

    right_click(cx, "github-issue-42");
    let copy_url = cx.debug_bounds("link-menu-copy").unwrap().center();
    cx.simulate_click(copy_url, gpui::Modifiers::default());
    draw(cx);
    cx.update(|_, cx| {
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("https://github.com/coil398/hisyocode/issues/42")
        );
    });

    right_click(cx, "github-issue-42");
    cx.simulate_keystrokes("escape");
    draw(cx);
    view.read_with(cx, |root, _| assert!(root.context_menu.is_none()));

    right_click(cx, "github-issue-42");
    let insert_btn = cx.debug_bounds("link-menu-insert").unwrap().center();
    cx.simulate_click(insert_btn, gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.composer.draft,
            "https://github.com/coil398/hisyocode/issues/42"
        );
        assert_eq!(root.focus, Focus::Composer);
    });

    let drag_to_composer = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let start = cx.debug_bounds(selector).expect(selector).center();
        let mid = gpui::point(start.x + gpui::px(6.), start.y);
        let end = cx.debug_bounds("composer").unwrap().center();
        cx.simulate_event(MouseDownEvent {
            position: start,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        });
        cx.simulate_event(gpui::MouseMoveEvent {
            position: mid,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        draw(cx);
        cx.simulate_event(gpui::MouseMoveEvent {
            position: end,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        draw(cx);
        cx.simulate_event(gpui::MouseUpEvent {
            position: end,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        });
        draw(cx);
    };

    view.update(cx, |root, cx| {
        if let Some(repo) = root.github.repository.data.as_mut() {
            repo.branch = Some("no-matching-pull".into());
        }
        root.show_panel_tab(PanelTab::Pull);
        root.github.tab = Some(PanelTab::Pull);
        root.github.shown = Some(Query::Pulls(PullFilter::Open));
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("github-pr-18").is_some());
    cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(760.)));
    draw(cx);
    assert!(cx.debug_bounds("github-pr-18").is_some());
    cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(760.)));
    draw(cx);
    assert!(cx.debug_bounds("github-pr-18").is_some());
    view.update(cx, |root, cx| {
        if let Some(repo) = root.github.repository.data.as_mut() {
            repo.branch = Some("main".into());
        }
        cx.notify();
    });
    draw(cx);
    drag_to_composer(cx, "github-pr-18");
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.composer.draft,
            "https://github.com/coil398/hisyocode/issues/42 https://github.com/coil398/hisyocode/pull/18"
        );
        assert_eq!(root.focus, Focus::Composer);
    });

    view.update(cx, |root, cx| {
        let key = RepoKey::from(root.github.repo().unwrap());
        let run = || Run {
            database_id: 7,
            workflow_name: "CI".into(),
            status: "completed".into(),
            conclusion: "success".into(),
            head_branch: "main".into(),
            event: "push".into(),
            created_at: "2026-11-29T10:00:00Z".into(),
            started_at: "2026-11-29T10:00:00Z".into(),
            updated_at: "2026-11-29T10:01:00Z".into(),
            url: "https://github.com/coil398/hisyocode/actions/runs/7".into(),
        };
        root.github.cache.entry(key.clone()).or_default().insert(
            Query::Runs(None),
            Cached {
                refresh: Refresh {
                    busy: true,
                    ..Refresh::default()
                },
                data: Some(Data::Runs(vec![run()])),
                ..Cached::default()
            },
        );
        root.github.cache.entry(key).or_default().insert(
            Query::Run(7),
            Cached {
                refresh: Refresh {
                    busy: true,
                    ..Refresh::default()
                },
                data: Some(Data::Run(
                    github::RunDetail {
                        run: run(),
                        jobs: Vec::new(),
                    },
                    None,
                )),
                ..Cached::default()
            },
        );
        root.show_panel_tab(PanelTab::Actions);
        root.github.tab = Some(PanelTab::Actions);
        root.github.shown = Some(Query::Runs(None));
        cx.notify();
    });
    for width in [360., 1400.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
        draw(cx);
        assert!(cx.debug_bounds("github-run-7").is_some());
    }
    view.update(cx, |root, cx| {
        root.github.detail = Some(Query::Run(7));
        cx.notify();
    });
    for width in [360., 1400.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
        draw(cx);
        assert!(cx.debug_bounds("github-run-detail-7").is_some());
    }

    view.update(cx, |root, cx| {
        let key = RepoKey::from(root.github.repo().unwrap());
        root.github.cache.entry(key).or_default().insert(
            Query::Issue(42),
            Cached {
                refresh: Refresh { busy: true, ..Refresh::default() },
                data: Some(Data::Issue(github::IssueDetail {
                    number: 42,
                    title: "Markdown 詳細".into(),
                    url: "https://github.com/coil398/hisyocode/issues/42".into(),
                    body: "## 見出し\n\n```rust\nlet value = \"とても長い文字列をひとつの行に書いたコードブロックの例です。折り返さずに横へ動かして読みます。\";\n```\n\n> 引用\n\n| 数 | 説明長めの列 | 列3 | 列4 | 列5 | 列6 | 列7 | 列8 | 列9 | 列10 |\n| ---: | :--- | --- | --- | --- | --- | --- | --- | --- | --- |\n| 12 | **[`foo`](https://example.com)** | alpha | bravo | charlie | delta | echo | foxtrot | golf | hotel |".into(),
                    comments: vec![sample_comment("コメント本文", None)],
                    state: "OPEN".into(),
                    author: None,
                    updated_at: "2026-11-29T10:00:00Z".into(),
                    labels: vec![github::Label { name: "bug".into() }, github::Label { name: "ui".into() }],
                    assignees: Vec::new(),
                })),
                error: None,
                used: None,
            },
        );
        root.show_panel_tab(PanelTab::Issue);
        root.github.tab = Some(PanelTab::Issue);
        root.github.detail = Some(Query::Issue(42));
        cx.notify();
    });
    for width in [360., 1400.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
        draw(cx);
        assert!(cx.debug_bounds("github-issue-detail-42").is_some());
        if width == 360. {
            let scroll = cx.debug_bounds("github-markdown-table-scroll").unwrap();
            let grid = cx.debug_bounds("github-markdown-table-grid").unwrap();
            assert!(grid.size.width > scroll.size.width);
        }
    }
    cx.simulate_resize(gpui::size(gpui::px(1000.), gpui::px(760.)));
    for id in ["github-issue-body-1-scroll", "github-issue-body-3-scroll"] {
        crate::ui::scroll_tests::assert_scrolls_sideways(cx, id, 0);
    }
    let first_row_second_cell = cx
        .debug_bounds("github-issue-body-3-cell-0-1")
        .expect("table header second cell");
    let second_row_second_cell = cx
        .debug_bounds("github-issue-body-3-cell-1-1")
        .expect("table body second cell");
    assert_eq!(first_row_second_cell.left(), second_row_second_cell.left());

    view.update(cx, |root, cx| {
        let key = RepoKey::from(root.github.repo().unwrap());
        root.github.cache.entry(key).or_default().insert(
            Query::Pull(18),
            Cached {
                refresh: Refresh {
                    busy: true,
                    ..Refresh::default()
                },
                data: Some(Data::Pull(github::PullDetail {
                    pull: sample_pr(),
                    body: "## PR 本文\n\n**[`foo`](https://example.com)**".into(),
                    comments: vec![Comment {
                        reaction_groups: vec![github::ReactionGroup {
                            content: "THUMBS_UP".into(),
                            users: github::ReactionUsers { total_count: 2 },
                        }],
                        ..sample_comment("コメント", None)
                    }],
                    reviews: vec![sample_comment("レビュー", None)],
                    created_at: "2026-01-01T00:00:00Z".into(),
                    labels: Vec::new(),
                    review_requests: Vec::new(),
                    latest_reviews: Vec::new(),
                    commits: vec![github::Commit {
                        oid: "abcdef0123456789".into(),
                        message_headline: "Add activity timeline".into(),
                        committed_date: "2026-01-02T00:00:00Z".into(),
                        authors: vec![github::User { login: "bob".into() }],
                    }],
                    inline: Some(Ok(vec![sample_comment(
                        "差分コメント",
                        Some("src/main.rs"),
                    )])),
                })),
                error: None,
                used: None,
            },
        );
        root.show_panel_tab(PanelTab::Pull);
        root.github.tab = Some(PanelTab::Pull);
        root.github.detail = Some(Query::Pull(18));
        cx.notify();
    });
    for width in [360., 1400.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
        draw(cx);
        assert!(cx.debug_bounds("github-pr-detail-18").is_some());
        if width == 1400. {
            assert!(cx.debug_bounds("github-pr-tab-files").is_some());
            assert!(cx.debug_bounds("github-activity-created").is_some());
            assert!(cx.debug_bounds("github-pr-approve").is_some());
            assert!(cx.debug_bounds("github-pr-merge").is_some());
            assert!(cx.debug_bounds("github-react-アクティビティ-0-THUMBS_UP").is_some());
        }
    }

    view.update(cx, |root, cx| {
        let key = RepoKey::from(root.github.repo().unwrap());
        let diff = format!("diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,2 @@\n-old {}\n+new\n same\n", "x".repeat(300));
        root.github.cache.entry(key).or_default().insert(Query::PullDiff(18), Cached {
            refresh: Refresh { busy: true, ..Refresh::default() },
            data: Some(Data::PullDiff(hisyocode_core::git::pr_diff::parse(&diff))),
            error: None,
            used: None,
        });
        root.show_pull_diff(18, Some("src/a.rs".into()), cx);
        cx.notify();
    });
    crate::ui::scroll_tests::assert_scrolls_sideways(cx, "github-diff-lines-0", 0);
    view.update(cx, |root, cx| {
        root.github.detail = Some(Query::Pull(18));
        cx.notify();
    });
    draw(cx);

    if let Some(pill) = cx.debug_bounds("thread-info-pill") {
        cx.simulate_click(pill.center(), gpui::Modifiers::default());
        draw(cx);
        std::thread::sleep(std::time::Duration::from_millis(240));
        draw(cx);
    }
    drag_to_composer(cx, "github-thread-pr");
    view.read_with(cx, |root, _| {
        assert!(root.fill.prefs.thread_info.expanded);
        assert_eq!(
            root.composer.draft,
            "https://github.com/coil398/hisyocode/issues/42 https://github.com/coil398/hisyocode/pull/18 https://github.com/coil398/hisyocode/pull/18"
        );
        assert_eq!(root.focus, Focus::Composer);
    });
}
