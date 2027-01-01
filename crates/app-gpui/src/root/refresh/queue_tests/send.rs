use super::*;

#[test]
fn state_file_reads_wait_for_saves_in_submission_order() {
    let home = tempfile::tempdir().unwrap();
    let mut root = RootView::new();
    root.start_state_writer(home.path().to_owned());
    let path = home.path().join("settings");
    for value in ["first", "second"] {
        let path = path.clone();
        root.save_state_file("test.settings.save", move || std::fs::write(path, value).map_err(|error| error.to_string())).unwrap();
    }
    let writer = root.state_writer.as_ref().unwrap();
    writer.after_pending_files().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(writer.file_revision(), 2);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "second");
}

#[test]
fn old_pr_poll_cannot_close_a_restarted_watch() {
    use hisyocode_core::git::pr_watch::PrWatch;
    let mut root = RootView::new();
    let key = (PathBuf::from("project"), 7);
    let old = WatchedPull::new(key.0.clone(), key.1, 1);
    root.pr_watches.insert(key.clone(), old);
    let old = root.pr_watches.remove(&key).unwrap().watch;
    root.pr_watches.insert(key.clone(), WatchedPull::new(key.0.clone(), key.1, 2));
    assert!(!root.finish_pr_watch(&key, 1, old, Some(("u".into(), hisyocode_core::git::prlink::PrState::Closed))));
    assert!(root.pr_watches.contains_key(&key));
    let current = PrWatch::new(key.0.clone(), key.1);
    assert!(root.finish_pr_watch(&key, 2, current, Some(("u".into(), hisyocode_core::git::prlink::PrState::Closed))));
    assert!(!root.pr_watches.contains_key(&key));
}

#[test]
fn automation_pr_delivery_retries_when_queue_lease_or_write_fails() {
    use hisyocode_core::automation::{Event, Rule, Store, Trigger};

    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path());
    let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
    let mut rule = Rule::new(&project);
    rule.name = "Review changes".into();
    rule.trigger = Trigger::PrReviewChanged;
    store.create_rule(rule).unwrap();
    let state_dir = home.path().join(".hisyocode");
    let lease = std::fs::OpenOptions::new().read(true).write(true)
        .open(state_dir.join("automation.lease")).unwrap();
    lease.try_lock().unwrap();
    let event = Event {
        trigger: Trigger::PrReviewChanged,
        at_ms: 123,
        context: serde_json::json!({"review":"APPROVED"}),
        manual: false,
    };
    let pending = deliver_pr_events(&store, home.path(), vec![(event, hisyocode_core::automation::PrDelivery::Review("review".into()))]);
    assert_eq!(pending.len(), 1);
    assert!(store.snapshot().unwrap().runs.is_empty());
    drop(lease);

    #[cfg(unix)]
    let pending = {
        use std::os::unix::fs::PermissionsExt;
        let original = state_dir.metadata().unwrap().permissions();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let writable = tempfile::NamedTempFile::new_in(&state_dir).is_ok();
        let pending = if writable {
            // Privileged test runners can write through directory permission bits.
            pending
        } else {
            deliver_pr_events(&store, home.path(), pending)
        };
        std::fs::set_permissions(&state_dir, original).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(store.snapshot().unwrap().runs.is_empty());
        pending
    };

    assert!(deliver_pr_events(&store, home.path(), pending).is_empty());
    let runs = store.snapshot().unwrap().runs;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].event.at_ms, 123);
    assert_eq!(runs[0].event.context["review"], "APPROVED");
}

#[test]
fn archive_pr_watch_persists_closed_and_merged_links_and_settles_the_conversation() {
    use hisyocode_core::git::prlink::{LinkKind, PrLink, PrState};
    use hisyocode_core::ui_prefs::ClosedPrAction;

    for (state, action) in [(PrState::Closed, ClosedPrAction::Settle), (PrState::Merged, ClosedPrAction::Keep)] {
        let home = tempfile::tempdir().unwrap();
        let session = super::super::super::test_session("watched", "会話", TurnStatus::Completed);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.sidebar = crate::sidebar::Sidebar::load_from(home.path().into());
        root.fill.prefs.closed_pr_action = action;
        let url = "https://example.org/project/pull/7";
        root.sidebar.link_item(key.clone(), PrLink {
            kind: LinkKind::Pr, number: 7, url: url.into(), title: None, state: PrState::Open,
        });
        let watch_key = (PathBuf::from("project"), 7);
        let watch = WatchedPull::new(watch_key.0.clone(), watch_key.1, 1);
        let poll = watch.watch.clone();
        root.pr_watches.insert(watch_key.clone(), watch);
        assert!(root.finish_pr_watch(&watch_key, 1, poll, Some((url.into(), state))));
        let saved = threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&key].links[0].state, state);
        assert!(matches!(saved.threads[&key].placement, threads::Placement::Settled { .. }));
    }
}

pub(super) const THREAD: &str = "h-queued-agy";

pub(super) const MESSAGE: &str = "queued message";

fn usage_limited_session(id: &str, completed_at_ms: u64) -> Session {
    let mut session = super::super::super::test_session(id, "usage limit", TurnStatus::Failed(ErrorClass::UsageLimit));
    session.agent = AgentKind::Claude;
    session.turns[0].completed_at = Some(completed_at_ms);
    session
}

