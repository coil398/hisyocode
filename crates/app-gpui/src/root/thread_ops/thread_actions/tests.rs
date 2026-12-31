use super::*;
use crate::root::InputField;
use super::super::{Focus, LivePanel, RollbackFilePreview, RollbackScope};
use hisyocode_core::git::checkpoint::{DiffStat, RepoRestoreStatus};
use hisyocode_core::session::TurnStatus;

fn git_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).current_dir(repo.path()).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-q"]);
    git(&["config", "core.autocrlf", "false"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo.path().join("README"), "test").unwrap();
    git(&["add", "README"]);
    git(&["commit", "-qm", "initial"]);
    git(&["branch", "other"]);
    repo
}

fn rollback_fixture(provider: &str) -> (tempfile::TempDir, tempfile::TempDir, RootView) {
    rollback_fixture_in(provider, true)
}

fn rollback_fixture_in(provider: &str, linked: bool) -> (tempfile::TempDir, tempfile::TempDir, RootView) {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, ItemPhase, StartParams, TurnOutcome};
    use hisyocode_core::{git::checkpoint, event_replay};
    let repo = git_repo();
    let home = tempfile::tempdir().unwrap();
    let worktree = if linked {
        let worktree = repo.path().join("linked");
        let output = std::process::Command::new("git").args(["worktree", "add", "-b", "rollback-test"])
            .arg(&worktree).current_dir(repo.path()).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        worktree
    } else {
        repo.path().to_owned()
    };
    let mut script = FakeScript::new("native-rollback");
    script.provider_id = Some(provider.into());
    script.capabilities.rollback = provider == "codex";
    for (turn, text) in [("one", "最初の発言"), ("two", "途中の発言"), ("three", "最後の発言")] {
        script.after_start.extend([
            AgentEvent::TurnStarted { turn_id: turn.into() },
            AgentEvent::Item {
                turn_id: turn.into(), item_id: format!("user-{turn}"), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: text.into(), exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id: turn.into(), outcome: TurnOutcome::Completed },
        ]);
    }
    let live = crate::live::LivePanel::fake(script);
    let supervisor = live.supervisor_handle().unwrap();
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let id = live.client().start(&ProviderId(provider.into()), StartParams {
        project: None,
        side_session: false, account_profile: None, cwd: worktree.clone(), additional_folders: Vec::new(),
        model: None, permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None,
        fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
    }).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let row = loop {
        if let Some(row) = crate::session_list::load_thread(home.path(), &id.0, Some(&supervisor))
            .filter(|row| row.turns.len() == 3 && row.turns[2].status == TurnStatus::Completed)
        {
            break row;
        }
        assert!(std::time::Instant::now() < deadline, "fake conversation did not finish");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    std::fs::write(worktree.join("README"), "途中\n").unwrap();
    let middle = checkpoint::save_safety(&worktree, &row.id).unwrap();
    std::fs::write(worktree.join("README"), "現在\n").unwrap();
    checkpoint::save_turn_end(&worktree, &row.id, 1, row.turns[1].started_at.unwrap(), &middle).unwrap();
    let latest = checkpoint::save_safety(&worktree, &row.id).unwrap();
    checkpoint::save_turn_end(&worktree, &row.id, 2, row.turns[2].started_at.unwrap(), &latest).unwrap();
    let mut root = RootView::with_sessions(vec![row, super::super::tests::session("other", "別の会話", TurnStatus::Completed)]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = live;
    (repo, home, root)
}

#[gpui::test]
fn rollback_dialog_updates_previews_and_ignores_stale_results(cx: &mut gpui::TestAppContext) {
    let (_repo, _home, mut root) = rollback_fixture("codex");
    root.dispatch("thread.rollbackChoose").unwrap();
    let key = root.displayed_key().unwrap();
    let old_generation = root.rollback_preview_generation;
    let dialog = root.rollback_dialog.as_ref().unwrap();
    assert_eq!(dialog.selected, 2);
    assert_eq!(dialog.entries[dialog.selected].dropped_messages, ["自分: 最後の発言"]);
    assert!(matches!(&dialog.file_preview, RollbackFilePreview::Repos(repos) if matches!(&repos[0].status, RepoRestoreStatus::Ready { stats } if stats == &[DiffStat { path: "README".into(), additions: 1, deletions: 1 }])));

    let (view, cx) = cx.add_window_view(|_, _| root);
    cx.simulate_keystrokes("up");
    view.update(cx, |root, _| {
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.selected, 1);
        assert_eq!(dialog.entries[dialog.selected].dropped_turns, 2);
        assert_eq!(dialog.entries[dialog.selected].dropped_messages, ["自分: 途中の発言", "自分: 最後の発言"]);
        root.apply_rollback_preview(&key, old_generation, 1, RollbackFilePreview::Unavailable("old generation".into()));
        let generation = root.rollback_preview_generation;
        root.apply_rollback_preview(&key, generation, 2, RollbackFilePreview::Unavailable("old turn".into()));
        root.apply_rollback_preview(&ThreadKey("other".into()), generation, 1, RollbackFilePreview::Unavailable("other thread".into()));
        assert!(matches!(&root.rollback_dialog.as_ref().unwrap().file_preview,
            RollbackFilePreview::Repos(repos) if matches!(&repos[0].status, RepoRestoreStatus::Ready { stats } if stats == &[DiffStat { path: "README".into(), additions: 1, deletions: 1 }])));
    });
    cx.simulate_keystrokes("up");
    view.update(cx, |root, _| {
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert!(matches!(&dialog.file_preview, RollbackFilePreview::Unavailable(reason) if reason == "この発言にはファイルの記録がありません"));
        assert_eq!(dialog.scope, Some(RollbackScope::ConversationOnly));
    });
    cx.simulate_keystrokes("escape");
    view.update(cx, |root, cx| {
        assert!(root.rollback_dialog.is_none());
        root.dispatch("thread.rollbackChoose").unwrap();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let bounds = cx.debug_bounds("rollback-dialog-body");
    // The scrim covers a sidebar row even when the dialog body is narrower.
    assert!(bounds.is_some());
    cx.simulate_click(gpui::point(px(10.), px(100.)), gpui::Modifiers::default());
    view.update(cx, |root, _| {
        assert!(root.rollback_dialog.is_none());
        assert_eq!(root.displayed_key(), Some(key));
        root.dispatch("thread.rollbackChoose").unwrap();
        let other = ThreadKey::of(&root.list.sessions[1]);
        root.select_key(&other);
        assert!(root.rollback_dialog.is_none());
    });
}

#[gpui::test]
fn rollback_shows_and_restores_multiple_repositories(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::git::checkpoint;
    let (repo, _home, mut root) = rollback_fixture("codex");
    let extra = git_repo();
    let worktree = repo.path().join("linked");
    let session = root.list.selected_session().unwrap();
    let key = ThreadKey::of(session);
    let paths = [worktree.clone(), extra.path().to_owned()];
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        id: 54, name: "複数リポジトリ".into(), folder: worktree.display().to_string(),
        additional_folders: vec![extra.path().display().to_string()], location: Location::Native, remote: None,
    });
    root.workspaces.threads.insert(key, 1);
    let id = root.list.selected_session().unwrap().id.clone();
    std::fs::write(worktree.join("README"), "メインの記録\n").unwrap();
    std::fs::write(extra.path().join("README"), "追加の記録\n").unwrap();
    checkpoint::save_for_turn_repos_background_in(&hisyocode_core::sys::home_dir(), &paths, &Location::Native, &id, || Ok(2));
    checkpoint::wait_for_background_saves();
    std::fs::write(worktree.join("README"), "メインの変更\n").unwrap();
    std::fs::write(extra.path().join("README"), "追加の変更\n追加行\n").unwrap();
    root.open_rollback_dialog().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| root);
    cx.simulate_resize(gpui::size(px(1440.), px(1000.)));
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("rollback-repo-0").is_some());
    assert!(cx.debug_bounds("rollback-repo-1").is_some());
    view.read_with(cx, |root, _| {
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert!(dialog.entries[2].has_checkpoint);
        let RollbackFilePreview::Repos(repos) = &dialog.file_preview else { panic!("repository previews") };
        for (i, repo) in repos.iter().enumerate() {
            assert_eq!(repo.repo, paths[i]);
            assert_eq!(repo.status, RepoRestoreStatus::Ready {
                stats: vec![DiffStat { path: "README".into(), additions: 1, deletions: i as u64 + 1 }],
            });
        }
    });
    click_rollback_control(cx, "rollback-files");
    click_rollback_control(cx, "rollback-confirm");
    assert_eq!(std::fs::read_to_string(worktree.join("README")).unwrap(), "メインの記録\n");
    assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "追加の記録\n");
    view.read_with(cx, |root, _| {
        assert_eq!(root.last_rollback.as_deref(), Some("ファイルを戻しました（2 リポジトリ、2 ファイル）"));
    });
}

