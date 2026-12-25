use super::*;
use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, Live, PromptPart};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
};

#[derive(Default)]
struct Recording {
    fail_start: AtomicBool,
    fail: AtomicBool,
    starts: Mutex<Vec<StartParams>>,
    events: Mutex<Option<Sender<AgentEvent>>>,
    sends: Mutex<Vec<Vec<PromptPart>>>,
    options: Mutex<Vec<TurnOptions>>,
    interrupts: Mutex<usize>,
}

struct TestAdapter(&'static str, Arc<Recording>);
struct TestLive(Arc<Recording>, Sender<AgentEvent>);

impl Adapter for TestAdapter {
    fn id(&self) -> ProviderId {
        ProviderId(self.0.into())
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::all()
    }
    fn probe(&self) -> Availability {
        Availability::Ready {
            version: "test".into(),
        }
    }

    fn start(
        &self,
        params: StartParams,
        events: Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        let model = params.model.clone().unwrap_or_default();
        self.1.starts.lock().unwrap().push(params);
        if self.1.fail_start.load(Ordering::SeqCst) {
            return Err(AgentError::Rejected { message: "test start rejection".into() });
        }
        *self.1.events.lock().unwrap() = Some(events.clone());
        events
            .send(AgentEvent::Started {
                native_session_id: format!("native-{}", self.0),
                model,
            })
            .unwrap();
        Ok(Box::new(TestLive(self.1.clone(), events)))
    }
}

impl Live for TestLive {
    fn native_session_id(&self) -> Option<String> {
        None
    }

    fn send(&self, text: &str) -> Result<(), AgentError> {
        self.send_prompt_with_options(&[PromptPart::Text(text.into())], &TurnOptions::default())
    }

    fn send_prompt_with_options(
        &self,
        parts: &[PromptPart],
        options: &TurnOptions,
    ) -> Result<(), AgentError> {
        use hisyocode_core::agent::{ItemKind, ItemPhase, TurnOutcome};
        self.0.options.lock().unwrap().push(options.clone());
        self.0.sends.lock().unwrap().push(parts.to_vec());
        if self.0.fail.load(Ordering::SeqCst) {
            return Err(AgentError::Rejected {
                message: "test rejection".into(),
            });
        }
        let turn_id = format!("turn-{}", self.0.sends.lock().unwrap().len());
        self.1
            .send(AgentEvent::TurnStarted {
                turn_id: turn_id.clone(),
            })
            .unwrap();
        for (item_id, kind, text) in [
            (
                "user",
                ItemKind::UserMessage,
                parts
                    .iter()
                    .find_map(|part| match part {
                        PromptPart::Text(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .unwrap_or(""),
            ),
            ("answer", ItemKind::AgentMessage, "続きの返答"),
        ] {
            self.1
                .send(AgentEvent::Item {
                    turn_id: turn_id.clone(),
                    item_id: item_id.into(),
                    phase: ItemPhase::Completed,
                    kind,
                    text: text.into(),
                    exit_code: None,
                    outcome: None,
                })
                .unwrap();
        }
        self.1
            .send(AgentEvent::TurnCompleted {
                turn_id,
                outcome: TurnOutcome::Completed,
            })
            .unwrap();
        Ok(())
    }

    fn steer(&self, text: &str) -> Result<(), AgentError> {
        self.send(text)
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        *self.0.interrupts.lock().unwrap() += 1;
        Ok(())
    }

    fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> {
        Ok(())
    }

    fn stop(&self) -> Result<(), AgentError> {
        let _ = self.1.send(AgentEvent::Exited { code: Some(0) });
        Ok(())
    }
}

fn fixture() -> (
    tempfile::TempDir,
    RootView,
    ThreadKey,
    Arc<Recording>,
    Arc<Recording>,
) {
    let home = tempfile::tempdir().unwrap();
    let mut anchor = super::super::tests::session("anchor", "会話", TurnStatus::Completed);
    anchor.cwd = Some(home.path().to_owned());
    anchor.model.model = Some("first-model".into());
    anchor.turns[0].items = vec![
        TurnItem::UserMessage {
            text: "最初の質問".into(),
        },
        TurnItem::AssistantMessage {
            text: "最初の返答".into(),
        },
    ];
    let key = ThreadKey::of(&anchor);
    let claude = Arc::new(Recording::default());
    let codex = Arc::new(Recording::default());
    let client = crate::live::LocalAgent::new(vec![
        Arc::new(TestAdapter("claude", claude.clone())),
        Arc::new(TestAdapter("codex", codex.clone())),
    ]);
    let mut root = RootView::with_sessions(vec![anchor]);
    root.term_base = Some(home.path().to_owned());
    root.live = LivePanel::new(Box::new(client));
    root.live.refresh();
    hisyocode_core::event_replay::persist_supervised(
        home.path().to_owned(),
        &root.live.supervisor_handle().unwrap(),
    );
    root.list.select(0);
    (home, root, key, claude, codex)
}

fn open(root: &mut RootView, provider: &str, model: &str) {
    root.open_provider_switch_dialog(
        ProviderId(provider.into()),
        model.into(),
        Some("high".into()),
    )
    .unwrap();
}

fn send(root: &mut RootView, key: &ThreadKey, text: &str) {
    let switching = root.pending_provider_switch().is_some();
    root.composer.set_draft(text);
    root.send_composer().unwrap();
    if switching {
        assert!(root.thread_send_pending(key));
    }
    refresh::wait_agent_jobs(root);
}

fn wait_for_turns(root: &mut RootView, turns: usize) {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        root.live.refresh();
        root.refresh.revision += 1;
        let home = root.worktree_home();
        let supervisor = root.live.supervisor_handle();
        for key in root.provider_switch.store.hidden_segments() {
            if let Some(session) = load_switch_segment(&home, supervisor.as_ref(), &key) {
                if let Some(index) = root.list.index_of(&key) {
                    root.list.sessions[index] = session;
                }
            }
        }
        root.sync_provider_switch(None);
        if root.transcript_session().is_some_and(|session| {
            session.turns.get(turns - 1).is_some_and(|turn| {
                turn.status == TurnStatus::Completed
                    && turn
                        .items
                        .iter()
                        .any(|item| matches!(item, TurnItem::AssistantMessage { .. }))
            })
        }) && root
            .local_thread_state(root.list.selected_session())
            .is_some_and(|(_, status)| status == SessionStatus::Idle)
        {
            return;
        }
        assert!(
            Instant::now() < until,
            "combined transcript did not reach {turns} turns"
        );
        std::thread::yield_now();
    }
}

#[gpui::test]
fn provider_switch_confirmation_and_clear_are_clickable(cx: &mut gpui::TestAppContext) {
    let (_home, mut root, _, _, _) = fixture();
    open(&mut root, "claude", "next-model");
    let (view, cx) = cx.add_window_view(move |_, _| root);
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        cx.update(|window, cx| window.draw(cx).clear());
        let center = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(center, gpui::Modifiers::default());
    };
    click(cx, "provider-switch-confirm");
    view.update(cx, |root, _| {
        assert!(root.pending_provider_switch().is_some())
    });
    click(cx, "provider-switch-clear");
    view.update(cx, |root, _| {
        assert!(root.pending_provider_switch().is_none());
        open(root, "claude", "next-model");
    });
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_click(gpui::point(px(8.), px(8.)), gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert!(root.provider_switch.dialog.is_none()));
}

#[test]
fn provider_switch_dialog_budget_cancel_and_reload() {
    let (home, mut root, key, _, _) = fixture();
    root.dispatch("thread.switchProvider").unwrap();
    assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
    open(&mut root, "claude", "next-model");
    assert_eq!(root.composer_menu, None);
    let dialog = root.provider_switch.dialog.as_ref().unwrap();
    assert_eq!(dialog.budget, 8192);
    assert!(dialog.preview.prompt.contains("最初の質問"));
    root.set_provider_switch_budget(0);
    assert!(
        root.provider_switch
            .dialog
            .as_ref()
            .unwrap()
            .preview
            .prompt
            .is_empty()
    );
    root.handle_key("escape").unwrap();
    assert!(root.provider_switch.dialog.is_none());
    assert!(root.pending_provider_switch().is_none());

    open(&mut root, "claude", "next-model");
    root.set_provider_switch_budget(16384);
    root.handle_key("enter").unwrap();
    assert_eq!(root.selected_key(), Some(key.clone()));
    assert_eq!(root.composer_provider().unwrap().as_str(), "claude");
    assert_eq!(root.current_model_id().as_deref(), Some("next-model"));
    assert_eq!(root.chosen_effort().as_deref(), Some("high"));
    assert_eq!(
        provider_switch::load(home.path()).chains[&key]
            .pending
            .as_ref(),
        root.pending_provider_switch()
    );
    root.clear_provider_switch().unwrap();
    assert_eq!(root.composer_provider().unwrap().as_str(), "codex");
    assert!(provider_switch::load(home.path()).chains.is_empty());
}

#[test]
fn provider_switch_keeps_selection_routes_continuation_and_can_switch_back() {
    let (home, mut root, key, claude, codex) = fixture();
    open(&mut root, "claude", "second-model");
    root.handle_key("enter").unwrap();
    send(&mut root, &key, "続きその一");
    wait_for_turns(&mut root, 2);
    let saved = provider_switch::load(home.path());
    let active = saved.active_segment(&key).unwrap().key.clone();
    assert_eq!(root.displayed_key(), Some(key.clone()));
    assert_eq!(saved.resolve_anchor(&active), key);
    assert!(saved.chains[&key].pending.is_none());
    assert_eq!(root.sidebar_filter.switch_provider(&key), Some("claude"));
    let visible = root
        .sidebar_sections()
        .into_iter()
        .flat_map(|(_, _, keys)| keys)
        .collect::<Vec<_>>();
    assert_eq!(visible.iter().filter(|row| *row == &key).count(), 1);
    assert!(!visible.contains(&active));
    assert!(root.list.index_of(&active).is_some());
    assert_eq!(
        root.provider_switch_transcript()
            .unwrap()
            .1
            .iter()
            .map(|turn| turn.provider.as_str())
            .collect::<Vec<_>>(),
        ["codex", "claude"]
    );
    assert_eq!(claude.starts.lock().unwrap()[0].cwd, home.path());
    assert_eq!(
        claude.starts.lock().unwrap()[0].effort.as_deref(),
        Some("high")
    );
    assert!(
        matches!(&claude.sends.lock().unwrap()[0][0], PromptPart::Text(text)
        if text.starts_with("<hisyocode_handoff>") && text.contains("最初の返答") && text.ends_with("続きその一"))
    );

    send(&mut root, &key, "同じ AI に続ける");
    assert_eq!(claude.starts.lock().unwrap().len(), 1);
    assert_eq!(
        claude.sends.lock().unwrap()[1],
        [PromptPart::Text("同じ AI に続ける".into())]
    );
    wait_for_turns(&mut root, 3);
    root.control_thread(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.thread_controls.is_empty() {
        root.finish_thread_controls();
        assert!(Instant::now() < deadline, "interrupt did not finish");
        std::thread::yield_now();
    }
    assert_eq!(*claude.interrupts.lock().unwrap(), 1);
    assert_eq!(*codex.interrupts.lock().unwrap(), 0);

    open(&mut root, "codex", "third-model");
    let preview = &root.provider_switch.dialog.as_ref().unwrap().preview.prompt;
    assert!(
        preview.contains("最初の質問")
            && preview.contains("続きその一")
            && preview.contains("同じ AI に続ける")
    );
    assert!(!preview.contains("<hisyocode_handoff>"));
    root.handle_key("enter").unwrap();
    send(&mut root, &key, "別の AI から続き");
    wait_for_turns(&mut root, 4);
    assert_eq!(codex.starts.lock().unwrap().len(), 1);
    assert_eq!(root.selected_key(), Some(key.clone()));
    assert_eq!(
        provider_switch::load(home.path()).chains[&key]
            .segments
            .len(),
        3
    );
    assert_eq!(
        root.provider_switch_transcript()
            .unwrap()
            .1
            .last()
            .unwrap()
            .model
            .as_deref(),
        Some("third-model")
    );
}

#[test]
fn plan_start_finishes_pending_provider_switch_after_sending_plan_and_handoff() {
    let (home, mut root, key, _claude, codex) = fixture();
    open(&mut root, "codex", "new-model");
    root.handle_key("enter").unwrap();
    root.select_key(&key);
    root.sync_plan_panel();
    root.plan.draft = "- [ ] 確定した計画".into();
    root.save_plan_draft().unwrap();

    assert!(root.pending_provider_switch_for(&key).is_some());
    root.start_work_from_plan().unwrap();

    assert_eq!(codex.sends.lock().unwrap().len(), 1);
    let sent = &codex.sends.lock().unwrap()[0];
    assert!(matches!(sent.first(), Some(PromptPart::Text(text))
        if text.contains("確定した計画") && text.contains("<hisyocode_handoff>") && text.contains("最初の質問")));
    assert!(root.pending_provider_switch_for(&key).is_none());
    let chain = provider_switch::load(home.path()).chains[&key].clone();
    assert!(chain.pending.is_none());
    assert_eq!(chain.segments.len(), 2);
    assert_eq!(chain.segments[1].provider, "codex");
}

#[gpui::test]
fn provider_switch_desktop_composes_history_in_a_background_job(cx: &mut gpui::TestAppContext) {
    let (_home, mut root, key, _, _) = fixture();
    open(&mut root, "claude", "next-model");
    root.confirm_provider_switch().unwrap();
    send(&mut root, &key, "バックグラウンドで読む");
    wait_for_turns(&mut root, 2);

    let active = root.active_switch_key(&key).clone();
    let index = root.list.index_of(&active).unwrap();
    root.list.sessions[index].turns.clear();
    root.provider_switch.cache = None;
    root.desktop_services = true;
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.sync_provider_switch(Some(cx));
        assert!(root.provider_switch.compose_job.is_some());
        assert_eq!(root.transcript_session().unwrap().turns.len(), 1);
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        if view.read_with(cx, |root, _| root.provider_switch.compose_job.is_none()) {
            break;
        }
        assert!(Instant::now() < deadline, "composing the switched transcript timed out");
        std::thread::yield_now();
    }
    view.update(cx, |root, cx| {
        assert_eq!(root.transcript_session().unwrap().turns.len(), 2);
        root.sync_provider_switch(Some(cx));
        assert!(root.provider_switch.compose_job.is_none());
        root.refresh.revision += 1;
        root.sync_provider_switch(Some(cx));
        assert!(root.provider_switch.compose_job.is_some());
        assert_eq!(root.transcript_session().unwrap().turns.len(), 2);
    });
    cx.run_until_parked();
}

#[test]
fn provider_switch_plan_mode_stays_on_anchor_and_reaches_first_prompt() {
    let (_home, mut root, key, claude, _) = fixture();
    root.set_thread_plan_mode(&key, true).unwrap();
    root.turn_options.entry(key.clone()).or_default().ultracode = Some(true);
    root.turn_options.entry(key.clone()).or_default().auto_compact = Some(false);
    open(&mut root, "claude", "next-model");
    root.confirm_provider_switch().unwrap();
    send(&mut root, &key, "計画を続ける");
    {
        let calls = claude.options.lock().unwrap();
        assert_eq!(calls[0].plan_mode, Some(true));
        assert_eq!(calls[0].ultracode, Some(true));
        assert_eq!(calls[0].auto_compact, Some(false));
        assert!(calls[0].send_id.is_some());
    }

    let active = root.active_switch_key(&key).clone();
    assert_ne!(active, key);
    assert!(root.chosen_ultracode());
    assert_eq!(root.thread_turn_options(&key).ultracode, Some(true));
    wait_for_turns(&mut root, 2);
    send(&mut root, &key, "設定を保って続ける");
    assert_eq!(claude.options.lock().unwrap()[1].ultracode, Some(true));
    root.set_thread_plan_mode(&key, false).unwrap();
    root.toggle_plan_mode().unwrap();
    assert_eq!(root.thread_turn_options(&key).plan_mode, Some(true));
    let (_, id) = active.0.split_once('/').unwrap();
    root.live.record_resolved_exit_plans(vec![ThreadId(id.into())]);
    assert!(root.apply_resolved_exit_plans());
    assert_eq!(root.thread_turn_options(&key).plan_mode, Some(false));
}

#[test]
fn provider_switch_keeps_speed_on_the_new_codex_segment() {
    let (_home, mut root, key, claude, codex) = fixture();
    open(&mut root, "claude", "next-model");
    root.set_provider_switch_budget(0);
    root.confirm_provider_switch().unwrap();
    send(&mut root, &key, "Claude に切り替える");
    wait_for_turns(&mut root, 2);
    assert_eq!(claude.sends.lock().unwrap()[0], [PromptPart::Text("Claude に切り替える".into())]);
    let previous = root.active_switch_key(&key).clone();
    assert_ne!(previous, key);

    open(&mut root, "codex", "fast-model");
    root.confirm_provider_switch().unwrap();
    let speed = Some(CodexSpeed::Priority);
    root.sidebar.store.threads.entry(previous).or_default().service_tier = speed;
    send(&mut root, &key, "Codex に切り替える");

    assert_eq!(codex.starts.lock().unwrap()[0].service_tier, speed);
    assert_eq!(root.thread_turn_options(&key).service_tier, speed);
    wait_for_turns(&mut root, 3);
    send(&mut root, &key, "同じ速度で続ける");
    let calls = codex.options.lock().unwrap();
    assert_eq!(calls[0].service_tier, speed);
    assert_eq!(calls[1].service_tier, speed);
}

#[test]
fn provider_switch_queue_waits_for_the_busy_segment_then_sends_to_the_new_ai() {
    use hisyocode_core::agent::{ItemKind, ItemPhase, RunStatus, TurnOutcome};

    let (home, mut root, key, claude, codex) = fixture();
    let supervisor = root.live.supervisor_handle().unwrap();
    let thread = ThreadId(root.list.selected_session().unwrap().id.0.clone());
    let params = StartParams {
        project: None,
        side_session: false, account_profile: None, cwd: home.path().to_owned(),
        additional_folders: Vec::new(), model: None, effort: None, service_tier: None,
        permission_mode: PermissionMode::Supervised, initial_prompt: None,
        resume_native_id: Some("native-codex".into()), fork_from_native_id: None, location: Location::Native,
    };
    supervisor.resume_owned(&ProviderId("codex".into()), params, thread.clone(), 0).unwrap();
    let events = codex.events.lock().unwrap().clone().unwrap();
    let wait_status = |expected: SessionStatus| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while supervisor.status(&thread) != Some(expected.clone()) {
            assert!(Instant::now() < deadline, "old provider did not reach {expected:?}");
            std::thread::yield_now();
        }
    };
    let turn_id = "old-provider-last-turn".to_owned();
    events.send(AgentEvent::TurnStarted { turn_id: turn_id.clone() }).unwrap();
    wait_status(SessionStatus::Running);
    root.composer.send_mode = "steer".into();
    open(&mut root, "claude", "next-model");
    root.confirm_provider_switch().unwrap();
    root.composer.set_draft("予約した続き");
    root.send_composer().unwrap();
    let item = &root.queue.threads[&key].items[0];
    assert_eq!(item.text, "予約した続き");
    assert!(matches!(root.queue_send_plan(item), Ok((QueueSendAction::Wait, None))));
    assert!(!root.try_start_queue_send(&key).unwrap());
    events.send(AgentEvent::Status { status: RunStatus::WaitingApproval }).unwrap();
    wait_status(SessionStatus::WaitingApproval);
    assert!(!root.try_start_queue_send(&key).unwrap());
    assert!(claude.starts.lock().unwrap().is_empty());
    assert!(codex.sends.lock().unwrap().is_empty());

    let last_reply = "切り替え確定後に届いた旧 AI の返答";
    assert!(!root.pending_provider_switch_for(&key).unwrap().handoff_prompt.contains(last_reply));
    events.send(AgentEvent::Item {
        turn_id: turn_id.clone(), item_id: "answer".into(), phase: ItemPhase::Completed,
        kind: ItemKind::AgentMessage, text: last_reply.into(), exit_code: None, outcome: None,
    }).unwrap();
    events.send(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed }).unwrap();
    wait_status(SessionStatus::Idle);
    root.list.selected = None;
    assert!(root.try_start_queue_send(&key).unwrap());
    refresh::wait_agent_jobs(&mut root);
    assert!(root.queue.threads.get(&key).is_none_or(|queue| queue.items.is_empty()));
    assert!(root.pending_provider_switch_for(&key).is_none());
    assert_eq!(claude.starts.lock().unwrap().len(), 1);
    assert!(matches!(&claude.sends.lock().unwrap()[0][0],
        PromptPart::Text(text) if text.starts_with("<hisyocode_handoff>")
            && text.ends_with("予約した続き") && text.contains(last_reply)));
    assert!(codex.sends.lock().unwrap().is_empty());
}

