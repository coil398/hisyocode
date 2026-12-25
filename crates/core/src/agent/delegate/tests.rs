use super::*;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn scripted(outcome: TurnOutcome, status: super::super::RunStatus) -> super::super::FakeScript {
    let mut script = super::super::FakeScript::new("fake");
    script.after_start = vec![
        AgentEvent::TurnStarted { turn_id: "turn-1".into() },
        AgentEvent::Item { turn_id: "turn-1".into(), item_id: "answer".into(), phase: ItemPhase::Completed, kind: ItemKind::AgentMessage, text: "child answer".into(), exit_code: None, outcome: None },
        AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome },
        AgentEvent::Status { status },
    ];
    script
}

fn start_parent(sup: &Supervisor) -> ThreadId {
    sup.start(&ProviderId("fake".into()), StartParams { project: None, side_session: false, account_profile: None, cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native }).unwrap()
}

#[test]
fn delegate_saved_first_reply_uses_the_contiguous_live_tail_before_it_is_persisted() {
    let home = tempfile::tempdir().unwrap();
    let script = scripted(TurnOutcome::Completed, super::super::RunStatus::Idle);
    let sup = Supervisor::new(vec![Arc::new(super::super::FakeAdapter::new(script))]);
    let child = start_parent(&sup);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let events = loop {
        let window = sup.events_since(&child, 0).unwrap();
        if window.events.iter().any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. })) {
            break window.events;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    };
    for event in events.iter().take_while(|event| !matches!(event.event, AgentEvent::TurnCompleted { .. })) {
        crate::events::append(home.path(), event).unwrap();
    }
    assert_eq!(saved_first_reply(home.path(), &child, None), None);
    assert_eq!(
        saved_first_reply(home.path(), &child, Some(&sup)),
        Some(FirstReplyResult::Completed("child answer".into())),
    );
}

#[test]
fn delegate_accounts_follow_provider_and_execution_location() {
    let home = tempfile::tempdir().unwrap();
    let sup = Supervisor::new(vec![Arc::new(super::super::FakeAdapter::new(super::super::FakeScript::new("parent")))]);
    let (_, mut params, _) = sup.start_meta(&start_parent(&sup)).unwrap();
    let wsl = Location::Wsl { distro: "TestDistro".into() };
    params.location = wsl.clone();
    params.account_profile = Some("remote-work".into());
    let claude = ProviderId("claude".into());
    let codex = ProviderId("codex".into());
    let accounts = crate::providers::account_profiles::AccountHome::for_location(home.path(), &Location::Native).unwrap();
    accounts.create("claude", "local-work").unwrap();
    crate::providers::account_profiles::remember_claude(home.path(), &Location::Native, Some("local-work")).unwrap();

    assert_eq!(delegated_account(home.path(), &claude, &wsl, Some((&claude, &params))).as_deref(), Some("remote-work"));
    assert_eq!(delegated_account(home.path(), &claude, &Location::Native, Some((&claude, &params))).as_deref(), Some("local-work"));
    assert_eq!(delegated_account(home.path(), &codex, &Location::Native, Some((&codex, &params))), None);
    assert_eq!(delegated_account(home.path(), &codex, &wsl, Some((&claude, &params))), None);
    params.location = Location::Native;
    assert_eq!(delegated_account(home.path(), &claude, &Location::Native, Some((&codex, &params))), None);
}

fn saved_link(id: usize) -> RemoteDelegation {
    use crate::threads::ThreadKey;
    RemoteDelegation {
        parent_key: ThreadKey("codex/parent".into()),
        parent_remote: None,
        parent_thread: ThreadId("parent".into()),
        child_key: ThreadKey(format!("@peer:child-{id}")),
        child_remote: Some("peer".into()),
        child_thread: ThreadId(format!("child-{id}")),
        target_label: "Peer".into(),
        launch_route: None,
        provider: ProviderId("claude".into()),
        model: Some("test-model".into()),
        cwd: "/repo".into(),
        branch: None,
        created_at: id as u64,
        delivered: id != 0,
        work_split_attempt: None,
    }
}

