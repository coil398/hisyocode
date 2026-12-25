use super::*;
use gpui::InputHandler;
use hisyocode_core::session::TurnStatus;

fn git_fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
    fixture_git(&cwd, &["init", "-qb", "main"]);
    fixture_git(&cwd, &["config", "core.autocrlf", "false"]);
    fixture_git(&cwd, &["config", "user.name", "Test"]);
    fixture_git(&cwd, &["config", "user.email", "test@example.invalid"]);
    (dir, cwd)
}

fn fixture_git(cwd: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn fixture_session(cwd: &Path, id: &str) -> Session {
    let mut session = super::super::tests::session(id, "差分", TurnStatus::Completed);
    session.cwd = Some(cwd.to_owned());
    session
}

#[gpui::test]
fn project_launch_preserves_membership_after_preparing_the_worktree(cx: &mut gpui::TestAppContext) {
    use crate::live::LivePanel;
    use hisyocode_core::{agent::{FakeScript, location::Location}, agent_projects, event_replay};

    let (_repo, cwd) = git_fixture();
    fixture_git(&cwd, &["commit", "--allow-empty", "-qm", "initial"]);
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(home.path(), "Release".into(), String::new(), "Review".into(), vec![
        agent_projects::ProjectFolder { location: Location::Native, remote: None, path: cwd.to_string_lossy().into_owned() },
    ]).unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.path().to_owned());
        root.term_base = Some(home.path().to_owned());
        let mut script = FakeScript::new("project-worktree-native");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        event_replay::persist_supervised(home.path().to_owned(), &root.live.supervisor_handle().unwrap());
        root.apply_agent_projects(super::super::projects::Projects::load(home.path()));
        root.open_project_thread(project.id.clone()).unwrap();
        root.project_git.fresh_primary = Some((root.primary_project().unwrap(), true));
        root.new_thread.worktree = Some(true);
        root
    });
    view.update(cx, |root, _| {
        assert!(root.fresh_worktree());
        root.type_text("Launch in worktree");
        root.dispatch("composer.send").unwrap();
        let threads = root.live.supervisor_handle().unwrap().list();
        assert_eq!(threads.len(), 1);
        let actual = PathBuf::from(&root.live.cwd);
        assert_ne!(actual, cwd);
        assert_eq!(fixture_git(&actual, &["rev-parse", "HEAD"]), fixture_git(&cwd, &["rev-parse", "HEAD"]));
        assert_eq!(agent_projects::project_of(home.path(), &ThreadKey::of_agent(&threads[0])).unwrap(), Some(project.id));
    });
}

#[gpui::test]
fn project_git_tracking_uses_closed_interval_and_honors_dirty(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "poll-interval")]);
        root.list.select(0);
        root.sync_diff_project_target();
        let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
        let branches = project_git::branches(&project).unwrap().unwrap();
        root.project_git.flow.mark_baselined(&branches.root);
        root.project_git.flow.set_agent_prev(&branches.root, true);
        root.project_git.branches = Some(branches);
        root
    });
    for (open, picker, dirty, elapsed, expected) in [
        (false, false, false, 4, false),
        (false, false, false, 10, true),
        (false, false, true, 0, true),
        (false, true, false, 2, false),
        (false, true, false, 3, true),
        (true, false, false, 2, false),
        (true, false, false, 3, true),
    ] {
        view.update(cx, |root, cx| {
            if open {
                root.show_panel_tab(PanelTab::Diff);
                root.project_git.files.data = Some(Vec::new());
            }
            let state = &mut root.project_git;
            let branch = &state.branches.as_ref().unwrap().root;
            state.flow.set_agent_prev(branch, true);
            state.picker = picker;
            state.dirty = dirty;
            state.last_read = Some(Instant::now() - Duration::from_secs(elapsed));
            root.sync_project_git(cx);
            assert_eq!(root.project_git.reading, expected, "open={open} picker={picker} dirty={dirty} elapsed={elapsed}");
        });
        cx.run_until_parked();
    }
}

fn click_diff(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn project_git_ask_side_buttons_pass_panel_and_file_diffs(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
    let (_dir, cwd) = git_fixture();
    std::fs::write(cwd.join("a.txt"), "base\n").unwrap();
    fixture_git(&cwd, &["add", "--", "a.txt"]);
    fixture_git(&cwd, &["commit", "-qm", "initial"]);
    std::fs::write(cwd.join("a.txt"), "one change\n").unwrap();
    std::fs::write(cwd.join("b.txt"), "another change\n").unwrap();
    let session = fixture_session(&cwd, "diff-owner");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session]);
        root.live = super::super::LivePanel::fake(FakeScript::new("side-diff"));
        root.list.select(0);
        root.show_panel_tab(PanelTab::Diff);
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1000.)));
    view.update(cx, |root, cx| root.sync_project_git(cx));
    cx.run_until_parked();

    for (selector, question, all) in [
        ("diff-ask-side", "全体への質問", Some(true)),
        ("diff-file-ask-side-0", "ファイルへの質問", Some(false)),
        ("diff-file-ask-side-0", "添付を外した質問", None),
    ] {
        click_diff(cx, selector);
        if all.is_none() {
            click_diff(cx, "side-pending-diff-clear");
        }
        view.update(cx, |root, _| {
            assert!(root.side_session_shown());
            assert_eq!(root.focus, Focus::Side);
            assert!(root.side.draft.is_empty());
            root.side.draft = question.into();
            root.send_side_session().unwrap();
            let thread = root.side.thread.as_ref().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            let prompt = loop {
                let events = root.live.events_since(thread, 0).unwrap().events;
                if let Some(text) = events.into_iter().find_map(|entry| match entry.event {
                    AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text.contains(question) => Some(text),
                    _ => None,
                }) { break text; }
                assert!(Instant::now() < deadline, "side prompt did not arrive");
                std::thread::sleep(Duration::from_millis(20));
            };
            if let Some(all) = all {
                assert!(prompt.contains("<hisyocode-diff-context") && prompt.contains("+one change"), "{prompt}");
                assert_eq!(prompt.contains("+another change"), all, "{prompt}");
            } else {
                assert_eq!(prompt, question);
            }
            root.discard_side_session().unwrap();
        });
        cx.run_until_parked();
    }
}

