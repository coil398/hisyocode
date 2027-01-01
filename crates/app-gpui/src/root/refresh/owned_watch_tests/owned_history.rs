use super::*;
use std::time::Instant;

#[gpui::test]
fn recent_message_preview_follows_selection_and_yields_to_loaded_detail(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let threads = [
        ("h-preview-a", "latest preview A"),
        ("h-preview-b", "latest preview B"),
    ];
    let user_text: Vec<_> = threads.iter().map(|(_, label)| format!("{label}{}", format!(" {label}").repeat(600))).collect();
    let assistant_text: Vec<_> = threads.iter().map(|(_, label)| {
        format!("BEGIN {label}\n{}\nLATEST TAIL VISIBLE", format!("reply to {label} with a wrapped line\n").repeat(22))
    }).collect();
    for (index, (id, _)) in threads.iter().enumerate() {
        let thread_id = ThreadId((*id).into());
        for (seq, event) in [
            AgentEvent::GuardianWarning { message: "history-padding".repeat(50_000) },
            AgentEvent::TurnStarted { turn_id: "turn".into() },
            AgentEvent::Item {
                turn_id: "turn".into(), item_id: "user".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: user_text[index].clone(), exit_code: None, outcome: None,
            },
            AgentEvent::Item {
                turn_id: "turn".into(), item_id: "assistant".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: assistant_text[index].clone(), exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: hisyocode_core::agent::TurnOutcome::Completed },
        ].into_iter().enumerate() {
            event_replay::append(home.path(), &ThreadEvent {
                thread_id: thread_id.clone(), seq: seq as u64 + 1, at_ms: seq as u64 + 1, event,
            }).unwrap();
        }
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let sessions = list.sessions;
    let first = sessions.iter().find(|session| session.id.0 == threads[0].0).unwrap();
    let first_key = ThreadKey::of(first);
    let second = sessions.iter().find(|session| session.id.0 == threads[1].0).unwrap();
    let second_key = ThreadKey::of(second);
    let second_index = sessions.iter().position(|session| ThreadKey::of(session) == second_key).unwrap();
    let recent_first = History::recent_messages(home.path(), &first.id.0).unwrap();
    let recent_second = History::recent_messages(home.path(), &second.id.0).unwrap();
    let mut first_history = History::new(home.path(), &first.id.0);
    first_history.refresh().unwrap();
    let first_summary = first_history.summary_raw().0;
    assert_eq!(first_summary.turns.last().unwrap().items, [TurnItem::UserMessage { text: String::new() }]);
    assert_eq!(recent_first, [
        TurnItem::UserMessage { text: user_text[0].clone() },
        TurnItem::AssistantMessage { text: assistant_text[0].clone() },
    ]);
    assert_eq!(recent_second, [
        TurnItem::UserMessage { text: user_text[1].clone() },
        TurnItem::AssistantMessage { text: assistant_text[1].clone() },
    ]);
    let formal_second = Arc::new(session_list::load_thread(home.path(), &second.id.0, None).unwrap());
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(sessions);
        root.list.select(root.list.index_of(&second_key).unwrap());
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root.refresh.detail_busy = true;
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(260.)));
    let load_selected_preview = |view: &gpui::Entity<RootView>, cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, cx| root.refresh_detail(cx));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let loaded = view.read_with(cx, |root, _| {
                root.refresh.recent_message_preview.as_ref().is_some_and(|(key, preview)| {
                    key == &ThreadKey::of(root.list.selected_session().unwrap()) && preview.as_ref().is_some_and(|preview| !preview.items.is_empty())
                })
            });
            if loaded { break; }
            assert!(Instant::now() < deadline, "recent message preview did not load");
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };
    let ((first_pending_key, first_pending_messages), (pending_key, pending_messages)) = view.update(cx, |root, cx| {
        root.list.select(root.list.index_of(&first_key).unwrap());
        root.refresh_detail(cx);
        let first_pending = root.refresh.recent_message_preview.clone().expect("thread A preview is pending");
        root.list.select(second_index);
        root.refresh_detail(cx);
        cx.notify();
        (first_pending, root.refresh.recent_message_preview.clone().expect("thread B preview starts immediately"))
    });
    assert_eq!(first_pending_key, first_key);
    assert!(first_pending_messages.is_none());
    assert_eq!(pending_key, second_key);
    assert!(pending_messages.is_none());

    load_selected_preview(&view, cx);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let latest_message_bounds = cx.debug_bounds("recent-message-1").expect("latest message is drawn");
    assert!(cx.debug_bounds("recent-message-0").is_none(), "offscreen messages are skipped");
    let (shown_key, shown) = view.read_with(cx, |root, _| root.refresh.recent_message_preview.clone().unwrap());
    assert_eq!(shown_key, second_key);
    let shown = shown.expect("loaded preview");
    assert_eq!(shown.items.as_ref(), recent_second.as_slice());
    let scroll_bounds = shown.list.viewport_bounds();
    assert_eq!(shown.list.logical_scroll_top().item_ix, shown.list.item_count());
    assert!(latest_message_bounds.size.height < px(400.),
        "a 260px window must not lay out the entire multiline reply: {latest_message_bounds:?}");
    assert!(latest_message_bounds.top() < scroll_bounds.top()
        && latest_message_bounds.bottom() <= scroll_bounds.bottom()
        && latest_message_bounds.bottom() > scroll_bounds.top(),
        "the tail of the long reply is visible in the first frame: message={latest_message_bounds:?}, scroll={scroll_bounds:?}");

    view.update(cx, |root, cx| {
        let items = (0..32).map(|index| if index % 2 == 0 {
            TurnItem::UserMessage { text: format!("質問 {index}") }
        } else {
            TurnItem::AssistantMessage { text: format!("回答 {index}") }
        }).collect();
        root.refresh.recent_message_preview = Some((second_key, Some(session_list::RecentMessagePreview::new(items))));
        cx.notify();
    });
    let selectors: Vec<&'static str> = (0..32).map(|i| &*format!("recent-message-{i}").leak()).collect();
    let visible_rows = |cx: &mut gpui::VisualTestContext, height| {
        cx.simulate_resize(gpui::size(px(960.), px(height)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let viewport = cx.debug_bounds("recent-message-preview").unwrap();
        let latest = cx.debug_bounds("recent-message-31").unwrap();
        assert!((viewport.bottom() - latest.bottom()).abs() <= crate::theme::SP_4 + px(1.));
        let rows: Vec<_> = selectors.iter().filter_map(|selector| cx.debug_bounds(selector)).collect();
        assert!(rows[0].top() <= viewport.top() + crate::theme::SP_4 + px(1.));
        assert!(rows.len() < 32, "do not lay out the whole history");
        rows.len()
    };
    let short = visible_rows(cx, 640.);
    assert!(short > 4);
    assert!(visible_rows(cx, 1000.) > short);

    view.update(cx, |root, cx| {
        root.list.set_detail(formal_second);
        root.refresh.detail_busy = false;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("recent-message-preview").is_none());
    assert!(cx.debug_bounds("transcript-rows").is_some());
}

#[gpui::test]
fn composer_send_to_first_bubble(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{FakeRule, FakeScript, StartParams, TurnOutcome};
    use std::time::Instant;

    let home = super::super::super::tests::temp_home("send-first-paint");
    let text = "送信直後の吹き出し";
    let mut script = FakeScript::new("native-send-first-paint");
    script.provider_id = Some("claude".into());
    script.rules.push(FakeRule {
        text: text.into(),
        events: vec![AgentEvent::TurnCompleted {
            turn_id: "send".into(), outcome: TurnOutcome::Completed,
        }],
    });
    let mut root = RootView::new();
    root.live = crate::live::LivePanel::fake(script);
    let supervisor = root.live.supervisor_handle().unwrap();
    event_replay::persist_supervised(home.clone(), &supervisor);
    let thread = supervisor.start(&ProviderId("claude".into()), StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: home.clone(), additional_folders: Vec::new(), model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
        effort: None, location: Location::Native,
    }).unwrap();
    root.start_owned_list(home.clone(), Instant::now());
    let (view, cx) = cx.add_window_view(|_, _| root);
    let deadline = Instant::now() + Duration::from_secs(30);
    let key = ThreadKey(format!("claude/{}", thread.0));
    while !view.update(cx, |root, cx| {
        root.poll_owned_list(cx);
        root.list.index_of(&key).is_some()
    }) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    view.update(cx, |root, cx| {
        root.select_key(&key);
        root.composer.set_draft(text);
        cx.notify();
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("user-message-bubble").is_none());

    let start = Instant::now();
    view.update(cx, |root, cx| {
        root.dispatch("composer.send").unwrap();
        cx.notify();
    });
    draw(cx);
    let first_frame = cx.debug_bounds("user-message-bubble").is_some();
    let mut refresh_ticks = 0;
    while cx.debug_bounds("user-message-bubble").is_none() {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(super::super::super::REFRESH_TICK_MS));
        refresh_ticks += 1;
        view.update(cx, |root, cx| root.poll_owned_list(cx));
        draw(cx);
    }
    eprintln!("send.first-paint first_frame={first_frame} refresh_ticks={refresh_ticks} elapsed_ms={:.2}",
        start.elapsed().as_secs_f64() * 1000.);
    assert!(first_frame);
    let pending_bounds = cx.debug_bounds("pending-user-message").unwrap();
    assert!(cx.debug_bounds("sending-user-message").is_some());
    let pending_progress = cx.debug_bounds("turn-progress").map_or(px(0.), |bounds| bounds.size.height);
    while view.read_with(cx, |root, _| root.pending_prompts.contains_key(&key)) {
        assert!(start.elapsed() < Duration::from_secs(30), "pending prompt was not replaced");
        std::thread::sleep(Duration::from_millis(5));
        view.update(cx, |root, cx| {
            root.poll_agent_jobs();
            root.poll_owned_list(cx);
        });
        cx.run_until_parked();
        draw(cx);
    }
    let confirmed_bounds = cx.debug_bounds("user-message-bubble").unwrap();
    assert!(cx.debug_bounds("sending-user-message").is_none());
    let confirmed_progress = cx.debug_bounds("turn-progress").map_or(px(0.), |bounds| bounds.size.height);
    assert_eq!(pending_bounds.origin.y + pending_progress,
        confirmed_bounds.origin.y + confirmed_progress);
    view.read_with(cx, |root, _| {
        assert!(!root.pending_prompts.contains_key(&key));
        let messages = root.transcript_session().unwrap().turns.iter().flat_map(|turn| &turn.items)
            .filter(|item| matches!(item, TurnItem::UserMessage { text: recorded } if recorded == text));
        assert_eq!(messages.count(), 1);
    });
    drop(view);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn owned_watcher_replays_parallel_batches_and_publishes_updates_and_deletions() {
    use hisyocode_core::agent::TurnOutcome;
    use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};

    let home = tempfile::tempdir().unwrap();
    let ids: Vec<_> = (0..8).map(|index| ThreadId(format!("h-parallel-{index}"))).collect();
    let append = |id: &ThreadId, seq, at_ms, event| event_replay::append(home.path(), &ThreadEvent {
        thread_id: id.clone(), seq, at_ms, event,
    }).unwrap();
    let start = |turn: &str| AgentEvent::TurnStarted { turn_id: turn.into() };
    let finish = |turn: &str| AgentEvent::TurnCompleted { turn_id: turn.into(), outcome: TurnOutcome::Completed };
    for id in ids.iter().rev() {
        append(id, 1, 1, AgentEvent::Title { title: id.0.clone() });
        append(id, 2, 2, start("first"));
        append(id, 3, 3, finish("first"));
        append(id, 4, 4, start("second"));
    }

    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let expected_rows: Vec<_> = ids.iter().map(|id| (id.0.clone(), Some(id.0.clone()))).collect();
    let rows = |list: &SessionList| list.sessions.iter().map(|row| (row.id.0.clone(), row.title.clone())).collect::<Vec<_>>();
    let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(rows(&initial), expected_rows);
    assert!(initial.turn_notices.is_empty());
    assert!(initial.sessions.iter().all(|row| row.turns.len() == 1 && row.turns[0].status == TurnStatus::Interrupted));
    let keys: Vec<_> = initial.sessions.iter().map(ThreadKey::of).collect();
    assert_eq!(watcher.histories.lock().unwrap().entries.len(), 8);

    for id in ids.iter().rev() {
        append(id, 5, 5, finish("second"));
    }
    let mut notices = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let updated = loop {
        let list = watcher.results.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        assert!(list.turn_notices.windows(2).all(|pair| pair[0].0 < pair[1].0));
        notices.extend(list.turn_notices.iter().cloned());
        if list.sessions.iter().all(|row| row.turns[0].status == TurnStatus::Completed) {
            break list;
        }
    };
    assert_eq!(rows(&updated), expected_rows);
    notices.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(notices, keys.into_iter().map(|key| (
        key, (5, 5), TurnNotice::new(TurnNoticeKind::Completed, Some("second".into())),
    )).collect::<Vec<_>>());

    std::fs::remove_file(hisyocode_core::events::log_path(home.path(), &ids[3].0).unwrap()).unwrap();
    let deleted = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let mut expected_rows = expected_rows;
    expected_rows.remove(3);
    assert_eq!(rows(&deleted), expected_rows);
    assert!(deleted.turn_notices.is_empty());
    assert!(!watcher.histories.lock().unwrap().entries.contains_key(&ids[3].0));
}

pub(super) struct SharedThread {
    pub(super) home: tempfile::TempDir,
    pub(super) id: ThreadId,
    pub(super) cache: Mutex<OwnedHistories>,
}

impl SharedThread {
    pub(super) fn new(id: &str) -> Self {
        let thread = Self {
            home: tempfile::tempdir().unwrap(), id: ThreadId(id.into()), cache: Default::default(),
        };
        thread.append(1, AgentEvent::Title { title: "thread ".repeat(20) });
        thread
    }

    pub(super) fn append(&self, seq: u64, event: AgentEvent) {
        event_replay::append(self.home.path(), &ThreadEvent {
            thread_id: self.id.clone(), seq, at_ms: seq, event,
        }).unwrap();
    }

    pub(super) fn shared(&self) -> Arc<Mutex<OwnedReplay>> {
        self.cache.lock().unwrap().shared_replay(&self.id.0).unwrap()
    }

    /// One watcher pass over this thread.
    pub(super) fn watch(&self, since: Option<u64>) -> Vec<crate::fill::TurnEvent> {
        let replay = self.cache.lock().unwrap().shared_replay(&self.id.0).unwrap_or_default();
        let work = PendingOwnedReplay {
            id: self.id.0.clone(), stamp: HistoryStamp::read(self.home.path(), &self.id.0, None), replay,
        };
        let (id, entry, notices) = work.load(self.home.path(), None, &self.cache, since, Instant::now()).unwrap();
        self.cache.lock().unwrap().entries.insert(id, entry);
        notices
    }

    pub(super) fn summary(&self) -> Session {
        self.cache.lock().unwrap().entries[&self.id.0].summary.clone()
    }
}

#[test]
fn sampled_initial_summary_replays_details_and_only_notifies_new_events() {
    use hisyocode_core::agent::TurnOutcome;
    use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};
    let thread = SharedThread::new("sampled-large-thread");
    thread.append(2, AgentEvent::TurnStarted { turn_id: "first".into() });
    let item_texts: Vec<_> = (0..40).map(|index| format!("{index:02}:{}", "x".repeat(15 * 1024 - 3))).collect();
    for (index, text) in item_texts.iter().enumerate() {
        thread.append(3 + index as u64, AgentEvent::Item {
            turn_id: "first".into(), item_id: format!("large-{index}"), phase: ItemPhase::Completed,
            kind: ItemKind::Reasoning, text: text.clone(), exit_code: None, outcome: None,
        });
    }
    thread.append(43, AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed });
    let log_path = hisyocode_core::events::log_path(thread.home.path(), &thread.id.0).unwrap();
    assert!(std::fs::metadata(log_path).unwrap().len() > 512 * 1024);
    assert!(thread.watch(None).is_empty());
    assert_eq!(thread.summary().turns.last().unwrap().status, TurnStatus::Completed);
    assert!(thread.shared().lock().unwrap().history.is_none());
    let shared = thread.shared();
    {
        let mut replay = shared.lock().unwrap();
        let history = replay.refresh(thread.home.path(), &thread.id.0).unwrap();
        history.set_window(0..1).unwrap();
        let (session, _, _) = history.snapshot_raw();
        let restored: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
            TurnItem::Reasoning { text } => Some(text),
            _ => None,
        }).collect();
        assert_eq!(restored.len(), item_texts.len());
        assert!(item_texts.iter().all(|expected| restored.iter().any(|actual| *actual == expected)));
    }

    thread.append(44, AgentEvent::TurnStarted { turn_id: "second".into() });
    thread.append(45, AgentEvent::TurnCompleted { turn_id: "second".into(), outcome: TurnOutcome::Completed });
    let notices = thread.watch(Some(0));
    let key = ThreadKey::of(&thread.summary());
    assert_eq!(notices, vec![
        (key.clone(), (44, 44), TurnNotice::new(TurnNoticeKind::Started, Some("second".into()))),
        (key, (45, 45), TurnNotice::new(TurnNoticeKind::Completed, Some("second".into()))),
    ]);
    assert_eq!(thread.summary().turns.last().unwrap().status, TurnStatus::Completed);
    assert!(thread.shared().lock().unwrap().history.is_some());
}