#[test]
fn provider_switch_resumes_the_queued_image_after_the_first_start_fails() {
    let (home, mut root, _, claude, codex) = fixture();
    claude.fail_start.store(true, Ordering::SeqCst);
    root.refresh.home = Some(home.path().to_owned());
    root.open_new_thread().unwrap();
    root.set_fresh_folder(home.path().display().to_string());
    root.new_thread.provider = Some(ProviderId("claude".into()));
    root.composer.set_draft("最初の質問");
    root.desktop_services = true;
    root.send_composer().unwrap();
    let (name, reserve) = root.local_jobs.pop().unwrap();
    assert_eq!(name, "supervisor.reserve");
    reserve().unwrap()(&mut root).unwrap();
    let key = root.selected_key().unwrap();
    let image = home.path().join("image.png");
    std::fs::write(&image, b"test").unwrap();
    root.enqueue_queue_prompt(key.clone(), "画像付きの続き", vec![image.clone()], 1).unwrap();
    root.dispatch("queue.hold").unwrap();
    let job = root.local_jobs.pop().unwrap().1;
    job().unwrap()(&mut root).unwrap();
    assert!(root.fresh_launch_failed(&key));
    assert!(root.fresh_launch_waiting(&key));

    open(&mut root, "codex", "next-model");
    root.confirm_provider_switch().unwrap();
    root.dispatch("queue.resume").unwrap();
    assert!(root.try_start_queue_send(&key).unwrap());
    refresh::wait_agent_jobs(&mut root);

    assert!(root.queue.list(&key).is_empty());
    assert!(root.pending_provider_switch_for(&key).is_none());
    assert!(!root.fresh_launch_waiting(&key));
    assert!(!root.fresh_launch_failed(&key));
    assert_eq!(root.selected_key(), Some(key.clone()));
    assert_eq!(claude.starts.lock().unwrap().len(), 1);
    let calls = codex.sends.lock().unwrap();
    assert_eq!(calls.as_slice(), &[vec![
        PromptPart::Text("画像付きの続き".into()),
        PromptPart::LocalImage { path: image },
    ]]);
    let (_, id) = key.0.split_once('/').unwrap();
    assert!(hisyocode_core::event_replay::list_thread_ids(home.path()).iter().any(|saved| saved == id));
    let anchor = hisyocode_core::event_replay::replay(home.path(), id).unwrap();
    assert_eq!(ThreadKey::of(&anchor), key);
}