#[test]
fn remote_delegation_history_prunes_only_delivered_inactive_links() {
    let home = tempfile::tempdir().unwrap();
    let file = delegation_file(home.path());
    assert!(remote_delegations(home.path()).unwrap().is_empty());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, serde_json::to_vec(&(0..REMOTE_DELEGATION_LIMIT + 2).map(saved_link).collect::<Vec<_>>()).unwrap()).unwrap();
    let mut latest = saved_link(REMOTE_DELEGATION_LIMIT + 1);
    latest.branch = Some("new-branch".into());
    let inactive = std::collections::BTreeSet::from([
        saved_link(0).child_key, saved_link(2).child_key, saved_link(REMOTE_DELEGATION_LIMIT).child_key,
    ]);
    latest.delivered = false;
    save_remote_delegation(home.path(), latest.clone(), &inactive).unwrap();
    let links = remote_delegations(home.path()).unwrap();
    assert_eq!(links.len(), REMOTE_DELEGATION_LIMIT);
    assert_eq!(links.first().unwrap().created_at, 0);
    assert_eq!(links[1].created_at, 1);
    assert_eq!(links.last().unwrap().branch, latest.branch);
    assert!(links.iter().all(|link| link.created_at != 2 && link.created_at != REMOTE_DELEGATION_LIMIT as u64));
    assert!(links.last().unwrap().delivered);
    mark_remote_delegation_delivered(home.path(), &saved_link(0).child_key).unwrap();
    assert!(remote_delegations(home.path()).unwrap()[0].delivered);
    assert_eq!(links.iter().filter(|link| link.child_key == latest.child_key).count(), 1);
}

#[test]
fn remote_delegation_lease_merges_concurrent_writes_and_delivery() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path();
    let file = delegation_file(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut legacy = serde_json::to_value(saved_link(0)).unwrap();
    legacy.as_object_mut().unwrap().remove("delivered");
    std::fs::write(&file, serde_json::to_vec(&vec![legacy]).unwrap()).unwrap();
    assert!(!remote_delegations(path).unwrap()[0].delivered);

    let writers = std::sync::Barrier::new(9);
    std::thread::scope(|scope| {
        for id in 1..=8 {
            let writers = &writers;
            scope.spawn(move || {
                writers.wait();
                save_remote_delegation(path, saved_link(id), &Default::default()).unwrap();
            });
        }
        writers.wait();
        mark_remote_delegation_delivered(path, &saved_link(0).child_key).unwrap();
    });
    let links = remote_delegations(path).unwrap();
    assert_eq!(links.iter().map(|link| link.created_at).collect::<Vec<_>>(), (0..=8).collect::<Vec<_>>());
    assert!(links[0].delivered);
    assert!(file.with_extension("lease").is_file());
}

fn wait_send(adapter: &super::super::FakeAdapter, contains: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(text) = adapter.calls().into_iter().find_map(|op| match op { super::super::fake::FakeOp::Send(text) if text.contains(contains) => Some(text), _ => None }) { return text; }
        assert!(std::time::Instant::now() < deadline, "parent did not receive result");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sends_child_result_to_idle_parent_and_keeps_initial_prompt() {
    let adapter = Arc::new(super::super::FakeAdapter::new(scripted(TurnOutcome::Completed, super::super::RunStatus::Idle)));
    let sup = Supervisor::new(vec![adapter.clone()]); let parent = start_parent(&sup);
    let out = delegate(&sup, DelegateRequest { parent: parent.clone(), provider: ProviderId("fake".into()), task: "fix it".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }).unwrap();
    assert_eq!(adapter.calls().iter().filter_map(|op| match op { super::super::fake::FakeOp::StartPrompt(text) => Some(text.as_str()), _ => None }).last(), Some("fix it"));
    assert!(wait_send(&adapter, "子スレッド（fake /").contains("child answer"));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!sup.list().iter().find(|t| t.thread_id == parent).unwrap().status.is_exited());
    sup.send(&parent, "again").unwrap();
    assert_ne!(out.child.0, "");
}