fn set_usage_windows(root: &mut RootView, windows: &[(f32, Option<u64>)]) {
    use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};

    root.live.usage = vec![(ProviderId("claude".into()), None, UsageState::Known {
        snapshot: RateLimitSnapshot {
            plan: None,
            windows: windows.iter().map(|&(used_percent, resets_at_ms)| RateWindow {
                label: "test".into(), used_percent, window_minutes: None, resets_at_ms,
            }).collect(),
        },
        at_ms: root.sidebar.now_ms,
    })];
}

#[test]
fn auto_resume_waits_for_a_full_window_and_uses_the_latest_reset() {
    let session = usage_limited_session("recent", 200);
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session, usage_limited_session("old", 99)]);
    root.started_at_ms = 100;
    assert!(!root.update_auto_resumes(200));

    set_usage_windows(&mut root, &[(100.0, None), (100.0, Some(200)), (98.0, Some(400))]);
    assert!(!root.update_auto_resumes(200));
    assert!(root.queue.auto_resume.is_empty());

    set_usage_windows(&mut root, &[(100.0, Some(400)), (101.0, Some(500)), (99.0, Some(600))]);
    assert!(root.update_auto_resumes(201));
    assert_eq!(root.queue.auto_resume.len(), 1);
    let entry = root.queue.auto_resume[&key];
    assert_eq!(entry.completed_at_ms, 200);
    assert_eq!(entry.resume_at_ms(), 60_500);
    assert!(!entry.estimated);
    assert!(!root.update_auto_resumes(202));
}

#[test]
fn auto_resume_estimates_reset_after_waiting_for_usage_window() {
    let session = usage_limited_session("recent", 200);
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.started_at_ms = 100;

    assert!(!root.update_auto_resumes(60_199));
    assert!(root.queue.auto_resume.is_empty());

    assert!(root.update_auto_resumes(60_200));
    let entry = root.queue.auto_resume[&key];
    assert!(entry.estimated);
    assert_eq!(entry.resume_at_ms(), 200 + 30 * 60_000);
}

#[test]
fn auto_resume_uses_codex_reset_time_from_usage_limit_error() {
    let mut session = usage_limited_session("codex", 200);
    session.agent = AgentKind::Codex;
    session.turns[0].items.push(TurnItem::Error {
        class: ErrorClass::UsageLimit,
        message: "You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Oct 25th, 2026 5:41 AM.".into(),
    });
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.started_at_ms = 100;

    assert!(root.update_auto_resumes(201));
    let entry = root.queue.auto_resume[&key];
    assert!(!entry.estimated);
    assert!(entry.reset_at_ms > entry.completed_at_ms);
    assert_eq!(entry.reset_at_ms, hisyocode_core::providers::limit_actions::reset_from_message(
        "You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Oct 25th, 2026 5:41 AM."
    ).unwrap());
}

#[test]
fn auto_resume_fires_once_and_preserves_queued_text() {
    let mut root = RootView::with_sessions(["empty", "queued", "changed", "cancelled"].into_iter()
        .map(|id| usage_limited_session(id, 200)).collect());
    root.started_at_ms = 100;
    let keys: Vec<_> = root.list.sessions.iter().map(ThreadKey::of).collect();
    let [empty, queued, changed, cancelled] = keys.as_slice() else { unreachable!() };
    let item = root.queue.enqueue(queued.clone(), MESSAGE, 200).unwrap();
    root.queue.hold(queued);
    set_usage_windows(&mut root, &[(100.0, Some(500))]);
    assert!(root.update_auto_resumes(200));
    assert!(root.cancel_auto_resume(cancelled, 200));
    let mut next = super::super::super::test_session("changed", "new turn", TurnStatus::Running).turns.remove(0);
    next.index = 1;
    root.list.sessions[2].turns.push(next);

    assert!(!root.update_auto_resumes(60_499));
    assert!(root.queue.list(empty).is_empty());
    assert!(root.update_auto_resumes(60_500));
    assert_eq!(root.queue.list(empty)[0].text, "続き");
    assert_eq!(root.queue.next_to_send(queued, ThreadState::Idle), Some(item));
    assert!(root.queue.list(changed).is_empty());
    assert!(root.queue.list(cancelled).is_empty());
    assert!(root.queue.auto_resume.is_empty());
    assert!(!root.update_auto_resumes(60_501));
    assert_eq!(root.queue.list(empty).len(), 1);
}

#[gpui::test]
fn successful_turn_retires_stale_usage_limit_before_reset_and_delivers_queue(cx: &mut gpui::TestAppContext) {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    let home = tempfile::tempdir().unwrap();
    resume(&root);
    root.list.sessions[0].turns[0].completed_at = Some(250);
    root.started_at_ms = 220; // Reservation was persisted before this app started.
    root.sidebar.now_ms = 300;
    root.queue.auto_resume.insert(key.clone(), AutoResume {
        completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false,
    });
    root.queue.save(home.path()).unwrap();
    root.start_state_writer(home.path().to_owned());
    let enqueue_key = key.clone();
    let item = root.update_queue(move |queue| queue.enqueue(enqueue_key.clone(), MESSAGE, 270)).unwrap();
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert!(!root.queue.auto_resume.contains_key(&key));
        assert!(root.refresh.queue_item_sending(&item.id));
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
        assert!(!root.update_auto_resumes(60_500));
        root.state_writer.take();
    });
    expect_prompt(&events);
    let saved = QueueStore::load(home.path()).unwrap();
    assert!(saved.auto_resume.is_empty());
    assert!(saved.list(&key).is_empty());
}

