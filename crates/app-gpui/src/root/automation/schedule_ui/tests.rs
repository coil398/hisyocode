use super::*;
use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};

#[test]
fn schedule_automatic_ai_requires_folder_permission() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("untrusted");
    std::fs::create_dir_all(cwd.join(".hisyocode")).unwrap();
    std::fs::write(schedule::path(&cwd), r#"{"jobs":[{
            "id":"unsafe","nextMs":1,"catchUp":true,
            "spec":{"type":"everyMinutes","everyMins":1},
            "task":{"type":"ai","prompt":"run","provider":"fake","permission":"FullAccess","worktree":false}
        }]}"#).unwrap();
    let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
    let mut root = RootView::new();
    root.term_base = Some(home.path().to_owned());
    root.live = LivePanel::fake(FakeScript::new("untrusted"));
    assert!(matches!(
        schedule::load_checked(home.path(), &cwd).unwrap().jobs[0].task(),
        TaskKind::Ai {
            permission: PermissionMode::FullAccess,
            ..
        }
    ));
    for (permission, at) in [
        (None, 60_001),
        (Some(false), 120_001),
        (Some(false), 180_001),
    ] {
        if let Some(allow) = permission {
            project_actions::set_permission(home.path(), &project, allow).unwrap();
        }
        let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), at).unwrap();
        let batch = root.schedule_attempt(loaded, at, true, None);
        let report = batch.run_with_clock(|| at).unwrap();
        assert_eq!(report.ask, permission.is_none());
        assert!(!report.changed);
    }
    assert!(root.live.supervisor_handle().unwrap().list().is_empty());
    assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, 1);
    assert!(schedule::history(home.path(), &cwd).unwrap().runs.is_empty());
}