#[test]
fn reverted_tail_uses_full_history_cache_on_initial_list_load() {
    let thread = SharedThread::new("sampled-reverted-thread");
    thread.append(2, AgentEvent::TurnStarted { turn_id: "first".into() });
    for index in 0..40 {
        thread.append(3 + index, AgentEvent::Item {
            turn_id: "first".into(), item_id: format!("large-{index}"), phase: ItemPhase::Completed,
            kind: ItemKind::Reasoning, text: format!("{index:02}:{}", "x".repeat(15 * 1024 - 3)),
            exit_code: None, outcome: None,
        });
    }
    thread.append(43, AgentEvent::TurnCompleted {
        turn_id: "first".into(), outcome: hisyocode_core::agent::TurnOutcome::Completed,
    });
    thread.append(44, AgentEvent::TurnReverted { before_turn_id: "first".into(), native_session_id: None });
    let log_path = hisyocode_core::events::log_path(thread.home.path(), &thread.id.0).unwrap();
    assert!(std::fs::metadata(log_path).unwrap().len() > 512 * 1024);

    assert!(thread.watch(None).is_empty());
    let replay = thread.shared();
    let replay = replay.lock().unwrap();
    assert!(replay.history.is_some());
    drop(replay);
    assert!(thread.summary().turns.is_empty());
}