#[gpui::test]
fn rollback_does_not_switch_explicit_file_scope_or_confirm_on_enter(cx: &mut gpui::TestAppContext) {
    let (repo, home, mut root) = rollback_fixture("codex");
    let id = root.list.selected_session().unwrap().id.0.clone();
    root.open_rollback_dialog().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| root);
    click_rollback_control(cx, "rollback-files");
    cx.simulate_keystrokes("enter");
    view.update(cx, |root, _| {
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.executable_scope(), Some(RollbackScope::FilesOnly));
        assert!(dialog.user_chose_scope);
    });
    cx.simulate_keystrokes("up up enter");
    view.update(cx, |root, _| {
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.selected, 0);
        assert_eq!(dialog.scope, None);
        assert_eq!(dialog.executable_scope(), None);
    });
    click_rollback_control(cx, "rollback-confirm");
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one", "two", "three"]);
    assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "現在\n");
    view.update(cx, |root, _| {
        assert!(root.rollback_dialog.is_some());
        assert!(root.last_rollback.is_none());
    });
}

fn click_rollback_control(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    cx.update(|window, cx| window.draw(cx).clear());
    let center = cx.debug_bounds(selector).unwrap().center();
    cx.simulate_click(center, gpui::Modifiers::default());
}

#[gpui::test]
fn rollback_restores_desktop_worktree_checkpoints_from_first_and_second_send(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{
        Adapter, AgentError, AgentEvent, ApprovalDecision, Availability, Capabilities,
        ItemKind, ItemPhase, Live, StartParams, TurnOutcome,
    };
    use hisyocode_core::{git::checkpoint, event_replay, git::project_git};
    use std::sync::{Arc, mpsc::Sender};
    use std::time::{Duration, Instant};

    struct WorktreeAdapter;
    struct WorktreeLive { events: Sender<AgentEvent> }

    impl Adapter for WorktreeAdapter {
        fn id(&self) -> ProviderId { ProviderId("codex".into()) }
        fn capabilities(&self) -> Capabilities { Capabilities::all() }
        fn probe(&self) -> Availability { Availability::Ready { version: "test".into() } }
        fn start(&self, _: StartParams, events: Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            events.send(AgentEvent::Started { native_session_id: "native-checkpoint-test".into(), model: "fake".into() }).unwrap();
            Ok(Box::new(WorktreeLive { events }))
        }
    }

    impl Live for WorktreeLive {
        fn native_session_id(&self) -> Option<String> { Some("native-checkpoint-test".into()) }
        fn send(&self, text: &str) -> Result<(), AgentError> {
            for event in [
                AgentEvent::TurnStarted { turn_id: text.into() },
                AgentEvent::Item {
                    turn_id: text.into(), item_id: format!("user-{text}"), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: text.into(), exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id: text.into(), outcome: TurnOutcome::Completed },
            ] {
                self.events.send(event).unwrap();
            }
            Ok(())
        }
        fn send_prompt_with_options(
            &self, parts: &[hisyocode_core::agent::PromptPart], _: &hisyocode_core::agent::TurnOptions,
        ) -> Result<(), AgentError> {
            self.send_prompt(parts)
        }
        fn revert(&self, _: &str) -> Result<(), AgentError> { Ok(()) }
        fn steer(&self, _: &str) -> Result<(), AgentError> { unreachable!() }
        fn interrupt(&self) -> Result<(), AgentError> { unreachable!() }
        fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> { unreachable!() }
        fn stop(&self) -> Result<(), AgentError> {
            let _ = self.events.send(AgentEvent::Exited { code: Some(0) });
            Ok(())
        }
    }

    let repo = git_repo();
    let home = tempfile::tempdir().unwrap();
    let extra = git_repo();
    let extra_file = extra.path().join("README");
    std::fs::write(&extra_file, "extra before first\n").unwrap();
    std::fs::write(repo.path().join(".worktreeinclude"), "local.txt\n").unwrap();
    std::fs::write(repo.path().join("local.txt"), "prepared\n").unwrap();
    let mut root = RootView::with_sessions(Vec::new());
    root.term_base = Some(home.path().to_owned());
    root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(WorktreeAdapter)])));
    let supervisor = root.live.supervisor_handle().unwrap();
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    root.open_new_thread().unwrap();
    root.set_fresh_location(None, Location::Native);
    root.set_fresh_folder(repo.path().display().to_string());
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        name: "複数リポジトリ".into(), folder: repo.path().display().to_string(),
        additional_folders: vec![extra.path().display().to_string()], ..Default::default()
    });
    root.new_thread.workspace = Some(1);
    root.new_thread.provider = Some(ProviderId("codex".into()));
    root.new_thread.worktree = Some(true);
    root.new_thread.worktree_branch = Some("desktop-checkpoint-test".into());
    root.project_git.project = Some(root.project_target().unwrap());
    root.project_git.branches = project_git::branches(&root.terminal_project().unwrap()).unwrap();

    root.desktop_services = true;
    root.composer.set_draft("first");
    root.dispatch("composer.send").unwrap();
    let (name, reserve) = root.local_jobs.pop().unwrap();
    assert_eq!(name, "supervisor.reserve");
    std::thread::spawn(reserve).join().unwrap().unwrap()(&mut root).unwrap();
    let key = root.displayed_key().unwrap();
    let (_, job) = root.local_jobs.pop().unwrap();
    let finish = std::thread::spawn(job).join().unwrap().unwrap();
    finish(&mut root).unwrap();
    let thread = root.list.sessions[root.list.index_of(&key).unwrap()].id.clone();
    let load_completed = |count: usize| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(session) = crate::session_list::load_thread(home.path(), &thread.0, Some(&supervisor))
                .filter(|session| session.turns.len() == count && session.turns[count - 1].status == TurnStatus::Completed)
            {
                return session;
            }
            assert!(Instant::now() < deadline, "send did not record turn {count}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let first = load_completed(1);
    let worktree = first.cwd.as_ref().unwrap();
    assert!(checkpoint::is_linked_worktree(worktree));
    let target = worktree.join("local.txt");
    checkpoint::wait_for_background_saves();
    std::fs::write(&target, "first\n").unwrap();

    std::fs::write(&extra_file, "extra before second\n").unwrap();
    root.composer.set_draft("second");
    root.dispatch("composer.send").unwrap();
    super::super::refresh::wait_agent_jobs(&mut root);
    let mut session = load_completed(2);
    checkpoint::wait_for_background_saves();
    std::fs::write(&target, "second\n").unwrap();
    checkpoint::load_turn_baselines(&mut session);
    for index in [0, 1] {
        assert_eq!(session.turns[index].checkpoint.as_ref().unwrap().git_ref, checkpoint::ref_name(&thread, index as u32));
        session.turns[index].checkpoint = None;
    }
    std::fs::write(&extra_file, "extra after second\n").unwrap();
    root.list.set_detail(session);
    root.desktop_services = false;
    root.open_rollback_dialog().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| root);
    cx.simulate_keystrokes("up");
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("rollback-repo-0").is_some());
    view.update(cx, |root, _| {
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.selected, 0);
        assert!(dialog.entries[0].has_checkpoint);
        let RollbackFilePreview::Repos(repos) = &dialog.file_preview else { panic!("repository previews") };
        assert_eq!(repos.len(), 2);
        for (repo, file) in repos.iter().zip(["local.txt", "README"]) {
            assert_eq!(repo.status, checkpoint::RepoRestoreStatus::Ready {
                stats: vec![DiffStat { path: file.into(), additions: 1, deletions: 1 }],
            });
        }
    });
    click_rollback_control(cx, "rollback-files");
    click_rollback_control(cx, "rollback-confirm");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "prepared\n");
    assert_eq!(std::fs::read_to_string(&extra_file).unwrap(), "extra before first\n");
    assert_eq!(event_replay::turn_ids(home.path(), &thread.0), ["first", "second"]);

    view.update(cx, |root, cx| { root.open_rollback_dialog().unwrap(); cx.notify(); });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("rollback-repo-0").is_some());
    view.update(cx, |root, _| {
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.selected, 1);
        assert!(dialog.entries[1].has_checkpoint);
        let RollbackFilePreview::Repos(repos) = &dialog.file_preview else { panic!("repository previews") };
        assert_eq!(repos.len(), 2);
        for (repo, file) in repos.iter().zip(["local.txt", "README"]) {
            assert_eq!(repo.status, checkpoint::RepoRestoreStatus::Ready {
                stats: vec![DiffStat { path: file.into(), additions: 1, deletions: 1 }],
            });
        }
    });
    click_rollback_control(cx, "rollback-conversation-files");
    click_rollback_control(cx, "rollback-confirm");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "first\n");
    assert_eq!(std::fs::read_to_string(&extra_file).unwrap(), "extra before second\n");
    assert_eq!(event_replay::turn_ids(home.path(), &thread.0), ["first"]);
}