const REVIEW_FINDINGS: &str = r#"[
        {"severity":"high","file":"new.txt","line":175,"side":"new","title":"高の指摘","body":"後ろのページ"},
        {"severity":"medium","file":"new.txt","line":2,"side":"new","title":"送る指摘","body":"ここだけ直す"},
        {"severity":"low","file":"new.txt","line":1,"side":"new","title":"任意の指摘","body":"送らない"}
    ]"#;

#[gpui::test]
fn project_git_diff_review_runs_jumps_inserts_sends_and_rejects_stale_results(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
    let (_dir, cwd) = git_fixture();
    let home = tempfile::tempdir().unwrap();
    let contents: String = (1..=180).map(|n| format!("行 {n}\n")).collect();
    std::fs::write(cwd.join("new.txt"), contents).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        root.live = super::super::LivePanel::fake(FakeScript::new("diff-review-existing"));
        root.live.cwd = cwd.display().to_string();
        let id = root.live.start().unwrap();
        let mut session = fixture_session(&cwd, &id.0);
        session.agent = AgentKind::Other("fake".into());
        root.list = super::super::SessionList::new(vec![session, fixture_session(&cwd, "another-thread")]);
        root.list.select(0);
        root.project_git.review_completion = Some(|_, agent, _, _, prompt, secs, limit, _| {
            assert_eq!((agent, secs, limit), (&AgentKind::Claude, 120, 32 * 1024));
            assert!(prompt.contains("作業中") && prompt.contains("new.txt") && prompt.contains("new:175 +行 175"));
            Ok(REVIEW_FINDINGS.into())
        });
        root.dispatch("diff.openReview").unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(1000.)));
    view.update(cx, |root, cx| root.sync_project_git(cx));
    cx.run_until_parked();
    view.update(cx, |root, _| {
        let state = &root.project_git;
        let files = state.files.data.as_ref().unwrap();
        assert!(!state.open(&files[0], files.len()));
        assert!(state.patch(&files[0]).is_none());
    });
    click_diff(cx, "diff-review-run");
    view.update(cx, |root, cx| root.sync_diff_review(cx));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert!(root.project_git.review.ran, "{:?}", root.last_error);
        assert_eq!(root.project_git.review.selected_ids, BTreeSet::from([0, 1]));
    });

    click_diff(cx, "diff-review-location-0");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        let state = &root.project_git;
        let display = &state.display[&(PathBuf::from("new.txt"), true)];
        assert!(display.open);
        assert_eq!(display.page, 1);
        assert_eq!(state.review.active_finding, Some(0));
    });
    let highlight = cx.debug_bounds("diff-review-highlight").unwrap();
    let viewport = view.read_with(cx, |root, _| root.project_git.list.0.viewport_bounds());
    assert!(highlight.top() < viewport.bottom() && highlight.bottom() > viewport.top(),
        "レビュー行 {highlight:?} が差分の表示範囲 {viewport:?} の外にあります");
    assert!(cx.debug_bounds("diff-inline-review-0").is_some());

    click_diff(cx, "diff-review-card-check-0");
    let (sent, received) = std::sync::mpsc::channel();
    let (supervisor, subscription, expected, owner, generation, thread) = view.update(cx, |root, _| {
        root.composer.set_draft("別の下書き");
        let (batch, expected) = root.review_fix_request().unwrap();
        assert_eq!(batch.ids, BTreeSet::from([1]));
        assert!(expected.contains("送る指摘") && !expected.contains("高の指摘") && !expected.contains("任意の指摘"));
        let supervisor = root.live.supervisor_handle().unwrap();
        let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                sent.send((event.thread_id.clone(), text.clone())).unwrap();
            }
        }));
        let thread = root.list.selected_session().unwrap().id.0.clone();
        (supervisor, subscription, expected, batch.owner, batch.generation, thread)
    });

    click_diff(cx, "diff-review-insert");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, format!("別の下書き\n\n{expected}")));
    view.update(cx, |root, _| {
        let key = root.selected_key().unwrap();
        root.turn_options.insert(key.clone(), hisyocode_core::agent::TurnOptions {
            model: Some("unsupported".into()), ..Default::default()
        });
        assert!(root.send_diff_review().is_err());
        assert_eq!(root.project_git.review.selected_ids, BTreeSet::from([1]));
        assert!(root.project_git.review.sent_ids.is_empty());
        assert!(received.try_recv().is_err());
        root.turn_options.remove(&key);
    });
    click_diff(cx, "diff-review-send");
    let (recipient, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!((recipient.0, text), (thread, expected.clone()));
    supervisor.unsubscribe(subscription);
    view.update(cx, |root, cx| {
        assert_eq!(root.composer.draft, format!("別の下書き\n\n{expected}"));
        assert!(root.project_git.review.selected_ids.is_empty());
        assert_eq!(root.project_git.review.sent_ids, BTreeSet::from([1]));
        let other = root.list.sessions.iter().find(|row| row.id.0 == "another-thread").unwrap();
        root.select_key(&ThreadKey::of(other));
        root.finish_diff_review(&owner, generation, Err("古いエラー".into()));
        assert_ne!(root.last_error.as_deref(), Some("古いエラー"));
        root.sync_diff_review(cx);
        root.finish_diff_review(&owner, generation, diff_review::parse_findings(REVIEW_FINDINGS));
        assert!(root.project_git.review.findings.is_empty());
        assert!(!root.project_git.review.ran);
    });
}

