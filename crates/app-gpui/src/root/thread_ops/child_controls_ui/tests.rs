use super::*;
use crate::root::tests::session;
use hisyocode_core::{
    agent::{
        AgentEvent, FakeRule, FakeScript, InputOption, InputQuestion, ThreadEvent, TurnOutcome,
    },
    event_replay,
    session::{SessionId, TurnStatus},
};
use std::{
    sync::mpsc::{self, Receiver},
    time::Duration,
};

#[test]
fn a_launched_thread_is_not_a_controlled_child() {
    let parent = session("parent", "親", TurnStatus::Running);
    let launched = session("launched", "始めたスレッド", TurnStatus::WaitingApproval);
    let mut delegated = session("delegated", "委譲", TurnStatus::Running);
    delegated.parent = Some(parent.id.clone());
    let [parent_key, launched_key, delegated_key] = [&parent, &launched, &delegated].map(ThreadKey::of);
    let mut root = RootView::with_sessions(vec![parent, launched, delegated]);
    root.sidebar.store.set_launched_by(launched_key.clone(), Some(parent_key.clone()), 1);

    assert_eq!(root.compute_sidebar_index().layout.2[&parent_key].len(), 2);
    let controlled: Vec<_> = root.children_of(parent_key, None).into_iter().map(|child| child.target.key).collect();
    assert!(controlled.contains(&delegated_key) && !controlled.contains(&launched_key), "{controlled:?}");
}

#[gpui::test]
fn delegate_restarted_local_child_resolves_native_key(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{agent::{delegate::{RemoteDelegation, save_remote_delegation}, ProviderId}, text::links::Remote};

    let home = tempfile::tempdir().unwrap();
    let thread = ThreadId("h-0000000000000045".into());
    let native = ThreadKey("codex/native-child".into());
    let parent = ThreadKey("@peer:parent".into());
    let grandchild = ThreadKey("@peer:grandchild".into());
    event_replay::save_meta(home.path(), &event_replay::ThreadMeta {
        side_session: false, account_profile: None, thread_id: thread.0.clone(), agent: "codex".into(),
        cwd: None, location: None, title: None, native_session_id: Some("native-child".into()),
        model: None, parent: None,
    }).unwrap();
    let child_link = RemoteDelegation {
        parent_key: parent, parent_remote: Some("peer".into()), parent_thread: ThreadId("parent".into()),
        child_key: ThreadKey(format!("codex/{}", thread.0)), child_remote: None, child_thread: thread.clone(),
        target_label: "手元".into(), launch_route: None, provider: ProviderId("codex".into()), model: None,
        cwd: home.path().to_path_buf(), branch: None, created_at: 0, delivered: true, work_split_attempt: None,
    };
    let grandchild_link = RemoteDelegation {
        parent_key: child_link.child_key.clone(), parent_remote: None, parent_thread: thread.clone(),
        child_key: grandchild.clone(), child_remote: Some("peer".into()), child_thread: ThreadId("grandchild".into()),
        ..child_link.clone()
    };
    save_remote_delegation(home.path(), child_link, &BTreeSet::new()).unwrap();
    let links = save_remote_delegation(home.path(), grandchild_link, &BTreeSet::new()).unwrap();
    let ids = saved_delegation_native_ids(home.path(), &links);
    // Reload the same cache used at startup, then remove the source to catch disk reads in rendering.
    std::fs::remove_file(event_replay::meta_path(home.path(), &thread.0).unwrap()).unwrap();
    let entity = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![session("native-child", "子", TurnStatus::Completed)]);
        root.term_base = Some(home.path().to_path_buf());
        root.set_remotes(vec![Remote { id: "peer".into(), name: "PC".into(), origin: "http://127.0.0.1".into(), token: "test".into(), routes: Vec::new() }]);
        root.remote_selected = Some(("peer".into(), ThreadId("parent".into())));
        root.load_delegation_links(links, ids);
        root
    });
    entity.update(cx, |root, cx| {
        assert!(root.live.thread_info(&thread.0).is_none());
        let children = root.children();
        let child = children.iter().find(|child| child.target.key == native).unwrap();
        assert_eq!(child.session.unwrap().id.0, "native-child");
        assert!(children.iter().any(|child| child.target.key == grandchild));
        assert!(root.render_child_controls_bar(px(300.), cx).is_some());
        let target = child.target.clone();
        root.open_child(&target);
        assert_eq!(root.displayed_key(), Some(native.clone()));
        assert!(root.children().iter().any(|child| child.target.key == grandchild));
        root.remote_selected = Some(("peer".into(), ThreadId("parent".into())));
        root.sidebar.store.delete(native, 1);
        assert!(root.children().is_empty());
        assert!(root.render_child_controls_bar(px(300.), cx).is_none());
    });
}

fn fixture(
    script: FakeScript,
    parents: &[Option<usize>],
) -> (RootView, Vec<ThreadId>, Receiver<ThreadEvent>) {
    fixture_with_live(LivePanel::fake(script), parents)
}

fn fixture_with_live(
    mut live: LivePanel,
    parents: &[Option<usize>],
) -> (RootView, Vec<ThreadId>, Receiver<ThreadEvent>) {
    live.cwd = std::env::temp_dir().display().to_string();
    let (sent, received) = mpsc::channel();
    live.supervisor_handle()
        .unwrap()
        .subscribe(Arc::new(move |event| {
            let _ = sent.send(event.clone());
        }));
    let mut ids: Vec<ThreadId> = Vec::new();
    for parent in parents {
        let id = if let Some(index) = parent {
            let parent = ids[*index].clone();
            let provider = live
                .supervisor_handle()
                .unwrap()
                .start_meta(&parent)
                .unwrap()
                .0;
            live.client()
                .delegate(hisyocode_core::agent::delegate::DelegateRequest {
                    parent,
                    provider,
                    task: "委譲".into(),
                    model: None,
                    location: hisyocode_core::agent::location::Location::Native,
                    cwd: std::env::temp_dir(),
                    worktree: None,
                })
                .unwrap()
                .child
        } else {
            live.start().unwrap()
        };
        ids.push(id);
    }
    live.refresh();
    let mut rows: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(index, id)| session(&id.0, &format!("スレッド {index}"), TurnStatus::Completed))
        .collect();
    for (row, parent) in rows.iter_mut().zip(parents) {
        row.parent = parent.map(|index| SessionId(ids[index].0.clone()));
        row.cwd = Some(std::env::temp_dir());
    }
    let key = ThreadKey::of(&rows[0]);
    let mut root = RootView::with_sessions(rows);
    root.live = live;
    root.select_key(&key);
    (root, ids, received)
}