#[test]
fn schedule_busy_conversation_defers_automatic_and_queues_manual() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("busy");
    std::fs::create_dir(&cwd).unwrap();
    let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
    project_actions::set_permission(home.path(), &project, true).unwrap();
    let mut anchor =
        super::super::tests::session("original", "元の会話", TurnStatus::Completed);
    anchor.cwd = Some(cwd.clone());
    let key = ThreadKey::of(&anchor);
    let mut active =
        super::super::tests::session("active", "作業中", TurnStatus::WaitingApproval);
    active.agent = AgentKind::Claude;
    active.cwd = Some(cwd.clone());
    let active_key = ThreadKey::of(&active);
    let mut root = RootView::with_sessions(vec![anchor, active]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};
    root.provider_switch.store.chains.insert(
        key.clone(),
        SwitchChain {
            anchor: key.clone(),
            segments: vec![
                SwitchSegment {
                    key: key.clone(),
                    provider: "codex".into(),
                    model: None,
                    started_at: None,
                },
                SwitchSegment {
                    key: active_key.clone(),
                    provider: "claude".into(),
                    model: None,
                    started_at: None,
                },
            ],
            pending: None,
        },
    );
    root.refresh.frame.default_permission = Some(PermissionMode::AutoReview);
    root.open_schedule_dialog().unwrap();
    root.edit_schedule(None);
    assert_eq!(root.schedule_editor_mut().unwrap().permission, PermissionMode::Supervised);
    root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
    root.edit_schedule(None);
    assert_eq!(root.schedule_editor_mut().unwrap().permission, PermissionMode::AutoEdits);
    root.schedule_editor_mut().unwrap().provider = ProviderId("codex".into());
    root.choose_schedule_thread(key.clone()).unwrap();
    let editor = root
        .schedule_ui
        .dialog
        .as_ref()
        .unwrap()
        .editor
        .as_ref()
        .unwrap();
    assert_eq!(editor.provider.as_str(), "claude");
    assert_eq!(editor.permission, PermissionMode::AutoEdits);
    assert_eq!(editor.target_thread.as_ref(), Some(&key));
    let job = schedule::put(
        home.path(), &cwd,
        None,
        JobDraft {
            name: None,
            spec: ScheduleSpec::Once { at_ms: 1 },
            task: TaskKind::Ai {
                prompt: "続き".into(),
                provider: ProviderId("codex".into()),
                model: Some("schedule-model".into()),
                permission: PermissionMode::AutoReview,
                target_thread: Some(key.clone()),
                worktree: false,
            },
            catch_up: false,
        },
        0,
    )
    .unwrap();
    let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), 2).unwrap();
    root.observe_schedule(&loaded, 2);
    let batch = root.schedule_attempt(loaded, 2, false, None);
    assert!(batch.run.is_none());
    let result = batch.run_with_clock(|| 2).unwrap();
    assert!(!result.changed);
    assert!(schedule::history(home.path(), &cwd).unwrap().runs.is_empty());
    root.live = LivePanel::fake(FakeScript::new("busy-queue"));
    root.start_state_writer(home.path().to_owned());
    root.list.select(1);
    root.run_schedule_now(project.clone(), &job.id, 2).unwrap();
    let queued = &root.queue.threads[&key].items[0];
    assert_eq!(queued.text, "続き");
    assert_eq!(
        queued.scheduled.as_ref().unwrap().model.as_deref(),
        None
    );
    assert_eq!(
        queued.scheduled.as_ref().unwrap().permission,
        PermissionMode::Supervised
    );
    assert_eq!(
        schedule::history(home.path(), &cwd).unwrap().runs[0].outcome,
        RunOutcome::Queued
    );
    assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, 1);
    let disk = QueueStore::load(home.path()).unwrap();
    assert_eq!(disk.threads[&key].items[0], *queued);
    assert_ne!(root.queue_key().as_ref(), Some(&key));
    assert!(!root.try_start_queue_send(&key).unwrap());
    assert!(root.refresh.queue_sending.is_empty());
    assert_eq!(root.queue_skip_reason(&key), Some("history_busy"));

    let late = job.next_ms + schedule::GRACE_MS + 1;
    let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), late).unwrap();
    root.observe_schedule(&loaded, late);
    assert!(root.schedule_attempt(loaded, late, false, None).run.is_none());

    // Replace the active segment after the occurrence was first seen.
    let (replacement, client) = schedule_live_session(&cwd);
    let replacement_key = ThreadKey::of(&replacement);
    root.list.sessions.push(replacement);
    root.live = client;
    root.provider_switch.store.chains.get_mut(&key).unwrap().segments.push(SwitchSegment {
        key: replacement_key.clone(), provider: "fake".into(), model: None, started_at: None,
    });
    let loaded = ScheduleProject::load_automatic(project, home.path(), late).unwrap();
    let result = root.schedule_attempt(loaded, late, false, None).run_with_clock(|| late).unwrap();
    let record = result.last.unwrap();
    assert_eq!(record.outcome, RunOutcome::Ran);
    assert_eq!(record.thread_id.as_deref(), replacement_key.0.split_once('/').map(|(_, id)| id));

    // The queued prompt was saved for Claude before the second provider switch.
    let scheduled = root.queue.threads.get_mut(&key).unwrap().items[0].scheduled.as_mut().unwrap();
    assert_eq!(scheduled.provider.as_ref().map(ProviderId::as_str), Some("claude"));
    scheduled.model = Some("claude-only".into());
    scheduled.permission = PermissionMode::AutoEdits;
    assert!(root.try_start_queue_send(&key).unwrap());
    super::super::refresh::wait_agent_jobs(&mut root);
    assert!(root.queue.list(&key).is_empty());
}