#[test]
fn readers_share_one_history_while_detail_is_reading() {
    use hisyocode_core::agent::TurnOutcome;
    let thread = SharedThread::new("h-shared-read");
    thread.append(2, AgentEvent::TurnStarted { turn_id: "turn".into() });
    thread.append(3, AgentEvent::Title { title: "thread".into() });
    thread.watch(None);
    thread.cache.lock().unwrap().selected = Some(thread.id.0.clone());

    // A read that starts over sees one more turn, because it replays the altered first record.
    let path = hisyocode_core::events::log_path(thread.home.path(), &thread.id.0).unwrap();
    let log = std::fs::read_to_string(&path).unwrap();
    let first = log.lines().next().unwrap();
    let altered = serde_json::to_string(&ThreadEvent {
        thread_id: thread.id.clone(), seq: 1, at_ms: 1, event: AgentEvent::TurnStarted { turn_id: String::new() },
    }).unwrap();
    let turn_id = "x".repeat(first.len() - altered.len());
    let altered = serde_json::to_string(&ThreadEvent {
        thread_id: thread.id.clone(), seq: 1, at_ms: 1, event: AgentEvent::TurnStarted { turn_id },
    }).unwrap();
    assert_eq!(altered.len(), first.len());
    std::fs::write(&path, log.replacen(first, &altered, 1)).unwrap();
    thread.append(4, AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed });

    let shared = thread.shared();
    let mut detail = shared.lock().unwrap();
    let notices = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| thread.watch(Some(1)));
        while Arc::strong_count(&shared) < 3 {
            std::thread::yield_now();
        }
        let history = detail.refresh(thread.home.path(), &thread.id.0).unwrap();
        history.set_window(0..1).unwrap();
        assert_eq!(history.snapshot(None).0.turns.len(), 1);
        release_replay(&thread.cache, &thread.id.0, detail);
        watcher.join().unwrap()
    });
    assert_eq!(notices.len(), 1);
    assert_eq!(thread.summary().turns.len(), 1);
    assert_eq!(thread.summary().turns[0].status, TurnStatus::Completed);
    let mut replay = shared.lock().unwrap();
    let history = replay.refresh(thread.home.path(), &thread.id.0).unwrap();
    assert_eq!(history.snapshot(None).0.turns.len(), 1, "the log was read from the start again");
    let mut cold = History::new(thread.home.path(), &thread.id.0);
    cold.refresh().unwrap();
    assert_eq!(cold.snapshot(None).0.turns.len(), 2);
}

#[test]
fn watcher_reports_each_notice_once_when_detail_reads_first() {
    use hisyocode_core::agent::TurnOutcome;
    use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};
    let thread = SharedThread::new("h-watcher-detail-notices");
    assert!(thread.watch(None).is_empty());
    let notice = |seq, kind| (
        ThreadKey::of(&thread.summary()), (seq, seq), TurnNotice::new(kind, Some("turn".into())),
    );
    let detail = || {
        let shared = thread.shared();
        let mut replay = shared.lock().unwrap();
        replay.refresh(thread.home.path(), &thread.id.0).unwrap().set_window(0..1).unwrap();
        release_replay(&thread.cache, &thread.id.0, replay);
    };

    thread.append(2, AgentEvent::TurnStarted { turn_id: "turn".into() });
    detail();
    assert_eq!(thread.watch(Some(1)), [notice(2, TurnNoticeKind::Started)]);
    thread.append(3, AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed });
    detail();
    assert_eq!(thread.watch(Some(1)), [notice(3, TurnNoticeKind::Completed)]);
    thread.append(4, AgentEvent::Title { title: "updated".into() });
    assert!(thread.watch(Some(1)).is_empty());
}

#[test]
fn deselected_history_drops_its_window_when_the_reader_finishes() {
    let thread = SharedThread::new("h-deselect-while-reading");
    for turn in 0..8 {
        thread.append(turn + 2, AgentEvent::TurnStarted { turn_id: format!("turn-{turn}") });
    }
    thread.watch(None);
    thread.cache.lock().unwrap().selected = Some(thread.id.0.clone());
    let shared = thread.shared();
    let mut detail = shared.lock().unwrap();
    detail.refresh(thread.home.path(), &thread.id.0).unwrap().set_window(0..8).unwrap();
    {
        let mut cache = thread.cache.lock().unwrap();
        let id = cache.selected.take().unwrap();
        cache.deselect(&id);
    }
    assert!(detail.history.as_ref().unwrap().snapshot(None).1.is_empty());
    release_replay(&thread.cache, &thread.id.0, detail);
    assert!(!shared.lock().unwrap().history.as_ref().unwrap().snapshot(None).1.is_empty());
}