#[test]
fn provider_switch_failed_send_restores_draft_and_image_and_retains_pending() {
    let (home, mut root, key, claude, _) = fixture();
    claude.fail.store(true, Ordering::SeqCst);
    open(&mut root, "claude", "next-model");
    root.handle_key("enter").unwrap();
    let attachment = Attachment {
        path: home.path().join("image.png"),
        bytes: 4,
        is_dir: false,
    };
    std::fs::write(&attachment.path, b"test").unwrap();
    root.composer.attachments.push(attachment.clone());
    send(&mut root, &key, "失敗したら戻す");
    assert_eq!(root.composer.draft, "失敗したら戻す");
    assert_eq!(root.composer.attachments, [attachment.clone()]);
    assert!(
        claude.sends.lock().unwrap()[0].contains(&PromptPart::LocalImage {
            path: attachment.path
        })
    );
    assert!(root.thread_errors[&key].contains("切り替え先に送信できませんでした"));
    let store = provider_switch::load(home.path());
    assert_eq!(store.chains[&key].segments.len(), 1);
    assert_eq!(
        store.chains[&key].pending.as_ref(),
        root.pending_provider_switch()
    );

    claude.fail.store(false, Ordering::SeqCst);
    root.send_composer().unwrap();
    refresh::wait_agent_jobs(&mut root);
    assert!(root.composer.draft.is_empty());
    assert!(root.composer.attachments.is_empty());
    assert!(root.pending_provider_switch().is_none());
    assert!(!root.thread_errors.contains_key(&key));
}