#[test]
fn schedule_busy_pending_switch_leaves_later_action_runnable() {
    use hisyocode_core::providers::provider_switch::{PendingSwitch, SwitchChain, SwitchSegment};

    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
    project_actions::set_permission(home.path(), &project, true).unwrap();
    let action = project_actions::add(&cwd, "確認", "echo", vec!["ok".into()]).unwrap();
    let mut session = super::super::tests::session("busy", "作業中", TurnStatus::Running);
    session.cwd = Some(cwd.clone());
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.term_base = Some(home.path().to_owned());
    root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
        anchor: key.clone(),
        segments: vec![SwitchSegment { key: key.clone(), provider: "codex".into(), model: None, started_at: None }],
        pending: Some(PendingSwitch {
            provider: "claude".into(), model: None, effort: None,
            budget_bytes: 0, handoff_prompt: String::new(), handoff_bytes: 0,
            handoff_clips: 0, truncated: false,
        }),
    });
    let busy = schedule::put(home.path(), &cwd, None, JobDraft {
        name: None,
        spec: ScheduleSpec::Once { at_ms: 1 },
        task: TaskKind::Ai {
            prompt: "続き".into(), provider: ProviderId("codex".into()),
            model: None, permission: PermissionMode::Supervised,
            target_thread: Some(key), worktree: false,
        },
        catch_up: false,
    }, 0).unwrap();
    let later = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
    assert!(busy.next_ms < later.next_ms);
    let loaded = ScheduleProject::load_automatic(project, home.path(), later.next_ms).unwrap();
    root.observe_schedule(&loaded, later.next_ms);
    let result = root.schedule_attempt(loaded, later.next_ms, false, None)
        .run_with_clock(|| later.next_ms).unwrap();
    let runs = schedule::history(home.path(), &cwd).unwrap().runs;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].job_id, later.id);
    assert_eq!(runs[0].outcome, RunOutcome::Ran);
    assert_eq!(result.action.unwrap().status, 0);
    assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, busy.next_ms);
}

#[test]
fn scheduled_idle_pending_switch_queues_for_pending_provider_automatically_and_manually() {
    use crate::live::LocalAgent;
    use hisyocode_core::agent::FakeAdapter;
    use hisyocode_core::providers::provider_switch::{PendingSwitch, SwitchChain, SwitchSegment};
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("pending");
    std::fs::create_dir(&cwd).unwrap();
    let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
    project_actions::set_permission(home.path(), &project, true).unwrap();
    let codex = FakeScript { provider_id: Some("codex".into()), ..FakeScript::new("pending-switch-codex") };
    let claude = FakeScript { provider_id: Some("claude".into()), ..FakeScript::new("pending-switch-claude") };
    let live = LivePanel::new(Box::new(LocalAgent::new(vec![
        Arc::new(FakeAdapter::new(codex)), Arc::new(FakeAdapter::new(claude)),
    ])));
    let session = start_schedule_session(&cwd, &live, AgentKind::Codex);
    let supervisor = live.supervisor_handle().unwrap();
    let (sent, received) = mpsc::channel();
    let _subscription = supervisor.subscribe(Arc::new(move |event| {
        if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
            let _ = sent.send((event.thread_id.clone(), text.clone()));
        }
    }));
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.live = live;
    root.term_base = Some(home.path().to_owned());
    root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
        anchor: key.clone(),
        segments: vec![SwitchSegment { key: key.clone(), provider: "codex".into(), model: None, started_at: None }],
        pending: Some(PendingSwitch {
            provider: "claude".into(), model: Some("pending-model".into()), effort: None,
            budget_bytes: 0, handoff_prompt: "handoff".into(), handoff_bytes: 0,
            handoff_clips: 0, truncated: false,
        }),
    });
    root.start_state_writer(home.path().to_owned());
    let _job = schedule::put(home.path(), &cwd, None, JobDraft {
        name: None,
        spec: ScheduleSpec::Once { at_ms: 1 },
        task: TaskKind::Ai {
            prompt: "automatic".into(), provider: ProviderId("claude".into()),
            model: Some("scheduled-claude-model".into()), permission: PermissionMode::Supervised,
            target_thread: Some(key.clone()), worktree: false,
        },
        catch_up: false,
    }, 0).unwrap();
    let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), 2).unwrap();
    let automatic = root.schedule_attempt(loaded, 2, false, None).run_with_clock(|| 2).unwrap();
    assert!(automatic.queue.is_some(), "idle pending switch must queue for its target provider");
    root.apply_schedule(project.clone(), Ok(automatic));
    let queued = &root.queue.threads[&key].items[0];
    assert_eq!(queued.scheduled.as_ref().unwrap().provider.as_ref().map(ProviderId::as_str), Some("claude"));

    let manual = schedule::put(home.path(), &cwd, None, JobDraft {
        name: None,
        spec: ScheduleSpec::Once { at_ms: 3 },
        task: TaskKind::Ai {
            prompt: "manual".into(), provider: ProviderId("codex".into()),
            model: Some("codex-only".into()), permission: PermissionMode::Supervised,
            target_thread: Some(key.clone()), worktree: false,
        },
        catch_up: false,
    }, 2).unwrap();
    root.run_schedule_now(project, &manual.id, 3).unwrap();
    let queued = &root.queue.threads[&key].items[1];
    let options = queued.scheduled.as_ref().unwrap();
    assert_eq!(options.provider.as_ref().map(ProviderId::as_str), Some("claude"));
    assert_eq!(options.model, None);

    assert!(root.try_start_queue_send(&key).unwrap());
    super::super::refresh::wait_agent_jobs(&mut root);
    let (thread, text) = received.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(text, "automatic");
    let (provider, params, _) = supervisor.start_meta(&thread).unwrap();
    assert_eq!(provider.as_str(), "claude");
    assert_eq!(params.model.as_deref(), Some("scheduled-claude-model"));
    let chain = &root.provider_switch.store.chains[&key];
    assert!(chain.pending.is_none());
    assert_eq!(chain.segments.len(), 2);
    let segment = &chain.segments[1];
    assert_eq!(segment.key, ThreadKey(format!("claude/{}", thread.0)));
    assert_eq!(segment.provider, "claude");
    assert_eq!(segment.model, params.model);
    assert_eq!(root.queue.list(&key)[0].text, "manual");
}