#[test]
fn waits_for_running_parent_to_become_idle() {
    use super::super::{fake::FakeOp, RunStatus};

    let mut script = scripted(TurnOutcome::Completed, RunStatus::Running);
    script.rules.push(super::super::FakeRule { text: "release".into(), events: vec![AgentEvent::Status { status: RunStatus::Idle }] });
    let adapter = Arc::new(super::super::FakeAdapter::new(script));
    let sup = Supervisor::new(vec![adapter.clone()]);
    let deadline = Duration::from_secs(5);
    let (events_tx, events_rx) = mpsc::channel();
    let sub = sup.subscribe(Arc::new(move |event| {
        let _ = events_tx.send(event.clone());
    }));
    let parent = start_parent(&sup);
    let running = std::iter::from_fn(|| events_rx.recv_timeout(deadline).ok()).any(|event| {
        event.thread_id == parent && matches!(event.event, AgentEvent::Status { status: RunStatus::Running })
    });
    assert!(running, "parent did not start running");

    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let mut release_rx = Some(release_rx);
    delegate_with_wait(&std::env::temp_dir(), &sup, DelegateRequest { parent: parent.clone(), provider: ProviderId("fake".into()), task: "task".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }, move |rx| {
        if let Some(release) = release_rx.take() {
            waiting_tx.send(()).unwrap();
            release.recv_timeout(deadline).unwrap();
        }
        rx.recv_timeout(deadline).is_ok()
    }).unwrap();
    waiting_rx.recv_timeout(deadline).expect("delegate did not wait for parent");
    assert!(!adapter.calls().iter().any(|op| matches!(op, FakeOp::Send(text) if text.starts_with("子スレッド"))));
    sup.send(&parent, "release").unwrap();
    release_tx.send(()).unwrap();
    loop {
        let event = events_rx.recv_timeout(deadline).expect("parent did not receive result");
        if event.thread_id == parent {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = event.event {
                if text.starts_with("子スレッド（fake /") {
                    assert!(text.contains("child answer"));
                    break;
                }
            }
        }
    }
    sup.unsubscribe(sub);
}

#[test]
fn sends_failed_child_result() {
    let adapter = Arc::new(super::super::FakeAdapter::new(scripted(TurnOutcome::Failed { message: "broken".into() }, super::super::RunStatus::Idle)));
    let sup = Supervisor::new(vec![adapter.clone()]); let parent = start_parent(&sup);
    delegate(&sup, DelegateRequest { parent, provider: ProviderId("fake".into()), task: "task".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }).unwrap();
    assert_eq!(wait_send(&adapter, "子スレッドが失敗"), "子スレッドが失敗: broken");
}

