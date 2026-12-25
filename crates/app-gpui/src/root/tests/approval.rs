use super::*;

#[gpui::test]
fn approval_is_hidden_before_the_background_job_runs(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let (live, id) = start_waiting_child();
        let mut root = RootView::with_sessions(vec![session(&id.0, "承認", TurnStatus::WaitingApproval)]);
        root.live = live;
        root.list.select(0);
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, _| {
        assert!(root.has_open_approval());
        root.dispatch("approval.allow").unwrap();
        assert!(!root.has_open_approval());
        assert_eq!(root.local_jobs.len(), 1);
        assert_eq!(root.live.pending.len(), 1);
    });
}

pub(super) fn start_waiting_child() -> (LivePanel, ThreadId) {
    let mut live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("native-child"));
    live.cwd = "/tmp/example".into();
    let child = live.start().unwrap();
    live.pending.push((child.clone(), ApprovalRequest {
        id: "child-call".into(),
        turn_id: "turn".into(),
        item_id: None,
        kind: ApprovalKind::Command {
            command: format!("ls {}", "/長いパス\n".repeat(50)),
            cwd: "/tmp/example".into(),
        },
        detail: None, reason: None, diff: None,
    }));
    (live, child)
}

#[test]
fn plan_mode_in_approval_dock_changes_only_after_acceptance() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript};

    for (action, desktop_services, planning) in [("deny", false, true), ("allow", false, false), ("always", true, false)] {
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native-plan");
        script.rules.push(FakeRule {
            text: "plan".into(),
            events: vec![AgentEvent::Approval { request: ApprovalRequest {
                id: "exit-plan".into(), turn_id: "plan".into(), item_id: None,
                kind: ApprovalKind::Other { summary: "ExitPlanMode".into() },
                detail: Some("# 計画".into()), reason: None, diff: None,
            } }],
        });
        let mut live = LivePanel::fake(script);
        live.cwd = home.path().display().to_string();
        let (ready, approval) = std::sync::mpsc::channel();
        live.supervisor_handle().unwrap().subscribe(Arc::new(move |event| {
            if matches!(event.event, AgentEvent::Approval { .. }) {
                let _ = ready.send(());
            }
        }));
        let id = live.start().unwrap();
        live.send_to(&id, "plan").unwrap();
        approval.recv_timeout(Duration::from_secs(5)).unwrap();
        live.refresh();
        let row = session(&id.0, "計画", TurnStatus::WaitingApproval);
        let key = ThreadKey::of(&row);
        let other = session("another-plan", "別の計画", TurnStatus::Completed);
        let other_key = ThreadKey::of(&other);
        let mut root = RootView::with_sessions(vec![row, other]);
        root.live = live;
        root.term_base = Some(home.path().into());
        root.select_key(&key);
        root.set_thread_plan_mode(&key, true).unwrap();
        root.set_thread_plan_mode(&other_key, true).unwrap();
        root.desktop_services = desktop_services;
        root.decide_current_approval(action).unwrap();
        if desktop_services {
            assert!(root.plan_mode());
            // The RPC may finish after the user has selected another thread.
            root.select_key(&other_key);
            let (_, answer) = root.local_jobs.pop().unwrap();
            answer().unwrap()(&mut root).unwrap();
        }
        assert_eq!(root.thread_turn_options(&key).plan_mode, Some(planning));
        assert_eq!(root.thread_turn_options(&other_key).plan_mode, Some(true));
        assert_eq!(hisyocode_core::session::plan_doc::load(home.path(), &key).unwrap().unwrap().planning, planning);
    }
}