#[gpui::test]
fn project_git_diff_review_sends_to_the_selected_new_thread_provider(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, ProviderId};
    let (_dir, cwd) = git_fixture();
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        let mut script = FakeScript::new("diff-review-fresh");
        script.provider_id = Some("codex".into());
        root.live = super::super::LivePanel::fake(script);
        root.open_folder_path(&cwd).unwrap();
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.new_thread.worktree = Some(false);
        root.composer.set_draft("新規スレッドの下書き");
        root.open_diff_review(false, None).unwrap();
        let review = &mut root.project_git.review;
        let owner = review.owner.clone().unwrap();
        let generation = review.generation;
        review.scope = Some(DiffScope::Working);
        review.scope_label = "作業中".into();
        root.finish_diff_review(&owner, generation, diff_review::parse_findings(REVIEW_FINDINGS));
        root.project_git.review.selected_ids = BTreeSet::from([1]);
        root
    });
    let (sent, received) = std::sync::mpsc::channel();
    let (supervisor, subscription, expected, recipient) = view.update(cx, |root, _| {
        let (_, expected) = root.review_fix_request().unwrap();
        let supervisor = root.live.supervisor_handle().unwrap();
        let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                sent.send((event.thread_id.clone(), text.clone())).unwrap();
            }
        }));
        root.send_diff_review().unwrap();
        let selected = root.list.selected_session().unwrap();
        assert_eq!(selected.agent, AgentKind::Codex);
        let recipient = selected.id.0.clone();
        assert!(root.project_git.review.selected_ids.is_empty());
        assert_eq!(root.project_git.review.sent_ids, BTreeSet::from([1]));
        root.open_new_thread().unwrap();
        assert_eq!(root.composer.draft, "新規スレッドの下書き");
        (supervisor, subscription, expected, recipient)
    });
    let (thread, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!((thread.0, text), (recipient, expected));
    supervisor.unsubscribe(subscription);
}

#[gpui::test]
fn project_git_diff_review_slash_palette_deep_commit_and_preview(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    let original: String = (1..=35).map(|n| format!("元の行 {n}\n")).collect();
    std::fs::write(cwd.join("tracked.txt"), &original).unwrap();
    fixture_git(&cwd, &["add", "tracked.txt"]);
    fixture_git(&cwd, &["commit", "-qm", "initial"]);
    let committed = original.replace("元の行 2\n", "コミットした行\n");
    std::fs::write(cwd.join("tracked.txt"), &committed).unwrap();
    fixture_git(&cwd, &["commit", "-qam", "review snapshot"]);
    std::fs::write(cwd.join("tracked.txt"), "現在の作業ツリー\n").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = fixture_session(&cwd, "review-commands");
        row.agent = AgentKind::Claude;
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.focus_composer();
        root.project_git.review_completion = Some(|_, agent, _, _, prompt, secs, _, _| {
            assert_eq!((agent, secs), (&AgentKind::Codex, 180));
            assert!(prompt.contains("コミット") && prompt.contains("+コミットした行"));
            assert!(!prompt.contains("現在の作業ツリー"));
            Ok(r#"[{"severity":"low","file":"tracked.txt","line":30,"side":"new","title":"コミット時の行","body":"確認"}]"#.into())
        });
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    view.update(cx, |root, cx| {
        assert!(crate::palette::commands().iter().any(|(id, _)| *id == "diff.openReview"));
        assert!(crate::palette::commands().iter().any(|(id, _)| *id == "diff.runReview"));
        for command in ["/code-review", "/agent-review"] {
            root.project_git.review.open = false;
            root.composer.set_draft(command);
            root.handle_key("enter").unwrap();
            assert!(root.composer.draft.is_empty());
            assert!(root.project_git.review.open);
            assert!(!root.project_git.review.queued);
        }
        root.dispatch("diff.openReview").unwrap();
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        root.dispatch("diff.runReview").unwrap();
        assert!(root.project_git.review.queued);
        root.dispatch("diff.modeCommit").unwrap();
        root.composer.set_draft("/agent-review 念入り");
        root.handle_key("enter").unwrap();
        assert!(root.project_git.review.queued);
        assert_eq!(root.project_git.review.depth, ReviewDepth::Deep);
        root.sync_project_git(cx);
        root.sync_scoped_diff(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| root.sync_diff_review(cx));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.project_git.review.selected_ids, BTreeSet::from([0]));
        assert!(root.project_git.review.scope_label.contains("review snapshot"));
    });
    click_diff(cx, "diff-review-location-0");
    view.update(cx, |root, cx| root.sync_file_preview(cx));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.file_view().unwrap().text, committed);
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("file-preview-target").is_some());
}

#[gpui::test]
fn project_git_workspace_repo_switch_updates_diff_and_branches(cx: &mut gpui::TestAppContext) {
    let (_main_dir, main) = git_fixture();
    let (_extra_dir, extra) = git_fixture();
    for (cwd, file, branch) in [(&main, "main.txt", "main-branch"), (&extra, "extra.txt", "extra-branch")] {
        fixture_git(cwd, &["switch", "-qc", branch]);
        std::fs::write(cwd.join(file), "before\n").unwrap();
        fixture_git(cwd, &["add", file]);
        fixture_git(cwd, &["commit", "-qm", "initial"]);
        std::fs::write(cwd.join(file), "after\n").unwrap();
    }
    let session = fixture_session(&main, "workspace-diff");
    let key = ThreadKey::of(&session);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session]);
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "workspace".into(), folder: main.display().to_string(),
            additional_folders: vec![extra.display().to_string()], ..Default::default()
        });
        root.workspaces.threads.insert(key.clone(), 1);
        root.select_key(&key);
        root.show_panel_tab(PanelTab::Diff);
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.run_until_parked();
    let check = |root: &RootView, cwd: &Path, file: &str, branch: &str| {
        assert_eq!(root.primary_project().unwrap().cwd, main);
        assert_eq!(root.terminal_project().unwrap().cwd, cwd);
        assert!(root.project_git.project == root.project_target().ok());
        assert_eq!(root.project_git.branches.as_ref().unwrap().current.as_deref(), Some(branch));
        let files = root.project_git.files.data.as_ref().unwrap();
        assert_eq!(files.iter().map(|file| file.path.as_path()).collect::<Vec<_>>(), [Path::new(file)]);
        assert_eq!(root.project_git.commit.owner.as_ref().unwrap().project.cwd, cwd);
    };
    view.read_with(cx, |root, _| check(root, &main, "main.txt", "main-branch"));
    click_diff(cx, "diff-repo-switch");
    view.read_with(cx, |root, _| check(root, &extra, "extra.txt", "extra-branch"));
    view.update(cx, |root, cx| {
        root.dispatch("repos.switch").unwrap();
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| check(root, &main, "main.txt", "main-branch"));
}