#[test]
fn worktree_branch_uses_task_slug_and_unique_suffix() {
    let path = std::env::temp_dir().join(format!("hisyocode-delegate-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&path).unwrap();
    let git = |args: &[&str]| crate::sys::cmd("git").current_dir(&path).args(args).output().unwrap();
    assert!(git(&["init", "-q"]).status.success());
    git(&["config", "user.email", "test@example.com"]); git(&["config", "user.name", "Test"]);
    std::fs::write(path.join("README"), "test").unwrap(); git(&["add", "README"]); assert!(git(&["commit", "-qm", "init"]).status.success());
    let slug = crate::generate::branch_name("Fix the parser").unwrap();
    let first = format!("hisyocode/{slug}");
    assert_eq!(unique_branch(&path, &first), first);
    assert!(git(&["branch", &first]).status.success());
    assert_eq!(unique_branch(&path, &first), format!("{first}-1"));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn worktree_setup_runs_only_for_a_new_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| crate::sys::cmd("git").args(args).output().unwrap();
    assert!(git(&["-C", repo.to_str().unwrap(), "init", "-q", "-b", "main"]).status.success());
    assert!(git(&["-C", repo.to_str().unwrap(), "-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "-qm", "initial", "--allow-empty"]).status.success());
    std::fs::write(repo.join(".worktreeinclude"), "included.txt\n").unwrap();
    std::fs::write(repo.join("included.txt"), "copied").unwrap();
    let action = crate::project::project_actions::add(&repo, "mark", "sh", vec!["-c".into(), "touch action-ran".into()]).unwrap();
    crate::project::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
    let source = ProjectDirectory::new(&repo, Location::Native).unwrap();
    crate::project::project_actions::set_permission(tmp.path(), &source, true).unwrap();

    let (worktree, _, created, report) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &repo, "task", Some("issue-61-test".into()), None).unwrap();
    assert!(created);
    assert_eq!(report.setup.unwrap().copied_files, vec![PathBuf::from("included.txt")]);
    assert!(worktree.join("action-ran").exists());
    std::fs::remove_file(worktree.join("action-ran")).unwrap();
    std::fs::remove_file(worktree.join("included.txt")).unwrap();

    let (reused, _, created, report) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &repo, "task", Some("issue-61-test".into()), None).unwrap();
    assert!(!created);
    assert!(report.setup.is_none());
    assert!(!reused.join("action-ran").exists());
    assert!(!reused.join("included.txt").exists());
}

#[test]
fn setup_from_linked_worktree_uses_main_checkout_includes_and_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo"); std::fs::create_dir_all(&repo).unwrap();
    let git = |cwd: &Path, args: &[&str]| crate::sys::cmd("git").args(["-C", cwd.to_str().unwrap()]).args(args).output().unwrap();
    assert!(git(&repo, &["init", "-q", "-b", "main"]).status.success());
    assert!(git(&repo, &["config", "user.name", "Test"]).status.success()); assert!(git(&repo, &["config", "user.email", "test@example.org"]).status.success());
    std::fs::write(repo.join("tracked"), "tracked").unwrap(); assert!(git(&repo, &["add", "tracked"]).status.success()); assert!(git(&repo, &["commit", "-qm", "init"]).status.success());
    std::fs::write(repo.join(".worktreeinclude"), "included.txt\n").unwrap(); std::fs::write(repo.join("included.txt"), "included").unwrap();
    let action = crate::project::project_actions::add(&repo, "main-action", "sh", vec!["-c".into(), "touch main-action-ran".into()]).unwrap();
    crate::project::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
    let source = ProjectDirectory::new(&repo, Location::Native).unwrap(); crate::project::project_actions::set_permission(tmp.path(), &source, true).unwrap();
    let linked = crate::git::worktrees::create_worktree(&repo, "linked", &tmp.path().join(".hisyocode")).unwrap();
    let (new, _, _, report) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &linked, "task", Some("from-linked".into()), None).unwrap();
    assert!(report.setup.unwrap().copied_files.contains(&PathBuf::from("included.txt")));
    assert_eq!(std::fs::read_to_string(new.join("included.txt")).unwrap(), "included");
    assert!(new.join("main-action-ran").exists());
}

fn monorepo(home: &Path) -> (PathBuf, PathBuf) {
    let repo = home.join("repo");
    let sub = repo.join("packages/app");
    std::fs::create_dir_all(&sub).unwrap();
    let git = |args: &[&str]| crate::sys::cmd("git").args(["-C", repo.to_str().unwrap()]).args(args).output().unwrap();
    assert!(git(&["init", "-q", "-b", "main"]).status.success());
    assert!(git(&["config", "user.name", "Test"]).status.success()); assert!(git(&["config", "user.email", "test@example.org"]).status.success());
    std::fs::write(sub.join("tracked"), "tracked").unwrap(); assert!(git(&["add", "."]).status.success()); assert!(git(&["commit", "-qm", "init"]).status.success());
    (repo, sub)
}

#[test]
fn setup_from_monorepo_subfolder_uses_its_action_and_permission_and_target() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, sub) = monorepo(tmp.path());
    let (program, args) = if cfg!(windows) {
        ("cmd", vec!["/C".into(), "cd > action-cwd".into()])
    } else {
        ("sh", vec!["-c".into(), "pwd > action-cwd".into()])
    };
    let action = crate::project::project_actions::add(&sub, "sub-action", program, args).unwrap();
    crate::project::project_actions::set_when(&sub, &action.id, Some("worktree")).unwrap();
    let source = ProjectDirectory::new(&sub, Location::Native).unwrap(); crate::project::project_actions::set_permission(tmp.path(), &source, true).unwrap();
    let (new, _, _, _) = prepare_worktree_with_setup_in(tmp.path(), &Location::Native, &sub, "task", Some("from-subfolder".into()), None).unwrap();
    let target = new.join("packages/app");
    let actual = std::fs::read_to_string(target.join("action-cwd")).unwrap();
    let actual = actual.trim();
    let actual = std::fs::canonicalize(actual).unwrap_or_else(|_| actual.into());
    let expected = std::fs::canonicalize(&target).unwrap_or(target);
    assert_eq!(actual, expected);
}