#[test]
fn remote_plan_approval_dock_persists_work_mode() {
    use std::io::{BufRead, BufReader, Read, Write};
    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (live, id) = start_waiting_child();
    let mut request = live.pending[0].1.clone();
    request.kind = ApprovalKind::Other { summary: "ExitPlanMode".into() };
    let mut root = RootView::with_sessions(Vec::new());
    root.term_base = Some(home.path().into());
    root.set_remotes(vec![hisyocode_core::text::links::Remote {
        id: "peer".into(), name: "Peer".into(), origin, token: String::new(),
        routes: Vec::new(),
    }]);
    root.remotes[0].panel.threads = live.threads.clone();
    root.remotes[0].panel.pending.push((id.clone(), request));
    root.select_remote("peer".into(), id.clone());
    let key = root.displayed_key().unwrap();
    root.set_thread_plan_mode(&key, true).unwrap();
    root.decide_current_approval("always").unwrap();
    assert!(root.plan_mode());

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" { break; }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = Some(value.trim().parse().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        let response = r#"{"id":"1","body":null}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
        assert_eq!(request.method, "agent.approve");
        assert_eq!(request.body["threadId"], id.0);
        assert_eq!(request.body["decision"], "accept_for_session");
    });
    let (_, answer) = root.local_jobs.pop().unwrap();
    answer().unwrap()(&mut root).unwrap();
    server.join().unwrap();
    assert!(!root.plan_mode());
    assert_eq!(root.thread_turn_options(&key).plan_mode, Some(false));
    assert!(!hisyocode_core::session::plan_doc::load(home.path(), &key).unwrap().unwrap().planning);
}

#[test]
fn approval_is_only_shown_for_the_requesting_child() {
    let (live, id) = start_waiting_child();
    let parent = session("h-parent", "親", TurnStatus::Completed);
    let mut child = session(&id.0, "子", TurnStatus::WaitingApproval);
    child.parent = Some(parent.id.clone());
    let mut root = RootView::with_sessions(vec![parent, child]);
    root.live = live;
    root.list.select(0);
    assert!(!root.has_open_approval());
    root.list.select(1);
    assert!(root.has_open_approval());
    assert_eq!(root.local_approvals().next().unwrap().0, id);
}

#[gpui::test]
fn approval_buttons_are_between_transcript_and_composer(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let (live, id) = start_waiting_child();
        let mut row = session(&id.0, "承認", TurnStatus::WaitingApproval);
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "確認する文章。\n".repeat(120) });
        let mut root = RootView::with_sessions(vec![row]);
        root.live = live;
        root.list.select(0);
        root
    });
    for (width, height) in [(960., 720.), (1600., 1000.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let transcript = cx.debug_bounds("detail").unwrap();
        let dock = cx.debug_bounds("approval-dock").unwrap();
        let composer = cx.debug_bounds("composer").unwrap();
        assert!(transcript.bottom() <= dock.top(), "{transcript:?} {dock:?}");
        assert!(dock.bottom() <= composer.top());
        assert_eq!(dock.left(), composer.left());
        assert_eq!(dock.size.width, composer.size.width);
        for id in ["approval-allow", "approval-always", "approval-deny"] {
            let button = cx.debug_bounds(id).unwrap();
            assert!(button.top() >= dock.top() && button.bottom() <= dock.bottom(), "{id}");
            assert!(button.left() >= dock.left() && button.right() <= dock.right(), "{id}");
        }
    }
}