#[test]
fn rollback_conversation_only_preserves_worktree_files() {
    let (repo, home, mut root) = rollback_fixture("codex");
    let before = root.list.selected_session().unwrap();
    let thread = before.id.0.clone();
    let turns: Vec<_> = before.turns[1..].iter().map(|turn| (turn.index, turn.started_at.unwrap())).collect();
    root.dispatch("thread.rollbackChoose").unwrap();
    root.handle_key("up").unwrap();
    root.rollback_dialog.as_mut().unwrap().scope = Some(RollbackScope::ConversationOnly);
    root.confirm_rollback_dialog().unwrap();
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &thread), ["one"]);
    assert_eq!(root.list.selected_session().unwrap().turns.len(), 1);
    assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "現在\n");
    assert_eq!(root.last_rollback.as_deref(), Some("会話を戻しました"));
    let refs = std::process::Command::new("git").current_dir(repo.path().join("linked"))
        .args(["for-each-ref", "--format=%(refname)", "refs/hisyocode/checkpoints"]).output().unwrap();
    assert!(refs.status.success());
    let refs = String::from_utf8(refs.stdout).unwrap();
    for (turn, at) in turns {
        let reference = hisyocode_core::git::checkpoint::ref_name(&hisyocode_core::session::SessionId(thread.clone()), turn);
        assert!(!refs.contains(&format!("{reference}-phone-{at}")));
    }
}

#[test]
fn rollback_from_partial_list_keeps_checkpoints_before_hidden_legacy_turns() {
    use hisyocode_core::{agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, TurnOutcome}, event_replay};
    use std::io::Write;
    let (repo, home, mut root) = rollback_fixture("codex");
    let listed = root.list.selected_session().unwrap().clone();
    let thread = listed.id.0.clone();
    let mut events = hisyocode_core::events::load(home.path(), &thread).unwrap();
    let started = events.iter().position(|event| matches!(event.event, AgentEvent::Started { .. })).unwrap();
    let legacy = vec![
        AgentEvent::Item {
            turn_id: "legacy".into(), item_id: "legacy-prompt".into(), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: "legacy turn".into(), exit_code: None, outcome: None,
        },
        AgentEvent::TurnCompleted { turn_id: "legacy".into(), outcome: TurnOutcome::Completed },
    ].into_iter().map(|event| ThreadEvent {
        thread_id: hisyocode_core::agent::ThreadId(thread.clone()), seq: 0, at_ms: 0, event,
    }).collect::<Vec<_>>();
    events.splice(started + 1..started + 1, legacy);
    let path = hisyocode_core::events::log_path(home.path(), &thread).unwrap();
    let mut file = std::fs::File::create(path).unwrap();
    for (seq, mut event) in events.into_iter().enumerate() {
        event.seq = seq as u64 + 1;
        event.at_ms = event.seq;
        serde_json::to_writer(&mut file, &event).unwrap();
        writeln!(file).unwrap();
    }

    let supervisor = root.live.supervisor_handle();
    let original_prior_ref = (listed.turns[2].index, listed.turns[2].started_at.unwrap());
    let complete = crate::session_list::load_thread(home.path(), &thread, supervisor.as_ref()).unwrap();
    assert_eq!(complete.turns.len(), 4);
    assert_eq!(event_replay::visible_turn_ids(&hisyocode_core::events::load(home.path(), &thread).unwrap(), false), ["one", "two", "three"]);
    let latest = hisyocode_core::git::checkpoint::save_safety(&repo.path().join("linked"), &complete.id).unwrap();
    hisyocode_core::git::checkpoint::save_turn_end(
        &repo.path().join("linked"), &complete.id, 3, complete.turns[3].started_at.unwrap(), &latest,
    ).unwrap();
    let checkpoint = |turn| hisyocode_core::git::checkpoint::ref_name(&complete.id, turn);
    let refs_before = std::process::Command::new("git").current_dir(repo.path().join("linked"))
        .args(["for-each-ref", "--format=%(refname)", "refs/hisyocode/checkpoints"]).output().unwrap();
    assert!(refs_before.status.success());
    let refs_before = String::from_utf8(refs_before.stdout).unwrap();
    assert!(refs_before.contains(&format!("{}-phone-{}", checkpoint(original_prior_ref.0), original_prior_ref.1)));
    assert!(refs_before.contains(&format!("{}-phone-{}", checkpoint(3), complete.turns[3].started_at.unwrap())));
    let mut partial = complete.clone();
    partial.turns = vec![complete.turns.last().unwrap().clone()];
    partial.turns[0].index = 0;
    root.list.sessions[0] = partial.clone();
    root.rollback_local_session(partial, "codex".into(), None, Some(RollbackScope::ConversationOnly),
        "会話を戻しました", None, None).unwrap();

    let refs = std::process::Command::new("git").current_dir(repo.path().join("linked"))
        .args(["for-each-ref", "--format=%(refname)", "refs/hisyocode/checkpoints"]).output().unwrap();
    assert!(refs.status.success());
    let refs = String::from_utf8(refs.stdout).unwrap();
    assert!(refs.contains(&format!("{}-phone-{}", checkpoint(original_prior_ref.0), original_prior_ref.1)));
    assert!(!refs.contains(&format!("{}-phone-{}", checkpoint(3), complete.turns[3].started_at.unwrap())));
}