#[cfg(unix)]
#[test]
fn setup_through_repo_and_subfolder_symlinks_copies_includes_and_runs_action() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let (repo, sub) = monorepo(tmp.path());
    let repo_link = tmp.path().join("repo-link");
    let sub_link = tmp.path().join("sub-link");
    symlink(&repo, &repo_link).unwrap();
    symlink(&sub, &sub_link).unwrap();
    std::fs::write(repo.join(".worktreeinclude"), "root-only.txt\n").unwrap();
    std::fs::write(repo.join("root-only.txt"), "root").unwrap();
    std::fs::write(sub.join(".worktreeinclude"), "sub-only.txt\n").unwrap();
    std::fs::write(sub.join("sub-only.txt"), "subfolder").unwrap();
    let action = crate::project::project_actions::add(&sub, "sub-action", "sh", vec!["-c".into(), "cat sub-only.txt > action-ran".into()]).unwrap();
    crate::project::project_actions::set_when(&sub, &action.id, Some("worktree")).unwrap();
    let source = ProjectDirectory::new(&sub, Location::Native).unwrap();
    crate::project::project_actions::set_permission(tmp.path(), &source, true).unwrap();

    for (cwd, branch) in [(repo_link.join("packages/app"), "via-repo"), (sub_link, "via-subfolder")] {
        let (worktree, _, created, report) = prepare_worktree_with_setup_in(
            tmp.path(), &Location::Native, &cwd, "task", Some(branch.into()), None,
        ).unwrap();
        assert!(created);
        assert_eq!(report.setup.unwrap().ran_actions.len(), 1);
        assert_eq!(std::fs::read_to_string(worktree.join("root-only.txt")).unwrap(), "root");
        let target = worktree.join("packages/app");
        assert_eq!(std::fs::read_to_string(target.join("sub-only.txt")).unwrap(), "subfolder");
        assert_eq!(std::fs::read_to_string(target.join("action-ran")).unwrap(), "subfolder");
        assert!(!worktree.join("sub-only.txt").exists());
    }
}