#[test]
fn approval_allow_reads_the_latest_supervisor_request() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = crate::live::LivePanel::fake(crate::live::tests::script());
    root.dispatch("thread.new").unwrap();
    root.new_thread.cwd = "/tmp/example".into();
    root.composer.set_draft("hello");
    root.dispatch("composer.send").unwrap();
    root.live.select_thread(0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while root.live.threads.first().and_then(|row| row.native_session_id.clone()).is_none() {
        root.live.refresh();
        assert!(std::time::Instant::now() < deadline, "thread never started");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // 要求が来るまで待つ（ここだけ読み直す）。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while root.live.pending.is_empty() {
        root.live.refresh();
        assert!(std::time::Instant::now() < deadline, "approval never arrived");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // 読み直し前の状態に戻す（承認の要求は来ているが、画面側の写しはまだ空）。
    root.live.pending.clear();
    assert!(!root.has_open_approval());
    root.dispatch("approval.allow").expect("allow from supervisor");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        root.live.refresh();
        if root.live.pending.is_empty() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "still pending: {:?}", root.live.pending);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn answers_wait_for_every_question_and_can_retry_the_last_reply() {
    use hisyocode_core::agent::InputQuestion;
    let questions = ["a", "b"].map(|id| InputQuestion {
        id: id.into(), header: String::new(), question: id.into(), options: vec![], is_secret: false, is_other: false,
        multi_select: false,
    });
    let mut saved = BTreeMap::new();
    assert_eq!(collect_input_answer(&mut saved, &questions, vec!["one".into()]).unwrap(), None);
    for value in ["two", "retry"] {
        let replies = collect_input_answer(&mut saved, &questions, vec![value.into()]).unwrap().unwrap();
        assert_eq!(replies, [("a".into(), vec!["one".into()]), ("b".into(), vec![value.into()])].into());
    }
}

struct ReviewAdapter(Arc<std::sync::Mutex<Vec<String>>>);

struct ReviewLive(Arc<std::sync::Mutex<Vec<String>>>, std::sync::mpsc::Sender<hisyocode_core::agent::AgentEvent>);

impl hisyocode_core::agent::Adapter for ReviewAdapter {
    fn id(&self) -> ProviderId { ProviderId("codex".into()) }
    fn capabilities(&self) -> hisyocode_core::agent::Capabilities { hisyocode_core::agent::Capabilities::all() }
    fn probe(&self) -> hisyocode_core::agent::Availability {
        hisyocode_core::agent::Availability::Ready { version: "test".into() }
    }
    fn start(
        &self, params: StartParams, events: std::sync::mpsc::Sender<hisyocode_core::agent::AgentEvent>,
    ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError> {
        let _ = events.send(hisyocode_core::agent::AgentEvent::Started {
            native_session_id: "native-review".into(), model: "test".into(),
        });
        self.0.lock().unwrap().push(format!("start:{:?}", params.permission_mode));
        Ok(Box::new(ReviewLive(self.0.clone(), events)))
    }
}

impl hisyocode_core::agent::Live for ReviewLive {
    fn native_session_id(&self) -> Option<String> { Some("native-review".into()) }
    fn send(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn steer(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> {
        let _ = self.1.send(hisyocode_core::agent::AgentEvent::Exited { code: Some(0) });
        Ok(())
    }
    fn retry_approval_review(
        &self, review: &hisyocode_core::session::ApprovalReview,
    ) -> Result<(), hisyocode_core::agent::AgentError> {
        self.0.lock().unwrap().push(review.id.clone());
        Ok(())
    }
}

#[gpui::test]
fn auto_review_transcript_requires_a_separate_confirmation_click(cx: &mut gpui::TestAppContext) {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let agent = Box::new(crate::live::LocalAgent::new(vec![Arc::new(ReviewAdapter(calls.clone()))]));
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut live = LivePanel::new(agent);
        live.cwd = "/tmp".into();
        let id = live.start().unwrap();
        let mut row = session(&id.0, "自動審査", TurnStatus::Completed);
        let review = serde_json::from_value(serde_json::json!({
            "id": "denial-only", "thread_id": "native-review", "decision": "denied",
            "reason": "The operation wrote outside the workspace.", "risk_level": "high",
            "action": {"type":"command","source":"shell","command":"printf test","cwd":"/tmp"},
            "denied_event": {"id": "denial-only"},
        })).unwrap();
        row.turns[0].items.push(TurnItem::ApprovalReview(review));
        let mut second_review = match row.turns[0].items.last().unwrap() {
            TurnItem::ApprovalReview(review) => review.clone(),
            _ => unreachable!(),
        };
        second_review.id = "denial-later-turn".into();
        let mut later_turn = row.turns[0].clone();
        later_turn.index = 1;
        later_turn.items = vec![TurnItem::ApprovalReview(second_review)];
        row.turns.push(later_turn);
        let mut root = RootView::with_sessions(vec![row]);
        root.live = live;
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        draw(cx);
    };
    cx.simulate_resize(size(px(1250.), px(850.)));
    draw(cx);
    assert!(cx.debug_bounds("approval-review-result").is_some());
    assert!(cx.debug_bounds("approval-review-action").is_some());
    assert!(cx.debug_bounds("approval-review-reason").is_some());
    assert!(cx.debug_bounds("approval-review-retry").is_none());
    click(cx, "approval-review-open");
    assert!(cx.debug_bounds("approval-review-confirmation").is_some());
    assert_eq!(*calls.lock().unwrap(), ["start:Supervised"]);
    click(cx, "approval-review-retry");
    assert_eq!(*calls.lock().unwrap(), ["start:Supervised", "denial-later-turn"]);
    view.read_with(cx, |root, _| assert!(root.expanded_tools.is_empty()));
}

#[gpui::test]
fn auto_review_project_setting_applies_to_a_new_thread(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{project::project_meta, session::PermissionMode};
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    let other = home.path().join("other");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&other).unwrap();
    let test_home = home.path().to_owned();
    let initial_project = project.clone();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let agent = Box::new(crate::live::LocalAgent::new(vec![Arc::new(ReviewAdapter(calls.clone()))]));
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(test_home);
        root.live = LivePanel::new(agent);
        root.live.refresh();
        root.open_new_thread().unwrap();
        root.set_fresh_folder(initial_project.display().to_string());
        root.dispatch("settings.open").unwrap();
        root.settings.select_page(crate::settings::Page::Project);
        root
    });
    cx.simulate_resize(size(px(1400.), px(1000.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let choice = cx.debug_bounds("settings-project-permission-自動審査").unwrap();
    cx.simulate_click(choice.center(), gpui::Modifiers::default());
    assert_eq!(project_meta::get(&project_meta::load(home.path()), &project)
        .unwrap().default_permission, Some(PermissionMode::AutoReview));
    view.update(cx, |root, _| {
        root.close_settings();
        root.set_fresh_folder(other.display().to_string());
        assert_eq!(root.current_permission(), PermissionMode::Supervised);
        root.set_fresh_folder(project.display().to_string());
        assert_eq!(root.current_permission(), PermissionMode::AutoReview);
        root.set_composer_permission(PermissionMode::AutoEdits);
        assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
        root.close_new_thread();
        root.open_new_thread().unwrap();
        root.set_fresh_folder(project.display().to_string());
        assert_eq!(root.current_permission(), PermissionMode::AutoReview);
        root.composer.set_draft("確認");
        root.dispatch("composer.send").unwrap();
    });
    assert_eq!(*calls.lock().unwrap(), ["start:AutoReview"]);
}

#[test]
fn quoted_thread_keeps_source_permission_over_project_default() {
    use hisyocode_core::{project::project_meta, session::PermissionMode};
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    std::fs::create_dir(&project).unwrap();
    project_meta::set_default_permission(home.path(), &project, Some(PermissionMode::AutoReview)).unwrap();
    let mut source = session("source", "元", TurnStatus::Completed);
    source.cwd = Some(project.clone());
    let key = ThreadKey::of(&source);
    let mut root = RootView::with_sessions(vec![source]);
    root.term_base = Some(home.path().to_owned());
    root.turn_options.entry(key).or_default().permission_mode = Some(PermissionMode::AutoEdits);
    root.list.select(0);
    root.open_new_thread_from_message("引用").unwrap();
    assert!(root.new_thread.permission_overridden);
    assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
}

pub(super) type RecordedAnswers = Arc<std::sync::Mutex<Vec<(String, BTreeMap<String, Vec<String>>)>>>;

/// 起動するとすぐ質問を出し、回答を記録するだけのアダプタ。
pub(super) struct QuestionAdapter(pub(super) RecordedAnswers, pub(super) bool);

pub(super) struct QuestionLive(pub(super) RecordedAnswers, pub(super) std::sync::mpsc::Sender<hisyocode_core::agent::AgentEvent>);

impl hisyocode_core::agent::Adapter for QuestionAdapter {
    fn id(&self) -> ProviderId { ProviderId("fake".into()) }
    fn capabilities(&self) -> hisyocode_core::agent::Capabilities { hisyocode_core::agent::Capabilities::all() }
    fn probe(&self) -> hisyocode_core::agent::Availability {
        hisyocode_core::agent::Availability::Ready { version: "test".into() }
    }
    fn start(
        &self, _: hisyocode_core::agent::StartParams, events: std::sync::mpsc::Sender<hisyocode_core::agent::AgentEvent>,
    ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError> {
        use hisyocode_core::agent::{AgentEvent, InputOption, InputQuestion};
        let option = |label: &str| InputOption { label: label.into(), description: format!("{label} の説明") };
        let questions = vec![
            InputQuestion { id: "0".into(), header: "形式".into(), question: "どの形式？".into(),
                options: vec![option("要約"), option("詳細")], is_secret: self.1, is_other: true, multi_select: false },
            InputQuestion { id: "1".into(), header: "節".into(), question: "どの節を入れる？".into(),
                options: vec![option("序論"), option("本論"), option("結論")], is_secret: false, is_other: true, multi_select: true },
        ];
        let _ = events.send(AgentEvent::Started { native_session_id: "native-question".into(), model: "m".into() });
        let _ = events.send(AgentEvent::Approval { request: ApprovalRequest {
            id: "ask".into(), turn_id: "turn".into(), item_id: None,
            kind: ApprovalKind::UserInput { prompt: "どの形式？\nどの節を入れる？".into(), questions },
            detail: None, reason: None, diff: None,
        } });
        Ok(Box::new(QuestionLive(self.0.clone(), events)))
    }
}

impl hisyocode_core::agent::Live for QuestionLive {
    fn native_session_id(&self) -> Option<String> { Some("native-question".into()) }
    fn send(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn steer(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> {
        let _ = self.1.send(hisyocode_core::agent::AgentEvent::Exited { code: Some(0) });
        Ok(())
    }
    fn answer_input(
        &self, approval_id: &str, answers: &BTreeMap<String, Vec<String>>,
    ) -> Result<(), hisyocode_core::agent::AgentError> {
        self.0.lock().unwrap().push((approval_id.into(), answers.clone()));
        Ok(())
    }
}

#[gpui::test]
fn question_options_answer_on_click_and_allow_several_choices(cx: &mut gpui::TestAppContext) {
    let recorded = RecordedAnswers::default();
    let adapter = QuestionAdapter(recorded.clone(), false);
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
        live.cwd = "/tmp/example".into();
        let id = live.start().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.pending.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            live.refresh();
        }
        assert_eq!(live.pending.len(), 1);
        let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
        root.live = live;
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        draw(cx);
    };
    cx.simulate_resize(size(px(1000.), px(900.)));
    draw(cx);
    assert!(cx.debug_bounds("question-option-2").is_none());
    click(cx, "question-option-1");
    assert!(recorded.lock().unwrap().is_empty());
    // 2 問目は複数選択。押しても送らず、選び直せる。
    for option in ["question-option-0", "question-option-1", "question-option-2", "question-option-1"] {
        click(cx, option);
    }
    assert!(recorded.lock().unwrap().is_empty());
    view.read_with(cx, |root, _| {
        assert_eq!(root.input_choices.values().next().map(|(_, chosen)| chosen.clone()), Some(BTreeSet::from([0, 2])));
    });
    click(cx, "approval-send");
    assert_eq!(*recorded.lock().unwrap(), vec![("ask".to_string(), BTreeMap::from([
        ("0".to_string(), vec!["詳細".to_string()]),
        ("1".to_string(), vec!["序論".to_string(), "結論".to_string()]),
    ]))]);
    view.read_with(cx, |root, _| assert!(root.input_choices.is_empty() && root.input_answers.is_empty()));
}

#[gpui::test]
fn enter_answers_a_secret_question_without_sending_a_message(cx: &mut gpui::TestAppContext) {
    let adapter = QuestionAdapter(RecordedAnswers::default(), true);
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
        live.cwd = "/tmp/example".into();
        let id = live.start().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.pending.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            live.refresh();
        }
        let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
        root.live = live;
        root.list.select(0);
        root
    });
    view.update(cx, |root, _| {
        assert!(root.composer_secret());
        root.composer.set_draft("sk-secret-value");
        root.send_composer().unwrap();
        assert!(root.composer.history_is_empty());
    });
    view.read_with(cx, |root, _| {
        let saved = root.input_answers.values().next().expect("answer recorded");
        assert_eq!(saved.values().next(), Some(&vec!["sk-secret-value".to_string()]));
        assert!(root.composer.draft.is_empty());
    });
}

#[gpui::test]
fn deep_link_during_secret_question_stashes_the_fresh_draft(cx: &mut gpui::TestAppContext) {
    let adapter = QuestionAdapter(RecordedAnswers::default(), true);
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
        live.cwd = "/tmp/example".into();
        let id = live.start().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.pending.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            live.refresh();
        }
        let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
        root.live = live;
        root.list.select(0);
        root
    });
    view.update(cx, |root, _| {
        assert!(root.composer_secret());
        root.composer.set_draft("新規スレッドの書きかけ");
        root.text_input.composer_secret.set(true);
        root.composer.set_prompt_stashes(vec![
            PromptStash { draft: "新規スレッドの書きかけ".into(), attachments: Vec::new() },
        ]);
        root.open_link_draft(&deep_link::Draft::default(), None).unwrap();
        assert_eq!(root.composer.prompt_stashes()[0].draft, "新規スレッドの書きかけ");
        assert!(!root.composer_secret());
    });
}