#[test]
fn announce_watcher_retains_turn_events_when_snapshots_are_coalesced() {
    use hisyocode_core::agent::TurnOutcome;
    use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-announcement".into());
    let append = |seq, event| event_replay::append(home.path(), &ThreadEvent {
        thread_id: id.clone(), seq, at_ms: seq, event,
    }).unwrap();
    let start = |turn_id: &str| AgentEvent::TurnStarted { turn_id: turn_id.into() };
    let finish = |turn_id: &str, outcome| AgentEvent::TurnCompleted { turn_id: turn_id.into(), outcome };
    append(1, start("first"));
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    assert!(watcher.results.recv_timeout(Duration::from_secs(30)).unwrap().turn_notices.is_empty());

    let wait_until = |seq| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let finished = watcher.results.latest.lock().unwrap().as_ref()
                .is_some_and(|update| update.list.turn_notices.last().is_some_and(|(_, (_, last), _)| *last == seq));
            if finished {
                return;
            }
            assert!(Instant::now() < deadline, "watcher did not publish event {seq}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    append(2, finish("first", TurnOutcome::Completed));
    wait_until(2);
    append(3, start("second"));
    append(4, finish("second", TurnOutcome::Failed { message: "test".into() }));
    wait_until(4);

    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(list.turn_notices.iter().map(|(_, _, notice)| notice.clone()).collect::<Vec<_>>(), [
        TurnNotice::new(TurnNoticeKind::Completed, Some("first".into())),
        TurnNotice::new(TurnNoticeKind::Started, Some("second".into())),
        TurnNotice::new(TurnNoticeKind::Failed, Some("second".into())),
    ]);
    let mut root = RootView::with_sessions(list.sessions);
    root.fill.prefs.screen_reader_announce = true;
    root.sync_announce();
    root.sync_turn_announcements(list.turn_notices);
    assert!(root.fill.screen_reader.sent.iter().any(|message| message.contains("作業を始めました")));
    assert!(root.fill.screen_reader.sent.iter().any(|message| message.contains("終わりました")));
    assert!(root.fill.screen_reader.sent.iter().any(|message| message.contains("失敗しました")));
}

#[gpui::test]
fn scrolling_owned_history_loads_old_turns_and_evicts_them_on_return(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::TurnOutcome;
    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-scroll".into());
    for turn in 0..40 {
        let turn_id = format!("turn-{turn}");
        let events = [
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: format!("scroll-fixture-{turn}"),
                exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
        ];
        for (index, event) in events.into_iter().enumerate() {
            let seq = turn * 3 + index as u64 + 1;
            event_replay::append(home.path(), &ThreadEvent {
                thread_id: id.clone(), seq, at_ms: seq, event,
            }).unwrap();
        }
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let activity = list.unread_activity[0].1.unwrap();
    assert_eq!(activity.marker(), (120, 120));
    assert_eq!(activity.kind, hisyocode_core::desktop::notify::Kind::Completed);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    let settle = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear());
            cx.run_until_parked();
            clock.advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
        }
    };
    settle(cx);
    view.read_with(cx, |root, _| {
        assert!(root.history_stubs().unwrap().contains_key(&0));
        assert!(root.list.selected_session().unwrap().turns[0].items.is_empty());
    });

    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let detail = cx.debug_bounds("detail").unwrap();
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: detail.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(8192.))),
        ..Default::default()
    });
    settle(cx);
    view.read_with(cx, |root, _| {
        let session = root.list.selected_session().unwrap();
        assert_eq!(session.turns[0].items, [TurnItem::UserMessage { text: "scroll-fixture-0".into() }]);
        assert!(session.turns[20].items.is_empty());
        assert!(root.detail_rows.contains(&session_list::TranscriptRow::Item(0, 0)));
    });

    view.update(cx, |root, cx| {
        root.detail_list.scroll_to(gpui::ListOffset {
            item_ix: root.detail_list.item_count(), offset_in_item: px(0.),
        });
        cx.notify();
    });
    settle(cx);
    view.read_with(cx, |root, _| {
        let session = root.list.selected_session().unwrap();
        assert!(session.turns[0].items.is_empty());
        assert!(!session.turns[39].items.is_empty());
        assert!(root.detail_rows.contains(&session_list::TranscriptRow::History(0)));
    });

    view.update(cx, |root, cx| {
        root.find.open = true;
        root.find.query = "scroll-fixture-20".into();
        root.refresh_find();
        cx.notify();
    });
    settle(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.find.current().unwrap().turn, 20);
        let session = root.list.selected_session().unwrap();
        assert!(!session.turns[20].items.is_empty());
        assert_eq!(root.detail_list_hit, Some((20, 0)));
    });

    event_replay::append(home.path(), &ThreadEvent {
        thread_id: id,
        seq: 121,
        at_ms: 121,
        event: AgentEvent::Item {
            turn_id: "turn-39".into(), item_id: "late-reply".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: "late reply".into(),
            exit_code: None, outcome: None,
        },
    }).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        view.update(cx, |root, cx| root.poll_owned_list(cx));
        settle(cx);
        if view.read_with(cx, |root, _| {
            root.detail_rows.contains(&session_list::TranscriptRow::Item(39, 1))
        }) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "appended event did not invalidate the transcript");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn periodic_refresh_keeps_scrolled_owned_history_rows_in_place(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::TurnOutcome;
    use session_list::TranscriptRow;

    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-stable-scroll".into());
    let recent = 40 - event_replay::RECENT_TURNS;
    let mut seq = 0;
    for turn in 0..40 {
        let turn_id = format!("turn-{turn}");
        let mut append = |event| {
            seq += 1;
            event_replay::append(home.path(), &ThreadEvent {
                thread_id: id.clone(), seq, at_ms: seq, event,
            }).unwrap();
        };
        let message = |item_id: &str, kind, text| AgentEvent::Item {
            turn_id: turn_id.clone(), item_id: item_id.into(), phase: ItemPhase::Completed,
            kind, text, exit_code: None, outcome: None,
        };
        append(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        append(message("prompt", ItemKind::UserMessage, format!("Prompt {turn}")));
        if turn >= recent {
            append(message("reply", ItemKind::AgentMessage, format!("Reply {turn}\n\n").repeat(4)));
        }
        append(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
    }
    let mut watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let sessions = list.sessions.clone();
    let key = ThreadKey::of(&sessions[0]);
    let latest = Arc::new(Mutex::new(None));
    let (publish, wake) = mpsc::sync_channel(1);
    let (_, previews) = mpsc::channel();
    watcher.results = OwnedResults { latest: latest.clone(), wake, previews };
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.revision = 1;
        root.refresh.detail_source_revision = 1;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root.fill.prefs.transcript_detail = TranscriptDetail::Replies;
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(1200.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    for _ in 0..4 {
        draw(cx);
        cx.run_until_parked();
    }
    let position = cx.debug_bounds("detail").unwrap().center();
    let wheel = |delta| gpui::ScrollWheelEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
        ..Default::default()
    };
    // Browse older turns, then scroll back toward the recent turns still in memory.
    for _ in 0..2 {
        cx.simulate_event(wheel(550.));
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }
    }
    // Dispatch without draining the executor so each history completion can be observed.
    cx.update(|window, cx| window.dispatch_scroll_wheel(wheel(-725.), cx));
    let snapshot = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        let list = &root.detail_list;
        assert!(list.logical_scroll_top().item_ix < list.item_count());
        let viewport = list.viewport_bounds();
        let visible: Vec<_> = root.detail_rows.iter().enumerate().filter_map(|(ix, row)| {
            let bounds = list.bounds_for_item(ix + 1)?;
            (bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top())
                .then(|| (row.clone(), bounds.top()))
        }).collect();
        (root.refresh.window.clone(), visible)
    });
    let mut frames = Vec::new();
    for reload in 0..=4 {
        if reload != 0 {
            // The selected log can change while its sidebar summary stays the same.
            *latest.lock().unwrap() = Some(OwnedUpdate {
                list: SessionList::new(sessions.clone()),
                changed: BTreeSet::from([key.clone()]),
            });
            publish.try_send(()).unwrap();
            view.update(cx, |root, cx| root.poll_owned_list(cx));
            draw(cx);
        }
        loop {
            let frame = snapshot(cx);
            if frames.last() != Some(&frame) {
                frames.push(frame);
            }
            if !clock.tick() {
                break;
            }
        }
        view.read_with(cx, |root, _| {
            assert_eq!(root.refresh.detail.as_ref().map(|(_, revision)| *revision), Some(1 + reload));
        });
        frames.push(snapshot(cx));
    }
    let initial = &frames[0].1;
    assert!(initial.iter().any(|(row, _)| matches!(row, TranscriptRow::History(_))));
    assert!(initial.iter().any(|(row, _)| row.turn_pos() >= recent));
    let loaded = frames.iter().position(|(_, rows)| {
        !rows.iter().any(|(row, _)| matches!(row, TranscriptRow::History(_)))
    }).expect("the visible history should load");
    assert_eq!(frames[loaded].1.first(), initial.first(), "loading moved the reading position");
    for (window, rows) in &frames[loaded + 1..] {
        assert_eq!(rows, &frames[loaded].1, "rows moved after loading; history window {window:?}");
    }
}

#[gpui::test]
fn reversing_scroll_while_history_loads_keeps_visible_turns(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::TurnOutcome;
    use session_list::TranscriptRow;

    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-reverse-scroll".into());
    let mut seq = 0;
    for turn in 0..40 {
        let turn_id = format!("turn-{turn}");
        let mut append = |event| {
            seq += 1;
            event_replay::append(home.path(), &ThreadEvent {
                thread_id: id.clone(), seq, at_ms: seq, event,
            }).unwrap();
        };
        let message = |item_id: &str, kind, text| AgentEvent::Item {
            turn_id: turn_id.clone(), item_id: item_id.into(), phase: ItemPhase::Completed,
            kind, text, exit_code: None, outcome: None,
        };
        append(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        append(message("prompt", ItemKind::UserMessage, format!("Prompt {turn}")));
        append(message("reply", ItemKind::AgentMessage, format!("Reply {turn}\n\n").repeat(3)));
        append(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root.fill.prefs.transcript_detail = TranscriptDetail::Replies;
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let settle = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..6 {
            draw(cx);
            cx.run_until_parked();
        }
    };
    settle(cx);
    let position = cx.debug_bounds("detail").unwrap().center();
    let wheel = |delta| gpui::ScrollWheelEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
        ..Default::default()
    };
    // Read older turns until the viewport is fully loaded.
    for _ in 0..3 {
        cx.simulate_event(wheel(500.));
        settle(cx);
    }
    let visible = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        let list = &root.detail_list;
        let viewport = list.viewport_bounds();
        root.detail_rows.iter().enumerate().filter_map(|(ix, row)| {
            let bounds = list.bounds_for_item(ix + 1)?;
            (bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top()).then(|| row.clone())
        }).collect::<Vec<_>>()
    });
    let before = visible(cx);
    assert!(!before.is_empty());
    assert!(!before.iter().any(|row| matches!(row, TranscriptRow::History(_))), "{before:?}");

    // Keep scrolling up, then turn back down before that window finishes loading.
    cx.update(|window, cx| window.dispatch_scroll_wheel(wheel(1500.), cx));
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.refresh.detail_busy), "the upward scroll should request older turns");
    cx.update(|window, cx| window.dispatch_scroll_wheel(wheel(-1500.), cx));
    draw(cx);
    let returned: BTreeSet<_> = visible(cx).iter()
        .filter(|row| !matches!(row, TranscriptRow::History(_)))
        .map(TranscriptRow::turn_pos).collect();
    assert!(!returned.is_empty());
    let mut frames = 0;
    loop {
        let rows = visible(cx);
        let stubbed: Vec<_> = rows.iter().filter(|row| matches!(row, TranscriptRow::History(pos) if returned.contains(pos))).collect();
        assert!(stubbed.is_empty(), "frame {frames}: visible turns fell back to placeholders: {stubbed:?}");
        frames += 1;
        if !clock.tick() {
            break;
        }
        draw(cx);
    }
    settle(cx);
    let after = visible(cx);
    assert!(!after.iter().any(|row| matches!(row, TranscriptRow::History(_))), "{after:?}");
}