#[test]
fn retiring_stale_usage_limit_preserves_manual_queue_hold() {
    let mut session = usage_limited_session("held", 200);
    let key = ThreadKey::of(&session);
    let mut next = super::super::super::test_session("held", "new turn", TurnStatus::Completed).turns.remove(0);
    next.index = 1;
    next.completed_at = Some(250);
    session.turns.push(next);
    let mut root = RootView::with_sessions(vec![session]);
    root.queue.auto_resume.insert(key.clone(), AutoResume {
        completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false,
    });
    let item = root.queue.enqueue(key.clone(), MESSAGE, 270).unwrap();
    root.queue.hold(&key);
    assert!(root.update_auto_resumes(300));
    assert!(!root.queue.auto_resume.contains_key(&key));
    assert!(root.queue.threads[&key].held);
    assert_eq!(root.queue.list(&key), vec![item]);
}

#[gpui::test]
fn usage_limit_pauses_background_queue_but_send_now_still_sends(cx: &mut gpui::TestAppContext) {
    let (mut root, key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
    resume(&root);
    root.list.sessions[0].turns[0].completed_at = Some(200);
    root.sidebar.now_ms = 300;
    root.queue.auto_resume.insert(key.clone(), AutoResume {
        completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false,
    });
    let item = root.queue.enqueue(key.clone(), MESSAGE, 200).unwrap();
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert_eq!(root.refresh.queue_flush_skips.get(&key), Some(&(item.id.clone(), "usage_limit")));
        assert!(root.refresh.queue_sending.is_empty());

        assert!(root.cancel_auto_resume(&key, 200));
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.is_empty());

        root.dispatch("queue.sendNow").unwrap();
        assert!(root.refresh.queue_item_sending(&item.id));
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
    });
    expect_prompt(&events);
}

#[gpui::test]
fn fallback_model_switch_sends_before_reset_and_finishes_matching_reservation(cx: &mut gpui::TestAppContext) {
    let (mut root, _key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
    let thread = resume(&root);
    root.list.sessions[0].agent = AgentKind::Claude;
    let key = ThreadKey::of(&root.list.sessions[0]);
    root.list.sessions[0].turns[0].completed_at = Some(200);
    root.sidebar.now_ms = 300;
    root.started_at_ms = 100;
    set_usage_windows(&mut root, &[(100.0, Some(50_000))]);
    assert!(root.update_auto_resumes(300));
    assert_eq!(root.queue.auto_resume[&key].completed_at_ms, 200);
    let session = root.list.sessions[0].clone();

    root.continue_after_fallback(&key, &session, &thread, "モデル sonnet".into()).unwrap();
    assert!(!root.queue.auto_resume.contains_key(&key));
    assert!(root.auto_resume_finished.contains(&(key.clone(), 200)));
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.contains_key(&key));
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
        assert!(!root.update_auto_resumes(301));
        assert!(!root.queue.auto_resume.contains_key(&key));
    });
    expect_event(&events, |event| matches!(event,
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. }
            if text == "上限に達したためモデル sonnetに切り替えました。続けてください。"));
}

#[gpui::test]
fn fallback_account_switch_sends_after_existing_reservation_is_finished(cx: &mut gpui::TestAppContext) {
    let (mut root, key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
    let thread = resume(&root);
    root.list.sessions[0].turns[0].completed_at = Some(200);
    root.sidebar.now_ms = 300;
    root.queue.auto_resume.insert(key.clone(), AutoResume {
        completed_at_ms: 200, reset_at_ms: 50_000, cancelled: false, estimated: false,
    });
    let session = root.list.sessions[0].clone();

    root.continue_after_fallback(&key, &session, &thread, "アカウント「予備」".into()).unwrap();
    assert!(!root.queue.auto_resume.contains_key(&key));
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.contains_key(&key));
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
    });
    expect_event(&events, |event| matches!(event,
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. }
            if text == "上限に達したためアカウント「予備」に切り替えました。続けてください。"));
}

pub(super) fn queued_root(status: TurnStatus) -> (RootView, ThreadKey, mpsc::Receiver<AgentEvent>) {
    queued_root_with(status, false)
}

#[test]
fn poll_agent_jobs_drives_the_next_queued_send_on_completion() {
    for job in ["reconnect", "interrupt", "queued send", "composer send"] {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let thread = resume(&root);
        match job {
            "reconnect" => {
                let (done, completed) = mpsc::channel();
                root.refresh.reconnecting.insert(key.clone(), ThreadJob(completed));
                done.send(Ok(ResumeAttempt::Connected(thread))).unwrap();
            }
            "interrupt" => {
                let (done, completed) = mpsc::channel();
                root.thread_controls.insert((thread.0, false), (None, completed));
                done.send(Ok(())).unwrap();
            }
            "queued send" => {
                let first = root.queue.enqueue(key.clone(), "previous prompt", 1).unwrap();
                let (done, completed) = mpsc::channel();
                root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
                    item: first, job: ThreadJob(completed), pending: None,
                });
                done.send(Ok(QueueDelivery::Sent(None))).unwrap();
            }
            "composer send" => {
                let (done, completed) = mpsc::channel();
                root.sending_threads.insert(key.clone(), ComposerSend {
                    job: ThreadJob(completed), draft: None, pending: None, open_new: false, diff_prompt: None,
                });
                done.send(Ok((super::super::super::AcceptedPrompt {
                    text: "previous prompt".into(), at: Instant::now(),
                }, None))).unwrap();
            }
            _ => unreachable!(),
        }
        let next = root.queue.enqueue(key.clone(), MESSAGE, 2).unwrap();

        assert!(root.poll_agent_jobs(), "{job}");
        assert!(root.refresh.queue_item_sending(&next.id), "{job}");
        wait_agent_jobs(&mut root);
        assert!(root.queue.list(&key).is_empty(), "{job}");
        expect_prompt(&events);
    }
}