#[test]
fn rollback_keeps_conversation_when_an_extra_repo_fails_and_can_retry() {
    use hisyocode_core::{git::checkpoint, event_replay, project::workspaces::Workspace};
    let (repo, home, mut root) = rollback_fixture("codex");
    let extra = git_repo();
    let main = repo.path().join("linked");
    let session = root.list.selected_session().unwrap();
    let id = session.id.clone();
    let key = ThreadKey::of(session);
    root.workspaces.put(Workspace {
        name: "workspace".into(), folder: main.display().to_string(),
        additional_folders: vec![extra.path().display().to_string()], ..Default::default()
    });
    root.workspaces.threads.insert(key, 1);
    let paths = [main.clone(), extra.path().to_owned()];
    let short_name = extra.path().file_name().unwrap().to_string_lossy();
    checkpoint::save_for_turn_repos_background_in(&hisyocode_core::sys::home_dir(), &paths, &Location::Native, &id, || Ok(2));
    checkpoint::wait_for_background_saves();
    std::fs::write(main.join("README"), "main changed\n").unwrap();
    std::fs::write(extra.path().join("README"), "extra changed\n").unwrap();
    root.open_rollback_dialog().unwrap();
    assert_eq!(root.rollback_dialog.as_ref().unwrap().executable_scope(), Some(RollbackScope::ConversationAndFiles));

    let lock = extra.path().join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    let error = root.confirm_rollback_dialog().unwrap_err();
    assert!(error.contains("linked を戻しました"), "{error}");
    assert!(error.contains(short_name.as_ref()) && error.contains("戻せませんでした"), "{error}");
    assert_eq!(event_replay::turn_ids(home.path(), &id.0), ["one", "two", "three"]);
    assert_eq!(std::fs::read_to_string(main.join("README")).unwrap(), "現在\n");
    assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "extra changed\n");

    std::fs::remove_file(lock).unwrap();
    root.open_rollback_dialog().unwrap();
    root.confirm_rollback_dialog().unwrap();
    assert_eq!(event_replay::turn_ids(home.path(), &id.0), ["one", "two"]);
    assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "test");
    for path in paths {
        let output = std::process::Command::new("git").current_dir(path)
            .args(["for-each-ref", "--format=%(refname)", &checkpoint::ref_name(&id, 2)]).output().unwrap();
        assert!(output.status.success() && output.stdout.is_empty());
    }
}

#[test]
fn rollback_edit_from_turn_restores_files_before_truncating() {
    let (repo, home, mut root) = rollback_fixture("codex");
    let mut session = root.list.selected_session().unwrap().clone();
    let id = session.id.0.clone();
    hisyocode_core::git::checkpoint::load_turn_baselines(&mut session);
    root.list.set_detail(session);
    root.edit_from_turn(1).unwrap();
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
    assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
    assert_eq!(root.composer.draft, "途中の発言");
}

#[test]
fn rollback_combined_skips_an_extra_repo_without_a_checkpoint() {
    let (repo, home, mut root) = rollback_fixture("codex");
    let extra = git_repo();
    let main = repo.path().join("linked");
    let session = root.list.selected_session().unwrap();
    let id = session.id.0.clone();
    let key = ThreadKey::of(session);
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: main.display().to_string(), additional_folders: vec![extra.path().display().to_string()],
        ..Default::default()
    });
    root.workspaces.threads.insert(key, 1);
    std::fs::write(extra.path().join("README"), "keep extra\n").unwrap();
    std::fs::write(extra.path().join(".git/MERGE_HEAD"), "in-progress\n").unwrap();
    root.open_rollback_dialog().unwrap();
    root.handle_key("up").unwrap();
    let dialog = root.rollback_dialog.as_ref().unwrap();
    assert_eq!(dialog.executable_scope(), Some(RollbackScope::ConversationAndFiles));
    let RollbackFilePreview::Repos(previews) = &dialog.file_preview else { panic!("repository previews") };
    assert!(matches!(&previews[1].status, RepoRestoreStatus::Unavailable(_)) && !previews[1].blocking);

    root.confirm_rollback_dialog().unwrap();
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
    assert_eq!(std::fs::read_to_string(main.join("README")).unwrap(), "途中\n");
    assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "keep extra\n");
}

#[test]
fn rollback_edit_from_turn_in_main_repo_ignores_git_operation_for_non_worktree() {
    let (repo, home, mut root) = rollback_fixture_in("codex", false);
    let session = root.list.selected_session().unwrap();
    let id = session.id.0.clone();
    std::fs::write(repo.path().join(".git/MERGE_HEAD"), "in-progress\n").unwrap();
    root.edit_from_turn(1).unwrap();
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
    assert_eq!(root.composer.draft, "途中の発言");
}

#[test]
fn rollback_combined_stops_before_revert_when_an_extra_folder_is_missing() {
    let (repo, home, mut root) = rollback_fixture("codex");
    let main = repo.path().join("linked");
    let missing = repo.path().join("missing-extra");
    let session = root.list.selected_session().unwrap();
    let id = session.id.0.clone();
    let key = ThreadKey::of(session);
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: main.display().to_string(), additional_folders: vec![missing.display().to_string()],
        ..Default::default()
    });
    root.workspaces.threads.insert(key, 1);
    root.open_rollback_dialog().unwrap();
    root.handle_key("up").unwrap();
    let dialog = root.rollback_dialog.as_ref().unwrap();
    assert_eq!(dialog.executable_scope(), Some(RollbackScope::ConversationAndFiles));
    let RollbackFilePreview::Repos(previews) = &dialog.file_preview else { panic!("repository previews") };
    assert!(matches!(&previews[1].status, RepoRestoreStatus::Unavailable(_)) && previews[1].blocking);

    let error = root.confirm_rollback_dialog().unwrap_err();
    assert!(error.contains("missing-extra") && error.contains("戻せませんでした"), "{error}");
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one", "two", "three"]);
    assert_eq!(std::fs::read_to_string(main.join("README")).unwrap(), "現在\n");
}

#[test]
fn rollback_edit_from_phone_turn_in_main_repo_keeps_files() {
    let (repo, home, mut root) = rollback_fixture_in("codex", false);
    let mut session = root.list.selected_session().unwrap().clone();
    let id = session.id.0.clone();
    hisyocode_core::git::checkpoint::load_turn_baselines(&mut session);
    assert!(session.turns[1].checkpoint.as_ref().unwrap().git_ref.contains("-phone-"));
    root.list.set_detail(session);

    root.edit_from_turn(1).unwrap();
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
    assert_eq!(std::fs::read_to_string(repo.path().join("README")).unwrap(), "現在\n");
    assert_eq!(root.composer.draft, "途中の発言");
}

#[test]
fn rollback_reports_revert_failure_after_restoring_files_and_refreshes_git() {
    let (repo, home, mut root) = rollback_fixture("opencode");
    let session = root.list.selected_session().unwrap().clone();
    root.project_git.dirty = false;
    let error = root.rollback_local_session(session.clone(), "opencode".into(), Some(1),
        Some(RollbackScope::ConversationAndFiles), "会話とファイルを戻しました", None, None).unwrap_err();
    assert!(error.starts_with("ファイルは戻しましたが、会話を戻せませんでした: "), "{error}");
    assert!(root.project_git.dirty);
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &session.id.0), ["one", "two", "three"]);
    assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
}