/// An event log that grows during the test, and the window that shows it.
pub(super) struct GrowingThread {
    pub(super) home: tempfile::TempDir,
    pub(super) id: ThreadId,
    pub(super) seq: u64,
}

impl GrowingThread {
    pub(super) fn new(id: &str) -> Self {
        Self { home: tempfile::tempdir().unwrap(), id: ThreadId(id.into()), seq: 0 }
    }

    pub(super) fn push(&mut self, event: AgentEvent) {
        self.seq += 1;
        event_replay::append(self.home.path(), &ThreadEvent {
            thread_id: self.id.clone(), seq: self.seq, at_ms: self.seq, event,
        }).unwrap();
    }

    pub(super) fn start(&mut self, turn: usize, prompt: String) {
        self.push(AgentEvent::TurnStarted { turn_id: format!("turn-{turn}") });
        self.message(turn, "prompt", ItemKind::UserMessage, prompt);
    }

    pub(super) fn message(&mut self, turn: usize, item: &str, kind: ItemKind, text: String) {
        self.push(AgentEvent::Item {
            turn_id: format!("turn-{turn}"), item_id: item.into(), phase: ItemPhase::Completed,
            kind, text, exit_code: None, outcome: None,
        });
    }

    pub(super) fn complete(&mut self, turn: usize) {
        self.push(AgentEvent::TurnCompleted {
            turn_id: format!("turn-{turn}"), outcome: hisyocode_core::agent::TurnOutcome::Completed,
        });
    }

    pub(super) fn open(&self) -> RootView {
        let watcher = OwnedWatcher::start(self.home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let mut root = RootView::with_sessions(list.sessions);
        root.desktop_services = true;
        root.refresh.revision = 1;
        root.refresh.home = Some(self.home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root.fill.prefs.transcript_detail = TranscriptDetail::Replies;
        root
    }
}

/// Opening the window runs background work; select the thread afterwards to see its first frames.
pub(super) fn select_thread(view: &gpui::Entity<RootView>, cx: &mut gpui::VisualTestContext, height: f32) {
    cx.simulate_resize(gpui::size(px(960.), px(height)));
    view.update(cx, |root, cx| {
        root.list.select(0);
        cx.notify();
    });
}

fn draw_frame(cx: &mut gpui::VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

/// Run background work one task at a time, drawing after each one.
fn each_frame(cx: &mut gpui::VisualTestContext, mut check: impl FnMut(&mut gpui::VisualTestContext)) {
    let clock = cx.executor();
    draw_frame(cx);
    check(cx);
    while clock.tick() {
        draw_frame(cx);
        check(cx);
    }
}

fn wait_for_watcher(view: &gpui::Entity<RootView>, cx: &mut gpui::VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let before = view.read_with(cx, |root, _| root.refresh.detail_source_revision);
    while view.read_with(cx, |root, _| root.refresh.detail_source_revision) == before {
        assert!(Instant::now() < deadline, "the watcher did not report the appended events");
        std::thread::sleep(Duration::from_millis(5));
        view.update(cx, |root, cx| root.poll_owned_list(cx));
    }
}

fn visible_rows(view: &gpui::Entity<RootView>, cx: &gpui::VisualTestContext)
    -> Vec<(session_list::TranscriptRow, gpui::Bounds<gpui::Pixels>)>
{
    view.read_with(cx, |root, _| {
        let list = &root.detail_list;
        let viewport = list.viewport_bounds();
        root.detail_rows.iter().enumerate().filter_map(|(ix, row)| {
            let bounds = list.bounds_for_item(ix + 1)?;
            (bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top()).then(|| (row.clone(), bounds))
        }).collect()
    })
}

#[gpui::test]
fn loaded_history_is_drawn_with_its_text_and_final_height(cx: &mut gpui::TestAppContext) {
    use session_list::TranscriptRow;

    let mut log = GrowingThread::new("h-prepared-history");
    for turn in 0..40 {
        log.start(turn, format!("{turn} 番目の質問です。\n二行に分けて、短い素の文とは別に扱わせます。"));
        log.message(turn, "reply", ItemKind::AgentMessage,
            format!("**{turn} 番目の返答**です。\n\n- 箇条書き\n- もう一つ\n\n折り返しの高さも確かめる長めの段落です。"));
        log.complete(turn);
    }
    let root = log.open();
    let key = ThreadKey::of(&root.list.sessions[0]);
    let (view, cx) = cx.add_window_view(|_, _| root);
    select_thread(&view, cx, 720.);
    let mut heights = BTreeMap::new();
    let mut shown = 0;
    let mut check = |cx: &mut gpui::VisualTestContext| {
        let rows = visible_rows(&view, cx);
        view.read_with(cx, |root, _| {
            assert!(root.transcript_entrances.is_empty(), "loaded history faded in like new messages");
            let cache = root.markdown_cache.borrow();
            for (row, bounds) in &rows {
                let &TranscriptRow::Item(turn, item) = row else { continue };
                shown += 1;
                let index = root.transcript_session().unwrap().turns[turn].index;
                assert!(cache.row_versions(&key, (index, item)).0.is_some(), "{row:?} was drawn without its text");
                let height = *heights.entry((turn, item)).or_insert(bounds.size.height);
                assert_eq!(height, bounds.size.height, "{row:?} changed height after it was drawn");
            }
        });
    };
    // Opening the thread, reading up into evicted turns, and coming back.
    each_frame(cx, &mut check);
    let position = cx.debug_bounds("detail").unwrap().center();
    for delta in [500., 900., 1500., -1200., -4000.] {
        cx.update(|window, cx| window.dispatch_scroll_wheel(gpui::ScrollWheelEvent {
            position, delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))), ..Default::default()
        }, cx));
        each_frame(cx, &mut check);
    }
    assert!(shown > 100, "only {shown} rows were checked");
}

#[gpui::test]
fn new_turns_do_not_evict_the_turns_on_screen(cx: &mut gpui::TestAppContext) {
    use session_list::TranscriptRow;

    let mut log = GrowingThread::new("h-growing-thread");
    for turn in 0..3 {
        log.start(turn, format!("質問 {turn}"));
        log.message(turn, "reply", ItemKind::AgentMessage, format!("返答 {turn}"));
        log.complete(turn);
    }
    let root = log.open();
    let (view, cx) = cx.add_window_view(|_, _| root);
    select_thread(&view, cx, 1400.);
    let presented = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        root.presented_transcript.as_ref().map_or_else(Vec::new, |(_, rows)| rows.to_vec())
    });
    for _ in 0..4 {
        each_frame(cx, |_| {});
    }
    for turn in 3..12 {
        // A short thread draws every row; a longer one draws the list's viewport.
        let shown: BTreeSet<_> = if view.read_with(cx, |root, _| root.detail_list_key.is_some()) {
            visible_rows(&view, cx).into_iter().map(|(row, _)| row).collect::<Vec<_>>()
        } else {
            presented(cx)
        }.iter().filter(|row| !matches!(row, TranscriptRow::History(_))).map(TranscriptRow::turn_pos).collect();
        assert!(shown.len() > 1, "turn {turn}: {shown:?}");
        log.start(turn, format!("質問 {turn}"));
        wait_for_watcher(&view, cx);
        each_frame(cx, |cx| {
            let evicted: Vec<_> = presented(cx).into_iter()
                .filter(|row| matches!(row, TranscriptRow::History(pos) if shown.contains(pos))).collect();
            assert!(evicted.is_empty(), "starting turn {turn} evicted visible turns: {evicted:?}");
        });
        log.message(turn, "reply", ItemKind::AgentMessage, format!("返答 {turn}"));
        log.complete(turn);
        wait_for_watcher(&view, cx);
        for _ in 0..4 {
            each_frame(cx, |_| {});
        }
    }
    // Following the tail releases old turns once they scroll away.
    view.read_with(cx, |root, _| {
        assert!(root.refresh.window.end <= 12 && root.refresh.window.len() <= 12, "{:?}", root.refresh.window);
    });
}