#[gpui::test]
fn project_git_whitespace_hides_hunk_actions_then_stages_original_patch(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    let path = cwd.join("file.txt");
    std::fs::write(&path, "before\n  indent\nlast\n").unwrap();
    fixture_git(&cwd, &["add", "--", "file.txt"]);
    fixture_git(&cwd, &["commit", "-qm", "initial"]);
    let changed = "after\n    indent\nlast\n";
    std::fs::write(&path, changed).unwrap();
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "diff-whitespace")]);
        root.list.select(0);
        root.fill.prefs.diff_ignore_whitespace = true;
        root.select_diff_mode(DiffMode::Unstaged).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("diff-file-ステージ").is_some());
    assert!(cx.debug_bounds("diff-hunk-ステージ").is_none());
    click_diff(cx, "diff-ignore-whitespace");
    click_diff(cx, "diff-hunk-ステージ");
    assert_eq!(fixture_git(&cwd, &["show", ":file.txt"]), changed);
    assert!(fixture_git(&cwd, &["diff", "--", "file.txt"]).is_empty());
}

#[gpui::test]
fn project_git_discard_dialog_cancels_ignores_enter_and_applies_on_confirmation(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    let path = cwd.join("file.txt");
    std::fs::write(&path, "before\n").unwrap();
    fixture_git(&cwd, &["add", "--", "file.txt"]);
    fixture_git(&cwd, &["commit", "-qm", "initial"]);
    std::fs::write(&path, "after\n").unwrap();
    let first = fixture_session(&cwd, "diff-discard");
    let other = fixture_session(&cwd, "diff-discard-other");
    let first_key = ThreadKey::of(&first);
    let other_key = ThreadKey::of(&other);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![first, other]);
        root.select_key(&first_key);
        root.fill.prefs.diff_ignore_whitespace = false;
        root.select_diff_mode(DiffMode::Unstaged).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.run_until_parked();
    click_diff(cx, "diff-hunk-破棄");
    cx.simulate_keystrokes("enter");
    view.read_with(cx, |root, _| {
        let pending = root.pending_confirm.as_ref().unwrap();
        assert_eq!(pending.command, DISCARD_CONFIRM);
        assert!(pending.detail.contains("file.txt\n@@"));
        assert!(pending.detail.contains("元に戻せません"));
    });
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
    click_diff(cx, "confirm-no");
    view.read_with(cx, |root, _| assert!(root.pending_confirm.is_none()));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
    click_diff(cx, "diff-hunk-破棄");
    view.update(cx, |root, cx| {
        root.select_key(&other_key);
        assert!(root.pending_confirm.is_none());
        root.select_key(&first_key);
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
    click_diff(cx, "diff-file-破棄");
    click_diff(cx, "confirm-yes");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        if !view.read_with(cx, |root, _| root.project_git.commit.running || root.project_git.commit.queued.is_some()) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "discard action did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "before\n");
}

#[gpui::test]
fn project_git_commit_editor_runs_commit_and_ignores_stale_thread_results(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    std::fs::write(cwd.join("file.txt"), "staged\n").unwrap();
    fixture_git(&cwd, &["add", "--", "file.txt"]);
    std::fs::write(cwd.join("file.txt"), "working\n").unwrap();
    let first = fixture_session(&cwd, "diff-commit");
    let other = fixture_session(&cwd, "diff-commit-other");
    let first_key = ThreadKey::of(&first);
    let other_key = ThreadKey::of(&other);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![first, other]);
        root.select_key(&first_key);
        root.show_panel_tab(PanelTab::Diff);
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.run_until_parked();
    click_diff(cx, "diff-commit-toggle");
    cx.simulate_input("変更を保存");
    cx.simulate_keystrokes("enter enter");
    let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "- さぶんをかくにん", None, window, cx);
        assert!(input.marked_text_range(window, cx).is_some());
        input.replace_text_in_range(None, "- 差分を確認", window, cx);
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("\n- 別の行\n- 本文の続き".into()));
    });
    #[cfg(target_os = "macos")]
    cx.simulate_keystrokes("cmd-v");
    #[cfg(not(target_os = "macos"))]
    cx.simulate_keystrokes("ctrl-v");
    let message = "変更を保存\n\n- 差分を確認\n- 別の行\n- 本文の続き";
    view.read_with(cx, |root, _| assert_eq!(root.commit_message(), message));
    click_diff(cx, "diff-commit-submit");
    assert_eq!(fixture_git(&cwd, &["log", "-1", "--format=%B"]).trim_end(), message);
    assert_eq!(fixture_git(&cwd, &["show", "HEAD:file.txt"]), "staged\n");
    assert_eq!(std::fs::read_to_string(cwd.join("file.txt")).unwrap(), "working\n");
    view.update(cx, |root, _| {
        assert!(root.commit_message().is_empty());
        assert_eq!(root.project_git.staged_count, Some(0));
        let owner = root.project_git.commit.owner.clone().unwrap();
        let generation = root.project_git.commit.generation;
        root.project_git.repo_actions.insert(owner.project.key());
        root.select_key(&other_key);
        root.dispatch("diff.openCommit").unwrap();
        assert!(!root.diff_action_available());
        root.set_commit_message("別のスレッドの文案".into());
        root.finish_diff_action(&owner, generation, "別のスレッドの文案", true, false, Ok("前の文案".into()));
        assert_eq!(root.commit_message(), "別のスレッドの文案");
        root.project_git.repo_actions.insert(owner.project.key());
        root.finish_diff_action(&owner, generation, "別のスレッドの文案", false, true,
            Err(format!("{}: rejected", hisyocode_core::git::project_git::COMMITTED_PUSH_FAILED)));
        assert!(root.last_error.as_deref().is_some_and(|error| error.starts_with(hisyocode_core::git::project_git::COMMITTED_PUSH_FAILED)));
        assert!(root.diff_action_available());
        root.finish_diff_action(&owner, generation, "別のスレッドの文案", false, true, Ok("コミットしました".into()));
        assert_eq!(root.commit_message(), "別のスレッドの文案");
    });
}