#[test]
fn rollback_files_only_preserves_unsupported_provider_conversation() {
    let (repo, home, mut root) = rollback_fixture("opencode");
    let before = root.list.selected_session().unwrap().clone();
    root.dispatch("thread.rollbackChoose").unwrap();
    root.handle_key("up").unwrap();
    let dialog = root.rollback_dialog.as_ref().unwrap();
    assert!(!dialog.can_conversation);
    assert_eq!(dialog.scope, Some(RollbackScope::FilesOnly));
    root.confirm_rollback_dialog().unwrap();
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &before.id.0), ["one", "two", "three"]);
    assert_eq!(root.list.selected_session(), Some(&before));
    assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
    assert_eq!(root.last_rollback.as_deref(), Some("ファイルを戻しました"));
}

#[test]
fn rollback_conversation_and_files_refills_composer_after_success() {
    let (repo, home, mut root) = rollback_fixture("codex");
    let id = root.list.selected_session().unwrap().id.0.clone();
    root.composer.set_draft("元の下書き");
    root.dispatch("thread.rollbackChoose").unwrap();
    root.handle_key("up").unwrap();
    let dialog = root.rollback_dialog.as_mut().unwrap();
    assert_eq!(dialog.scope, Some(RollbackScope::ConversationAndFiles));
    assert!(!dialog.fill_composer);
    dialog.fill_composer = true;
    root.confirm_rollback_dialog().unwrap();
    assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
    assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
    assert_eq!(root.composer.draft, "途中の発言");
    assert!(root.focus == Focus::Composer);
    assert_eq!(root.last_rollback.as_deref(), Some("会話とファイルを戻しました"));
}

#[test]
fn markdown_export_keeps_attachments_and_tool_results_in_item_order() {
    use hisyocode_core::agent::{AgentEvent, ItemKind, ItemOutcome, ItemPhase, ThreadEvent, TurnOutcome};

    let item = |item_id: &str, kind, phase, text: &str, outcome| AgentEvent::Item {
        turn_id: "turn".into(), item_id: item_id.into(), kind, phase, text: text.into(),
        exit_code: None, outcome,
    };
    let result_kind = || ItemKind::Other { name: "tool_result".into() };
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-export".into());
    let events = [
        AgentEvent::Attachment { path: "/tmp/before.png".into() },
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        item("user", ItemKind::UserMessage, ItemPhase::Completed,
            "確認して\n\n添付:\nC:\\work\\notes.md\n\n添付画像:\n/tmp/inline.png", None),
        item("search", ItemKind::ToolCall, ItemPhase::Started, r#"Search {"query":"answer"}"#, None),
        item("search", result_kind(), ItemPhase::Completed, "結果1\n```\n結果2", None),
        item("exec", ItemKind::Command, ItemPhase::Started, "cat missing", None),
        item("exec", result_kind(), ItemPhase::Completed, "No such file", Some(ItemOutcome::Failed)),
        AgentEvent::Attachment { path: "/tmp/after.png".into() },
        item("assistant", ItemKind::AgentMessage, ItemPhase::Completed, "報告", None),
        AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
    ];
    for (i, event) in events.into_iter().enumerate() {
        hisyocode_core::event_replay::append(home.path(), &ThreadEvent {
            thread_id: id.clone(), seq: i as u64 + 1, at_ms: i as u64, event,
        }).unwrap();
    }
    let session = hisyocode_core::event_replay::replay(home.path(), &id.0).unwrap();
    let full = thread_markdown("確認", &session, false);
    let expected = ["/tmp/before.png", "確認して", "C:\\work\\notes.md", "/tmp/inline.png", "Search",
        "    結果1\n    ```\n    結果2", "cat missing", "失敗", "No such file", "/tmp/after.png", "報告"];
    let offsets: Vec<_> = expected.iter().map(|part| full.find(part).unwrap_or_else(|| panic!("missing {part}"))).collect();
    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(thread_markdown("確認", &session, true), "# 確認\n\n## ユーザー\n\n確認して\n\n## エージェント\n\n報告\n");
    assert_eq!(without_attachment_refs("添付:\n説明します"), "添付:\n説明します");
    assert_eq!(without_attachment_refs("本文\n\n添付:\n\\\\server\\share\\notes.md"), "本文");
}

#[gpui::test]
fn markdown_export_reports_the_original_conversation_after_switching(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let blocked_home = home.path().join("not-a-directory");
    std::fs::write(&blocked_home, "").unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![
            super::super::tests::session("export-a", "元の会話", TurnStatus::Completed),
            super::super::tests::session("export-b", "別の会話", TurnStatus::Completed),
        ]);
        root.desktop_services = true;
        root.term_base = Some(home.path().to_owned());
        root.list.select(1);
        root
    });
    view.update(cx, |root, cx| {
        let target = ThreadKey::of(&root.list.sessions[0]);
        assert!(root.thread_menu_items(&target).other.iter().any(|item| item.0 == "thread.exportMessages"));
        root.run_thread_menu_action(&target, "thread.exportMessages").unwrap();
        assert!(root.last_thread_export.is_none());
        assert!(!home.path().join(".hisyocode/exports").exists());
        root.drive_manual_jobs(cx);
        root.list.select(1);
    });
    cx.run_until_parked();
    let saved = view.read_with(cx, |root, _| {
        assert!(root.fill.status.as_deref().unwrap().starts_with("「元の会話」を書き出した"));
        root.last_thread_export.clone().unwrap()
    });
    assert!(std::fs::read_to_string(&saved).unwrap().starts_with("# 元の会話\n"));

    view.update(cx, |root, cx| {
        root.term_base = Some(blocked_home);
        root.dispatch("thread.export").unwrap();
        root.drive_manual_jobs(cx);
        root.list.select(0);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert!(root.last_error.as_deref().unwrap().starts_with("「別の会話」を書き出せなかった"));
        assert_eq!(root.last_thread_export.as_ref(), Some(&saved));
    });
}

#[gpui::test]
fn resume_command_uses_the_native_session_id(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![
            super::super::tests::session("h-resume", "会話", TurnStatus::Completed),
        ]);
        root.term_base = Some(home.path().to_owned());
        root
    });
    view.read_with(cx, |root, _| {
        let key = ThreadKey::of(&root.list.sessions[0]);
        let id = root.list.sessions[0].id.0.clone();
        let agent = root.list.sessions[0].agent.runtime_name().to_owned();
        hisyocode_core::event_replay::save_meta(home.path(), &hisyocode_core::event_replay::ThreadMeta {
            account_profile: None, thread_id: id.clone(), agent, cwd: None, location: None, title: None,
            native_session_id: Some("native-123".into()), model: None, parent: None, side_session: false,
        }).unwrap();
        assert_eq!(root.resume_command(&key, false, None).as_deref(), Ok("codex resume native-123"));
    });
}