fn schedule_live_session(cwd: &Path) -> (Session, LivePanel) {
    let live = LivePanel::fake(FakeScript::new("scheduled-conversation"));
    let session = start_schedule_session(cwd, &live, AgentKind::Other("fake".into()));
    (session, live)
}

fn start_schedule_session(cwd: &Path, live: &LivePanel, agent: AgentKind) -> Session {
    let id = live.client().start(&ProviderId(agent.runtime_name().into()), StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: cwd.to_owned(),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        fork_from_native_id: None,
        effort: None,
        service_tier: None,
        location: Location::Native,
    }).unwrap();
    let mut session = super::super::tests::session(&id.0, "作業完了", TurnStatus::Completed);
    session.agent = agent;
    session.cwd = Some(cwd.to_owned());
    session
}

#[test]
fn schedule_sync_queue_resumes_saved_conversation_and_sends_slash_prompt() {
    use hisyocode_core::event_replay::{ThreadMeta, save_meta};
    use hisyocode_core::queue::ScheduledPrompt;

    let home = tempfile::tempdir().unwrap();
    let native_id = "scheduled-saved-native";
    let mut session = super::super::tests::session("scheduled-saved", "保存済み", TurnStatus::Completed);
    session.agent = AgentKind::Other("fake".into());
    session.cwd = Some(home.path().to_owned());
    save_meta(home.path(), &ThreadMeta {
        thread_id: session.id.0.clone(),
        agent: "fake".into(),
        cwd: Some(home.path().to_string_lossy().into_owned()),
        native_session_id: Some(native_id.into()),
        side_session: false, account_profile: None, location: None, title: None,
        model: None, parent: None,
    }).unwrap();
    let thread = ThreadId(session.id.0.clone());
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.list.select(0);
    root.term_base = Some(home.path().to_owned());
    root.live = LivePanel::fake(FakeScript::new(native_id));
    let supervisor = root.live.supervisor_handle().unwrap();
    assert!(supervisor.status(&thread).is_none());
    assert!(root.local_send_target("/compact", false).is_err());
    let (sent, received) = mpsc::channel();
    let _subscription = supervisor.subscribe(Arc::new(move |event| {
        if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
            let _ = sent.send((event.thread_id.clone(), text.clone()));
        }
    }));
    root.queue.enqueue_scheduled(key.clone(), "/compact", 1, ScheduledPrompt {
        provider: Some(ProviderId("fake".into())), model: None, permission: PermissionMode::Supervised,
    }).unwrap();

    root.flush_queue();

    assert!(root.queue.list(&key).is_empty());
    assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), (thread.clone(), "/compact".into()));
    let (_, params, _) = supervisor.start_meta(&thread).unwrap();
    assert_eq!(params.resume_native_id.as_deref(), Some(native_id));
}