#[gpui::test]
fn project_git_scoped_modes_load_and_reject_stale_results(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-qb", "main"]);
    let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
    assert!(git_flow::log(&project, 50).unwrap().is_empty());
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(cwd.join("tracked.txt"), "base\n").unwrap();
    git(&["add", "--", "tracked.txt"]);
    git(&["commit", "-qm", "initial"]);
    git(&["switch", "-qc", "topic"]);
    std::fs::write(cwd.join("committed.txt"), "committed change\n").unwrap();
    git(&["add", "--", "committed.txt"]);
    git(&["commit", "-qm", "topic change"]);

    let mut session = super::super::tests::session("scoped", "差分", TurnStatus::Completed);
    session.cwd = Some(cwd.clone());
    checkpoint::save(&cwd, &session.id, 0).unwrap();
    let mut no_checkpoint = session.turns[0].clone();
    no_checkpoint.index = 1;
    no_checkpoint.items.push(TurnItem::FileChange {
        path: "recorded.txt".into(), additions: Some(2), deletions: Some(1),
    });
    session.turns.push(no_checkpoint);
    std::fs::write(cwd.join("staged.txt"), "index change\n").unwrap();
    git(&["add", "--", "staged.txt"]);
    std::fs::write(cwd.join("tracked.txt"), "disk change\n").unwrap();
    std::fs::write(cwd.join("untracked.txt"), "untracked change\n").unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    });
    for (command, mode, expected) in [
        ("diff.modeWorking", DiffMode::Working, vec!["staged.txt", "tracked.txt", "untracked.txt"]),
        ("diff.modeStaged", DiffMode::Staged, vec!["staged.txt"]),
        ("diff.modeUnstaged", DiffMode::Unstaged, vec!["tracked.txt", "untracked.txt"]),
        ("diff.modeTurn", DiffMode::Turn, vec![]),
        ("diff.modeBranch", DiffMode::Branch, vec!["committed.txt"]),
        ("diff.modeCommit", DiffMode::Commit, vec!["committed.txt"]),
    ] {
        view.update(cx, |root, cx| {
            root.dispatch(command).unwrap();
            root.sync_project_git(cx);
            root.sync_scoped_diff(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.project_git.mode, mode);
            let files = root.project_git.visible_files().data.as_ref().unwrap();
            assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), expected);
            if mode == DiffMode::Turn {
                assert!(root.project_git.scoped_summary.as_ref().unwrap().contains("recorded.txt +2 -1"));
            }
            if mode == DiffMode::Branch {
                assert_eq!(root.project_git.scoped_summary.as_deref(), Some("遅れ 0 / 先行 1"));
            }
        });
        if mode == DiffMode::Turn {
            view.update(cx, |root, cx| {
                root.select_diff_choice(1);
                root.sync_scoped_diff(cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |root, _| {
                let files = root.project_git.scoped_files.data.as_ref().unwrap();
                assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(),
                    ["staged.txt", "tracked.txt", "untracked.txt"]);
            });
        }
    }

    view.update(cx, |root, cx| {
        let project = root.project_git.project.clone().unwrap();
        root.dispatch("diff.modeStaged").unwrap();
        let stale_generation = root.project_git.scoped_diff_generation;
        root.sync_scoped_diff(cx);
        root.dispatch("diff.modeUnstaged").unwrap();
        root.sync_scoped_diff(cx);
        assert!(!root.project_git.accept_scoped_diff(&project, DiffMode::Unstaged, stale_generation,
            ScopedDiffResult { choices: Vec::new(), selected: None, summary: None, files: Ok(Vec::new()) }));
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.project_git.scoped_files.data.as_ref().unwrap().len(), 2);
    });
}

#[gpui::test]
fn a_failed_read_keeps_the_diff_and_the_way_it_is_shown(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(cwd.join(name), "before\n".repeat(60)).unwrap();
    }
    fixture_git(&cwd, &["add", "--", "a.txt", "b.txt", "c.txt"]);
    fixture_git(&cwd, &["commit", "-qm", "initial"]);
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(cwd.join(name), "after\n".repeat(60)).unwrap();
    }
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "failed-read")]);
        root.list.select(0);
        root.select_diff_mode(DiffMode::Unstaged).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    let read = |cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, cx| {
            root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
            root.sync_project_git(cx);
            root.sync_scoped_diff(cx);
        });
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };
    read(cx);
    read(cx);
    view.update(cx, |root, _| {
        root.toggle_diff_search();
        root.set_diff_search_query("after".into());
        root.project_git.list.0.scroll_to(gpui::ListOffset { item_ix: 1, offset_in_item: px(5.) });
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let check = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        let state = &root.project_git;
        assert_eq!(state.mode, DiffMode::Unstaged);
        assert_eq!(state.search.query, "after");
        assert_eq!(state.search.hits.len(), 180);
        assert_eq!(state.branches.as_ref().map(|branches| branches.changed), Some(3));
        assert_eq!(root.working_diff_count(), Some(3));
        assert!(state.flow.state.is_some());
        assert_eq!(state.staged_count, Some(0));
        assert_eq!(state.list.0.logical_scroll_top().item_ix, 1);
    });
    check(cx);
    assert!(cx.debug_bounds("diff-error").is_none());

    let index = std::fs::read(cwd.join(".git/index")).unwrap();
    std::fs::write(cwd.join(".git/index"), "broken").unwrap();
    read(cx);
    check(cx);
    assert!(cx.debug_bounds("diff-error").is_some());
    std::fs::write(cwd.join(".git/index"), index).unwrap();
    read(cx);
    check(cx);
    view.read_with(cx, |root, _| assert!(root.project_git.scoped_files.error.is_none()));

    // タブを離れて戻っても、読み直しを待たずに前の差分を出す。
    view.update(cx, |root, cx| {
        root.show_panel_tab(PanelTab::Files);
        root.sync_project_git(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        root.show_panel_tab(PanelTab::Diff);
        let state = &root.project_git;
        assert_eq!(state.mode, DiffMode::Unstaged);
        assert_eq!(state.search.query, "after");
        assert_eq!(state.list.0.item_count(), 3);
    });
    read(cx);
    check(cx);
}

