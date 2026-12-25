use super::*;
use hisyocode_core::agent::{
    AgentEvent, FakeScript, ItemKind, ItemPhase, RunStatus, TurnOutcome,
};

fn parent_session(home: &std::path::Path) -> Session {
    let mut parent =
        super::super::tests::session("split-parent", "Parent", TurnStatus::Completed);
    parent.cwd = Some(home.to_owned());
    parent
}

fn editing_root(home: &std::path::Path) -> RootView {
    let parent = parent_session(home);
    let key = ThreadKey::of(&parent);
    let mut root = RootView::with_sessions(vec![parent]);
    root.set_worktree_test_home(home);
    root.select_key(&key);
    root
}

fn assignment(order: u32) -> Assignment {
    Assignment {
        title: "Review".into(),
        task: "Review the request".into(),
        provider: ProviderId("codex".into()),
        model: None,
        remote: None,
        folder: None,
        order,
    }
}

#[test]
fn work_split_never_prefills_question_answers() {
    use hisyocode_core::agent::{ApprovalKind, ApprovalRequest, InputQuestion};
    let home = tempfile::tempdir().unwrap();
    for is_secret in [false, true] {
        let mut script = FakeScript::new("split-question");
        script.provider_id = Some("codex".into());
        script.after_start = vec![AgentEvent::Approval {
            request: ApprovalRequest {
                id: "question".into(),
                turn_id: "turn".into(),
                item_id: None,
                kind: ApprovalKind::UserInput {
                    prompt: "enter value".into(),
                    questions: vec![InputQuestion {
                        id: "value".into(),
                        header: String::new(),
                        question: "enter value".into(),
                        options: Vec::new(),
                        is_secret,
                        is_other: true,
                        multi_select: false,
                    }],
                },
                detail: None,
                reason: None,
                diff: None,
            },
        }];
        let mut live = LivePanel::fake(script);
        live.cwd = home.path().display().to_string();
        let thread = live.start().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while live.pending.is_empty() {
            assert!(Instant::now() < until, "question did not arrive");
            live.refresh();
            std::thread::yield_now();
        }
        let mut parent = parent_session(home.path());
        parent.id = hisyocode_core::session::SessionId(thread.0);
        let key = ThreadKey::of(&parent);
        let mut root = RootView::with_sessions(vec![parent]);
        root.set_worktree_test_home(home.path());
        root.live = live;
        root.select_key(&key);
        root.composer.set_draft("private answer");
        assert_eq!(root.composer_secret(), is_secret);
        assert!(root.composer_answers_question());
        root.open_work_split(None).unwrap();
        assert_eq!(
            root.work_splits
                .editor
                .as_ref()
                .unwrap()
                .text(Field::Request),
            ""
        );
    }
    let mut root = editing_root(home.path());
    root.composer.set_draft("ordinary draft");
    root.open_work_split(None).unwrap();
    assert_eq!(
        root.work_splits
            .editor
            .as_ref()
            .unwrap()
            .text(Field::Request),
        "ordinary draft"
    );
}

#[gpui::test]
fn work_split_proposal_wait_disables_edits_and_ime(cx: &mut gpui::TestAppContext) {
    use gpui::EntityInputHandler;

    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = editing_root(home.path());
        root.open_work_split(None).unwrap();
        root.insert_input(InputField::WorkSplit(Field::Request), "🙂末尾");
        root.work_splits.editor.as_mut().unwrap().proposal = true;
        root
    });
    cx.update(|window, cx| {
        view.update(cx, |root, cx| {
            root.ensure_focus(cx).focus(window);
            let field = InputField::WorkSplit(Field::Request);
            root.type_text("追記");
            root.on_text_edit_key("backspace", window, cx);
            root.on_text_edit_key("delete", window, cx);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("paste".into()));
            root.text_edit_action(field, super::super::text_input::EditMenuAction::Paste, cx);
            root.replace_and_mark_text_in_range(None, "候補", Some(2..2), window, cx);
            root.replace_text_in_range(None, "確定", window, cx);
            assert!(root.selected_text_range(false, window, cx).is_none());
            assert!(root.marked_text_range(window, cx).is_none());
            assert!(root.text_for_range(0..99, &mut None, window, cx).is_none());
            assert!(!root.apply_text_history(field, false));
            let editor = root.work_splits.editor.as_mut().unwrap();
            assert_eq!(editor.text(Field::Request), "🙂末尾");
            editor.proposal = false;
            assert_eq!(
                root.selected_text_range(false, window, cx).unwrap().range,
                4..4
            );
            assert!(root.apply_text_history(field, false));
            assert_eq!(
                root.work_splits
                    .editor
                    .as_ref()
                    .unwrap()
                    .text(Field::Request),
                ""
            );
        });
    });
}