#[test]
fn schedule_revocation_after_preceding_action_leaves_later_occurrence_untouched() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
    project_actions::set_permission(home.path(), &project, true).unwrap();
    let action = project_actions::add(&cwd, "確認", "echo", vec!["ok".into()]).unwrap();
    let first = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
    let second = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
    let mut root = RootView::new();
    root.term_base = Some(home.path().to_owned());
    let now = first.next_ms;
    let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), now).unwrap();
    root.observe_schedule(&loaded, now);
    let first_run = root.schedule_attempt(loaded, now, false, None).run_with_clock(|| now).unwrap();
    assert_eq!(first_run.last.unwrap().job_id, first.id);
    let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), now).unwrap();
    let batch = root.schedule_attempt(loaded, now, false, None);
    assert_eq!(batch.run.as_ref().unwrap().job.id, second.id);
    let denied = batch.run_with_clock(|| {
        project_actions::set_permission(home.path(), &project, false).unwrap();
        now
    }).unwrap();
    assert!(!denied.changed);
    assert_eq!(schedule::history(home.path(), &cwd).unwrap().runs.len(), 1);
    assert_eq!(schedule::load(home.path(), &cwd).jobs[1].next_ms, second.next_ms);
}

#[test]
fn schedule_observed_behind_an_action_runs_after_grace() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
    project_actions::set_permission(home.path(), &project, true).unwrap();
    let action = project_actions::add(&cwd, "確認", "echo", vec!["ok".into()]).unwrap();
    let first = schedule::add(home.path(), &cwd, &action.id, 1, 0).unwrap();
    let second = schedule::put(home.path(), &cwd, None, JobDraft {
        name: None,
        spec: ScheduleSpec::Once { at_ms: first.next_ms },
        task: TaskKind::Action { action_id: action.id },
        catch_up: false,
    }, 0).unwrap();
    let mut root = RootView::new();
    root.term_base = Some(home.path().to_owned());
    let loaded = ScheduleProject::load_automatic(project.clone(), home.path(), first.next_ms).unwrap();
    root.observe_schedule(&loaded, first.next_ms);
    let first_run = root.schedule_attempt(loaded, first.next_ms, false, None)
        .run_with_clock(|| first.next_ms).unwrap();
    assert_eq!(first_run.last.unwrap().job_id, first.id);

    let late = second.next_ms + schedule::GRACE_MS + 1;
    let loaded = ScheduleProject::load_automatic(project, home.path(), late).unwrap();
    root.observe_schedule(&loaded, late);
    let result = root.schedule_attempt(loaded, late, false, None).run_with_clock(|| late).unwrap();
    let record = result.last.unwrap();
    assert_eq!(record.job_id, second.id);
    assert_eq!(record.outcome, RunOutcome::Ran);
}

#[test]
fn schedule_queue_write_failure_records_failure_without_leaving_an_item() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
    let mut target = super::super::tests::session("busy", "作業中", TurnStatus::Running);
    target.cwd = Some(cwd.clone());
    let key = ThreadKey::of(&target);
    let mut root = RootView::with_sessions(vec![target]);
    root.term_base = Some(home.path().to_owned());
    root.start_state_writer(home.path().to_owned());
    // The writer can load the empty queue, but its destination cannot be created.
    std::fs::create_dir_all(home.path().join(".hisyocode/queue.json")).unwrap();
    let job = schedule::put(home.path(), &cwd, None, JobDraft {
        name: None,
        spec: ScheduleSpec::Once { at_ms: 1 },
        task: TaskKind::Ai {
            prompt: "続き".into(), provider: ProviderId("codex".into()),
            model: None, permission: PermissionMode::Supervised,
            target_thread: Some(key.clone()), worktree: false,
        },
        catch_up: false,
    }, 0).unwrap();
    root.run_schedule_now(project, &job.id, 2).unwrap();
    let runs = schedule::history(home.path(), &cwd).unwrap().runs;
    assert_eq!(runs[0].outcome, RunOutcome::Failed);
    assert_eq!(runs[0].reason.as_deref(), Some("キューを保存できません"));
    assert!(root.schedule_ui.error.is_some());
    assert!(root.queue.list(&key).is_empty());
}