#[gpui::test]
fn reading_an_unchanged_repository_does_not_redraw_or_repeat_the_status(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    std::fs::write(cwd.join("a.txt"), "before\n").unwrap();
    fixture_git(&cwd, &["add", "--", "a.txt"]);
    fixture_git(&cwd, &["commit", "-qm", "initial"]);
    std::fs::write(cwd.join("a.txt"), "after\n").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "unchanged")]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Diff);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    let read = |cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, cx| {
            root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
            root.sync_project_git(cx);
        });
        cx.run_until_parked();
    };
    read(cx);
    view.update(cx, |root, cx| {
        // 差分と同じ git status の結果を使い、もう一度実行しない。
        root.refresh_git_background(cx);
        assert!(!root.refresh.git_busy);
        let status = root.git_status.as_ref().unwrap();
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.changes.iter().map(|change| change.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
    });
    read(cx);
    let count = super::super::root_regions::NotifyCount::watch(&view, cx);
    read(cx);
    assert_eq!(count.take(), (0, 0));
    std::fs::write(cwd.join("a.txt"), "after again\n").unwrap();
    read(cx);
    assert_eq!(count.take(), (0, 1));
    view.read_with(cx, |root, _| assert_eq!(root.working_diff_count(), Some(1)));
    read(cx);
    assert_eq!(count.take(), (0, 0));
}

#[gpui::test]
fn the_staged_diff_follows_the_index_while_the_working_diff_is_unchanged(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    let write = |text: &str, stage: bool| {
        std::fs::write(cwd.join("a.txt"), text).unwrap();
        if stage { fixture_git(&cwd, &["add", "--", "a.txt"]); }
    };
    write("before\n", true);
    fixture_git(&cwd, &["commit", "-qm", "initial"]);
    write("first\n", true);
    write("working\n", false);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "staged")]);
        root.list.select(0);
        root.select_diff_mode(DiffMode::Staged).unwrap();
        root
    });
    let staged = |cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, cx| {
            root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
            root.sync_project_git(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| root.project_git.scoped_files.data.as_ref().unwrap()[0].hunks[0].lines
            .iter().find(|line| line.mark == '+').unwrap().text.clone())
    };
    staged(cx);
    assert_eq!(staged(cx), "first");
    write("second\n", true);
    write("working\n", false);
    assert_eq!(staged(cx), "second");
}