#[test]
fn delegate_failed_launch_removes_only_new_worktree_and_branch() {
    let home = tempfile::tempdir().unwrap();
    let (repo, _) = monorepo(home.path());
    let sup = Supervisor::new(vec![Arc::new(super::super::FakeAdapter::new(super::super::FakeScript::new("parent")))]);
    let parent = start_parent(&sup);
    let git = |args: &[&str]| crate::sys::cmd("git").current_dir(&repo).args(args).output().unwrap();
    assert!(git(&["branch", "existing"]).status.success());
    for branch in ["new-launch", "existing"] {
        let request = DelegateRequest {
            parent: parent.clone(), provider: ProviderId("missing".into()), task: "launch".into(),
            model: None, location: Location::Native, cwd: repo.clone(),
            worktree: Some(WorktreeChoice { branch: Some(branch.into()) }),
        };
        let error = delegate_detailed_in(home.path(), &sup, request).unwrap_err().to_string();
        assert!(!error.contains("後始末"), "{error}");
        let trees = git(&["worktree", "list", "--porcelain"]);
        assert_eq!(String::from_utf8_lossy(&trees.stdout).matches("worktree ").count(), 1);
        assert_eq!(git(&["show-ref", "--verify", &format!("refs/heads/{branch}")]).status.success(), branch == "existing");
    }
}

#[test]
fn delegate_detailed_in_returns_worktree_setup_failure_with_log() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, _) = monorepo(tmp.path());
    let action = crate::project::project_actions::add(&repo, "fail setup", "sh", vec!["-c".into(), "echo setup-broken >&2; exit 7".into()]).unwrap();
    crate::project::project_actions::set_when(&repo, &action.id, Some("worktree")).unwrap();
    let source = ProjectDirectory::new(&repo, Location::Native).unwrap();
    crate::project::project_actions::set_permission(tmp.path(), &source, true).unwrap();
    let adapter = Arc::new(super::super::FakeAdapter::new(super::super::FakeScript::new("fake")));
    let sup = Supervisor::new(vec![adapter]);
    let parent = start_parent(&sup);
    let error = delegate_detailed_in(tmp.path(), &sup, DelegateRequest {
        parent, provider: ProviderId("fake".into()), task: "task".into(), model: None,
        location: Location::Native, cwd: repo, worktree: Some(WorktreeChoice { branch: Some("fail-setup".into()) }),
    }).unwrap_err();
    let DelegateError::WorktreeSetup(failure) = error else { panic!("unexpected error: {error:?}") };
    assert_eq!(failure.exit_code, Some(7));
    assert!(!failure.worktree_path.exists());
    let log = failure.log_path.unwrap();
    assert!(log.starts_with(tmp.path().join(".hisyocode/worktree-setup")));
    assert!(std::fs::read_to_string(log).unwrap().contains("stderr:\nsetup-broken"));
    assert_eq!(sup.list().len(), 1);
}

#[test]
fn wsl_reuse_checks_the_git_directory_and_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = ["source", "dest", "other"].map(|name| tmp.path().join(name));
    let [source, dest, other] = paths.each_ref().map(|path| path.to_str().unwrap());
    let git = |args: &[&str]| {
        let output = crate::sys::cmd("git").args(args).output().unwrap();
        if output.status.success() {
            Ok(String::from_utf8(output.stdout).unwrap().trim_end().to_string())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    };
    for dir in [source, other] {
        git(&["init", "-q", "-b", "main", dir]).unwrap();
        git(&["-C", dir, "-c", "user.name=Test", "-c", "user.email=test@example.org",
            "-c", "commit.gpgsign=false", "commit", "-qm", "initial", "--allow-empty"]).unwrap();
    }
    git(&["-C", source, "worktree", "add", "-b", "task", dest]).unwrap();
    check_wsl_worktree(source, dest, "task", git).unwrap();
    assert!(check_wsl_worktree(source, dest, "main", git).is_err());
    assert!(check_wsl_worktree(other, dest, "task", git).is_err());
    let subdir = paths[1].join("nested");
    std::fs::create_dir(&subdir).unwrap();
    assert!(check_wsl_worktree(source, subdir.to_str().unwrap(), "task", git).is_err());
}