#[test]
fn work_split_history_tracks_the_plan_and_the_surviving_step() {
    let home = tempfile::tempdir().unwrap();
    let mut root = editing_root(home.path());
    let title = InputField::WorkSplit(Field::Title(0));
    let next_title = InputField::WorkSplit(Field::Title(1));
    root.open_work_split(None).unwrap();
    root.commit_input(title, "first".into(), 5);
    root.commit_input(title, "same".into(), 4);
    let first_key = root.history_key(title);
    root.work_splits.editor.as_mut().unwrap().add_step();
    root.commit_input(next_title, "second".into(), 6);
    root.commit_input(next_title, "same".into(), 4);
    let survivor_key = root.history_key(next_title);
    let editor = root.work_splits.editor.as_mut().unwrap();
    editor.plan.steps.remove(0);
    editor.orders.remove(0);
    assert_ne!(first_key, root.history_key(title));
    assert_eq!(survivor_key, root.history_key(title));
    assert!(root.apply_text_history(title, false));
    assert_eq!(
        root.work_splits
            .editor
            .as_ref()
            .unwrap()
            .text(Field::Title(0)),
        "second"
    );
    assert!(root.apply_text_history(title, true));
    let editor = root.work_splits.editor.as_mut().unwrap();
    let mut replacement = assignment(1);
    replacement.title = "same".into();
    editor.apply_proposal(Proposal {
        instructions: String::new(),
        steps: vec![replacement],
    });
    assert!(!root.apply_text_history(title, false));
    let request = InputField::WorkSplit(Field::Request);
    root.commit_input(request, "old plan".into(), 8);
    root.commit_input(request, "same".into(), 4);
    root.close_work_split();
    root.composer.set_draft("same");
    root.open_work_split(None).unwrap();
    assert!(!root.apply_text_history(request, false));
    assert!(!root.apply_text_history(request, true));
}

#[test]
fn work_split_ignores_proposals_from_a_closed_editor_and_earlier_requests() {
    let home = tempfile::tempdir().unwrap();
    let mut root = editing_root(home.path());
    root.open_work_split(None).unwrap();
    root.confirm_work_split(false).unwrap();
    let id = root.work_splits.plans.keys().next().unwrap().clone();
    root.open_work_split(Some(id.clone())).unwrap();
    root.work_splits.editor.as_mut().unwrap().plan.request = "first request".into();
    // Queue the request without starting a configured model.
    root.desktop_services = true;
    root.propose_work_split().unwrap();
    let old = root.work_splits.editor.as_ref().unwrap().revision;
    root.local_jobs.clear();
    root.close_work_split();
    root.open_work_split(Some(id)).unwrap();
    root.work_splits.editor.as_mut().unwrap().plan.request = "new request".into();
    root.propose_work_split().unwrap();
    root.local_jobs.clear();
    let editor = root.work_splits.editor.as_mut().unwrap();
    assert!(editor.revision > old);
    editor.plan.instructions = "my edits".into();
    assert!(!editor.finish_proposal(old, Ok(Proposal::default())));
    assert_eq!(editor.plan.instructions, "my edits");
    assert!(editor.proposal);
    let current = editor.revision;
    assert!(editor.finish_proposal(
        current,
        Ok(Proposal {
            instructions: "current".into(),
            steps: Vec::new()
        })
    ));
    assert_eq!(editor.plan.instructions, "current");
}