#[gpui::test]
fn background_queue_sends_start_for_multiple_threads(cx: &mut gpui::TestAppContext) {
    let mut first = super::super::super::test_session("h-queue-first", "first", TurnStatus::Completed);
    first.agent = AgentKind::Other("agy".into());
    let mut second = super::super::super::test_session(THREAD, "second", TurnStatus::Completed);
    second.agent = AgentKind::Other("agy".into());
    let first_key = ThreadKey::of(&first);
    let second_key = ThreadKey::of(&second);

    let mut script = FakeScript::new("native-agy");
    script.provider_id = Some("agy".into());
    script.rules.push(FakeRule {
        text: MESSAGE.into(),
        events: vec![AgentEvent::TurnCompleted {
            turn_id: "queued-second".into(),
            outcome: TurnOutcome::Completed,
        }],
    });
    let mut root = RootView::with_sessions(vec![first, second]);
    root.live = LivePanel::fake(script);
    root.list.select(1);
    root.desktop_services = true;
    resume(&root);

    let first_item = root.queue.enqueue(first_key.clone(), "first queued", 1).unwrap();
    root.queue.enqueue(second_key.clone(), MESSAGE, 1).unwrap();
    let (release, blocked) = mpsc::channel();
    root.refresh.queue_sending.insert(first_key.clone(), PendingQueueSend {
        item: first_item,
        job: ThreadJob::spawn("queue.first.blocked", move || {
            blocked.recv().unwrap();
            Ok(QueueDelivery::Sent(None))
        }).unwrap(),
        pending: None,
    });

    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.contains_key(&first_key));
        assert!(root.refresh.queue_sending.contains_key(&second_key));
        assert!(root.thread_send_pending(&first_key));
        assert!(root.thread_send_pending(&second_key));
    });

    release.send(()).unwrap();
    view.update(cx, |root, _| {
        wait_agent_jobs(root);
        assert!(root.queue.list(&first_key).is_empty());
        assert!(root.queue.list(&second_key).is_empty());
    });
}

pub(super) fn queued_root_with(status: TurnStatus, mid_turn_prompt: bool) -> (RootView, ThreadKey, mpsc::Receiver<AgentEvent>) {
    let mut row = super::super::super::test_session(THREAD, "queue", status);
    // send ids are only issued for Claude rows.
    row.agent = if mid_turn_prompt { AgentKind::Claude } else { AgentKind::Other("agy".into()) };
    let key = ThreadKey::of(&row);
    let mut script = FakeScript::new("native-agy");
    script.provider_id = Some("agy".into());
    script.capabilities.steer = false;
    script.capabilities.mid_turn_prompt = mid_turn_prompt;
    script.rules.push(FakeRule {
        text: MESSAGE.into(),
        events: vec![AgentEvent::TurnCompleted {
            turn_id: "queued".into(),
            outcome: TurnOutcome::Completed,
        }],
    });
    script.rules.push(FakeRule {
        text: "上限に達したためモデル sonnetに切り替えました。続けてください。".into(),
        events: vec![AgentEvent::TurnCompleted {
            turn_id: "fallback".into(),
            outcome: TurnOutcome::Completed,
        }],
    });
    script.rules.push(FakeRule {
        text: "上限に達したためアカウント「予備」に切り替えました。続けてください。".into(),
        events: vec![AgentEvent::TurnCompleted {
            turn_id: "fallback-account".into(),
            outcome: TurnOutcome::Completed,
        }],
    });
    script.rules.push(FakeRule {
        text: "working".into(),
        events: vec![
            AgentEvent::TurnStarted { turn_id: "working".into() },
            AgentEvent::Approval { request: ApprovalRequest {
                id: "finish".into(),
                turn_id: "working".into(),
                item_id: None,
                kind: ApprovalKind::Other { summary: "finish turn".into() },
                detail: None, reason: None, diff: None,
            }},
            AgentEvent::TurnCompleted { turn_id: "working".into(), outcome: TurnOutcome::Completed },
        ],
    });
    if mid_turn_prompt {
        // The fake worker parks on an approval; a mid-turn prompt provider keeps taking input instead.
        script.rules[1].events.truncate(1);
    }
    let mut root = RootView::with_sessions(vec![row]);
    root.live = LivePanel::fake(script);
    root.list.select(0);
    root.desktop_services = true;
    let (tx, rx) = mpsc::channel();
    root.live.supervisor_handle().unwrap().subscribe(Arc::new(move |event| {
        let _ = tx.send(event.event.clone());
    }));
    (root, key, rx)
}

pub(super) fn resume(root: &RootView) -> ThreadId {
    resume_at(root, std::env::temp_dir())
}

fn resume_at(root: &RootView, cwd: PathBuf) -> ThreadId {
    let thread = ThreadId(THREAD.into());
    root.live.supervisor_handle().unwrap().resume_owned(&ProviderId("agy".into()), StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd,
        additional_folders: Vec::new(),
        model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: Some("native-agy".into()),
        service_tier: None,
        fork_from_native_id: None,
        effort: None,
        location: Location::Native,
    }, thread.clone(), 0).unwrap();
    thread
}