#[gpui::test]
fn project_git_scoped_refresh_keeps_branch_choice_and_search_position(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(cwd.join("base.txt"), "base\n").unwrap();
    git(&["add", "--", "base.txt"]);
    git(&["commit", "-qm", "initial"]);
    let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
    assert!(load_diff_choices(&project, DiffMode::Branch, None).unwrap().is_empty());
    git(&["branch", "aaa-release"]);
    git(&["switch", "-qc", "topic"]);
    std::fs::write(cwd.join("b.txt"), "find old\n").unwrap();
    std::fs::write(cwd.join("c.txt"), "keep here\n".repeat(100)).unwrap();
    git(&["add", "--", "b.txt", "c.txt"]);
    git(&["commit", "-qm", "topic change"]);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = super::super::tests::session("refresh-scope", "差分", TurnStatus::Completed);
        session.cwd = Some(cwd.clone());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.select_diff_mode(DiffMode::Branch).unwrap();
        root
    });
    view.update(cx, |root, cx| {
        root.sync_project_git(cx);
        root.sync_scoped_diff(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        let state = &root.project_git;
        let choices = state.choices.as_ref().unwrap();
        assert_eq!(choices[state.selected_choice.unwrap()].label, "main");
        let index = choices.iter().position(|choice| choice.label == "aaa-release").unwrap();
        root.select_diff_choice(index);
        root.sync_scoped_diff(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        root.toggle_diff_search();
        root.set_diff_search_query("find".into());
        let state = &mut root.project_git;
        assert_eq!(state.search.hits[0].preview, "find old");
        assert_eq!(state.search.selected, Some(0));
        state.scoped_display.get_mut(&(PathBuf::from("b.txt"), false)).unwrap().open = false;
        state.list.0.scroll_to(gpui::ListOffset { item_ix: 1, offset_in_item: px(5.) });
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| assert_eq!(root.project_git.list.0.logical_scroll_top().item_ix, 1));

    std::fs::write(cwd.join("a.txt"), "new file\n").unwrap();
    std::fs::write(cwd.join("b.txt"), "find new\n").unwrap();
    git(&["add", "--", "a.txt", "b.txt"]);
    git(&["commit", "-qm", "next change"]);
    git(&["branch", "new-base"]);
    view.update(cx, |root, cx| {
        root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
        root.sync_project_git(cx);
        root.sync_scoped_diff(cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let state = &root.project_git;
        assert_eq!(state.mode, DiffMode::Branch);
        assert_eq!(state.choices.as_ref().unwrap()[state.selected_choice.unwrap()].label, "aaa-release");
        assert!(state.choices.as_ref().unwrap().iter().any(|choice| choice.label == "new-base"));
        assert_eq!(state.search.query, "find");
        assert_eq!(state.search.hits.len(), 1);
        assert_eq!(state.search.hits[0].preview, "find new");
        assert!(!state.scoped_display[&(PathBuf::from("b.txt"), false)].open);
        let top = state.list.0.logical_scroll_top();
        assert_eq!(top.item_ix, 2);
        assert_eq!(top.offset_in_item, px(5.));
    });
}

#[gpui::test]
fn project_git_diff_search_jumps_across_collapsed_files_and_pages(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-qb", "main"]);
    let contents: String = (0..PATCH_PAGE_LINES + 10).map(|row| {
        if [5, PATCH_PAGE_LINES + 4].contains(&row) { "変更 Match\n".to_owned() } else { format!("{row}\n") }
    }).collect();
    std::fs::write(cwd.join("a.txt"), contents).unwrap();
    git(&["add", "--", "a.txt"]);
    std::fs::write(cwd.join("b.txt"), "変更 match\n新規だけ\n").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = super::super::tests::session("search-diff", "差分", TurnStatus::Completed);
        session.cwd = Some(cwd.clone());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.dispatch("diff.search").unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    view.update(cx, |root, cx| root.sync_project_git(cx));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        let state = &root.project_git;
        let files = state.files.data.as_ref().unwrap();
        assert_eq!(files.len(), 2);
        assert!(files[1].untracked);
        assert!(!state.open(&files[1], files.len()) && state.patch(&files[1]).is_none());
        assert_eq!(root.input_target(), Some(InputField::DiffSearch));
        root.type_text("新規だけ");
        assert!(root.project_git.search.hits.is_empty());
        root.sync_project_git(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        let state = &root.project_git;
        assert_eq!(state.search.selected, Some(0));
        assert_eq!(state.search.hits[0].path, Path::new("b.txt"));
        assert!(state.display[&(PathBuf::from("b.txt"), true)].open);
        root.set_diff_search_query("変更 MATCH".into());
    });
    for (command, selected, file_index, page) in [
        (None, 0, 0, 0),
        (Some("diff.searchNext"), 1, 0, 1),
        (Some("diff.searchNext"), 2, 1, 0),
        (Some("diff.searchPrev"), 1, 0, 1),
    ] {
        view.update(cx, |root, cx| {
            if let Some(command) = command {
                root.fill.prefs.diff_split = true;
                root.dispatch(command).unwrap();
            }
            let state = &root.project_git;
            assert_eq!(state.search.hits.len(), 3);
            assert_eq!(state.search.selected, Some(selected));
            let hit = &state.search.hits[selected];
            assert_eq!(hit.file_index, file_index);
            let display = &state.display[&(hit.path.clone(), file_index == 1)];
            assert!(display.open);
            assert_eq!(display.page, page);
            assert_eq!(state.list.0.logical_scroll_top().item_ix, file_index);
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("diff-search-highlight").is_some());
    }
}

#[gpui::test]
fn project_git_long_diff_lines_scroll_sideways_in_both_layouts(cx: &mut gpui::TestAppContext) {
    use crate::ui::scroll_tests::assert_scrolls_sideways;
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().canonicalize().unwrap();
    diff_comments::add_range(&cwd, &cwd, "src/a.rs", 9, None, Some(CommentSide::New), None, &"長いコメント".repeat(60)).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = super::super::tests::session("wide-diff", "差分", TurnStatus::Completed);
        session.cwd = Some(cwd.clone());
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(cwd.clone());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Diff);
        root.refresh.frame.comment_cwd = Some(cwd.clone());
        root.refresh.frame.comments = diff_comments::list(&cwd, &cwd);
        root.project_git.project = root.project_target().ok();
        root.project_git.reading = true; // 用意した差分を読み直さない。
        root.project_git.set_files(vec![FileDiff {
            path: "src/a.rs".into(), deleted: false, untracked: false, added: 3, removed: 3,
            summary: Vec::new(),
            hunks: [8, 40].map(|start| project_git::Hunk {
                header: format!("@@ -{start},3 +{start},3 @@"),
                lines: (start..start + 3).map(|n| project_git::Line {
                    old: Some(n), new: None, mark: '-', text: format!("old {n} {}", "a".repeat(300)),
                }).chain((start..start + 3).map(|n| project_git::Line {
                    old: None, new: Some(n), mark: '+', text: format!("new {n} {}", "b".repeat(n as usize * 10)),
                })).collect(),
            }).into(),
        }], &mut Vec::new());
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    assert_scrolls_sideways(cx, "diff-lines", 0);
    view.update(cx, |root, cx| {
        root.fill.prefs.diff_split = true;
        cx.notify();
    });
    for column in [0, 1] {
        assert_scrolls_sideways(cx, "diff-split-lines", column);
    }
}

#[gpui::test]
fn diff_headers_show_the_whole_file_name_in_a_narrow_panel(cx: &mut gpui::TestAppContext) {
    let (_dir, cwd) = git_fixture();
    let nested = cwd.join("crates/app-gpui/src/root/git");
    std::fs::create_dir_all(&nested).unwrap();
    for text in ["first\n", "second\n"] {
        for folder in [&nested, &cwd] {
            std::fs::write(folder.join("note.md"), text).unwrap();
        }
        if text == "first\n" {
            fixture_git(&cwd, &["add", "--", "."]);
            fixture_git(&cwd, &["commit", "-qm", "initial"]);
        }
    }
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "diff-names")]);
        root.list.select(0);
        root.select_diff_mode(DiffMode::Working).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("diff-file-破棄").is_some());
    let [nested, top] = ["diff-file-name-0", "diff-file-name-1"].map(|name| cx.debug_bounds(name).unwrap());
    assert!(top.size.width > px(40.), "{top:?}");
    assert_eq!(nested.size.width, top.size.width, "the folder gives way before the name");
}