#[test]
fn work_split_recovers_child_when_launch_callback_was_lost() {
    use hisyocode_core::agent::delegate::{save_remote_delegation, RemoteDelegation};
    let home = tempfile::tempdir().unwrap();
    let mut root = editing_root(home.path());
    let parent = root.displayed_key().unwrap();
    let mut plan = Plan::new(
        parent.clone(),
        "Request".into(),
        Proposal {
            instructions: String::new(),
            steps: vec![assignment(1), assignment(1)],
        },
    );
    plan.start().unwrap();
    work_split::save(home.path(), &plan).unwrap();
    let (plan, leases) = work_split::update(home.path(), &plan.id, |saved| {
        saved
            .steps
            .iter_mut()
            .map(|step| step.claim(home.path()))
            .collect::<Result<Vec<_>, _>>()
    })
    .unwrap();
    assert!(root.drive_work_splits());
    assert!(root.work_splits.plans[&plan.id]
        .steps
        .iter()
        .all(|step| step.state == State::Running));
    let child = ThreadKey("codex/recovered".into());
    let record = RemoteDelegation {
        parent_key: parent.clone(),
        parent_remote: None,
        parent_thread: ThreadId("split-parent".into()),
        child_key: child.clone(),
        child_remote: None,
        child_thread: ThreadId("recovered".into()),
        target_label: "Local".into(),
        launch_route: None,
        provider: ProviderId("codex".into()),
        model: None,
        cwd: home.path().into(),
        branch: None,
        created_at: 0,
        delivered: true,
        work_split_attempt: plan.steps[0].attempt.clone(),
    };
    let mut unrelated = record.clone();
    unrelated.parent_key = ThreadKey("codex/unrelated".into());
    unrelated.child_key = ThreadKey("codex/wrong".into());
    unrelated.work_split_attempt = plan.steps[1].attempt.clone();
    for link in [record, unrelated] {
        save_remote_delegation(home.path(), link, &BTreeSet::new()).unwrap();
    }
    drop(leases);
    let mut reopened = editing_root(home.path());
    assert!(reopened.drive_work_splits());
    let saved = &reopened.work_splits.plans[&plan.id];
    assert_eq!(saved.steps[0].child.as_ref(), Some(&child));
    assert_eq!(saved.steps[0].state, State::Running);
    assert_eq!(saved.steps[1].state, State::Failed);
    assert_eq!(
        work_split::load_new(home.path(), |_| false).unwrap(),
        [saved.clone()]
    );
    assert_eq!(reopened.remote_delegations.len(), 1);
    assert_eq!(reopened.remote_delegations[0].parent_key, parent);
    assert!(reopened.toggle_child_controls().is_ok());
}

#[test]
fn work_split_second_desktop_does_not_observe_another_local_desktops_child() {
    let home = tempfile::tempdir().unwrap();
    let mut first = editing_root(home.path());
    let mut second = editing_root(home.path());
    let mut plan = Plan::new(
        first.displayed_key().unwrap(),
        "Request".into(),
        Proposal {
            instructions: String::new(),
            steps: vec![assignment(1)],
        },
    );
    plan.start().unwrap();
    work_split::save(home.path(), &plan).unwrap();
    let (plan, lease) = work_split::update(home.path(), &plan.id, |saved| {
        saved.steps[0].claim(home.path())
    })
    .unwrap();
    let ticket = Ticket::for_step(&plan, 0);
    first.work_splits.launching.insert(ticket.clone(), lease);
    first
        .finish_work_split_launch(ticket, Ok(ThreadKey("codex/first-desktop-child".into())))
        .unwrap();
    second.drive_work_splits();
    assert_eq!(
        second.work_splits.plans[&plan.id].steps[0].state,
        State::Running
    );
    second.stop_work_split(&plan.id).unwrap();
    second.work_splits.last_poll = None;
    second.drive_work_splits();
    assert_eq!(
        second.work_splits.plans[&plan.id].steps[0].state,
        State::Stopping
    );
}

#[test]
fn work_split_recovers_completed_child_from_saved_launch_marker() {
    check_saved_child_recovery("codex", false);
}

#[test]
fn work_split_recovers_renamed_agy_child_and_opens_its_native_session() {
    check_saved_child_recovery("agy", true);
}