pub(super) fn expect_event(events: &mpsc::Receiver<AgentEvent>, predicate: impl Fn(AgentEvent) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let event = events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        if predicate(event) {
            break;
        }
    }
}

pub(super) fn expect_prompt(events: &mpsc::Receiver<AgentEvent>) {
    expect_event(events, |event| matches!(event,
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == MESSAGE));
}

#[gpui::test]
fn auto_resume_reconnects_an_unselected_saved_thread_after_startup(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (mut root, key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
    let mut session = root.list.sessions.remove(0);
    session.turns[0].completed_at = Some(200);
    root.list = session_list::SessionList::new(Vec::new());
    root.term_base = Some(home.path().to_owned());
    event_replay::persist(home.path(), &ThreadEvent {
        thread_id: ThreadId(THREAD.into()), seq: 1, at_ms: 100,
        event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "test".into() },
    }, Some(&MetaHint {
        agent: "agy".into(), cwd: Some(home.path().display().to_string()), ..Default::default()
    })).unwrap();
    let mut saved = QueueStore::default();
    saved.enqueue(key.clone(), MESSAGE, 200).unwrap();
    saved.auto_resume.insert(key.clone(), AutoResume { completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false });
    saved.save(home.path()).unwrap();
    root.start_state_writer(home.path().to_owned());
    root.started_at_ms = 60_000;
    root.sidebar.now_ms = 60_500;

    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert!(root.queue.auto_resume.contains_key(&key));
        assert!(root.queue.threads[&key].held);

        let mut preview = session.clone();
        preview.turns.clear();
        root.refresh.owned_previews.insert(key.clone(), preview);
        root.select_key(&key);
        root.list.selected = None;
        root.flush_queue_background(cx);
        assert!(root.queue.auto_resume.contains_key(&key), "selecting the empty-turn preview must not consume the saved resume");
        assert!(!root.refresh.queue_sending.contains_key(&key), "the saved prompt must wait for the confirmed history");

        root.apply_owned_list(session_list::SessionList::new(vec![session]), BTreeSet::new(), cx);
        root.flush_queue_background(cx);
        assert!(root.selected_key().is_none());
        assert!(root.queue.auto_resume.is_empty());
        assert!(root.refresh.queue_sending.contains_key(&key));
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
        root.state_writer.take();
    });
    expect_prompt(&events);
    let saved = QueueStore::load(home.path()).unwrap();
    assert!(saved.auto_resume.is_empty());
    assert!(saved.list(&key).is_empty());
}

#[gpui::test]
fn scheduled_preview_queue_waits_in_background_but_sends_on_explicit_now(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::queue::ScheduledPrompt;
    use hisyocode_core::session::PermissionMode;

    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native-fake-preview");
    script.rules.push(FakeRule {
        text: MESSAGE.into(),
        events: vec![AgentEvent::TurnCompleted {
            turn_id: "scheduled-preview".into(), outcome: TurnOutcome::Completed,
        }],
    });
    let live = LivePanel::fake(script);
    let id = live.client().start(&ProviderId("fake".into()), StartParams {
        project: None, side_session: false, account_profile: None, cwd: home.path().to_owned(),
        additional_folders: Vec::new(), model: None, permission_mode: PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, service_tier: None, fork_from_native_id: None,
        effort: None, location: Location::Native,
    }).unwrap();
    let mut preview = super::super::super::test_session(&id.0, "preview", TurnStatus::Completed);
    preview.agent = AgentKind::Other("fake".into());
    preview.cwd = Some(home.path().to_owned());
    let key = ThreadKey::of(&preview);
    let (sent, events) = mpsc::channel();
    live.supervisor_handle().unwrap().subscribe(Arc::new(move |event| {
        let _ = sent.send(event.event.clone());
    }));
    let mut root = RootView::with_sessions(Vec::new());
    root.live = live;
    root.desktop_services = true;
    preview.turns.clear();
    root.refresh.revision = 0;
    root.refresh.owned_previews.insert(key.clone(), preview);
    root.select_key(&key);
    let item = root.queue.enqueue_scheduled(key.clone(), MESSAGE, 1, ScheduledPrompt {
        provider: Some(ProviderId("fake".into())), model: None, permission: PermissionMode::Supervised,
    }).unwrap();
    let view = cx.new(|_| root);

    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.is_empty(), "background delivery must wait for the confirmed history");
        assert_eq!(root.queue.list(&key), [item.clone()]);
        assert_eq!(root.queue_skip_reason(&key), Some("session_missing"));

        root.queue_selected = Some(item.id.clone());
        root.dispatch("queue.sendNow").unwrap_or_else(|error| panic!(
            "explicit send failed: {error}; queue skip reason: {:?}", root.queue_skip_reason(&key),
        ));
        assert_eq!(root.queue_send_now_item.get(&key), Some(&item.id));
        let sending = root.refresh.queue_sending.get(&key).expect("explicit send did not start");
        assert_eq!(sending.item.id, item.id, "manual send must start the queued item that was held in background");
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty(),
            "explicit send did not consume the item; last error: {:?}", root.last_error);
    });
    expect_prompt(&events);
}