#[test]
fn archive_closed_pr_waits_for_a_delegated_child_on_another_pc() {
    use hisyocode_core::agent::{ProviderId, delegate::RemoteDelegation};
    use hisyocode_core::git::prlink::{LinkKind, PrLink, PrState};
    let row = session("parent", "親", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let mut root = RootView::with_sessions(vec![row]);
    let (peer, ids, _) = fixture(FakeScript::new("remote-native"), &[None]);
    root.set_remotes(vec![hisyocode_core::text::links::Remote {
        id: "peer".into(), name: "Peer".into(), origin: "http://127.0.0.1:1".into(), token: "test".into(),
        routes: Vec::new(),
    }]);
    root.remotes[0].state = crate::remote::RemoteState::Unreachable {
        backoff: hisyocode_core::remote::reconnect::Backoff::default(), next_try_ms: 0,
    };
    root.remotes[0].panel.threads = peer.live.threads.clone();
    root.fill.prefs.closed_pr_action = hisyocode_core::ui_prefs::ClosedPrAction::Settle;
    root.sidebar.store.link(key.clone(), PrLink {
        kind: LinkKind::Pr, state: PrState::Closed, number: 1, url: "https://example.org/pull/1".into(), title: None,
    }, root.sidebar.now_ms);
    root.remote_delegations.push(RemoteDelegation {
        parent_key: key.clone(), parent_remote: None, parent_thread: ThreadId("parent".into()),
        child_key: root.remotes[0].key(&ids[0]), child_remote: Some("peer".into()), child_thread: ids[0].clone(),
        target_label: "Peer".into(), launch_route: None, provider: ProviderId("fake".into()), model: None, cwd: std::env::temp_dir(),
        branch: None, created_at: 0, delivered: true, work_split_attempt: None,
    });

    root.remotes[0].panel.threads[0].status = SessionStatus::Running;
    root.apply_closed_pr_action();
    assert_eq!(root.sidebar.store.threads[&key].placement, hisyocode_core::threads::Placement::Active);
    root.remotes[0].state = crate::remote::RemoteState::Connected;
    root.remotes[0].panel.threads[0].status = SessionStatus::WaitingApproval;
    root.remotes[0].panel.threads[0].pending_approvals_count = 1;
    root.apply_closed_pr_action();
    assert_eq!(root.sidebar.store.threads[&key].placement, hisyocode_core::threads::Placement::Active);
    root.remotes[0].panel.threads[0].status = SessionStatus::Idle;
    root.remotes[0].panel.threads[0].pending_approvals_count = 0;
    root.apply_closed_pr_action();
    assert!(matches!(root.sidebar.store.threads[&key].placement, hisyocode_core::threads::Placement::Settled { .. }));
}

#[test]
fn child_controls_follow_cross_pc_links_and_remote_grandchildren() {
    use hisyocode_core::agent::{ProviderId, delegate::RemoteDelegation};
    let (mut root, ids, _) = fixture(FakeScript::new("local-native"), &[None, None]);
    let (remote_fixture, remote_ids, _) = fixture(FakeScript::new("remote-native"), &[None, Some(0), None]);
    root.set_remotes(vec![hisyocode_core::text::links::Remote {
        id: "peer".into(), name: "Peer".into(), origin: "http://127.0.0.1:1".into(), token: "test".into(),
        routes: Vec::new(),
    }]);
    root.remotes[0].state = crate::remote::RemoteState::Connected;
    root.remotes[0].panel.threads = remote_fixture.live.threads.clone();
    let parent = root.displayed_key().unwrap();
    let child = root.remotes[0].key(&remote_ids[0]);
    let grandchild = root.remotes[0].key(&remote_ids[1]);
    let old_local_child = ThreadKey::of(&root.list.sessions[1]);
    let native = "native-local-child";
    root.list.sessions[1].id.0 = native.into();
    root.live.threads.iter_mut().find(|info| info.thread_id == ids[1]).unwrap().native_session_id = Some(native.into());
    let local_child = ThreadKey::of(&root.list.sessions[1]);
    let local_grandchild = root.remotes[0].key(&remote_ids[2]);
    root.remote_delegations = vec![
        RemoteDelegation {
            parent_key: parent.clone(), parent_remote: None, parent_thread: ids[0].clone(),
            child_key: child.clone(), child_remote: Some("peer".into()), child_thread: remote_ids[0].clone(),
            target_label: "Peer".into(), launch_route: None, provider: ProviderId("fake".into()), model: None,
            cwd: std::env::temp_dir(), branch: None, created_at: 10, delivered: false, work_split_attempt: None,
        },
        RemoteDelegation {
            parent_key: grandchild.clone(), parent_remote: Some("peer".into()), parent_thread: remote_ids[1].clone(),
            child_key: old_local_child.clone(), child_remote: None, child_thread: ids[1].clone(),
            target_label: "この PC".into(), launch_route: None, provider: ProviderId("fake".into()), model: None,
            cwd: std::env::temp_dir(), branch: None, created_at: 11, delivered: false, work_split_attempt: None,
        },
        RemoteDelegation {
            parent_key: old_local_child.clone(), parent_remote: None, parent_thread: ids[1].clone(),
            child_key: local_grandchild.clone(), child_remote: Some("peer".into()), child_thread: remote_ids[2].clone(),
            target_label: "Peer".into(), launch_route: None, provider: ProviderId("fake".into()), model: None,
            cwd: std::env::temp_dir(), branch: None, created_at: 12, delivered: false, work_split_attempt: None,
        },
    ];
    let displayed = root.children();
    assert_eq!(displayed.len(), 4);
    assert!(displayed.iter().any(|entry| entry.target.key == child && entry.location_label.as_deref() == Some("Peer")));
    assert_eq!(
        root.live_child_targets().into_iter().map(|target| target.key).collect::<BTreeSet<_>>(),
        BTreeSet::from([child, grandchild.clone(), local_child.clone(), local_grandchild.clone()]),
    );

    root.select_remote("peer".into(), remote_ids[1].clone());
    let targets = root.live_child_targets();
    assert_eq!(targets.len(), 2);
    let target = targets.iter().find(|target| target.remote_id.is_none()).unwrap();
    assert_eq!(target.key, local_child);
    assert_eq!(target.thread, ids[1]);
    assert!(root.children().iter().any(|child| child.target.key == local_child && child.session.is_some()));
    root.open_child(target);
    assert_eq!(root.displayed_key(), Some(local_child.clone()));
    assert!(root.children().iter().any(|child| child.target.key == local_grandchild));

    root.select_remote("peer".into(), remote_ids[1].clone());
    for deleted in [local_child, old_local_child] {
        root.sidebar.store.threads.entry(deleted.clone()).or_default().placement =
            hisyocode_core::threads::Placement::Deleted { at: 12 };
        assert!(root.children().is_empty());
        root.sidebar.store.threads.remove(&deleted);
    }
}

fn wait_for(
    events: &Receiver<ThreadEvent>,
    thread: &ThreadId,
    predicate: impl Fn(&AgentEvent) -> bool,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
        if &event.thread_id == thread && predicate(&event.event) {
            return;
        }
    }
}