fn check_saved_child_recovery(provider: &str, renamed: bool) {
    let home = tempfile::tempdir().unwrap();
    let parent = parent_session(home.path());
    let parent_key = ThreadKey::of(&parent);
    let step = Assignment {
        provider: ProviderId(provider.into()),
        ..assignment(1)
    };
    let mut plan = Plan::new(
        parent_key.clone(),
        "Request".into(),
        Proposal {
            instructions: String::new(),
            steps: vec![step],
        },
    );
    plan.start().unwrap();
    work_split::save(home.path(), &plan).unwrap();
    let (plan, lease) = work_split::update(home.path(), &plan.id, |saved| {
        saved.steps[0].claim(home.path())
    })
    .unwrap();
    let marker = launch_marker(plan.steps[0].attempt.as_ref().unwrap());
    let thread = ThreadId("completed-before-link".into());
    let native_id = "native-recovered-child";
    let hint = hisyocode_core::event_replay::MetaHint {
        side_session: false,
        account_profile: None,
        agent: provider.into(),
        cwd: Some(home.path().display().to_string()),
        model: None,
        native_session_id: Some(native_id.into()),
        location: Some(Location::Native),
        parent: None,
        title: Some(marker.clone()),
    };
    let mut events = Vec::new();
    if renamed {
        events.push(AgentEvent::Item {
            turn_id: "initial".into(),
            item_id: "prompt".into(),
            phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: format!("{marker} Review\n\nReview the request"),
            exit_code: None,
            outcome: None,
        });
        events.push(AgentEvent::Title {
            title: "Renamed by provider".into(),
        });
    }
    events.extend([
        AgentEvent::Item {
            turn_id: "initial".into(),
            item_id: "answer".into(),
            phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage,
            text: "Recovered answer".into(),
            exit_code: None,
            outcome: None,
        },
        AgentEvent::TurnCompleted {
            turn_id: "initial".into(),
            outcome: TurnOutcome::Completed,
        },
    ]);
    for (index, event) in events.into_iter().enumerate() {
        hisyocode_core::event_replay::persist(
            home.path(),
            &hisyocode_core::agent::ThreadEvent {
                thread_id: thread.clone(),
                seq: index as u64 + 1,
                at_ms: 0,
                event,
            },
            Some(&hint),
        )
        .unwrap();
    }
    let child_session = hisyocode_core::event_replay::replay(home.path(), &thread.0).unwrap();
    let native_key = ThreadKey::of(&child_session);
    let prefix = if provider == "agy" {
        "other:agy"
    } else {
        "codex"
    };
    assert_eq!(native_key, ThreadKey(format!("{prefix}/{native_id}")));
    if renamed {
        assert_eq!(child_session.title.as_deref(), Some("Renamed by provider"));
    }
    let mut root = RootView::with_sessions(vec![parent, child_session]);
    root.set_worktree_test_home(home.path());
    root.select_key(&parent_key);
    drop(lease);
    root.drive_work_splits();
    let child = ThreadKey(format!("{prefix}/{}", thread.0));
    assert_eq!(
        root.work_splits.plans[&plan.id].steps[0].child.as_ref(),
        Some(&child)
    );
    let links = delegate::remote_delegations(home.path()).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].parent_key, parent_key);
    assert_eq!(links[0].child_key, child);
    assert!(links[0].delivered);
    assert!(root.toggle_child_controls().is_ok());
    root.open_work_split_child(&child);
    assert_eq!(root.displayed_key(), Some(native_key));
    root.work_splits.last_poll = None;
    root.drive_work_splits();
    let step = &root.work_splits.plans[&plan.id].steps[0];
    assert_eq!(step.state, State::Done);
    assert_eq!(step.result.as_deref(), Some("Recovered answer"));
}

#[test]
fn work_split_remote_stop_survives_disconnect_until_exit_is_observed() {
    check_remote_stop_after_reconnect(false);
}

#[test]
fn work_split_remote_stop_finishes_when_fresh_list_has_no_child() {
    check_remote_stop_after_reconnect(true);
}