#[gpui::test]
fn restart_restores_claude_history_without_sending_the_saved_prompt(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{ItemPhase, RunStatus};

    for completed in [true, false] {
        let home = super::super::super::tests::temp_home("claude-restart");
        let thread = ThreadId("h-claude-restart".into());
        let turn_id = "claude-before-restart-2".to_string();
        let native = "native-claude";
        let hint = MetaHint {
            agent: "claude".into(),
            cwd: Some(home.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let events = [
            AgentEvent::Started { native_session_id: native.into(), model: "claude-opus-5-5".into() },
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: format!("{turn_id}-user"),
                phase: ItemPhase::Completed, kind: ItemKind::UserMessage, text: MESSAGE.into(),
                exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            AgentEvent::Status { status: RunStatus::Idle },
        ];
        for (index, event) in events.into_iter().take(if completed { 5 } else { 3 }).enumerate() {
            let seq = index as u64 + 1;
            event_replay::persist(&home, &ThreadEvent {
                thread_id: thread.clone(), seq, at_ms: seq, event,
            }, Some(&hint)).unwrap();
        }
        let saved = session_list::load_thread(&home, &thread.0, None).unwrap();
        let key = ThreadKey::of(&saved);
        let mut queue = QueueStore::default();
        let item = queue.enqueue(key.clone(), MESSAGE, 3).unwrap();
        queue.save(&home).unwrap();

        let mut script = FakeScript::new(native);
        script.provider_id = Some("claude".into());
        script.rules.push(FakeRule {
            text: MESSAGE.into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "explicit-send".into() }],
        });
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.live = LivePanel::fake(script);
            root.start_state_writer(home.clone());
            root.start_owned_list(home.clone(), Instant::now());
            root.term_base = Some(home.clone());
            root
        });
        view.update(cx, |root, cx| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while root.list.sessions.is_empty() {
                root.poll_owned_list(cx);
                assert!(Instant::now() < deadline, "owned history did not load");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(root.selected_key().is_none());
            root.flush_queue_background(cx);
            root.select_key(&key);
            let turn = &root.list.selected_session().unwrap().turns[0];
            assert_eq!(turn.status, if completed { TurnStatus::Completed } else { TurnStatus::Interrupted });
            root.reconnect_selected_acp(cx);
            root.flush_queue_background(cx);
            wait_agent_jobs(root);

            let supervisor = root.live.supervisor_handle().unwrap();
            assert_eq!(supervisor.status(&thread), None, "startup must not launch Claude or start a turn");
            assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));

            let (tx, rx) = mpsc::channel();
            supervisor.subscribe(Arc::new(move |record| { let _ = tx.send(record.event.clone()); }));
            root.dispatch("queue.sendNow").unwrap();
            wait_agent_jobs(root);
            expect_prompt(&rx);
            expect_event(&rx, |event| matches!(event, AgentEvent::TurnStarted { .. }));
            root.state_writer.take();
            root.refresh.owned_watcher.take();
        });
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[gpui::test]
fn queue_flush_sends_front_on_the_next_tick_after_reconnect(cx: &mut gpui::TestAppContext) {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    let thread = resume(&root);
    assert!(root.live.thread_info(&thread.0).is_none());
    root.list.selected_session_mut().unwrap().turns[0].items.extend((0..40).map(|index|
        TurnItem::AssistantMessage { text: format!("前の発言 {index}") },
    ));
    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    root.queue_selected = Some(item.id.clone());
    // Queue progress does not depend on completion of the UI live snapshot.
    root.refresh.live_busy = true;
    let (view, cx) = cx.add_window_view(|_, _| root);
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    view.update(cx, |root, cx| {
        assert_eq!(root.detail_list_key.as_ref(), Some(&key));
        root.detail_list.scroll_to(gpui::ListOffset { item_ix: 0, offset_in_item: px(0.) });
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("transcript-latest").is_some());
    view.update(cx, |root, cx| {
        root.dispatch("queue.sendNow").unwrap();
        assert!(root.refresh.queue_item_sending(&item.id));
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("pending-user-message").is_some());
    view.update(cx, |root, _| {
        assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
        assert!(!root.thread_send_pending(&key));
    });
    expect_prompt(&events);
}

#[test]
fn workspace_background_queue_checkpoints_only_the_receiving_threads_repos() {
    use hisyocode_core::{git::checkpoint, project::workspaces::Workspace};

    let home = tempfile::tempdir().unwrap();
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    root.term_base = Some(home.path().to_owned());
    let git = |cwd: &Path, args: &[&str]| {
        let output = std::process::Command::new("git").current_dir(cwd).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    let [w1, w2] = ["w1", "w2"].map(|name| {
        let main = home.path().join(name);
        let extra = main.join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        git(&extra, &["init", "-q"]);
        git(&extra, &["config", "user.name", "Test"]);
        git(&extra, &["config", "user.email", "test@example.com"]);
        std::fs::write(extra.join("record.txt"), name).unwrap();
        root.workspaces.put(Workspace {
            name: name.into(), folder: main.display().to_string(),
            additional_folders: vec![extra.display().to_string()], ..Default::default()
        });
        main
    });
    root.list.selected_session_mut().unwrap().cwd = Some(w2.clone());
    let mut displayed = super::super::super::test_session("queue-visible", "Workspace 1", TurnStatus::Completed);
    displayed.cwd = Some(w1.clone());
    let displayed_key = ThreadKey::of(&displayed);
    root.list.push(displayed);
    root.list.select(root.list.index_of(&displayed_key).unwrap());

    let supervisor = root.live.supervisor_handle().unwrap();
    let thread = resume_at(&root, w2.clone());
    expect_event(&events, |event| matches!(event, AgentEvent::Started { .. }));
    event_replay::persist(home.path(), &ThreadEvent {
        thread_id: thread.clone(), seq: 1, at_ms: 1,
        event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "test".into() },
    }, Some(&MetaHint {
        agent: "agy".into(), cwd: Some(w2.display().to_string()), ..Default::default()
    })).unwrap();
    assert_eq!(supervisor.status(&thread), Some(SessionStatus::Idle));
    assert_eq!(root.selected_key().as_ref(), Some(&displayed_key));
    root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    assert!(root.try_start_queue_send(&key).unwrap());
    wait_agent_jobs(&mut root);
    expect_prompt(&events);
    assert!(root.queue.list(&key).is_empty());

    checkpoint::wait_for_background_saves();
    let reference = checkpoint::ref_name(&hisyocode_core::session::SessionId(thread.0), 0);
    assert_eq!(git(&w2.join("extra"), &["show", &format!("{reference}:record.txt")]), "w2");
    assert!(git(&w1.join("extra"), &["for-each-ref", "refs/hisyocode"]).is_empty());
}

#[gpui::test]
fn queue_flush_sends_after_busy_turn_completes(cx: &mut gpui::TestAppContext) {
    let (mut root, key, events) = queued_root(TurnStatus::Running);
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    supervisor.send(&thread, "working").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
    root.live.refresh();
    root.composer.set_draft(MESSAGE);
    root.dispatch("composer.send").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| root);

    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert_eq!(root.queue.list(&key).len(), 1);
        assert!(root.refresh.queue_sending.is_empty());
    });
    supervisor.approve(&thread, "finish", ApprovalDecision::Accept).unwrap();
    expect_event(&events, |event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }));
    view.update(cx, |root, cx| {
        assert_eq!(root.live.thread_info(&thread.0).unwrap().status, SessionStatus::Running);
        root.flush_queue_background(cx);
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("pending-user-message").is_some());
    view.update(cx, |root, _| {
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
    });
    expect_prompt(&events);
}