#[test]
fn folder_permission_language_covers_scheduled_and_event_triggered_execution() {
    use hisyocode_core::ui_prefs::UiLanguage;
    let mut root = RootView::new();
    let home = tempfile::tempdir().unwrap();
    let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
    for (language, title, allow, deny) in [
        (UiLanguage::Ja, "このフォルダでアクションと AI の定期実行や、PR・Webhook・Slack などをきっかけにした自動実行を許可しますか？", "許可する", "動かさない"),
        (UiLanguage::En, "Allow automatic execution in this folder, including scheduled actions and AI tasks and automations triggered by PRs, webhooks, or Slack?", "Allow", "Don’t allow"),
    ] {
        root.fill.prefs.language = language;
        root.ask_action_permission(project.clone(), None);
        assert_eq!(root.pending_confirm.as_ref().unwrap().title, title);
        assert_eq!(i18n::ui_label(language, "許可する"), allow);
        assert_eq!(i18n::ui_label(language, "動かさない"), deny);
    }
}

#[gpui::test]
fn schedule_dialog_runs_new_and_existing_conversations_and_opens_history(
    cx: &mut gpui::TestAppContext,
) {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let prompt = "決めた日時の依頼";
    let mut root = RootView::new();
    root.term_base = Some(home.path().to_owned());
    root.live = LivePanel::fake(FakeScript::new("scheduled-conversation"));
    let supervisor = root.live.supervisor_handle().unwrap();
    let existing = root
        .live
        .client()
        .start(
            &ProviderId("fake".into()),
            StartParams {
                project: None,
                side_session: false,
                account_profile: None,
                cwd: cwd.clone(),
                additional_folders: Vec::new(),
                model: None,
                permission_mode: PermissionMode::Supervised,
                initial_prompt: None,
                resume_native_id: None,
                fork_from_native_id: None,
                effort: None,
                service_tier: None,
                location: Location::Native,
            },
        )
        .unwrap();
    let mut session =
        super::super::tests::session(&existing.0, "続ける会話", TurnStatus::Completed);
    session.agent = AgentKind::Other("fake".into());
    session.cwd = Some(cwd.clone());
    let existing_key = ThreadKey::of(&session);
    root.list = SessionList::new(vec![session]);
    root.list.select(0);
    root.composer.set_draft("編集中の下書き");
    let (sent, received) = mpsc::channel();
    let _subscription = supervisor.subscribe(Arc::new(move |event| {
        if let AgentEvent::Item {
            kind: ItemKind::UserMessage,
            text,
            ..
        } = &event.event
        {
            let _ = sent.send((event.thread_id.clone(), text.clone()));
        }
    }));
    let (view, cx) = cx.add_window_view(|_, _| root);
    cx.simulate_resize(gpui::size(px(1200.), px(1000.)));
    view.update(cx, |root, cx| {
        root.dispatch("schedule.open").unwrap();
        cx.notify();
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &str| {
        cx.run_until_parked();
        let bounds = cx
            .debug_bounds(Box::leak(selector.to_owned().into_boxed_str()))
            .unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    };
    click(cx, "schedule-add");
    cx.simulate_keystrokes("tab");
    view.update(cx, |root, _| {
        assert!(root.schedule_ui.field.is_none());
        assert_eq!(root.schedule_ui.focused_button, Some("schedule-task-ai".into()));
    });
    cx.simulate_keystrokes("tab enter");
    view.update(cx, |root, _| assert!(!root.schedule_editor_mut().unwrap().ai));
    cx.simulate_keystrokes("shift-tab enter shift-tab");
    view.update(cx, |root, _| assert!(root.schedule_editor_mut().unwrap().ai));
    view.update(cx, |root, cx| {
        assert_eq!(root.schedule_ui.field, Some(ScheduleField::Name));
        root.set_schedule_text(ScheduleField::Name, "定期確認".into());
        root.set_schedule_text(ScheduleField::Prompt, prompt.into());
        root.set_schedule_text(ScheduleField::Model, "fake-model".into());
        cx.notify();
    });
    cx.simulate_keystrokes("shift-tab shift-tab");
    view.update(cx, |root, _| {
        assert_eq!(root.schedule_ui.focused_button, Some("schedule-cancel".into()));
    });
    cx.simulate_keystrokes("shift-tab enter");
    view.update(cx, |root, _| {
        assert_eq!(
            root.pending_confirm.as_ref().unwrap().command,
            "action.trust"
        );
    });
    click(cx, "confirm-yes");
    let job = schedule::load(home.path(), &cwd).jobs.remove(0);
    assert!(job.next_ms > hisyocode_core::sys::now_ms());
    assert_eq!(
        schedule::registered_projects(home.path()).unwrap(),
        vec![schedule::RegisteredProject {
            cwd: cwd.clone(),
            location: Location::Native
        }]
    );
    click(cx, &format!("schedule-pause-{}", job.id));
    assert!(schedule::load(home.path(), &cwd).jobs[0].paused);
    click(cx, &format!("schedule-run-{}", job.id));
    let (created, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!(text, prompt);
    assert_ne!(created, existing);
    let (_, params, _) = supervisor.start_meta(&created).unwrap();
    assert_eq!(params.model.as_deref(), Some("fake-model"));
    assert_eq!(params.permission_mode, PermissionMode::Supervised);
    assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, job.next_ms);
    let record = schedule::history(home.path(), &cwd).unwrap().runs.remove(0);
    assert_eq!(
        (record.outcome, record.thread_id.as_deref()),
        (RunOutcome::Ran, Some(created.0.as_str()))
    );
    view.update(cx, |root, _| {
        assert_eq!(root.composer.draft, "編集中の下書き")
    });
    click(cx, &format!("schedule-history-thread-{}", record.id));
    view.update(cx, |root, cx| {
        assert!(
            root.schedule_ui.dialog.is_none(),
            "{:?}",
            root.schedule_ui.error
        );
        assert_eq!(root.list.selected_session().unwrap().id.0, created.0);
        root.open_schedule_dialog().unwrap();
        cx.notify();
    });

    click(cx, &format!("schedule-pause-{}", job.id));
    assert!(!schedule::load(home.path(), &cwd).jobs[0].paused);
    view.update(cx, |root, cx| {
        root.edit_schedule(Some(&job.id));
        root.choose_schedule_thread(existing_key.clone()).unwrap();
        root.set_schedule_text(ScheduleField::Model, String::new());
        root.save_schedule(2000).unwrap();
        cx.notify();
    });
    click(cx, &format!("schedule-run-{}", job.id));
    assert_eq!(
        received.recv_timeout(Duration::from_secs(4)).unwrap(),
        (existing.clone(), prompt.into())
    );
    let record = schedule::history(home.path(), &cwd).unwrap().runs.pop().unwrap();
    assert_eq!(
        (record.outcome, record.thread_id.as_deref()),
        (RunOutcome::Ran, Some(existing.0.as_str()))
    );
    assert_eq!(schedule::load(home.path(), &cwd).jobs[0].next_ms, job.next_ms);
    click(cx, &format!("schedule-history-thread-{}", record.id));
    view.update(cx, |root, _| {
        assert_eq!(root.selected_key(), Some(existing_key));
        assert!(root.schedule_ui.dialog.is_none());
    });

    view.update(cx, |root, _| {
        root.sidebar.now_ms = job.next_ms + schedule::GRACE_MS;
        root.poll_schedule();
    });
    let history = schedule::history(home.path(), &cwd).unwrap();
    let skipped = history.runs.last().unwrap();
    assert_eq!(skipped.outcome, RunOutcome::Skipped);
    assert!(skipped.reason.is_some());
    assert!(skipped.thread_id.is_none());
    assert_eq!(history.runs.len(), 3);
    assert!(received.try_recv().is_err());
    assert_eq!(
        schedule::load(home.path(), &cwd).jobs[0].next_ms,
        job.next_ms + schedule::GRACE_MS + 1_800_000
    );
}