#[gpui::test]
fn project_git_diff_comment_click_and_shift_save_range(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().canonicalize().unwrap();
    let path = PathBuf::from("src/a.rs");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = super::super::tests::session("diff", "差分", TurnStatus::Completed);
        session.cwd = Some(cwd.clone());
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(cwd.clone());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Diff);
        root.project_git.project = root.project_target().ok();
        root.project_git.reading = true; // 用意した差分を読み直さない。
        root.project_git.set_files(vec![FileDiff {
            path: path.clone(), deleted: false, untracked: false, added: 3, removed: 3,
            summary: Vec::new(),
            hunks: vec![project_git::Hunk {
                header: "@@ -8,3 +8,3 @@".into(),
                lines: (8..=10).map(|n| project_git::Line {
                    old: Some(n), new: None, mark: '-', text: format!("old {n}"),
                }).chain((8..=10).map(|n| project_git::Line {
                    old: None, new: Some(n), mark: '+', text: format!("new {n}"),
                })).collect(),
            }],
        }], &mut Vec::new());
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    for (split, side, first, first_selector, last_selector) in [
        (false, "new", 10, "diff-comment-new-10", "diff-comment-new-8"),
        (true, "old", 8, "diff-comment-old-8", "diff-comment-old-10"),
    ] {
        view.update(cx, |root, cx| {
            root.fill.prefs.diff_split = split;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector, shift| {
            let row = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
            cx.simulate_click(row.center(), gpui::Modifiers { shift, ..Default::default() });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        click(cx, first_selector, false);
        view.read_with(cx, |root, _| {
            let target = root.diff_comment_target().unwrap();
            assert_eq!((target.start_line, target.end_line), (first, None));
        });
        click(cx, last_selector, true);
        view.update(cx, |root, _| {
            let target = root.diff_comment_target().unwrap();
            assert_eq!((target.start_line, target.end_line), (8, Some(10)));
            assert_eq!(target.excerpt.as_deref(), Some(format!("{side} 8\n{side} 9\n{side} 10").as_str()));
            assert_eq!(root.palette.argument_hint.as_deref(), Some("src/a.rs:8-10 へコメント"));
            root.palette.query = format!("{side} のコメント");
            root.dispatch("diff.comment").unwrap();
        });
    }
    let comments = diff_comments::list(&cwd, &cwd);
    assert_eq!(comments.len(), 2);
    assert_eq!((comments[0].side, comments[1].side), (Some(CommentSide::New), Some(CommentSide::Old)));
    assert_eq!(comments[1].end_line, Some(10));
    assert_eq!(comments[1].excerpt.as_deref(), Some("old 8\nold 9\nold 10"));
}

#[gpui::test]
fn project_git_diff_comment_location_previews_deleted_and_renamed_files(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let cwd = hisyocode_core::git::checkpoint::strip_verbatim(home.path().canonicalize().unwrap());
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    };
    let original = "first\nsecond\nthird\n";
    git(&["init", "-q"]);
    std::fs::write(cwd.join("deleted.txt"), original).unwrap();
    std::fs::write(cwd.join("old.txt"), "original name\ndifferent text\n").unwrap();
    git(&["add", "--", "deleted.txt", "old.txt"]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture"]);
    std::fs::remove_file(cwd.join("deleted.txt")).unwrap();
    git(&["mv", "--", "old.txt", "renamed.txt"]);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.term_base = Some(cwd.clone());
        root.open_folder_path(&cwd).unwrap();
        for file in ["deleted.txt", "renamed.txt"] {
            diff_comments::add_range(&cwd, &cwd, file, 2, None, Some(CommentSide::Old), None, "確認").unwrap();
        }
        root.refresh.frame.comment_cwd = Some(cwd.clone());
        root.refresh.frame.comments = diff_comments::list(&cwd, &cwd);
        root.show_panel_tab(PanelTab::Diff);
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    for (selector, path, text) in [
        ("diff-comment-location-c1", "deleted.txt", original),
        ("diff-comment-location-c2", "renamed.txt", "original name\ndifferent text\n"),
    ] {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        view.update(cx, |root, cx| root.sync_file_preview(cx));
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            let file = root.file_view().unwrap_or_else(|| panic!("{:?}", root.last_error));
            assert_eq!(file.path, cwd.join(path));
            assert_eq!(file.text, text);
        });
        assert!(cx.debug_bounds("file-preview-target").is_some());
    }
}

#[test]
fn returning_untracked_file_starts_closed() {
    let path = PathBuf::from("new.txt");
    let file = || FileDiff {
        path: path.clone(), deleted: false, untracked: true, added: 1, removed: 0,
        hunks: Vec::new(), summary: Vec::new(),
    };
    let mut state = ProjectGit::default();
    let mut reload = Vec::new();
    state.set_files(vec![file()], &mut reload);
    state.display.insert((path.clone(), true), FileDisplay { open: true, page: 1 });
    state.set_files(vec![file()], &mut reload);
    assert!(state.open(&file(), 1));
    state.set_files(Vec::new(), &mut reload);
    state.set_files(vec![file()], &mut reload);
    assert!(!state.open(&file(), 1));
}

#[test]
fn diff_visibility_is_shared_between_projects() {
    let session = |id: &str, cwd: &str| {
        let mut session = super::super::tests::session(id, id, TurnStatus::Completed);
        session.cwd = Some(cwd.into());
        session
    };
    let sessions = vec![session("one", "/project/one"), session("same", "/project/one"), session("two", "/project/two")];
    let mut root = RootView::with_sessions(sessions.clone());
    root.list.select(0);
    root.show_panel_tab(PanelTab::Diff);
    root.list.select(1);
    assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
    root.list.select(2);
    assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
    root.list.select(0);
    assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
    root.toggle_right_panel();
    assert_eq!(root.panel_tab(), None);
    root.toggle_right_panel();
    assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
    assert_eq!(RootView::with_sessions(sessions).panel_tab(), None);
}