#[test]
fn queue_send_now_interrupts_a_busy_provider_without_steer() {
    let (mut root, key, events) = queued_root(TurnStatus::Running);
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    root.queue_selected = Some(item.id.clone());
    let (idle, _) = root.queue_send_plan(&item).unwrap();
    assert_eq!(idle.label(), "今すぐ送る");
    supervisor.send(&thread, "working").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
    assert!(root.dispatch_with_queue_action("queue.sendNow", Some(idle)).is_err());
    assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));
    let (busy, _) = root.queue_send_plan(&item).unwrap();
    assert_eq!(busy.label(), "中断して送る");
    root.dispatch_with_queue_action("queue.sendNow", Some(busy)).unwrap();
    expect_event(&events, |event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.poll_agent_jobs() {
        assert!(Instant::now() < deadline, "interrupt job did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!root.queue.list(&key)[0].front);
    assert!(root.refresh.queue_item_sending(&item.id));
    wait_agent_jobs(&mut root);
    assert!(root.queue.list(&key).is_empty());
    expect_prompt(&events);
}

#[test]
fn stale_send_action_does_not_become_steer_when_the_thread_starts_running() {
    use hisyocode_core::agent::{ApprovalKind, ApprovalRequest};
    use std::sync::{Arc, mpsc};

    let mut row = super::super::super::test_session(THREAD, "queue", TurnStatus::Completed);
    row.agent = AgentKind::Other("agy".into());
    let key = ThreadKey::of(&row);
    let mut script = FakeScript::new("stale-send-action");
    script.provider_id = Some("agy".into());
    script.capabilities.steer = true;
    script.rules.push(FakeRule {
        text: "working".into(),
        events: vec![
            AgentEvent::TurnStarted { turn_id: "working".into() },
            AgentEvent::Approval { request: ApprovalRequest {
                id: "hold".into(), turn_id: "working".into(), item_id: None,
                kind: ApprovalKind::Other { summary: "hold turn".into() },
                detail: None, reason: None, diff: None,
            } },
        ],
    });
    let mut root = RootView::with_sessions(vec![row]);
    root.live = LivePanel::fake(script);
    root.list.select(0);
    root.desktop_services = true;
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    let (tx, events) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));

    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    root.queue_selected = Some(item.id.clone());
    let (shown, _) = root.queue_send_plan(&item).unwrap();
    assert_eq!(shown.label(), "今すぐ送る");
    supervisor.send(&thread, "working").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
    assert_eq!(root.queue_send_plan(&item).unwrap().0.label(), "作業中に送る");
    assert!(root.dispatch_with_queue_action("queue.sendNow", Some(shown)).is_err());
    assert_eq!(root.queue.list(&key), [item]);
}

#[test]
fn queue_send_now_sends_mid_turn_without_interrupting_when_the_provider_takes_prompts() {
    let (mut root, key, events) = queued_root_with(TurnStatus::Running, true);
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    supervisor.send(&thread, "working").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { .. }));
    root.live.refresh();
    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    root.queue_selected = Some(item.id);
    root.dispatch("queue.sendNow").unwrap();
    assert!(root.refresh.queue_sending.contains_key(&key));
    expect_event(&events, |event| {
        assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
        matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, item_id, text, .. }
            if text == MESSAGE && item_id.starts_with("hisyocode-send:"))
    });
    wait_agent_jobs(&mut root);
    assert!(root.queue.list(&key).is_empty());
    assert!(root.queue_send_now_item.is_empty());
}