fn check_remote_stop_after_reconnect(missing: bool) {
    let home = tempfile::tempdir().unwrap();
    let mut root = editing_root(home.path());
    let parent = root.displayed_key().unwrap();
    let thread = ThreadId("h-remote".into());
    let mut plan = Plan::new(
        parent,
        "Request".into(),
        Proposal {
            instructions: String::new(),
            steps: vec![assignment(1), assignment(2)],
        },
    );
    plan.start().unwrap();
    plan.steps[0].state = State::Approval;
    plan.steps[0].assignment.remote = Some("peer".into());
    plan.steps[0].child = Some(ThreadKey(format!("@peer:{}", thread.0)));
    work_split::save(home.path(), &plan).unwrap();
    root.work_splits.plans.insert(plan.id.clone(), plan.clone());
    root.stop_work_split(&plan.id).unwrap();
    assert!(root
        .pending_remote_stop_ids()
        .contains(&("peer".into(), thread.0.clone())));
    let mut reopened = editing_root(home.path());
    reopened.drive_work_splits();
    assert_eq!(
        reopened.work_splits.plans[&plan.id].steps[0].state,
        State::Stopping
    );
    assert_eq!(
        reopened.work_splits.plans[&plan.id].steps[1].state,
        State::Stopped
    );
    assert!(!reopened.work_splits.plans[&plan.id].settled());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    reopened.set_remotes(vec![hisyocode_core::text::links::Remote {
        id: "peer".into(),
        name: "Peer".into(),
        origin: format!("http://{}", listener.local_addr().unwrap()),
        token: "test".into(),
        routes: Vec::new(),
    }]);
    reopened.remotes[0].state = crate::remote::RemoteState::Connected;
    let server = missing.then(|| {
        std::thread::spawn(move || {
            use hisyocode_server::http::{read_request, write_response};

            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&mut stream).unwrap();
            let rpc: hisyocode_server::RpcRequest =
                serde_json::from_slice(&request.body).unwrap();
            assert_eq!(rpc.method, "agent.list");
            write_response(
                &mut stream,
                200,
                "OK",
                "application/json",
                br#"{"id":"1","body":[]}"#,
            )
            .unwrap();
        })
    });
    if !missing {
        reopened.remotes[0]
            .panel
            .threads
            .push(hisyocode_core::agent::ThreadInfo {
                thread_id: thread,
                provider: ProviderId("codex".into()),
                parent: None,
                delegated: true,
                account_profile: None,
                native_session_id: None,
                status: SessionStatus::Exited { code: Some(0) },
                pending_approvals_count: 0,
                started_at_ms: 0,
                location: Location::Native,
                supports_images: false,
                prompt_title: None,
                available_commands: None,
                sidebar: None,
                last_outcome: None,
            });
    }
    reopened.work_splits.last_poll = None;
    assert!(reopened.drive_work_splits());
    assert_eq!(
        reopened.work_splits.plans[&plan.id].steps[0].state,
        State::Stopped
    );
    assert!(reopened.work_splits.plans[&plan.id].settled());
    assert!(reopened.pending_remote_stop_ids().is_empty());
    if let Some(server) = server {
        server.join().unwrap();
    }
}

#[gpui::test]
fn work_split_failed_predecessor_leaves_stop_button_for_waiting_steps(
    cx: &mut gpui::TestAppContext,
) {
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = editing_root(home.path());
        let mut plan = Plan::new(
            root.displayed_key().unwrap(),
            "Request".into(),
            Proposal {
                instructions: String::new(),
                steps: vec![assignment(1), assignment(2)],
            },
        );
        plan.start().unwrap();
        plan.steps[0].state = State::Failed;
        work_split::save(home.path(), &plan).unwrap();
        root.drive_work_splits();
        root
    });
    cx.simulate_resize(size(px(1200.), px(900.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let stop = cx.debug_bounds("work-split-stop").unwrap().center();
    cx.simulate_click(stop, gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.work_splits.plans.values().next().unwrap().steps[1].state,
            State::Stopped
        );
    });
}