#[gpui::test]
fn skipping_a_secret_question_clears_the_typed_value(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().to_path_buf();
    let adapter = QuestionAdapter(RecordedAnswers::default(), true);
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
        live.cwd = "/tmp/example".into();
        let id = live.start().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.pending.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            live.refresh();
        }
        let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
        root.live = live;
        root.list.select(0);
        root.start_draft_store(&home_path);
        root.composer.set_prompt_stashes(vec![
            PromptStash { draft: "保存した下書き A".into(), attachments: Vec::new() },
            PromptStash { draft: "保存した下書き B".into(), attachments: Vec::new() },
        ]);
        root.persist_thread_drafts();
        root
    });
    cx.simulate_resize(size(px(960.), px(700.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let stash_button = cx.debug_bounds("stash-btn").expect("退避ボタン");
    cx.simulate_click(stash_button.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        assert!(root.composer_secret());
        assert!(root.composer_menu.is_none());
        assert_eq!(root.composer.prompt_stashes().len(), 2);
    });
    let actions = cx.debug_bounds("composer-actions").expect("入力欄の操作");
    cx.simulate_click(actions.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("composer-actions-menu").is_some());
    assert!(cx.debug_bounds("composer.stashes").is_none());
    view.update(cx, |root, _| {
        assert!(root.composer_secret());
        root.composer_menu = Some(ComposerMenu::Stashes);
        assert_eq!(root.restore_composer_stash(0), Err("秘密の入力中は退避を使えません".into()));
        assert!(root.composer_menu.is_none());
        root.composer_menu = Some(ComposerMenu::Stashes);
        root.remove_composer_stash(0);
        assert!(root.composer_menu.is_none());
        assert_eq!(root.composer.prompt_stashes().len(), 2);
        root.composer.set_draft("sk-secret-value");
        root.decide_current_approval("deny").unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.composer.prompt_stashes().len(), 2);
        drop(root.take_draft_flush());
    });
    let saved: Vec<serde_json::Value> = serde_json::from_slice(
        &std::fs::read(home.path().join(".hisyocode/prompt-stashes.json")).unwrap(),
    ).unwrap();
    assert_eq!(saved.len(), 2);
}