#[gpui::test]
fn resume_command_carries_the_account_folder(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![
            super::super::tests::session("h-account", "会話", TurnStatus::Completed),
        ]);
        root.term_base = Some(home.path().to_owned());
        root
    });
    view.read_with(cx, |root, _| {
        let key = ThreadKey::of(&root.list.sessions[0]);
        let id = root.list.sessions[0].id.0.clone();
        let agent = root.list.sessions[0].agent.runtime_name().to_owned();
        let account = AccountHome::for_location(home.path(), &Location::Native).unwrap();
        let folder = account.create("codex", "work").unwrap().host;
        hisyocode_core::event_replay::save_meta(home.path(), &hisyocode_core::event_replay::ThreadMeta {
            account_profile: Some("work".into()), thread_id: id, agent, cwd: None, location: None, title: None,
            native_session_id: Some("native-9".into()), model: None, parent: None, side_session: false,
        }).unwrap();
        assert!(root.resumable(&key));
        let shell = |program: &str| ShellChoice {
            id: program.into(), label: program.into(), program: program.into(), args: Vec::new(), location: Location::Native,
        };
        let folder = folder.to_str().unwrap();
        const FLAGS_CMD: &str = "-c \"cli_auth_credentials_store=file\" -c \"model_provider=openai\"";
        const FLAGS: &str = "-c 'cli_auth_credentials_store=file' -c 'model_provider=openai'";
        assert_eq!(
            root.resume_command(&key, false, Some(&shell("/bin/bash"))).unwrap(),
            format!("env CODEX_HOME='{folder}' codex {FLAGS} resume native-9"),
        );
        assert_eq!(
            root.resume_command(&key, false, Some(&shell("pwsh.exe"))).unwrap(),
            format!("& {{ $o = @{{ 'CODEX_HOME' = $env:CODEX_HOME }}; $env:CODEX_HOME = '{folder}'; try {{ codex {FLAGS} resume native-9 }} finally {{ $env:CODEX_HOME = $o['CODEX_HOME'] }} }}"),
        );
        assert_eq!(
            root.resume_command(&key, false, Some(&shell("cmd.exe"))).unwrap(),
            format!("cmd /c \"set \"CODEX_HOME={folder}\" && codex {FLAGS_CMD} resume native-9\""),
        );
    });
}