#[gpui::test]
fn stored_images_reserve_their_height_before_decoding(cx: &mut gpui::TestAppContext) {
    use base64::Engine as _;
    use hisyocode_core::session::conversation_image::{ConversationImage, ImageSource};

    let mut log = GrowingThread::new("h-image-height");
    let encoded = |width, height| {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(width, height).write_to(&mut png, image::ImageFormat::Png).unwrap();
        base64::engine::general_purpose::STANDARD.encode(png.into_inner())
    };
    image::RgbImage::new(1020, 700).save(log.home.path().join("wide.png")).unwrap();
    log.start(0, "画像を出して".into());
    log.push(AgentEvent::OutputImages {
        turn_id: "turn-0".into(), item_id: "image".into(), tool: false,
        images: vec![ConversationImage { label: "図".into(), source: ImageSource::Base64(encoded(1020, 200).into()) }],
    });
    log.message(0, "reply", ItemKind::AgentMessage,
        format!("本文の画像です。\n\n![図]({})\n\n![消えた図](/missing/image.png)", log.home.path().join("wide.png").display()));
    log.complete(0);
    let root = log.open();
    let (view, cx) = cx.add_window_view(|_, _| root);
    select_thread(&view, cx, 1400.);
    let mut tops = None;
    each_frame(cx, |cx| {
        if cx.debug_bounds("recent-message-preview").is_some() {
            assert!(tops.is_none(), "the text preview replaced the loaded transcript");
            assert!(cx.debug_bounds("transcript-image-thumbnail").is_none());
            return;
        }
        let Some(bounds) = cx.debug_bounds("assistant-message") else { return };
        let image = cx.debug_bounds("transcript-image-thumbnail").unwrap();
        assert_eq!(*tops.get_or_insert((bounds, image)), (bounds, image), "decoding an image moved the transcript");
    });
    assert!(tops.is_some());
    assert!(cx.update(|_, cx| crate::transcript::image::test_decodes(cx)) >= 2);
    drop(view);
}

#[gpui::test]
fn detail_is_shown_even_when_the_log_grows_during_each_load(cx: &mut gpui::TestAppContext) {
    let mut log = GrowingThread::new("h-busy-thread");
    log.start(0, "質問".into());
    let root = log.open();
    let (view, cx) = cx.add_window_view(|_, _| root);
    select_thread(&view, cx, 720.);
    each_frame(cx, |_| {});
    log.message(0, "reply", ItemKind::AgentMessage, "作業中の返答".into());
    view.update(cx, |root, cx| {
        root.refresh.detail_source_revision += 1;
        root.refresh_detail(cx);
    });
    let clock = cx.executor();
    for _ in 0..200 {
        view.update(cx, |root, _| {
            if root.refresh.detail_busy {
                root.refresh.detail_source_revision += 1;
            }
        });
        assert!(clock.tick());
        if view.read_with(cx, |root, _| root.list.selected_detail().unwrap().turns[0].items.len() == 2) {
            return;
        }
    }
    panic!("each new event discarded the finished load");
}

#[gpui::test]
fn detail_message_jumps_cross_history_stubs_in_both_directions(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::TurnOutcome;
    use session_list::TranscriptRow;
    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-message-jump".into());
    for turn in 0..24 {
        let turn_id = format!("turn-{turn}");
        let message = |item_id: &str, kind| AgentEvent::Item {
            turn_id: turn_id.clone(), item_id: item_id.into(), phase: ItemPhase::Completed,
            kind, text: format!("{item_id} {turn}"), exit_code: None, outcome: None,
        };
        let events = [
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            message("user", ItemKind::UserMessage),
            message("reply", ItemKind::AgentMessage),
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
        ];
        for (offset, event) in events.into_iter().enumerate() {
            let seq = turn * 4 + offset as u64 + 1;
            event_replay::append(home.path(), &ThreadEvent { thread_id: id.clone(), seq, at_ms: seq, event }).unwrap();
        }
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(640.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let update_history = |cx: &mut gpui::VisualTestContext| {
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
    };
    for _ in 0..4 {
        update_history(cx);
    }
    view.read_with(cx, |root, _| assert!(root.history_stubs().unwrap().contains_key(&0)));

    let jump = |cx: &mut gpui::VisualTestContext, command, turn, item| {
        view.update(cx, |root, cx| {
            root.dispatch(command).unwrap();
            cx.notify();
        });
        let expected = TranscriptRow::Item(turn, item);
        for _ in 0..8 {
            update_history(cx);
            if view.read_with(cx, |root, _| root.message_jump.as_ref().is_some_and(|jump| jump.target == expected)) {
                break;
            }
        }
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.message_jump.as_ref().map(|jump| &jump.target), Some(&expected));
            let index = root.detail_rows.iter().position(|row| *row == expected).unwrap() + 1;
            if let Some(bounds) = root.detail_list.bounds_for_item(index) {
                assert!(root.detail_list.viewport_bounds().contains(&bounds.center()), "{expected:?}");
            } else {
                assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count(),
                    "unmeasured jump target {expected:?}");
            }
        });
        assert!(cx.debug_bounds("detail").unwrap().contains(
            &cx.debug_bounds("transcript-message-focus").unwrap().center()));
    };
    for turn in (0..24).rev() {
        jump(cx, "detail.prevMessage", turn, 1);
        jump(cx, "detail.prevMessage", turn, 0);
    }
    jump(cx, "detail.prevMessage", 0, 0);
    for turn in 0..24 {
        if turn > 0 {
            jump(cx, "detail.nextMessage", turn, 0);
        }
        jump(cx, "detail.nextMessage", turn, 1);
    }
    view.update(cx, |root, cx| {
        root.dispatch("detail.nextMessage").unwrap();
        cx.notify();
    });
    update_history(cx);
    view.read_with(cx, |root, _| {
        assert!(root.message_jump.is_none());
        assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
    });
    for _ in 0..4 {
        update_history(cx);
    }
    view.update(cx, |root, cx| {
        assert!(!root.refresh.detail_busy);
        // Keep the stubs but make a new history load unavailable.
        root.desktop_services = false;
        let stub = root.detail_rows.iter().position(|row| matches!(row, TranscriptRow::History(_))).unwrap();
        root.detail_list.scroll_to(gpui::ListOffset { item_ix: stub + 2, offset_in_item: px(0.) });
        root.dispatch("detail.prevMessage").unwrap();
        assert!(matches!(root.message_jump.as_ref().map(|jump| &jump.target), Some(TranscriptRow::History(_))));
        cx.notify();
    });
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.message_jump.is_none()));
}

#[gpui::test]
fn loading_a_history_placeholder_keeps_the_offset_into_its_turn(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::TurnOutcome;
    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-history-offset".into());
    for turn in 0..40 {
        let turn_id = format!("turn-{turn}");
        let events = [
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: format!("offset-fixture-{turn}"),
                exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
        ];
        for (index, event) in events.into_iter().enumerate() {
            let seq = turn * 3 + index as u64 + 1;
            event_replay::append(home.path(), &ThreadEvent {
                thread_id: id.clone(), seq, at_ms: seq, event,
            }).unwrap();
        }
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    let settle = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear());
            cx.run_until_parked();
            clock.advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
        }
    };
    settle(cx);

    let (turn, placeholder_ix) = view.read_with(cx, |root, _| {
        root.detail_rows.iter().enumerate()
            .find_map(|(index, row)| match row {
                session_list::TranscriptRow::History(turn) => Some((*turn, index)),
                _ => None,
            })
            .expect("transcript should contain an unloaded history placeholder")
    });
    view.update(cx, |root, cx| {
        root.detail_list.scroll_to(gpui::ListOffset {
            item_ix: placeholder_ix + 1,
            offset_in_item: px(20.),
        });
        cx.notify();
    });
    settle(cx);

    view.read_with(cx, |root, _| {
        assert!(!root.history_stubs().unwrap().contains_key(&turn));
        let top = root.detail_list.logical_scroll_top();
        let row = &root.detail_rows[top.item_ix - 1];
        assert_eq!(row.turn_pos(), turn);
        assert_eq!(row, &session_list::TranscriptRow::Item(turn, 0));
        assert!((f32::from(top.offset_in_item) - 20.).abs() <= 1.,
            "expected to keep a 20pt turn offset, got {}pt", f32::from(top.offset_in_item));
    });
}