fn wait_for_stops(root: &mut RootView) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !root.thread_controls.is_empty() {
        root.finish_thread_controls();
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn request(id: &str, kind: ApprovalKind) -> ApprovalRequest {
    ApprovalRequest {
        id: id.into(),
        turn_id: "turn".into(),
        item_id: None,
        kind,
        detail: None,
        reason: None,
        diff: None,
    }
}

fn prompted(request: ApprovalRequest) -> FakeScript {
    let mut script = FakeScript::new("child-approval-native");
    script.rules.push(FakeRule {
        text: "ask".into(),
        events: vec![
            AgentEvent::Approval { request },
            AgentEvent::TurnCompleted {
                turn_id: "turn".into(),
                outcome: TurnOutcome::Completed,
            },
        ],
    });
    script
}

fn process_approval(root: &mut RootView) {
    let (_, work) = root.local_jobs.pop().unwrap();
    work().unwrap()(root).unwrap();
}

fn wait_for_child_prompt_jobs(root: &mut RootView) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !root.child_controls.followup_sends.is_empty()
        || !root.child_controls.resumed_queue_sends.is_empty()
    {
        root.poll_child_prompt_jobs();
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn edit_child(root: &mut RootView, target: ChildTarget, draft: &str) {
    let restored = root
        .child_controls
        .failed_followup_drafts
        .remove(&target.key);
    root.child_controls.followup_target = Some(ChildFollowUpTarget {
        parent: root.displayed_key().unwrap(),
        child: target,
        title: "子".into(),
    });
    root.child_controls.followup_draft = restored.unwrap_or_else(|| draft.into());
    root.focus = Focus::ChildFollowUp;
}

#[gpui::test]
fn collapsed_local_card_answers_child_and_keeps_parent(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let mut plan = request("exit", ApprovalKind::Other { summary: "ExitPlanMode".into() });
    plan.diff = Some(format!("@@ -1 +1 @@\n-old\n+new {}", "x".repeat(400)));
    let (mut root, ids, events) = fixture(
        prompted(plan),
        &[None, Some(0)],
    );
    let child = ids[1].clone();
    root.term_base = Some(home.path().into());
    let parent = root.displayed_key().unwrap();
    let child_key = root.children()[0].target.key.clone();
    root.set_thread_plan_mode(&parent, true).unwrap();
    root.set_thread_plan_mode(&child_key, true).unwrap();
    root.live.client().send(&child, "ask").unwrap();
    wait_for(&events, &child, |event| {
        matches!(event, AgentEvent::Approval { .. })
    });
    root.live.refresh();
    root.dispatch("thread.toggleChildControls").unwrap();

    let (view, cx) = cx.add_window_view(move |_, _| root);
    cx.simulate_resize(gpui::size(px(1050.), px(360.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("composer").unwrap().bottom() <= px(360.));
    cx.simulate_resize(gpui::size(px(1050.), px(850.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("child-approval").is_some());
    crate::ui::scroll_tests::assert_scrolls_sideways(cx, "child-approval-diff-lines", 0);
    let deny = cx.debug_bounds("child-approval-deny").unwrap().center();
    cx.simulate_click(deny, gpui::Modifiers::default());
    view.update(cx, |root, cx| {
        process_approval(root);
        assert_eq!(root.displayed_key(), Some(parent.clone()));
        assert_eq!(root.thread_turn_options(&child_key).plan_mode, Some(true));
        cx.notify();
    });
    wait_for(&events, &child, |event| {
        matches!(event, AgentEvent::TurnCompleted { .. })
    });
    view.update(cx, |root, cx| {
        root.live.refresh();
        root.prune_approval_answers();
        root.live.client().send(&child, "ask").unwrap();
        wait_for(&events, &child, |event| {
            matches!(event, AgentEvent::Approval { .. })
        });
        root.live.refresh();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let allow = cx.debug_bounds("child-approval-allow").unwrap().center();
    cx.simulate_click(allow, gpui::Modifiers::default());
    view.update(cx, |root, _| {
        process_approval(root);
        assert_eq!(root.displayed_key(), Some(parent.clone()));
        assert_eq!(root.thread_turn_options(&parent).plan_mode, Some(true));
        assert_eq!(root.thread_turn_options(&child_key).plan_mode, Some(false));
    });
    wait_for(&events, &child, |event| {
        matches!(event, AgentEvent::TurnCompleted { .. })
    });
}

type Answers = Arc<std::sync::Mutex<Vec<(String, BTreeMap<String, Vec<String>>)>>>;

struct QuestionAdapter(ApprovalRequest, Answers);
struct QuestionLive(Answers, mpsc::Sender<AgentEvent>);

impl hisyocode_core::agent::Adapter for QuestionAdapter {
    fn id(&self) -> hisyocode_core::agent::ProviderId {
        hisyocode_core::agent::ProviderId("fake".into())
    }

    fn capabilities(&self) -> hisyocode_core::agent::Capabilities {
        hisyocode_core::agent::Capabilities::all()
    }

    fn probe(&self) -> hisyocode_core::agent::Availability {
        hisyocode_core::agent::Availability::Ready {
            version: "test".into(),
        }
    }

    fn start(
        &self,
        _: hisyocode_core::agent::StartParams,
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError>
    {
        events
            .send(AgentEvent::Approval {
                request: self.0.clone(),
            })
            .unwrap();
        Ok(Box::new(QuestionLive(self.1.clone(), events)))
    }
}

impl hisyocode_core::agent::Live for QuestionLive {
    fn native_session_id(&self) -> Option<String> {
        None
    }
    fn send(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
        unreachable!()
    }
    fn steer(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
        unreachable!()
    }
    fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> {
        unreachable!()
    }
    fn respond(
        &self,
        _: &str,
        _: ApprovalDecision,
    ) -> Result<(), hisyocode_core::agent::AgentError> {
        unreachable!()
    }
    fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> {
        let _ = self.1.send(AgentEvent::Exited { code: Some(0) });
        Ok(())
    }

    fn answer_input(
        &self,
        id: &str,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Result<(), hisyocode_core::agent::AgentError> {
        self.0.lock().unwrap().push((id.into(), answers.clone()));
        Ok(())
    }
}

#[gpui::test]
fn child_question_accepts_single_multiple_and_freeform_answers(cx: &mut gpui::TestAppContext) {
    let question = |id: &str, multi_select| InputQuestion {
        id: id.into(),
        header: id.into(),
        question: "どれを選びますか？".into(),
        options: ["甲", "乙"]
            .into_iter()
            .map(|label| InputOption {
                label: label.into(),
                description: String::new(),
            })
            .collect(),
        is_other: true,
        is_secret: false,
        multi_select,
    };
    let recorded = Answers::default();
    let adapter = QuestionAdapter(
        request(
            "ask-child",
            ApprovalKind::UserInput {
                prompt: "質問".into(),
                questions: vec![question("one", false), question("two", true)],
            },
        ),
        recorded.clone(),
    );
    let live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(
        adapter,
    )])));
    let (root, _, _) = fixture_with_live(live, &[None, Some(0)]);
    let parent = root.displayed_key();
    let target = root.children()[0].target.clone();
    let (view, cx) = cx.add_window_view(move |_, _| root);
    cx.simulate_resize(gpui::size(px(1050.), px(900.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("child-approval").is_some());
    view.update(cx, |root, _| {
        root.choose_child_answer(&target, "ask-child", 0, 1)
            .unwrap();
        let key = (
            RootView::child_approval_key(&target),
            "ask-child".to_owned(),
        );
        assert_eq!(root.input_answers[&key]["one"], ["乙"]);
        root.choose_child_answer(&target, "ask-child", 1, 1)
            .unwrap();
        root.choose_child_answer(&target, "ask-child", 1, 0)
            .unwrap();
        root.choose_child_answer(&target, "ask-child", 1, 1)
            .unwrap();
        assert_eq!(root.input_choices[&key].1, BTreeSet::from([0]));
        root.sync_child_answer_target();
        root.focus = Focus::ChildApprovalAnswer;
        root.insert_input(InputField::ChildApprovalAnswer, "補足");
        root.handle_key("shift-enter").unwrap();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    use gpui::InputHandler;
    let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "にほんご", None, window, cx);
        assert!(input.marked_text_range(window, cx).is_some());
        input.replace_text_in_range(None, "日本語", window, cx);
    });
    view.update(cx, |root, _| {
        let key = (
            RootView::child_approval_key(&target),
            "ask-child".to_owned(),
        );
        assert_eq!(root.child_controls.answer_draft, "補足\n日本語");
        root.handle_key("cmd-enter").unwrap();
        process_approval(root);
        assert_eq!(root.displayed_key(), parent);
        assert!(!root.input_choices.contains_key(&key));
        assert!(!root.input_answers.contains_key(&key));
    });
    assert_eq!(
        *recorded.lock().unwrap(),
        vec![(
            "ask-child".into(),
            BTreeMap::from([
                ("one".into(), vec!["乙".into()]),
                ("two".into(), vec!["甲".into(), "補足\n日本語".into()]),
            ])
        )]
    );
}

#[gpui::test]
fn remote_card_and_followup_send_to_child_without_switching(cx: &mut gpui::TestAppContext) {
    use std::io::{BufRead, BufReader, Read, Write};
    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (local, ids, _) = fixture(FakeScript::new("remote-fixture-native"), &[None, Some(0), Some(1)]);
    let mut root = RootView::with_sessions(Vec::new());
    root.term_base = Some(home.path().into());
    root.set_remotes(vec![hisyocode_core::text::links::Remote {
        id: "peer".into(),
        name: "Peer".into(),
        origin,
        token: "test".into(),
        routes: Vec::new(),
    }]);
    let mut listed = local.live.threads.clone();
    let status = listed
        .iter_mut()
        .find(|info| info.thread_id == ids[2])
        .unwrap();
    status.pending_approvals_count = 2;
    let child_events = [
        request(
            "command",
            ApprovalKind::Command {
                command: "ls".into(),
                cwd: "/tmp".into(),
            },
        ),
        request(
            "exit",
            ApprovalKind::Other {
                summary: "ExitPlanMode".into(),
            },
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, request)| ThreadEvent {
        thread_id: ids[2].clone(),
        seq: index as u64 + 1,
        at_ms: 1,
        event: AgentEvent::Approval { request },
    })
    .collect::<Vec<_>>();
    let requests_ids = ids.clone();
    listener.set_nonblocking(true).unwrap();

    let server = std::thread::spawn(move || {
        let mut actions = Vec::new();
        while actions.len() < 6 {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        break stream;
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::yield_now()
                    }
                    Err(error) => panic!("RPC request missing: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse().unwrap());
                    }
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
            use serde_json::json;
            let data = match request.method.as_str() {
                "agent.list" => json!(listed),
                "agent.eventsBatch" => {
                    let windows = requests_ids
                        .iter()
                        .map(|id| {
                            let events = if id == &requests_ids[2] {
                                child_events.clone()
                            } else {
                                Vec::new()
                            };
                            (
                                id.0.clone(),
                                hisyocode_server::rpc::agent_rpc::AgentEventsResult::Window(
                                    hisyocode_core::agent::EventWindow {
                                        events,
                                        truncated: false,
                                    },
                                ),
                            )
                        })
                        .collect::<BTreeMap<_, _>>();
                    json!(windows)
                }
                "agent.providers" | "agent.locations" | "agent.usage" => json!([]),
                "app.version" => json!({}),
                _ => {
                    actions.push(request.clone());
                    json!(null)
                }
            };
            let response = if request.body["parts"][0]["text"] == "失敗する追記" {
                json!({"id":request.id,"body":data,"error":"追記を受け付けられません"})
            } else {
                if request.body["resumeChild"] == true {
                    std::thread::sleep(crate::remote::IO_TIMEOUT + Duration::from_millis(200));
                }
                json!({"id":request.id,"body":data})
            }.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
        }
        actions
    });

    let remote = &mut root.remotes[0];
    let poll = remote.begin_poll(0, false).unwrap();
    let generation = poll.generation;
    let snapshot = poll.fetch().snapshot;
    assert!(snapshot.is_ok(), "{:?}", snapshot.err());
    assert!(remote.finish_poll(generation, snapshot, 0, false));
    assert_eq!(
        remote.session(&ids[2]).unwrap().parent.as_ref().unwrap().0,
        ids[1].0
    );
    let parent = remote.key(&ids[0]);
    let child = remote.key(&ids[2]);
    root.select_remote("peer".into(), ids[0].clone());
    root.set_thread_plan_mode(&child, true).unwrap();

    let (view, cx) = cx.add_window_view(move |_, _| root);
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} was not rendered"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    };
    cx.simulate_resize(gpui::size(px(1050.), px(850.)));
    click(cx, "child-approval-deny");
    view.update(cx, |root, cx| {
        process_approval(root);
        assert_eq!(root.displayed_key(), Some(parent.clone()));
        assert_eq!(root.thread_turn_options(&child).plan_mode, Some(true));
        cx.notify();
    });
    click(cx, "child-approval-always");
    view.update(cx, |root, _| {
        process_approval(root);
        assert_eq!(root.thread_turn_options(&child).plan_mode, Some(false));
        let target = root.children().into_iter().find(|entry| entry.target.key == child).unwrap().target;
        let thread = target.thread.clone();
        let set_status = |root: &mut RootView, status| {
            root.remotes[0]
                .panel
                .threads
                .iter_mut()
                .find(|info| info.thread_id == thread)
                .unwrap()
                .status = status;
        };
        set_status(root, SessionStatus::Running);
        edit_child(root, target, "追記");
        root.handle_key("ctrl-s").unwrap();
        root.handle_key("ctrl-shift-enter").unwrap();
        assert_eq!(root.child_controls.followup_draft, "追記");
        root.handle_key("ctrl-enter").unwrap();
        assert_eq!(root.displayed_key(), Some(parent.clone()));
        assert!(!root.child_followup_open());
        assert_eq!(root.input_target(), Some(InputField::Composer));
        assert_eq!(root.queue.list(&child)[0].text, "追記");
        root.queue.enqueue(child.clone(), "失敗する追記", 2).unwrap();
        assert!(!root.flush_remote_child_queue());
        set_status(root, SessionStatus::Idle);
        assert!(root.flush_remote_child_queue());
        let stale = root.remotes[0].begin_poll(1_000, false).unwrap();
        let drain = |root: &mut RootView| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while root.child_controls.remote_queue_send.is_some() {
                root.flush_remote_child_queue();
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        drain(root);
        assert_eq!(root.queue.list(&child)[0].text, "失敗する追記");
        assert!(!root.flush_remote_child_queue());
        let generation = stale.generation;
        assert!(root.remotes[0].finish_poll(generation, stale.fetch().snapshot, 1_000, false));
        assert!(!root.flush_remote_child_queue());
        let fresh = root.remotes[0].begin_poll(2_000, false).unwrap();
        let generation = fresh.generation;
        assert!(root.remotes[0].finish_poll(generation, fresh.fetch().snapshot, 2_000, false));
        set_status(root, SessionStatus::Running);
        assert!(!root.flush_remote_child_queue());
        set_status(root, SessionStatus::Idle);
        assert!(root.flush_remote_child_queue());
        drain(root);
        assert!(root.queue.threads[&child].held);
        assert_eq!(root.thread_errors[&parent], "追記を受け付けられません");
        assert!(!root.thread_errors.contains_key(&child));
        let direct_parent = root.remotes[0].key(&ids[1]);
        assert!(!root.thread_errors.contains_key(&direct_parent));
        root.select_remote("peer".into(), ids[2].clone());
        let failure = root.queue.list(&child)[0].clone();
        root.finish_child_queue_delivery(failure, direct_parent.clone(), None, Err("再送失敗".into()));
        assert_eq!(root.thread_errors[&direct_parent], "再送失敗");
        root.select_remote("peer".into(), ids[0].clone());
    });
    click(cx, "child-queue-resume");
    view.update(cx, |root, _| {
        assert!(!root.queue.threads[&child].held);
        assert_eq!(root.displayed_key(), Some(parent.clone()));
    });
    click(cx, "child-queue-delete");
    view.update(cx, |root, _| {
        assert!(root.queue.list(&child).is_empty());
        let target = root.children().into_iter().find(|entry| entry.target.key == child).unwrap().target;
        edit_child(root, target, "書きかけの追記");
        root.select_remote("peer".into(), ids[2].clone());
        assert_eq!(root.input_target(), Some(InputField::Composer));
        root.type_text("別の会話");
        assert_eq!(root.composer.draft, "別の会話");
        root.select_remote("peer".into(), ids[0].clone());
        root.remotes[0].panel.threads.iter_mut()
            .find(|info| info.thread_id == ids[2]).unwrap().status = SessionStatus::Exited { code: Some(0) };
        root.queue.enqueue(child.clone(), "停止中の子に追記", 3).unwrap();
        assert!(!root.queue.threads[&child].held);
    });
    click(cx, "child-queue-resume");
    view.update(cx, |root, _| {
        wait_for_child_prompt_jobs(root);
        assert!(root.queue.list(&child).is_empty());
        assert!(!root.thread_errors.contains_key(&parent));
        assert_eq!(root.displayed_key(), Some(parent.clone()));
        let target = root.children().into_iter().find(|entry| entry.target.key == child).unwrap().target;
        root.stop_child(&target).unwrap();
    });

    let requests = server.join().unwrap();
    for request in &requests {
        assert_eq!(request.body["threadId"], ids[2].0);
    }
    assert_eq!(requests[0].method, "agent.approve");
    assert_eq!(requests[0].body["approvalId"], "command");
    assert_eq!(requests[0].body["decision"], "decline");
    assert_eq!(requests[1].method, "agent.approve");
    assert_eq!(requests[1].body["approvalId"], "exit");
    assert_eq!(requests[1].body["decision"], "accept_for_session");
    assert_eq!(requests[2].method, "agent.sendPrompt");
    assert_eq!(requests[2].body["parts"][0]["text"], "追記");
    assert_eq!(requests[2].body["options"]["planMode"], false);
    assert_eq!(requests[3].body["parts"][0]["text"], "失敗する追記");
    assert_eq!(requests[4].method, "agent.sendPrompt");
    assert_eq!(requests[4].body["resumeChild"], true);
    assert_eq!(requests[4].body["options"]["planMode"], false);
    assert_eq!(requests[4].body["parts"][0]["text"], "停止中の子に追記");
    assert_eq!(requests[5].method, "agent.stop");
}

struct FollowUpAdapter {
    provider: &'static str,
    started: mpsc::Sender<(mpsc::Sender<AgentEvent>, Arc<std::sync::atomic::AtomicBool>)>,
    sent: mpsc::Sender<hisyocode_core::agent::TurnOptions>,
}

struct FollowUpLive {
    events: mpsc::Sender<AgentEvent>,
    busy: Arc<std::sync::atomic::AtomicBool>,
    sent: mpsc::Sender<hisyocode_core::agent::TurnOptions>,
}

impl hisyocode_core::agent::Adapter for FollowUpAdapter {
    fn id(&self) -> hisyocode_core::agent::ProviderId {
        hisyocode_core::agent::ProviderId(self.provider.into())
    }

    fn capabilities(&self) -> hisyocode_core::agent::Capabilities {
        hisyocode_core::agent::Capabilities {
            steer: false,
            mid_turn_prompt: false,
            ..hisyocode_core::agent::Capabilities::all()
        }
    }

    fn probe(&self) -> hisyocode_core::agent::Availability {
        hisyocode_core::agent::Availability::Ready {
            version: "test".into(),
        }
    }

    fn start(
        &self,
        params: hisyocode_core::agent::StartParams,
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError>
    {
        let busy = params.initial_prompt.as_deref() == Some("委譲");
        events
            .send(AgentEvent::Started {
                native_session_id: "followup-native".into(),
                model: "fake".into(),
            })
            .unwrap();
        if busy {
            events
                .send(AgentEvent::TurnStarted {
                    turn_id: "active".into(),
                })
                .unwrap();
        }
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(busy));
        self.started.send((events.clone(), busy.clone())).unwrap();
        Ok(Box::new(FollowUpLive {
            events,
            busy,
            sent: self.sent.clone(),
        }))
    }
}

impl hisyocode_core::agent::Live for FollowUpLive {
    fn native_session_id(&self) -> Option<String> {
        Some("followup-native".into())
    }

    fn send(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
        if self.busy.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(hisyocode_core::agent::AgentError::Rejected {
                message: "a prompt is already active".into(),
            });
        }
        Ok(())
    }

    fn send_prompt_with_options(
        &self,
        _: &[hisyocode_core::agent::PromptPart],
        options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), hisyocode_core::agent::AgentError> {
        self.send("")?;
        self.sent.send(options.clone()).unwrap();
        Ok(())
    }

    fn steer(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
        unreachable!()
    }
    fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> {
        unreachable!()
    }
    fn respond(
        &self,
        _: &str,
        _: ApprovalDecision,
    ) -> Result<(), hisyocode_core::agent::AgentError> {
        unreachable!()
    }
    fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> {
        let _ = self.events.send(AgentEvent::Exited { code: Some(0) });
        Ok(())
    }
}

#[test]
fn busy_acp_child_is_queued_and_stopped_child_resumes_in_plan_mode() {
    use hisyocode_core::agent::{CodexSpeed, TurnOptions};
    for (provider, stopped, cold, queued) in [
        ("codex", false, false, false),
        ("codex", true, false, false),
        ("codex", true, true, true),
        ("agy", true, true, false),
        ("grok", true, false, false),
        ("devin", true, false, false),
        ("registered-acp", true, false, false),
    ] {
        let home = tempfile::tempdir().unwrap();
        let (started, launches) = mpsc::channel();
        let (sent, sends) = mpsc::channel();
        let live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(
            FollowUpAdapter { provider, started, sent },
        )])));
        let (mut root, ids, events) = fixture_with_live(live, &[None, Some(0)]);
        let child = &ids[1];
        if provider != "codex" {
            use hisyocode_core::session::AgentKind;
            let session = root.list.sessions.iter_mut().find(|session| session.id.0 == child.0).unwrap();
            session.agent = match provider {
                "grok" => AgentKind::Grok,
                "devin" => AgentKind::Devin,
                _ => AgentKind::Other(provider.into()),
            };
            assert!(!root.resumable(&root.children()[0].target.key));
        }
        let parent = root.displayed_key();
        let (_, _) = launches.recv_timeout(Duration::from_secs(5)).unwrap();
        let (child_events, busy) = launches.recv_timeout(Duration::from_secs(5)).unwrap();
        root.term_base = Some(home.path().into());
        let target = root.children()[0].target.clone();
        let expected = TurnOptions {
            plan_mode: Some(true),
            model: Some("test-model".into()),
            effort: Some("high".into()),
            service_tier: Some(CodexSpeed::Priority),
            ..TurnOptions::default()
        };
        root.turn_options
            .insert(target.key.clone(), expected.clone());
        if stopped {
            event_replay::append(
                home.path(),
                &ThreadEvent {
                    thread_id: child.clone(),
                    seq: 1,
                    at_ms: 1,
                    event: AgentEvent::Started {
                        native_session_id: "followup-native".into(),
                        model: "fake".into(),
                    },
                },
            )
            .unwrap();
            root.live.client().stop(child).unwrap();
            wait_for(&events, child, |event| {
                matches!(event, AgentEvent::Exited { .. })
            });
            if cold {
                root.live
                    .supervisor_handle()
                    .unwrap()
                    .forget(child)
                    .unwrap();
            }
            root.live.refresh();
        } else {
            assert_eq!(
                root.live.supervisor_handle().unwrap().status(child),
                Some(SessionStatus::Running)
            );
            assert!(
                root.live
                    .client()
                    .send(child, "追記")
                    .unwrap_err()
                    .contains("a prompt is already active")
            );
        }
        let key = target.key;
        let reloaded_target = root.children()[0].target.clone();
        if queued {
            root.queue.enqueue(key.clone(), "追記", 1).unwrap();
            let parent = parent.as_ref().unwrap();
            root.thread_errors.insert(parent.clone(), "前の配送エラー".into());
            assert!(!root.try_start_queue_send(&key).unwrap());
            root.resume_child_queue(&key).unwrap();
            assert!(root.child_queue_resume_pending(&key));
            assert!(!root.try_start_queue_send(&key).unwrap());
            wait_for_child_prompt_jobs(&mut root);
            assert!(root.queue.list(&key).is_empty());
            assert!(!root.thread_errors.contains_key(parent));
        } else {
            edit_child(&mut root, reloaded_target, "追記");
            root.handle_key("ctrl-enter").unwrap();
            wait_for_child_prompt_jobs(&mut root);
        }
        if !stopped {
            assert_eq!(root.queue.list(&key)[0].text, "追記");
            assert!(!root.try_start_queue_send(&key).unwrap());
            assert!(sends.try_recv().is_err());
            busy.store(false, std::sync::atomic::Ordering::SeqCst);
            child_events
                .send(AgentEvent::TurnCompleted {
                    turn_id: "active".into(),
                    outcome: TurnOutcome::Completed,
                })
                .unwrap();
            wait_for(&events, child, |event| {
                matches!(event, AgentEvent::TurnCompleted { .. })
            });
            assert!(root.try_start_queue_send(&key).unwrap());
            super::super::refresh::wait_agent_jobs(&mut root);
            assert!(root.queue.list(&key).is_empty());
        }
        let actual = sends.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(actual.plan_mode, expected.plan_mode);
        assert_eq!(actual.model, expected.model);
        assert_eq!(actual.effort, expected.effort);
        assert_eq!(actual.service_tier, expected.service_tier);
        assert_eq!(root.displayed_key(), parent);
        assert!(!root.child_followup_open());
        assert!(root.live.supervisor_handle().unwrap().list().iter().any(
            |info| info.thread_id == *child
                && info.delegated
                && info.parent.as_ref() == Some(&ids[0])
        ));
    }
}

#[test]
fn stop_one_or_all_descendants_without_stopping_parent() {
    use hisyocode_core::agent::{ProviderId, delegate::RemoteDelegation};
    let (mut root, ids, events) = fixture(
        FakeScript::new("stop-child-native"),
        &[None, Some(0), Some(0), Some(1)],
    );
    let parent = root.displayed_key();
    let target = root
        .children()
        .into_iter()
        .find(|child| child.target.thread == ids[2])
        .unwrap()
        .target;
    let supervisor = root.live.supervisor_handle().unwrap();
    let grandchild_link = RemoteDelegation {
        parent_key: ThreadKey(format!("codex/{}", ids[2].0)), parent_remote: None,
        parent_thread: ids[2].clone(), child_key: ThreadKey("codex/grandchild".into()),
        child_remote: None, child_thread: ThreadId("grandchild".into()), target_label: "手元".into(), launch_route: None,
        provider: ProviderId("codex".into()), model: None, cwd: std::env::current_dir().unwrap(),
        branch: None, created_at: 0, delivered: false, work_split_attempt: None,
    };
    root.remote_delegations.push(grandchild_link.clone());
    root.stop_child(&target).unwrap();
    assert!(root.remote_delegations[0].delivered);
    root.drive_delegation_watches();
    assert!(root.remote_delegations[0].delivered);
    wait_for(&events, &ids[2], |event| {
        matches!(event, AgentEvent::Exited { .. })
    });
    for index in [0, 1, 3] {
        assert!(!supervisor.status(&ids[index]).unwrap().is_exited());
    }
    root.live.refresh();
    root.dispatch("thread.stopChildren").unwrap();
    wait_for_stops(&mut root);
    for index in [1, 3] {
        assert!(supervisor.status(&ids[index]).unwrap().is_exited());
    }
    assert!(!supervisor.status(&ids[0]).unwrap().is_exited());
    assert_eq!(root.displayed_key(), parent);
}

#[test]
fn stopping_parent_also_stops_descendants_even_after_parent_exit() {
    for parent_exited in [false, true] {
        let (mut root, ids, events) = fixture(
            FakeScript::new("stop-parent-native"),
            &[None, Some(0), Some(1)],
        );
        if parent_exited {
            root.live.client().stop(&ids[0]).unwrap();
            wait_for(&events, &ids[0], |event| {
                matches!(event, AgentEvent::Exited { .. })
            });
            root.live.refresh();
        }
        let parent = root.displayed_key();
        root.dispatch("thread.stop").unwrap();
        wait_for_stops(&mut root);
        assert!(ids.iter().all(|id| {
            root.live
                .supervisor_handle()
                .unwrap()
                .status(id)
                .unwrap()
                .is_exited()
        }));
        assert_eq!(root.displayed_key(), parent);
    }
}

#[test]
fn stopping_parent_does_not_advance_another_parents_pending_child_revision() {
    let (mut root, ids, _) = fixture(FakeScript::new("local-native"), &[None, None]);
    let parent = root.displayed_key().unwrap();
    let other = ThreadKey::of(&root.list.sessions[1]);
    root.child_controls.pending_remote_stops.insert(
        ("peer-q".into(), "child-q".into()),
        PendingRemoteStop { parent: other, job: None, last_attempt: None },
    );
    root.control_thread_with_children(true).unwrap();
    assert_eq!(root.delegation_stop_revisions.get(&ThreadKey("@peer-q:child-q".into())), None);
    assert!(root.delegation_stop_revisions[&parent] > 0);
    assert!(!root.child_controls.pending_remote_stops.is_empty());
    assert_eq!(ids.len(), 2);
}

#[test]
fn followup_clears_editor_before_running_beside_manual_jobs_and_restores_on_error() {
    let (mut root, ids, events) =
        fixture(FakeScript::new("async-followup-native"), &[None, Some(0)]);
    let target = root.children()[0].target.clone();
    root.desktop_services = true;
    root.manual_job_busy = true;
    root.serial_command("project.action.run", || Ok(()), |_, _| Ok(())).unwrap();

    edit_child(&mut root, target.clone(), "追記");
    root.handle_key("enter").unwrap();
    assert!(root.child_controls.followup_draft.is_empty());
    assert!(!root.child_followup_open());
    let _ = root.handle_key("enter");
    assert_eq!(root.child_controls.followup_sends.len(), 1);
    wait_for_child_prompt_jobs(&mut root);
    wait_for(&events, &ids[1], |event| {
        matches!(event, AgentEvent::Item { kind: hisyocode_core::agent::ItemKind::UserMessage, text, .. } if text == "追記")
    });
    assert_eq!(root.manual_jobs.len(), 1);
    assert_eq!(root.manual_jobs[0].0, "project.action.run");
    assert!(root.manual_job_busy);
    wait_for(&events, &ids[1], |event| matches!(event, AgentEvent::TurnCompleted { .. }));

    root.turn_options.insert(target.key.clone(), hisyocode_core::agent::TurnOptions {
        effort: Some("unsupported".into()),
        ..Default::default()
    });
    let parent = root.child_parent_key().unwrap();
    edit_child(&mut root, target.clone(), "  復元する追記  ");
    root.handle_key("enter").unwrap();
    assert!(root.child_controls.followup_draft.is_empty());
    wait_for_child_prompt_jobs(&mut root);
    assert_eq!(root.child_controls.followup_draft, "  復元する追記  ");
    assert!(root.child_followup_open());
    assert!(root.child_controls.followup_target.as_ref().unwrap().child == target);
    assert!(root.thread_errors[&parent].contains("追記できませんでした"));
}

#[test]
fn selection_clears_drafts_and_late_send_keeps_reopened_editor() {
    let (mut root, ids, _) = fixture(
        FakeScript::new("late-child-followup-native"),
        &[None, Some(0), None, Some(2)],
    );
    let parent = root.displayed_key().unwrap();
    let other = root.children()[0].target.key.clone();
    let target = root.children()[0].target.clone();
    root.desktop_services = true;
    root.turn_options.insert(target.key.clone(), hisyocode_core::agent::TurnOptions {
        effort: Some("unsupported".into()),
        ..Default::default()
    });
    edit_child(&mut root, target.clone(), "同じ追記");
    root.child_controls.answer_target = Some((target.key.clone(), "ask".into()));
    root.child_controls.answer_draft = "古い回答".into();
    root.send_child_followup().unwrap();
    root.select_key(&other);
    assert_eq!(root.input_target(), Some(InputField::Composer));
    root.type_text("切り替え先の下書き");
    assert_eq!(root.composer.draft, "切り替え先の下書き");
    assert!(root.child_controls.followup_draft.is_empty());
    assert!(root.child_controls.answer_draft.is_empty());
    assert!(root.child_controls.answer_target.is_none());
    assert!(!root.child_followup_open());
    let another = ThreadKey::of(
        root.list
            .sessions
            .iter()
            .find(|session| session.id.0 == ids[2].0)
            .unwrap(),
    );
    root.select_key(&another);
    let another_target = root.children()[0].target.clone();
    edit_child(&mut root, another_target, "別の追記");
    wait_for_child_prompt_jobs(&mut root);
    assert_eq!(root.displayed_key(), Some(another));
    assert_eq!(root.child_controls.followup_draft, "別の追記");
    assert!(root.thread_errors[&parent].contains("追記できませんでした"));
    assert_eq!(root.child_controls.failed_followup_drafts[&target.key], "同じ追記");

    root.select_key(&parent);
    edit_child(&mut root, target.clone(), "別の初期文面");
    assert_eq!(root.child_controls.followup_draft, "同じ追記");
    root.send_child_followup().unwrap();
    root.close_child_followup();
    edit_child(&mut root, target, "同じ追記");
    wait_for_child_prompt_jobs(&mut root);
    assert_eq!(root.child_controls.followup_draft, "同じ追記");
    assert!(root.child_followup_open());

    root.turn_options.clear();
    root.send_child_followup().unwrap();
    wait_for_child_prompt_jobs(&mut root);
    assert!(!root.child_followup_open());
    assert_eq!(root.input_target(), Some(InputField::Composer));
    root.type_text("親への入力");
    assert!(root.composer.draft.ends_with("親への入力"));
}

#[gpui::test]
fn failed_followup_keeps_its_draft_when_another_child_is_open(_cx: &mut gpui::TestAppContext) {
    let (mut root, _, _) = fixture(
        FakeScript::new("same-parent-child-followup-native"),
        &[None, Some(0), Some(0)],
    );
    let parent = root.displayed_key().unwrap();
    let children = root.children();
    assert_eq!(children.len(), 2);
    let failed = children[0].target.clone();
    let other = children[1].target.clone();
    root.turn_options.insert(failed.key.clone(), hisyocode_core::agent::TurnOptions {
        effort: Some("unsupported".into()),
        ..Default::default()
    });

    edit_child(&mut root, failed.clone(), "失敗した子の文面");
    root.send_child_followup().unwrap();
    edit_child(&mut root, other, "別の子の文面");
    wait_for_child_prompt_jobs(&mut root);

    assert_eq!(root.child_controls.followup_draft, "別の子の文面");
    assert_eq!(root.child_controls.failed_followup_drafts[&failed.key], "失敗した子の文面");
    assert!(root.thread_errors[&parent].contains("追記できませんでした"));
    edit_child(&mut root, failed, "初期文面");
    assert_eq!(root.child_controls.followup_draft, "失敗した子の文面");
}

#[test]
fn native_forks_and_transfers_are_excluded_from_both_group_stops() {
    let home = tempfile::tempdir().unwrap();
    for command in ["thread.stop", "thread.stopChildren"] {
        let (mut root, ids, _) =
            fixture(FakeScript::new("fork-native"), &[None, Some(0), None]);
        let supervisor = root.live.supervisor_handle().unwrap();
        let (provider, mut params, _) = supervisor.start_meta(&ids[0]).unwrap();
        params.fork_from_native_id = Some("fork-native".into());
        let fork = supervisor
            .fork_owned(home.path(), &provider, params, ids[0].clone(), "分岐".into(), None)
            .unwrap();
        let mut fork_row = session(&fork.0, "分岐", TurnStatus::Completed);
        let parent_id = root.list.selected_session().unwrap().id.clone();
        fork_row.parent = Some(parent_id.clone());
        let mut rows = root.list.sessions.clone();
        rows.push(fork_row);
        let transfer = &mut rows[2];
        transfer.parent = Some(parent_id);
        let parent = root.displayed_key().unwrap();
        root.sidebar
            .store
            .set_parent(ThreadKey::of(transfer), Some(parent.clone()), 1);
        root.list = crate::session_list::SessionList::new(rows);
        root.select_key(&parent);
        root.live.refresh();
        assert_eq!(
            root.children()
                .iter()
                .map(|child| &child.target.thread)
                .collect::<Vec<_>>(),
            [&ids[1]]
        );

        root.desktop_services = true;
        root.manual_job_busy = true;
        root.dispatch(command).unwrap();
        assert!(root.manual_jobs.is_empty());
        assert!(root.thread_controls.contains_key(&(ids[1].0.clone(), true)));
        assert_eq!(
            root.thread_controls.contains_key(&(ids[0].0.clone(), true)),
            command == "thread.stop"
        );
        root.dispatch("thread.stopChildren")
            .unwrap_or_else(|error| {
                assert_eq!(error, "実行中の子スレッドはありません");
            });
        wait_for_stops(&mut root);
        assert!(supervisor.status(&ids[1]).unwrap().is_exited());
        assert!(!supervisor.status(&fork).unwrap().is_exited());
        assert!(!supervisor.status(&ids[2]).unwrap().is_exited());
        assert_eq!(
            supervisor.status(&ids[0]).unwrap().is_exited(),
            command == "thread.stop"
        );
    }
}

#[test]
fn new_approval_keeps_the_active_secret_answer_and_isolates_parent_input() {
    let (mut root, ids, _) =
        fixture(FakeScript::new("secret-child"), &[None, Some(0), Some(0)]);
    root.live.pending.push((ids[1].clone(), secret_question()));
    root.sync_child_answer_target();
    root.composer.set_draft("親の下書き");
    root.focus = Focus::ChildApprovalAnswer;
    root.type_text("秘密の下書き");
    root.live.pending.push((
        ids[2].clone(),
        request(
            "new",
            ApprovalKind::Other {
                summary: "確認".into(),
            },
        ),
    ));
    let mut rows = root.list.sessions.clone();
    rows[2].updated_at = Some(100);
    root.list.sessions = rows;
    assert_eq!(root.children()[0].target.thread, ids[2]);
    root.sync_child_answer_target();
    assert_eq!(root.current_child_question().unwrap().0.thread, ids[1]);
    assert_eq!(root.focus, Focus::ChildApprovalAnswer);
    assert!(root.child_answer_secret());
    assert_eq!(root.child_controls.answer_draft, "秘密の下書き");
    for stroke in ["ctrl-shift-enter", "ctrl-s"] {
        root.handle_key(stroke).unwrap();
    }
    assert_eq!(root.child_controls.answer_draft, "秘密の下書き");

    root.live.pending.remove(0);
    root.sync_child_answer_target();
    assert_eq!(
        root.child_controls.active_approval.as_ref().unwrap().1,
        "new"
    );
    assert_eq!(root.focus, Focus::List);
    assert!(root.child_controls.answer_draft.is_empty());
    assert_eq!(root.input_target(), None);
    root.type_text("続きの入力");
    for stroke in [
        "enter",
        "ctrl-enter",
        "cmd-enter",
        "ctrl-shift-enter",
        "ctrl-s",
        "backspace",
    ] {
        root.handle_key(stroke).unwrap();
    }
    assert_eq!(root.composer.draft, "親の下書き");
    assert!(root.local_jobs.is_empty());
    let other = ThreadKey::of(&root.list.sessions[2]);
    root.select_key(&other);
    assert!(!root.child_controls.returned_to_list);
    assert_eq!(root.input_target(), Some(InputField::Composer));
    root.type_text("別の会話への入力");
    assert_eq!(root.composer.draft, "別の会話への入力");
}

fn secret_question() -> ApprovalRequest {
    request(
        "secret",
        ApprovalKind::UserInput {
            prompt: "質問".into(),
            questions: vec![InputQuestion {
                id: "0".into(),
                header: "入力".into(),
                question: "値は？".into(),
                options: Vec::new(),
                is_secret: true,
                is_other: true,
                multi_select: false,
            }],
        },
    )
}

#[test]
fn approval_and_reply_failures_are_shown_on_the_parent() {
    for request in [
        secret_question(),
        request(
            "missing",
            ApprovalKind::Other {
                summary: "確認".into(),
            },
        ),
    ] {
        let (mut root, ids, _) = fixture(FakeScript::new("approval-failure"), &[None, Some(0)]);
        let parent = root.displayed_key().unwrap();
        let id = request.id.clone();
        let question = matches!(request.kind, ApprovalKind::UserInput { .. });
        // The last UI snapshot contains a request which the supervisor no longer has.
        root.live.pending.push((ids[1].clone(), request));
        let target = root.children()[0].target.clone();
        if question {
            root.sync_child_answer_target();
            root.focus = Focus::ChildApprovalAnswer;
            root.type_text("秘密");
            root.handle_key("ctrl-enter").unwrap();
        } else {
            root.decide_child_approval(&target, &id, ApprovalDecision::Accept)
                .unwrap();
        }
        root.live.client().stop(&ids[1]).unwrap();
        process_approval(&mut root);
        assert_eq!(root.displayed_key(), Some(parent.clone()));
        let error = root
            .shown_error()
            .expect("the parent shows the failed child operation");
        assert_eq!(&root.thread_errors[&parent], error);
        assert!(!error.contains("秘密"));
        assert!(!root.approval_hidden(&RootView::child_approval_key(&target), &id));
    }
}

#[test]
fn local_graph_combines_turn_links_and_provider_segments_and_excludes_transfers() {
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};
    let mut parent = session("parent", "親", TurnStatus::Completed);
    let mut segment = session("segment", "切り替え先", TurnStatus::Completed);
    let mut child = session("child", "子", TurnStatus::Completed);
    let via_turn = session("via-turn", "履歴からの子", TurnStatus::Completed);
    let mut via_meta = session("via-meta", "引き継ぎ先", TurnStatus::Completed);
    via_meta.parent = Some(via_turn.id.clone());
    let mut deleted = session("deleted", "削除済み", TurnStatus::Completed);
    parent.parent = Some(via_meta.id.clone());
    child.parent = Some(segment.id.clone());
    segment.parent = Some(parent.id.clone());
    deleted.parent = Some(parent.id.clone());
    segment.turns[0].items.push(TurnItem::Subagent {
        child: via_turn.id.clone(),
    });
    let parent_key = ThreadKey::of(&parent);
    let child_key = ThreadKey::of(&child);
    let via_turn_key = ThreadKey::of(&via_turn);
    let via_meta_key = ThreadKey::of(&via_meta);
    let deleted_key = ThreadKey::of(&deleted);
    let segment_key = ThreadKey::of(&segment);
    let unrelated = session("unrelated", "子なし", TurnStatus::Completed);
    let unrelated_key = ThreadKey::of(&unrelated);
    let mut root =
        RootView::with_sessions(vec![parent, segment, child, via_turn, via_meta, deleted, unrelated]);
    root.sidebar
        .store
        .set_parent(via_meta_key.clone(), Some(via_turn_key.clone()), 1);
    root.sidebar.store.delete(deleted_key, 1);
    root.provider_switch.store.chains.insert(
        parent_key.clone(),
        SwitchChain {
            anchor: parent_key.clone(),
            segments: [parent_key.clone(), segment_key]
                .into_iter()
                .map(|key| SwitchSegment {
                    key,
                    provider: "codex".into(),
                    model: None,
                    started_at: None,
                })
                .collect(),
            pending: None,
        },
    );
    root.select_key(&parent_key);
    let children: BTreeSet<_> = root
        .children()
        .into_iter()
        .map(|child| child.target.key)
        .collect();
    assert_eq!(children, BTreeSet::from([child_key, via_turn_key]));
    root.select_key(&unrelated_key);
    assert!(!root.has_local_child_link(&unrelated_key));
    assert!(root.children().is_empty());
}