#[test]
fn child_worktree_removal_rechecks_changes_and_keeps_the_branch() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().join(".hisyocode");
    let repo = ProjectDirectory::new(&fixture.path().join("parent repo"), Location::Native).unwrap();
    std::fs::create_dir(&repo.cwd).unwrap();
    git(&repo, &["init", "-q"]).unwrap();
    let commit = |project: &ProjectDirectory| {
        git(project, &[
            "-c", "core.hooksPath=.", "-c", "user.email=test@example.com", "-c", "user.name=Test",
            "commit", "-qm", "fixture",
        ]).unwrap();
    };
    std::fs::write(repo.cwd.join("file"), "initial").unwrap();
    std::fs::write(repo.cwd.join(".gitignore"), "ignored\n").unwrap();
    git(&repo, &["add", "file", ".gitignore"]).unwrap();
    commit(&repo);
    let path = crate::git::worktrees::create_worktree(&repo.cwd, "hisyocode/child", &base).unwrap();
    let child = ProjectDirectory::new(&path, Location::Native).unwrap();
    let status = || read_child_worktree(&child, &base).unwrap().unwrap().0;
    assert!(is_child_worktree_path(&child.cwd));
    assert_eq!(status().branch.as_deref(), Some("hisyocode/child"));
    assert!(!status().dirty);

    std::fs::write(path.join("file"), "edited").unwrap();
    let assert_preserved = |name: &str, content: &str| {
        assert!(status().dirty);
        assert_eq!(remove_child_worktree_in(&child, &base).unwrap_err(), "未コミットのファイルがある");
        assert_eq!(std::fs::read_to_string(path.join(name)).unwrap(), content);
    };
    assert_preserved("file", "edited");
    git(&child, &["add", "file"]).unwrap();
    assert_preserved("file", "edited");
    commit(&child);
    std::fs::write(path.join("untracked"), "keep").unwrap();
    assert_preserved("untracked", "keep");
    std::fs::remove_file(path.join("untracked")).unwrap();
    std::fs::write(path.join("ignored"), "build output").unwrap();
    assert!(!status().dirty);

    let head = git(&child, &["rev-parse", "HEAD"]).unwrap();
    remove_child_worktree_in(&child, &base).unwrap();
    assert!(!path.exists());
    assert!(read_child_worktree(&child, &base).unwrap().is_none());
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/hisyocode/child"]).unwrap(), head);
    assert_eq!(std::fs::read_to_string(repo.cwd.join("file")).unwrap(), "initial");
}

#[test]
fn child_worktree_removal_rejects_an_ordinary_repo_at_a_managed_path() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().join(".hisyocode");
    let path = base.join("worktrees").join("project").join("ordinary");
    std::fs::create_dir_all(&path).unwrap();
    let repo = ProjectDirectory::new(&path, Location::Native).unwrap();
    git(&repo, &["init", "-q"]).unwrap();
    assert!(is_child_worktree_path(&path));
    assert!(remove_child_worktree_in(&repo, &base).is_err());
    assert!(path.join(".git").is_dir());
}

#[test]
fn wsl_worktree_argv_and_destination_are_linux_paths() {
    assert_eq!(
        wsl_git_argv("Ubuntu", &["-C", "/home/me/repo", "rev-parse", "--show-toplevel"]),
        ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "rev-parse", "--show-toplevel"]
    );
    assert_eq!(
        wsl_show_ref_argv("Ubuntu", "/home/me/repo", "hisyocode/task"),
        ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "show-ref", "--verify", "--quiet", "refs/heads/hisyocode/task"]
    );
    assert_eq!(
        wsl_worktree_add_argv("Ubuntu", "/home/me/repo", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task", true),
        ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "worktree", "add", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task"]
    );
    assert_eq!(
        wsl_worktree_add_argv("Ubuntu", "/home/me/repo", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task", false),
        ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "worktree", "add", "-b", "hisyocode/task", "/home/me/.hisyocode/worktrees/repo/hisyocode-task"]
    );
    assert_eq!(
        wsl_worktree_path("/home/me", Path::new("/work/repo"), "hisyocode/task-1").unwrap(),
        PathBuf::from("/home/me/.hisyocode/worktrees/repo/hisyocode-task-1")
    );
}