#[gpui::test]
fn owned_history_loads_old_turns_visible_above_short_recent_turns(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::TurnOutcome;
    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("h-short-tail".into());
    // Background turns have no prompt, so their placeholders have no title.
    let mut seq = 0;
    for turn in 0..12 {
        let turn_id = format!("turn-{turn}");
        let events = [
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "reply".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: format!("short-reply-{turn}"),
                exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
        ];
        for event in events {
            seq += 1;
            event_replay::append(home.path(), &ThreadEvent {
                thread_id: id.clone(), seq, at_ms: seq, event,
            }).unwrap();
        }
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(900.)));
    for _ in 0..8 {
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
    }
    view.read_with(cx, |root, _| {
        assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
        let recent = 12 - event_replay::RECENT_TURNS;
        let session = root.list.selected_session().unwrap();
        assert!(!session.turns[recent - 1].items.is_empty(), "visible placeholder stayed blank");
        assert!(root.detail_rows.contains(&session_list::TranscriptRow::Item(recent - 1, 0)));
    });
}

#[test]
fn short_incremental_list_updates_stay_out_of_the_log() {
    assert_eq!(owned_load_logged(false, Duration::from_millis(3)), cfg!(feature = "bench"));
    assert!(owned_load_logged(false, Duration::from_millis(50)));
    assert!(owned_load_logged(true, Duration::ZERO));
}

#[gpui::test]
fn hooks_of_old_turns_are_read_only_while_a_panel_lists_them(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{HookStatus, TurnOutcome};
    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    for id in ["h-hooks", "h-other"] {
        let events = (0..12).flat_map(|turn| {
            let turn_id = format!("turn-{turn}");
            [
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "hook".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::Hook {
                        event: "PreToolUse".into(), label: "hook".into(), status: HookStatus::Succeeded,
                        source: None, duration_ms: None,
                    },
                    text: format!("output {turn}"), exit_code: Some(0), outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ]
        });
        for (index, event) in events.enumerate() {
            let seq = index as u64 + 1;
            event_replay::append(home.path(), &ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq, event }).unwrap();
        }
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });
    let settle = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear());
            cx.run_until_parked();
            clock.advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
        }
    };
    let outputs = |root: &RootView| root.panel_turns().flat_map(|(_, items)| items).filter_map(|item| match item {
        TurnItem::Hook(run) => Some(run.output.clone()),
        _ => None,
    }).collect::<Vec<_>>();
    let all: Vec<_> = (0..12).map(|turn| format!("output {turn}")).collect();
    settle(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.history_stubs().unwrap()[&0].hook_count, 1);
        assert!(root.refresh.hooks.is_none());
    });

    view.update(cx, |root, cx| { root.show_panel_tab(PanelTab::Hooks); cx.notify(); });
    view.read_with(cx, |root, _| assert!(root.history_hooks_loading()));
    settle(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.history_hooks_loading());
        assert_eq!(outputs(root), all);
    });

    view.update(cx, |root, cx| { root.fill.prefs.right_panel.open = false; root.list.select(1); cx.notify(); });
    settle(cx);
    view.read_with(cx, |root, _| assert!(root.refresh.hooks.is_none()));
}

#[test]
fn phone_reloads_evicted_history_without_removing_sidebar_rows() {
    let home = super::super::super::tests::temp_home("owned-history-cap");
    for index in 0..OWNED_HISTORY_CACHE + 2 {
        let id = format!("h-cache-{index:03}");
        let event = ThreadEvent {
            thread_id: ThreadId(id.clone()),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::Item {
                turn_id: "turn".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: id, exit_code: None, outcome: None,
            },
        };
        hisyocode_core::events::append(&home, &event).unwrap();
    }
    let mut root = RootView::new();
    root.load_phone_test_home(home);
    assert_eq!(root.list.sessions.len(), OWNED_HISTORY_CACHE + 2);
    let watcher = root.refresh.owned_watcher.as_ref().unwrap();
    let cache = watcher.histories.lock().unwrap();
    let retained = cache.entries.values().filter(|entry| entry.replay.lock().unwrap().history.is_some()).count();
    assert_eq!(retained, OWNED_HISTORY_CACHE);
    let (id, _) = cache.entries.iter().find(|(_, entry)| entry.replay.lock().unwrap().history.is_none()).unwrap();
    let id = id.clone();
    drop(cache);
    let (session, count) = root.phone_history().unwrap()(&id, None, 25).unwrap();
    assert_eq!(count, 1);
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item, TurnItem::UserMessage { text } if text == &id
    )));
}