#[test]
fn queue_send_now_without_an_explicit_interrupt_waits_for_idle() {
    let (mut root, key, events) = queued_root(TurnStatus::Running);
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    supervisor.send(&thread, "working").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    // A shared queue can already have a front item when the desktop sees it.
    root.queue.send_now(&item.id).unwrap();
    assert!(!root.try_start_queue_send(&key).unwrap());

    root.queue_selected = Some(item.id.clone());
    root.dispatch("queue.sendNow").unwrap();
    assert!(root.refresh.queue_sending.is_empty());
    assert_eq!(root.queue.list(&key), [item]);
    assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));

    supervisor.approve(&thread, "finish", ApprovalDecision::Accept).unwrap();
    expect_event(&events, |event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }));
    assert!(root.try_start_queue_send(&key).unwrap());
    wait_agent_jobs(&mut root);
    expect_prompt(&events);
}

#[test]
fn composer_send_with_a_mid_turn_provider_and_earlier_queued_prompt() {
    for (mode, state) in [
        ("queue", "normal"),
        ("queue", "held"),
        ("queue", "front"),
        ("now", "normal"),
        ("now", "held"),
        ("now", "front"),
        ("now", "editing"),
        ("now", "sending"),
        ("now", "reconnecting"),
    ] {
        let (mut root, key, events) = queued_root_with(TurnStatus::Running, true);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        let caps = supervisor.thread_capabilities(&thread).unwrap();
        assert!(!caps.steer && caps.mid_turn_prompt && caps.interrupt);
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { .. }));
        root.live.refresh();
        let earlier = root.queue.enqueue(key.clone(), "earlier prompt", 1).unwrap();
        let (done, result) = mpsc::channel();
        let (connected, reconnect_result) = mpsc::channel();
        match state {
            "held" => root.dispatch("queue.hold").unwrap(),
            "front" => root.queue.send_now(&earlier.id).unwrap(),
            "editing" => {
                root.queue_selected = Some(earlier.id.clone());
                root.dispatch("queue.edit").unwrap();
            }
            "sending" => {
                root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
                    item: earlier.clone(), job: ThreadJob(result), pending: None,
                });
            }
            "reconnecting" => {
                root.refresh.reconnecting.insert(key.clone(), ThreadJob(reconnect_result));
            }
            _ => {}
        }
        root.composer.send_mode = mode.into();
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        assert!(root.queue_interrupt_item.is_empty(), "{mode}, {state}");
        match state {
            "sending" => done.send(Ok(QueueDelivery::Sent(None))).unwrap(),
            "reconnecting" => connected.send(Ok(ResumeAttempt::Connected(thread.clone()))).unwrap(),
            _ => {}
        }
        wait_agent_jobs(&mut root);
        if mode == "now" && matches!(state, "normal" | "held" | "front") {
            expect_event(&events, |event| {
                assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
                matches!(event, AgentEvent::Item { turn_id, text, .. } if turn_id == "working" && text == MESSAGE)
            });
            assert_eq!(root.queue.list(&key)[0].id, earlier.id);
        } else {
            let expected = match state {
                "editing" | "sending" => vec![MESSAGE],
                // すぐ送るの文は、つなぎ直したら待っている文より先に作業中のターンへ送る。
                "reconnecting" => vec![MESSAGE, "earlier prompt"],
                _ => vec!["earlier prompt", MESSAGE],
            };
            assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), expected);
            assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));
        }
        if state == "front" && root.try_start_queue_send(&key).unwrap() {
            wait_agent_jobs(&mut root);
        }
        assert!(!events.try_iter().any(|event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })), "{mode}, {state}");
    }
}

#[test]
fn composer_send_now_keeps_working_without_mid_turn_support() {
    let (mut root, key, events) = queued_root(TurnStatus::Running);
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    supervisor.send(&thread, "working").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
    root.live.refresh();
    let earlier = root.queue.enqueue(key.clone(), "earlier prompt", 1).unwrap();
    root.dispatch("queue.hold").unwrap();
    root.composer.send_mode = "now".into();
    root.composer.set_draft(MESSAGE);
    root.dispatch("composer.send").unwrap();
    wait_agent_jobs(&mut root);

    assert!(supervisor.status(&thread).is_some_and(queue_thread_busy),
        "ordinary composer.send interrupted the current turn");
    assert!(root.queue_interrupt_item.is_empty());
    assert_eq!(root.queue.list(&key)[0], earlier);
    assert_eq!(root.queue.list(&key)[1].text, MESSAGE);
}

#[test]
fn queue_send_now_while_a_send_is_pending_waits_for_that_turn_to_finish() {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    root.composer.set_draft("working");
    root.dispatch("composer.send").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));

    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    let (action, _) = root.queue_send_plan(&item).unwrap();
    assert_eq!(action.label(), "送信を予約");
    root.dispatch_with_queue_action("queue.sendNow", Some(action)).unwrap();
    wait_agent_jobs(&mut root);
    assert!(!root.try_start_queue_send(&key).unwrap());
    assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));
    assert_eq!(root.queue.list(&key), [item]);

    supervisor.approve(&thread, "finish", ApprovalDecision::Accept).unwrap();
    expect_event(&events, |event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }));
    assert!(root.try_start_queue_send(&key).unwrap());
    wait_agent_jobs(&mut root);
    expect_prompt(&events);
}