#[gpui::test]
fn header_submenu_flips_with_the_measured_parent_position(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let row = super::super::tests::session("header-menu", "会話", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.prefs.right_panel.open = false;
        root
    });
    cx.simulate_resize(size(px(1750.), px(1100.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let trigger = cx.debug_bounds("thread-actions").unwrap();
    cx.simulate_click(trigger.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("thread-submenu-chevron").is_some());
    assert!(cx.debug_bounds("thread-submenu").is_none());

    let row = cx.debug_bounds("thread-menu-other").unwrap();
    cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let parent = cx.debug_bounds("thread-menu").unwrap();
    let submenu = cx.debug_bounds("thread-submenu").unwrap();
    assert_eq!(submenu.left(), parent.right() + SUBMENU_GAP);
    assert_eq!(submenu.top(), row.top());
    assert!(submenu.right() <= px(1750.));

    cx.simulate_resize(size(px(1000.), px(900.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let parent = cx.debug_bounds("thread-menu").unwrap();
    let row = cx.debug_bounds("thread-menu-other").unwrap();
    let submenu = cx.debug_bounds("thread-submenu").unwrap();
    assert!(parent.right() + SUBMENU_GAP + submenu.size.width > px(1000.));
    assert_eq!(submenu.right() + SUBMENU_GAP, parent.left());
    assert_eq!(submenu.top(), row.top().min(px(900.) - submenu.size.height));
    assert!(submenu.bottom() <= px(900.));
    assert!(submenu.left() >= px(0.));
    assert!(cx.debug_bounds("thread-submenu-chevron").is_some());
}

#[gpui::test]
fn sidebar_submenu_stays_inside_a_short_narrow_window(cx: &mut gpui::TestAppContext) {
    let mut row = super::super::tests::session("sidebar-menu", "会話", TurnStatus::Completed);
    row.cwd = Some(std::env::temp_dir());
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.sidebar.collapsed = false;
        root
    });
    cx.simulate_resize(size(px(1200.), px(800.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let trigger = cx.debug_bounds("thread-codex/sidebar-menu").unwrap();
    cx.simulate_event(gpui::MouseDownEvent {
        position: trigger.center(),
        button: gpui::MouseButton::Right,
        click_count: 1,
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let row = cx.debug_bounds("thread-menu-pr").unwrap();
    cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let parent = cx.debug_bounds("thread-menu").unwrap();
    let submenu = cx.debug_bounds("thread-submenu").unwrap();
    assert_eq!(submenu.left(), parent.right() + SUBMENU_GAP);
    assert_eq!(submenu.top(), row.top().min(px(800.) - submenu.size.height));

    let row = cx.debug_bounds("thread-menu-other").unwrap();
    cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let submenu = cx.debug_bounds("thread-submenu").unwrap();
    assert_eq!(submenu.top(), row.top().min(px(800.) - submenu.size.height));
    let viewport = size(px(480.), px(320.));
    cx.simulate_resize(viewport);
    cx.update(|window, cx| window.draw(cx).clear());
    let submenu = cx.debug_bounds("thread-submenu").unwrap();
    assert!(submenu.left() >= px(0.) && submenu.right() <= viewport.width);
    assert!(submenu.top() >= px(0.) && submenu.bottom() <= viewport.height);
    assert!(submenu.top() < cx.debug_bounds("thread-menu-other").unwrap().top());
    assert!(cx.debug_bounds("thread-submenu-chevron").is_some());
}

#[test]
fn copy_submenu_offers_title_ref_id_folder_and_links() {
    let mut row = super::super::tests::session("copy", "コピー対象", TurnStatus::Completed);
    row.cwd = Some(std::env::temp_dir());
    row.turns[0].items.push(TurnItem::AssistantMessage { text: "前の https://example.com/a".into() });
    row.turns[0].items.push(TurnItem::AssistantMessage { text: "後の https://example.com/b".into() });
    let mut root = RootView::with_sessions(vec![row]);
    let key = ThreadKey::of(&root.list.sessions[0]);
    let ids: Vec<_> = root.thread_menu_items(&key).copy.iter().map(|item| item.0).collect();
    assert_eq!(ids, ["copy.title", "copy.link", "copy.ref", "copy.id", "copy.cwd", "copy.resume", "copy.lastLink", "copy.links"]);
    assert!(root.thread_copy_text(&key, "copy.resume").unwrap().0.contains(" copy"));
    assert_eq!(root.thread_copy_text(&key, "copy.title").unwrap().0, "コピー対象");
    assert_eq!(root.thread_copy_text(&key, "copy.id").unwrap().0, "copy");
    assert_eq!(root.thread_copy_text(&key, "copy.ref").unwrap().0,
        hisyocode_core::session::thread_ref::format_mention(&key.0));
    assert_eq!(root.thread_copy_text(&key, "copy.cwd").unwrap().0, std::env::temp_dir().display().to_string());
    assert_eq!(root.thread_copy_text(&key, "copy.lastLink").unwrap().0, "https://example.com/b");
    assert_eq!(root.thread_copy_text(&key, "copy.links").unwrap().0, "https://example.com/b\nhttps://example.com/a");
    root.list.sessions[0].turns.clear();
    root.list.sessions[0].cwd = None;
    let ids: Vec<_> = root.thread_menu_items(&key).copy.iter().map(|item| item.0).collect();
    assert_eq!(ids, ["copy.title", "copy.link", "copy.ref", "copy.id", "copy.resume"]);
}

#[test]
fn context_menu_updates_the_clicked_row_and_tracks_its_state() {
    let mut row = super::super::tests::session("b", "B", TurnStatus::Completed);
    row.cwd = Some(std::env::temp_dir());
    let mut root = RootView::with_sessions(vec![
        super::super::tests::session("a", "A", TurnStatus::Completed),
        row,
    ]);
    root.list.select(0);
    let selected = root.selected_key().unwrap();
    let target = ThreadKey::of(&root.list.sessions[1]);
    root.show_thread_context(target.clone(), gpui::point(px(20.), px(30.)));
    let choices = root.thread_menu_items(&target);
    assert_eq!(choices.primary.iter().map(|item| item.0).collect::<Vec<_>>(), [
        "thread.markUnread", "thread.mute", "thread.rename", "thread.retitle", "thread.addLabel", "thread.pin", "thread.archive",
        "thread.settle", "thread.switchProvider", "thread.shareGuest", "thread.fork", "thread.forkWorktree", "thread.delegate", "thread.transfer", "thread.rollback", "thread.rollbackChoose", "thread.delete",
    ]);
    root.run_thread_menu_action(&target, "thread.markUnread").unwrap();
    assert!(root.unread.thread(&target));
    assert_eq!(root.thread_menu_items(&target).primary[0], ("thread.markRead", "既読にする"));
    root.run_thread_menu_action(&target, "thread.markRead").unwrap();
    assert!(!root.unread.thread(&target));
    assert!(choices.pr.iter().all(|item| item.0.starts_with("pr.")));
    assert!(choices.pr.iter().any(|item| item.0 == "pr.review"));
    assert!(choices.other.iter().any(|item| item.0 == "thread.export"));
    assert!(choices.primary.iter().any(|item| item.0 == "thread.settle"));
    root.run_thread_menu_action(&target, "thread.settle").unwrap();
    assert!(matches!(root.sidebar.store.threads[&target].placement, Placement::Settled { .. }));
    assert!(root.thread_menu_items(&target).primary.iter().any(|item| item.0 == "thread.unsettle"));
    root.run_thread_menu_action(&target, "thread.unsettle").unwrap();
    root.run_thread_menu_action(&target, "thread.pin").unwrap();
    assert!(root.sidebar.store.threads[&target].pin.is_some());
    assert_eq!(root.selected_key(), Some(selected));
    assert!(root.sidebar_context.is_none());
    assert!(root.thread_menu_items(&target).primary.iter().any(|item| item.0 == "thread.unpin"));
    root.run_thread_menu_action(&target, "thread.archive").unwrap();
    assert!(root.thread_menu_items(&target).primary.iter().any(|item| item.0 == "thread.unarchive"));
    root.run_thread_menu_action(&target, "thread.unarchive").unwrap();
    root.run_thread_menu_action(&target, "thread.rename").unwrap();
    assert_eq!(root.selected_key(), Some(target.clone()));
    root.type_text("変更後");
    root.dispatch("confirm").unwrap();
    assert_eq!(root.sidebar.store.threads[&target].title.as_deref(), Some("変更後"));
    let home = tempfile::tempdir().unwrap();
    root.term_base = Some(home.path().to_owned());
    root.run_thread_menu_action(&target, "thread.export").unwrap();
    let export = root.last_thread_export.as_ref().unwrap();
    assert!(std::fs::read_to_string(export).unwrap().starts_with("# 変更後\n"));
    assert!(root.last_export.is_none());
    root.run_thread_menu_action(&target, "thread.rollback").unwrap();
    root.handle_key("down").unwrap();
    assert_eq!(root.selected_key().as_ref(), Some(&target));
    assert_eq!(root.pending_confirm.take().unwrap().thread_keys, vec![target.clone()]);
    root.run_thread_menu_action(&target, "thread.delete").unwrap();
    assert!(matches!(root.sidebar.store.threads[&target].placement, Placement::Deleted { .. }));
}

#[test]
fn fork_dialog_reads_git_branches_and_handles_branch_input_and_escape() {
    let repo = git_repo();
    let mut row = super::super::tests::session("fork-dialog", "Test", TurnStatus::Completed);
    row.cwd = Some(repo.path().to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.dispatch("thread.forkChoose").unwrap();
    let dialog = root.fork_dialog.as_ref().unwrap();
    assert!(dialog.git_available && dialog.use_worktree);
    assert!(dialog.branches.contains(&"other".to_owned()));
    root.insert_input(InputField::ForkBranch, "feature-test");
    assert_eq!(root.fork_dialog.as_ref().unwrap().branch, "feature-test");
    root.set_fork_location(false);
    assert!(!root.fork_dialog.as_ref().unwrap().use_worktree);
    root.set_fork_location(true);
    assert!(root.fork_dialog.as_ref().unwrap().use_worktree);
    root.set_fork_base("other".into());
    assert_eq!(root.fork_dialog.as_ref().unwrap().base_branch.as_deref(), Some("other"));
    assert_eq!(RootView::fork_worktree_options(root.fork_dialog.as_ref().unwrap()), Some(ForkWorktreeOptions {
        branch: Some("feature-test".into()), base: Some("refs/heads/other".into()),
    }));
    root.handle_key("escape").unwrap();
    assert!(root.fork_dialog.is_none());
}

#[test]
fn fork_dialog_and_worktree_action_handle_non_git_folder() {
    let folder = tempfile::tempdir().unwrap();
    let mut row = super::super::tests::session("fork-nongit", "Test", TurnStatus::Completed);
    row.cwd = Some(folder.path().to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    assert_eq!(root.dispatch("thread.forkWorktree"), Err("Git リポジトリがありません".into()));
    root.open_fork_dialog().unwrap();
    let dialog = root.fork_dialog.as_ref().unwrap();
    assert!(!dialog.git_available);
    assert!(!dialog.use_worktree);
    assert!(root.confirm_fork_dialog().is_err());
    assert!(root.fork_dialog.is_none());
}

#[test]
fn fork_dialog_closes_on_thread_switch_and_ignores_stale_confirmation() {
    let repo = git_repo();
    let mut first = super::super::tests::session("fork-first", "First", TurnStatus::Completed);
    first.cwd = Some(repo.path().to_owned());
    first.location = Some(Location::Native);
    let mut second = super::super::tests::session("fork-second", "Second", TurnStatus::Completed);
    second.cwd = Some(repo.path().to_owned());
    second.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![first, second]);
    root.list.select(0);
    root.open_fork_dialog().unwrap();
    root.select_key(&ThreadKey("codex/fork-second".into()));
    assert!(root.fork_dialog.is_none());

    root.list.select(0);
    root.open_fork_dialog().unwrap();
    root.list.select(1);
    assert!(root.confirm_fork_dialog().is_ok());
}

#[test]
fn fork_worktree_failure_cleanup_removes_only_the_managed_path() {
    let base = tempfile::tempdir().unwrap();
    let worktree = base.path().join("worktrees/repo/fork");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join("partial"), "created").unwrap();
    cleanup_fork_worktree(&Location::Native, &worktree, base.path()).unwrap();
    assert!(!worktree.exists());
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    assert!(cleanup_fork_worktree(&Location::Native, &outside, base.path()).is_err());
    assert!(outside.exists());
}

#[test]
fn fork_worktree_starts_in_new_worktree_and_keeps_parent_cwd() {
    use hisyocode_core::agent::{FakeScript, ProviderId, StartParams};
    use hisyocode_core::session::PermissionMode;
    let repo = git_repo();
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native-fork");
    script.provider_id = Some("codex".into());
    let live = crate::live::LivePanel::fake(script);
    let parent = live.client().start(&ProviderId("codex".into()), StartParams {
        project: None,
        side_session: false, account_profile: None, cwd: repo.path().to_owned(), additional_folders: Vec::new(),
        model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
        fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
    }).unwrap();
    let mut live = live;
    live.refresh();
    let mut row = super::super::tests::session(&parent.0, "Parent", TurnStatus::Completed);
    row.turns[0].items.push(TurnItem::AssistantMessage { text: "元の返事".into() });
    row.cwd = Some(repo.path().to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = live;
    root.dispatch("thread.forkWorktree").unwrap();
    let fork = root.list.sessions.iter().find(|session| session.id.0 != parent.0).unwrap();
    let cwd = fork.cwd.as_ref().unwrap();
    assert_ne!(cwd, repo.path());
    assert!(cwd.join("README").is_file());
    assert_eq!(root.list.sessions.iter().find(|session| session.id.0 == parent.0).unwrap().cwd.as_deref(), Some(repo.path()));
    let events = root.live.supervisor_handle().unwrap().events_since(&ThreadId(fork.id.0.clone()), 0).unwrap();
    assert!(events.events.iter().any(|record| matches!(
        &record.event, hisyocode_core::agent::AgentEvent::Item { text, .. } if text == "元の返事"
    )));
}

#[test]
fn failed_fork_removes_the_worktree_created_for_that_attempt() {
    let repo = git_repo();
    let home = tempfile::tempdir().unwrap();
    let mut row = super::super::tests::session("missing-parent", "Parent", TurnStatus::Completed);
    row.cwd = Some(repo.path().to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = crate::live::LivePanel::empty();
    assert!(root.dispatch("thread.forkWorktree").is_err());
    let managed = home.path().join(".hisyocode/worktrees");
    assert!(!managed.exists() || std::fs::read_dir(managed).unwrap().all(|repo| {
        std::fs::read_dir(repo.unwrap().path()).unwrap().next().is_none()
    }));
}

#[test]
fn failed_fork_preserves_reused_worktree_and_untracked_files() {
    let repo = git_repo();
    let home = tempfile::tempdir().unwrap();
    let base = home.path().join(".hisyocode");
    let (worktree, _, created) = hisyocode_core::agent::delegate::prepare_worktree_in_checked(
        &base, &Location::Native, repo.path(), "Parent", Some("already-there".into()), None,
    ).unwrap();
    assert!(created);
    std::fs::write(worktree.join("keep.txt"), "keep").unwrap();
    let mut row = super::super::tests::session("missing-parent", "Parent", TurnStatus::Completed);
    row.cwd = Some(repo.path().to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = crate::live::LivePanel::empty();
    assert!(root.fork_thread_with_options(Some(ForkWorktreeOptions {
        branch: Some("already-there".into()), base: None,
    })).is_err());
    assert!(worktree.is_dir());
    assert_eq!(std::fs::read_to_string(worktree.join("keep.txt")).unwrap(), "keep");
}

#[test]
fn failed_fork_worktree_setup_keeps_failure_log_and_removes_new_worktree() {
    let repo = git_repo();
    let home = tempfile::tempdir().unwrap();
    let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), Location::Native).unwrap();
    hisyocode_core::project::project_actions::add(repo.path(), "失敗", "sh", vec!["-c".into(), "exit 7".into()]).unwrap();
    let action = hisyocode_core::project::project_actions::load(repo.path()).actions.into_iter().next().unwrap();
    hisyocode_core::project::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
    hisyocode_core::project::project_actions::set_permission(home.path(), &project, true).unwrap();
    let mut row = super::super::tests::session("missing-parent", "Parent", TurnStatus::Completed);
    row.cwd = Some(repo.path().to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = crate::live::LivePanel::empty();
    assert!(root.dispatch("thread.forkWorktree").is_err());
    let failure = root.last_worktree_setup_failure.as_ref().unwrap();
    let log_path = failure.log_path.clone().unwrap();
    assert!(log_path.is_file());
    assert!(!failure.worktree_path.exists());
    root.dispatch("worktree.openSetupError").unwrap();
    assert!(log_path.is_file());
}

#[test]
fn failed_fork_worktree_setup_from_subfolder_removes_root_and_keeps_log() {
    let repo = git_repo();
    let sub = repo.path().join("packages/app");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("tracked"), "tracked").unwrap();
    for args in [&["add", "packages/app"][..], &["commit", "-qm", "add subfolder"][..]] {
        assert!(std::process::Command::new("git").current_dir(repo.path()).args(args).status().unwrap().success());
    }
    let home = tempfile::tempdir().unwrap();
    let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), Location::Native).unwrap();
    let action = hisyocode_core::project::project_actions::add(
        repo.path(), "準備エラー", "sh", vec!["-c".into(), "touch partial; echo setup-broken >&2; exit 7".into()],
    ).unwrap();
    hisyocode_core::project::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
    hisyocode_core::project::project_actions::set_permission(home.path(), &project, true).unwrap();
    let mut row = super::super::tests::session("fork-subfolder", "Parent", TurnStatus::Completed);
    row.cwd = Some(sub);
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = crate::live::LivePanel::empty();

    let branch = "fork-subfolder-test";
    let error = root.fork_thread_with_options(Some(ForkWorktreeOptions {
        branch: Some(branch.into()), base: None,
    })).unwrap_err();
    let failure = root.last_worktree_setup_failure.as_ref().unwrap();
    assert_eq!(error, failure.summary);
    assert_eq!(failure.exit_code, Some(7));
    let expected = hisyocode_core::git::worktrees::worktree_path(
        &home.path().join(".hisyocode"), &hisyocode_core::git::worktrees::repo_name(repo.path()).unwrap(), branch,
    ).unwrap();
    assert_eq!(failure.worktree_path, expected);
    assert!(!expected.exists());
    let log = std::fs::read_to_string(failure.log_path.as_ref().unwrap()).unwrap();
    assert!(log.lines().any(|line| line == format!("cwd: {}", expected.display())));
    assert!(log.contains("stderr:\nsetup-broken"));
    root.dispatch("worktree.openSetupError").unwrap();
}

#[test]
fn delegate_worktree_setup_failure_can_be_opened_from_palette() {
    use hisyocode_core::agent::FakeScript;
    use hisyocode_core::session::PermissionMode;
    let repo = git_repo();
    let home = tempfile::tempdir().unwrap();
    let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), Location::Native).unwrap();
    let action = hisyocode_core::project::project_actions::add(
        repo.path(), "子スレッドの準備エラー", "sh", vec!["-c".into(), "exit 7".into()],
    ).unwrap();
    hisyocode_core::project::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
    hisyocode_core::project::project_actions::set_permission(home.path(), &project, true).unwrap();
    let mut script = FakeScript::new("native-delegate");
    script.provider_id = Some("codex".into());
    let mut live = crate::live::LivePanel::fake(script);
    let parent = live.client().start(&ProviderId("codex".into()), StartParams {
        project: None,
        side_session: false, account_profile: None, cwd: repo.path().to_owned(), additional_folders: Vec::new(),
        model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
        fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
    }).unwrap();
    live.refresh();
    let mut row = super::super::tests::session(&parent.0, "Parent", TurnStatus::Completed);
    row.cwd = Some(repo.path().to_owned());
    row.location = Some(Location::Native);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = live;
    root.composer.draft = "codex wt=delegate-setup-test task".into();

    let error = root.dispatch("thread.delegate").unwrap_err();
    let failure = root.last_worktree_setup_failure.as_ref().unwrap();
    assert_eq!(error, failure.summary);
    assert_eq!(failure.exit_code, Some(7));
    assert!(failure.log_path.as_ref().unwrap().is_file());
    root.dispatch("worktree.openSetupError").unwrap();
    assert!(root.file_preview_visible());
}