#[test]
fn app_watcher_loads_owned_history_and_ignores_provider_roots() {
    let home = super::super::super::tests::temp_home("owned-watch");
    let claude = home.join(".claude/projects/proj/external-claude.jsonl");
    let codex = home.join(".codex/sessions/2026/11/28/rollout-2026-11-28T12-00-00-external.jsonl");
    let child = home.join(".claude/projects/proj/native-owned/subagents/agent-provider-child.jsonl");
    for (path, row) in [
        (&claude, r#"{"type":"user","sessionId":"external-claude","cwd":"/external/claude","message":{"role":"user","content":"external Claude"}}"#),
        (&codex, r#"{"timestamp":"2026-11-28T12:00:00Z","type":"session_meta","payload":{"id":"external-codex","cwd":"/external/codex"}}"#),
        (&child, r#"{"type":"user","sessionId":"native-owned","agentId":"provider-child","cwd":"/owned","message":{"role":"user","content":"provider child"}}"#),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{row}\n")).unwrap();
    }

    let mut rollout = std::fs::OpenOptions::new().append(true).open(&codex).unwrap();
    rollout.write_all(br#"{"timestamp":"2026-11-28T12:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"external Codex"}]}}"#).unwrap();
    rollout.write_all(b"\n").unwrap();

    let event = |seq, event| ThreadEvent {
        thread_id: ThreadId("h-owned".into()),
        seq,
        at_ms: seq,
        event,
    };
    event_replay::persist(&home, &event(1, AgentEvent::Started {
        native_session_id: "native-owned".into(),
        model: "demo".into(),
    }), Some(&MetaHint {
        agent: "claude".into(),
        cwd: Some("/owned".into()),
        ..Default::default()
    })).unwrap();

    event_replay::persist(&home, &event(2, AgentEvent::Item {
        turn_id: "turn-1".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
        kind: ItemKind::UserMessage, text: "owned prompt".into(), exit_code: None, outcome: None,
    }), None).unwrap();

    let mut list = session_list::load_owned(&home, None);
    assert_eq!(list.sessions.len(), 1);
    list.select(0);
    let detail = list.selected_session().unwrap();
    assert_eq!(detail.id.0, "h-owned");
    assert_eq!(detail.title.as_deref(), Some("owned prompt"));
    assert_eq!(detail.cwd.as_deref(), Some(Path::new("/owned")));

    let watcher = OwnedWatcher::start(home.clone(), None).unwrap();
    assert_eq!(watcher._watcher.root(), hisyocode_core::events::events_dir(&home));
    let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(initial.sessions.len(), 1);
    assert_eq!(initial.sessions[0].id.0, "h-owned");
    let mut root = RootView::with_sessions(initial.sessions);
    root.dispatch("palette.open").unwrap();
    root.type_text("external");
    let items = crate::palette::collect_with(
        &root.palette.query, &root.list.sessions, root.sidebar.now_ms, None, |_| None,
    );
    assert!(items.iter().all(|item| item.thread_key.is_none()));

    for path in [claude, codex, child] {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{{}}").unwrap();
    }
    assert!(matches!(watcher.results.recv_timeout(Duration::from_millis(650)),
        Err(mpsc::RecvTimeoutError::Timeout)));

    event_replay::persist(&home, &event(3, AgentEvent::Title { title: "app updated".into() }), None).unwrap();
    let updated = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(updated.sessions.len(), 1);
    assert_eq!(updated.sessions[0].title.as_deref(), Some("app updated"));
    drop(watcher);
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn opening_a_long_thread_at_the_tail_loads_only_visible_turns(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::TurnOutcome;

    let clock = cx.executor();
    let home = tempfile::tempdir().unwrap();
    let write_thread = |id: &str, turns: usize, prefix: &str| {
        let thread_id = ThreadId(id.into());
        for turn in 0..turns {
            let turn_id = format!("turn-{turn}");
            let events = [
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: format!("{prefix}-{turn}"),
                    exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ];
            for (index, event) in events.into_iter().enumerate() {
                let seq = turn as u64 * 3 + index as u64 + 1;
                event_replay::append(home.path(), &ThreadEvent {
                    thread_id: thread_id.clone(), seq, at_ms: seq, event,
                }).unwrap();
            }
        }
    };
    write_thread("h-short-tail", 40, "short-tail");
    let turns = 200usize;
    write_thread("h-visible-tail", turns, "visible-tail");
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let short = list.sessions.iter().position(|session| session.id.0 == "h-short-tail").unwrap();
    let long = list.sessions.iter().position(|session| session.id.0 == "h-visible-tail").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(short);
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(1800.)));
    let mut min_start = turns;
    let observe = |cx: &mut gpui::VisualTestContext, min_start: &mut usize| {
        view.read_with(cx, |root, _| {
            let Some(session) = root.list.selected_session() else {
                return;
            };
            if session.id.0 != "h-visible-tail" {
                return;
            }
            let window = root.refresh.window.clone();
            assert!(
                session.turns[0].items.is_empty(),
                "opening at the tail restored turn 0; window={window:?}"
            );
            if !window.is_empty() {
                *min_start = (*min_start).min(window.start);
            }
        });
    };
    for _ in 0..8 {
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
    }
    view.update(cx, |root, cx| {
        root.list.select(long);
        cx.notify();
    });
    for _ in 0..8 {
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        observe(cx, &mut min_start);
    }
    view.read_with(cx, |root, _| {
        let session = root.list.selected_session().unwrap();
        let window = root.refresh.window.clone();
        assert_eq!(session.id.0, "h-visible-tail");
        assert!(
            min_start >= turns.saturating_sub(48),
            "tail window started far above the visible tail; min_start={min_start} window={window:?}"
        );
        assert!(
            root.detail_rows.contains(&session_list::TranscriptRow::History(0)),
            "turn 0 should stay a placeholder; window={window:?}"
        );
        assert!(
            session.turns[turns - 1].items.iter().any(|item| matches!(item, TurnItem::UserMessage { text } if text == "visible-tail-199")),
            "the newest turn should be loaded on the first tail paint"
        );
        let loaded_tail = (turns.saturating_sub(8)..turns).all(|pos| !session.turns[pos].items.is_empty());
        assert!(loaded_tail, "the visible tail turns should be loaded; window={window:?}");
    });
}

#[gpui::test]
fn external_writer_enter_waits_for_release_then_sends_once(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, TurnOutcome};

    let home = tempfile::tempdir().unwrap();
    let id = "h-external-enter";
    let native_id = "01990000-0000-7000-8000-000000000021";
    let prompt = "待機後に送る";
    let event = |seq, event| ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq, event };
    event_replay::persist(home.path(), &event(1, AgentEvent::Started {
        native_session_id: native_id.into(), model: "model".into(),
    }), Some(&MetaHint { agent: "codex".into(), cwd: Some(home.path().to_string_lossy().into_owned()), ..Default::default() })).unwrap();
    event_replay::append(home.path(), &event(2, AgentEvent::TurnStarted { turn_id: "turn".into() })).unwrap();
    event_replay::append(home.path(), &event(3, AgentEvent::Item {
        turn_id: "turn".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
        kind: ItemKind::UserMessage, text: "existing prompt".into(), exit_code: None, outcome: None,
    })).unwrap();
    let other_id = "h-other-chat";
    let other_event = |seq, event| ThreadEvent { thread_id: ThreadId(other_id.into()), seq, at_ms: seq, event };
    event_replay::persist(home.path(), &other_event(1, AgentEvent::Started {
        native_session_id: "01990000-0000-7000-8000-000000000022".into(), model: "model".into(),
    }), Some(&MetaHint { agent: "codex".into(), cwd: Some(home.path().to_string_lossy().into_owned()), title: Some("other".into()), ..Default::default() })).unwrap();
    event_replay::append(home.path(), &other_event(2, AgentEvent::TurnStarted { turn_id: "done".into() })).unwrap();
    event_replay::append(home.path(), &other_event(3, AgentEvent::TurnCompleted {
        turn_id: "done".into(), outcome: TurnOutcome::Completed,
    })).unwrap();

    let mut script = FakeScript::new(native_id);
    script.provider_id = Some("codex".into());
    script.rules.push(FakeRule { text: prompt.into(), events: vec![AgentEvent::TurnCompleted {
        turn_id: "resume".into(), outcome: TurnOutcome::Completed,
    }] });
    let mut root = RootView::new();
    root.live = crate::live::LivePanel::fake(script);
    let supervisor = root.live.supervisor_handle().unwrap();
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);

    let log = hisyocode_core::events::log_path(home.path(), id).unwrap();
    let owner = std::fs::OpenOptions::new().read(true).write(true).create(true).open(log.with_extension("lease")).unwrap();
    owner.lock().unwrap();
    let watcher = OwnedWatcher::start(home.path().to_owned(), Some(supervisor.handle())).unwrap();
    let timeout = Duration::from_secs(30);
    let initial = watcher.results.recv_timeout(timeout).unwrap();
    let session = initial.sessions.iter().find(|session| session.id.0 == id).unwrap();
    assert_eq!(session.id.0, id);
    assert_ne!(session.id.0, native_id);
    assert_eq!(session.turns.last().unwrap().status, hisyocode_core::session::TurnStatus::Running);
    let key = ThreadKey::of(session);
    assert!(initial.external_writers.contains(&key));

    root.list = initial;
    root.desktop_services = true;
    root.refresh.revision = 1;
    root.refresh.home = Some(home.path().to_owned());
    root.term_base = Some(home.path().to_owned());
    root.refresh.owned_watcher = Some(watcher);
    let other_key = ThreadKey::of(root.list.sessions.iter().find(|session| session.id.0 == other_id).unwrap());
    root.list.select(root.list.index_of(&key).unwrap());
    root.composer.set_draft(prompt);
    let (view, cx) = cx.add_window_view(|_, _| root);
    view.read_with(cx, |root, _| {
        assert!(root.progress_turn().is_some());
        assert!(root.external_writer_active_for(&key));
    });
    view.update(cx, |root, _| root.handle_key("enter").unwrap());
    view.read_with(cx, |root, _| {
        assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), [prompt]);
        assert!(root.refresh.queue_sending.is_empty());
        assert!(root.sending_threads.is_empty());
        assert!(!root.queue_send_now_item.contains_key(&key));
        assert!(root.composer.draft.is_empty());
    });
    view.update(cx, |root, _| {
        let item = root.queue.list(&key).into_iter().next().unwrap();
        root.finish_queue_delivery(item, Err(hisyocode_core::agent::HISTORY_IN_USE.into()));
        assert_eq!(root.queue.list(&key).len(), 1);
        assert!(!root.queue.threads[&key].held);
        assert!(root.external_writer_active_for(&key));
    });

    event_replay::append(home.path(), &event(4, AgentEvent::TurnCompleted {
        turn_id: "turn".into(), outcome: TurnOutcome::Completed,
    })).unwrap();
    let idle_deadline = Instant::now() + timeout;
    loop {
        let idle = view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            root.refresh_detail(cx);
            root.poll_agent_jobs();
            let status = |session: &hisyocode_core::session::Session| session.turns.last().map(|turn| turn.status.clone());
            let summary = root.list.index_of(&key).and_then(|i| status(&root.list.sessions[i]));
            let detail = root.list.selected_detail()
                .filter(|session| ThreadKey::of(session) == key).and_then(|session| status(session));
            let completed = summary == Some(hisyocode_core::session::TurnStatus::Completed) && detail == summary;
            assert!(completed || Instant::now() < idle_deadline,
                "external completion: revision={} detail_source={} selected={:?} summary={summary:?} detail={detail:?} busy={} skip={:?}",
                root.refresh.revision, root.refresh.detail_source_revision, root.selected_key(),
                root.refresh.detail_busy, root.refresh.queue_flush_skips.get(&key));
            completed
        });
        if idle { break; }
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    view.read_with(cx, |root, _| {
        assert!(root.list.external_writers.contains(&key));
        assert_eq!(root.queue.list(&key).len(), 1);
        assert!(root.refresh.queue_sending.is_empty());
        assert!(root.sending_threads.is_empty());
    });
    view.update(cx, |root, _| root.list.select(root.list.index_of(&other_key).unwrap()));

    owner.unlock().unwrap();
    let sent_prompt_count = || hisyocode_core::events::load(home.path(), id).unwrap().into_iter().filter(|event|
        matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == prompt)
    ).count();
    let deadline = Instant::now() + timeout;
    loop {
        let queue_empty = view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            root.poll_agent_jobs();
            root.queue.list(&key).is_empty()
        });
        let matching = sent_prompt_count();
        assert!(matching <= 1, "queued prompt was sent more than once");
        if queue_empty && matching == 1 { break; }
        if Instant::now() >= deadline {
            view.read_with(cx, |root, _| panic!(
                "queued prompt: empty={queue_empty} persisted={matching} selected={:?} external={} skip={:?} error={:?}",
                root.selected_key(), root.external_writer_active_for(&key), root.refresh.queue_flush_skips.get(&key),
                root.thread_errors.get(&key),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    supervisor.shutdown();
    assert_eq!(sent_prompt_count(), 1);
    view.read_with(cx, |root, _| {
        assert!(!root.list.external_writers.contains(&key));
        assert_eq!(root.selected_key().as_ref(), Some(&other_key));
        assert!(root.queued_local_sends.get(&key).is_none_or(VecDeque::is_empty));
    });
}