#[gpui::test]
fn enter_in_the_composer_answers_the_open_question(cx: &mut gpui::TestAppContext) {
    let recorded = RecordedAnswers::default();
    let adapter = QuestionAdapter(recorded.clone(), false);
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
        live.cwd = "/tmp/example".into();
        let id = live.start().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.pending.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            live.refresh();
        }
        let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
        root.live = live;
        root.list.select(0);
        root
    });
    view.update(cx, |root, _| {
        assert!(root.composer_answers_question());
        for answer in ["箇条書きで", "全部"] {
            root.focus_composer();
            root.type_text(answer);
            root.handle_key("enter").unwrap();
            assert!(root.composer.draft.is_empty());
        }
        assert!(root.queue.threads.values().all(|queue| queue.items.is_empty()));
    });
    assert_eq!(*recorded.lock().unwrap(), vec![("ask".to_string(), BTreeMap::from([
        ("0".to_string(), vec!["箇条書きで".to_string()]),
        ("1".to_string(), vec!["全部".to_string()]),
    ]))]);
}

#[test]
fn approval_command_requires_selection() {
    let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::WaitingApproval)]);
    assert_eq!(root.dispatch("approval.allow"), Err("未選択".into()));
    root.list.select(0);
    assert_eq!(root.dispatch("approval.allow"), Err("承認の要求ではありません".into()));
}

#[test]
fn approval_displays_inner_shell_command_and_preserves_other_commands() {
    for (full, display) in [
        ("/usr/bin/zsh -lc 'touch flow-test.txt'", "touch flow-test.txt"),
        ("/usr/bin/zsh -lc pwd", "pwd"),
        ("bash -c \"printf '%s' hello\"", "printf '%s' hello"),
        ("sh -c 'printf '\\''%s'\\'' value'", "printf '%s' value"),
        ("sh -c 'one' trailing", "sh -c 'one' trailing"),
        ("node -c 'file.js'", "node -c 'file.js'"),
        (r#""C:\Program Files\Git\bin\bash.exe" -c 'printf ok'"#, "printf ok"),
    ] {
        assert_eq!(approval_command_label(full), display);
    }
}