#[gpui::test]
fn work_split_language_editor_and_saved_parent_result(cx: &mut gpui::TestAppContext) {
    use crate::theme::hover_test::Labels;

    let home = tempfile::tempdir().unwrap();
    let parent = parent_session(home.path());
    let parent_key = ThreadKey::of(&parent);
    let mut plan = Plan::new(
        parent_key.clone(),
        "Original work".into(),
        Proposal::default(),
    );
    let mut step = Step::new(Assignment {
        title: "Planning".into(),
        task: "Review notes".into(),
        provider: ProviderId("codex".into()),
        model: Some("test-model".into()),
        remote: None,
        folder: None,
        order: 1,
    });
    step.state = State::Done;
    step.result = Some("Final handoff".into());
    plan.steps.push(step);
    plan.start().unwrap();
    work_split::save(home.path(), &plan).unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![parent]);
        root.set_worktree_test_home(home.path());
        root.fill.prefs.language = UiLanguage::En;
        root.select_key(&parent_key);
        assert!(root.drive_work_splits());
        root
    });
    cx.simulate_resize(size(px(1200.), px(900.)));
    let labels = [
        "Split work with the secretary",
        "Work split results",
        "Shared instructions",
        "Start work",
    ];
    cx.update(|_, app| {
        app.set_global(Labels(
            labels
                .into_iter()
                .map(|label| (label.into(), None))
                .collect(),
        ))
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("work-split-card").is_some());
    assert!(cx.debug_bounds("work-split-result").is_some());
    for label in &labels[1..2] {
        assert!(
            cx.update(|_, app| app
                .global::<Labels>()
                .0
                .get(*label)
                .is_some_and(Option::is_some)),
            "{label}"
        );
    }

    let menu = cx.debug_bounds("thread-actions").unwrap().center();
    cx.simulate_click(menu, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let other = cx.debug_bounds("thread-menu-other").unwrap().center();
    cx.simulate_mouse_move(other, None, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let opener = cx.debug_bounds("thread.workSplit").unwrap().center();
    assert!(cx.update(|_, app| {
        app.global::<Labels>()
            .0
            .get(labels[0])
            .is_some_and(Option::is_some)
    }));
    cx.simulate_click(opener, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("work-split-editor").is_some());
    assert!(cx.debug_bounds("work-split-start").is_some());
    for label in &labels[2..] {
        assert!(
            cx.update(|_, app| app
                .global::<Labels>()
                .0
                .get(*label)
                .is_some_and(Option::is_some)),
            "{label}"
        );
    }
    view.update(cx, |root, _| {
        root.insert_input(InputField::WorkSplit(Field::Request), "New request");
        assert_eq!(
            root.work_splits.editor.as_ref().unwrap().plan.request,
            "New request"
        );
        root.handle_key("escape").unwrap();
        assert!(root.work_splits.editor.is_none());
    });
}

#[test]
fn work_split_uses_delegated_children_and_advances_in_the_background() {
    let home = tempfile::tempdir().unwrap();
    let parent = parent_session(home.path());
    let other = super::super::tests::session("unrelated", "Unrelated", TurnStatus::Completed);
    let other_key = ThreadKey::of(&other);
    let key = ThreadKey::of(&parent);
    let mut root = RootView::with_sessions(vec![parent, other]);
    root.set_worktree_test_home(home.path());
    root.select_key(&key);
    root.fill.prefs.language = UiLanguage::En;
    let mut fake = FakeScript::new("fake-split-child");
    fake.provider_id = Some("codex".into());
    fake.after_start = vec![
        AgentEvent::Status {
            status: RunStatus::Running,
        },
        AgentEvent::Item {
            turn_id: "initial".into(),
            item_id: "answer".into(),
            phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage,
            text: "test child result".into(),
            exit_code: None,
            outcome: None,
        },
        AgentEvent::TurnCompleted {
            turn_id: "initial".into(),
            outcome: TurnOutcome::Completed,
        },
        AgentEvent::Status {
            status: RunStatus::Idle,
        },
    ];
    root.live = LivePanel::fake(fake);

    root.dispatch("thread.workSplit").unwrap();
    let editor = root.work_splits.editor.as_mut().unwrap();
    editor.plan.request = "Parent request".into();
    editor.apply_proposal(Proposal {
        instructions: "Shared constraint".into(),
        steps: ["Explore", "Check", "Write"]
            .into_iter()
            .enumerate()
            .map(|(index, title)| Assignment {
                title: title.into(),
                task: format!("Task {index}"),
                provider: ProviderId("codex".into()),
                model: None,
                remote: None,
                folder: None,
                order: if index < 2 { 1 } else { 2 },
            })
            .collect(),
    });
    let id = editor.plan.id.clone();
    root.confirm_work_split(true).unwrap();
    assert_eq!(root.remote_delegations.len(), 2);
    assert!(root.work_splits.plans[&id].steps[2].child.is_none());

    root.select_key(&other_key);
    let until = Instant::now() + Duration::from_secs(5);
    while !root.work_splits.plans[&id].settled() {
        assert!(Instant::now() < until, "{:?}", root.work_splits.plans[&id]);
        root.work_splits.last_poll = None;
        root.drive_work_splits();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(root.displayed_key(), Some(other_key));
    let plan = &root.work_splits.plans[&id];
    assert!(
        plan.steps.iter().all(|step| step.state == State::Done),
        "{plan:?}"
    );
    assert_eq!(root.remote_delegations.len(), 3);
    let supervisor = root.live.supervisor_handle().unwrap();
    for (index, step) in plan.steps.iter().enumerate() {
        let (_, child) = child_identity(step.child.as_ref().unwrap()).unwrap();
        let events = supervisor.events_since(&child, 0).unwrap().events;
        let text = events
            .iter()
            .find_map(|event| match &event.event {
                AgentEvent::Item {
                    kind: ItemKind::UserMessage,
                    text,
                    ..
                } => Some(text),
                _ => None,
            })
            .unwrap();
        assert!(text.contains("Shared constraint") && text.contains(&format!("Task {index}")));
        assert_eq!(
            text.matches("test child result").count(),
            if index == 2 { 2 } else { 0 }
        );
    }
    let loaded = work_split::load_new(home.path(), |_| false).unwrap();
    assert_eq!(loaded, [plan.clone()]);
    assert!(loaded[0]
        .summary(UiLanguage::En)
        .contains("2. Write · codex · Completed"));
}
