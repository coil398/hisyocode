use super::*;

#[test]
fn prepare_project_delivers_memory_instructions_when_resuming() {
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(home.path(), "課題".into(), String::new(), "指示".into(), vec![]).unwrap();
    let note = memory::save(home.path(), &project.id, None, "再開時の記憶".into(), "本文".into(), None).unwrap();
    let mut params = params();

    assert_eq!(prepare_project(home.path(), &mut params, &Member { project: Some(project.id), ..Member::default() }, true, false), None);
    let instructions = params.project.unwrap().instructions.unwrap();
    assert!(instructions.contains("# 記憶\n"));
    assert!(instructions.contains(&format!("- 再開時の記憶 (id: {note})")));
}

#[test]
fn coordinator_role_is_delivered_only_to_coordinators() {
    use crate::agent_projects::tasks;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
    let note = memory::save(home, &project.id, None, "決めたこと".into(), "本文".into(), None).unwrap();
    let (fake, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.to_owned());
    let launch = |coordinator| StartParams {
        project: Some(super::super::super::ProjectLaunch {
            id: project.id.to_string(),
            coordinator,
            instructions: None,
        }),
        initial_prompt: Some("依頼".into()),
        ..params()
    };
    let key = |thread: &ThreadId| ThreadKey::for_runtime(provider().as_str(), thread.as_str());
    let coordinator = sup.start(&provider(), launch(true)).unwrap();
    let calls = fake.calls();
    let Some(FakeOp::StartPrompt(text)) = calls.last() else { panic!("missing start prompt") };
    let note_at = text.find(&format!("- 決めたこと (id: {note})")).unwrap();
    assert!(note_at < text.find("# 調整役\n").unwrap());
    assert!(!text.contains("利用者が画面で始めるまで"));
    assert!(agent_projects::members(home).unwrap()[&key(&coordinator)].coordinator);
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&coordinator)));

    let ordinary = sup.start(&provider(), launch(false)).unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::StartPrompt(text)) if text.contains("# 記憶") && !text.contains("# 調整役")));
    assert!(!agent_projects::members(home).unwrap()[&key(&ordinary)].coordinator);

    agent_projects::update(home, &project.id, |project| {
        project.instructions = "新しい指示".into();
        project.confirm_tasks = true;
    }).unwrap();
    sup.send(&coordinator, "更新後の依頼").unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("新しい指示") && text.contains("# 調整役") && text.contains("利用者が画面で始めるまで")));
    sup.send(&ordinary, "更新後の依頼").unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("新しい指示") && !text.contains("# 調整役")));

    sup.clear(&coordinator).unwrap();
    sup.send(&coordinator, "クリア後の依頼").unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("# 調整役")));

    let branch = sup.fork_owned(home, &provider(), StartParams {
        initial_prompt: None,
        fork_from_native_id: Some("native-project".into()),
        ..launch(true)
    }, coordinator.clone(), "分岐".into(), None).unwrap();
    let child = sup.start_delegated(&provider(), launch(true), coordinator.clone()).unwrap();
    for thread in [branch, child] {
        let members = agent_projects::members(home).unwrap();
        assert!(!members[&key(&thread)].coordinator);
        assert_eq!(members[&key(&thread)].project.as_ref(), Some(&project.id));
        sup.send(&thread, "分岐・子の依頼").unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if !text.contains("# 調整役")));
    }
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&coordinator)));

    let replacement = sup.start(&provider(), launch(true)).unwrap();
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&replacement)));
    assert!(sup.start(&provider(), StartParams {
        permission_mode: PermissionMode::AutoReview, ..launch(true)
    }).is_err());
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&replacement)));
}

#[test]
fn replacing_the_coordinator_delivers_both_roles_with_the_next_prompt() {
    use crate::agent_projects::tasks;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
    let (fake, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.to_owned());
    let start = |coordinator| sup.start(&provider(), StartParams {
        project: Some(super::super::super::ProjectLaunch { id: project.id.to_string(), coordinator, instructions: None }),
        initial_prompt: Some("依頼".into()),
        ..params()
    }).unwrap();
    let previous = start(true);
    let next = start(false);
    let bystander = start(false);
    let key = |thread: &ThreadId| ThreadKey::for_runtime(provider().as_str(), thread.as_str());

    tasks::set_coordinator(home, &project.id, key(&next)).unwrap();

    let members = agent_projects::members(home).unwrap();
    assert_eq!([&previous, &next, &bystander].map(|thread| members[&key(thread)].coordinator), [false, true, false]);
    assert!(members.values().all(|member| member.project.as_ref() == Some(&project.id)));
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&next)));
    let send = |thread| {
        sup.send(thread, "次の依頼").unwrap();
        let Some(FakeOp::Send(text)) = fake.calls().pop() else { panic!("missing send") };
        text
    };
    let text = send(&next);
    assert!(text.contains("以下が最新です") && text.contains("# 調整役"));
    assert_eq!(send(&next), "次の依頼");
    let text = send(&previous);
    assert!(text.contains("以下が最新です") && !text.contains("# 調整役"));
    assert_eq!(send(&bystander), "次の依頼");
}

#[test]
fn a_native_coordinator_keeps_its_role_after_the_first_resume() {
    use crate::agent_projects::tasks;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
    let native = ThreadKey::for_runtime(provider().as_str(), "native-project");
    agent_projects::set_project(home, &native, Some(project.id.clone())).unwrap();
    tasks::set_coordinator(home, &project.id, native).unwrap();
    let (_, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.to_owned());

    sup.resume_owned(&provider(), StartParams {
        resume_native_id: Some("native-project".into()), ..params()
    }, ThreadId("h-resumed".into()), 0).unwrap();

    let resumed = ThreadKey::for_runtime(provider().as_str(), "h-resumed");
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(resumed.clone()));
    assert!(agent_projects::members(home).unwrap()[&resumed].coordinator);
}

struct NativeInstructionsAdapter(FakeAdapter);

impl Adapter for NativeInstructionsAdapter {
    fn id(&self) -> ProviderId { self.0.id() }
    fn capabilities(&self) -> Capabilities { self.0.capabilities() }
    fn probe(&self) -> Availability { self.0.probe() }
    fn native_instructions(&self) -> bool { true }
    fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
        if params.initial_prompt.as_deref() == Some("開始エラー") {
            return Err(AgentError::Rejected { message: "開始エラー".into() });
        }
        self.0.start(params, events)
    }
}

#[test]
fn coordinator_role_is_passed_to_native_start_clear_and_resume() {
    use crate::agent_projects::tasks;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
    let boot = || {
        let sup = Supervisor::new(vec![Arc::new(NativeInstructionsAdapter(FakeAdapter::new(FakeScript::new("native-project"))))]);
        sup.subscribe_to_history(home.to_owned());
        sup
    };
    let launch = |coordinator| StartParams {
        project: Some(super::super::super::ProjectLaunch {
            id: project.id.to_string(),
            coordinator,
            instructions: None,
        }),
        ..params()
    };
    let check = |sup: &Supervisor, thread: &ThreadId, coordinator| {
        let (_, params, _) = sup.start_meta(thread).unwrap();
        let text = params.project.unwrap().instructions.unwrap();
        assert!(text.contains("# 記憶"));
        assert_eq!(text.contains("# 調整役"), coordinator);
    };
    let sup = boot();
    let coordinator = sup.start(&provider(), launch(true)).unwrap();
    let ordinary = sup.start(&provider(), launch(false)).unwrap();
    assert!(sup.start(&provider(), StartParams {
        initial_prompt: Some("開始エラー".into()), ..launch(true)
    }).is_err());
    let key = ThreadKey::for_runtime(provider().as_str(), coordinator.as_str());
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key.clone()));
    check(&sup, &coordinator, true);
    check(&sup, &ordinary, false);
    sup.clear(&coordinator).unwrap();
    check(&sup, &coordinator, true);
    sup.shutdown();

    let sup = boot();
    for (thread, coordinator) in [(coordinator, true), (ordinary, false)] {
        sup.resume_owned(&provider(), StartParams {
            resume_native_id: Some("native-project".into()),
            ..params()
        }, thread.clone(), 0).unwrap();
        check(&sup, &thread, coordinator);
    }
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key));
}

pub(super) struct McpCallerAdapter {
    pub(super) inner: FakeAdapter,
    pub(super) tokens: Arc<Mutex<Vec<String>>>,
}

impl Adapter for McpCallerAdapter {
    fn id(&self) -> ProviderId { self.inner.id() }
    fn capabilities(&self) -> Capabilities { self.inner.capabilities() }
    fn probe(&self) -> Availability { self.inner.probe() }
    fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
        self.tokens.lock().unwrap().push(
            crate::mcp_selection::agent_endpoint(&params).unwrap().token,
        );
        self.inner.start(params, events)
    }
}

#[test]
fn clear_restarts_with_the_same_mcp_caller() {
    crate::mcp_selection::set_hisyocode_endpoint(Some(crate::mcp_selection::Endpoint {
        url: "http://127.0.0.1:17475/mcp".into(),
        supervised_token: "hym_fixture".into(),
        full_token: "hym_full_fixture".into(),
    }));
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(McpCallerAdapter {
        inner: FakeAdapter::new(FakeScript::new("native-1")),
        tokens: Arc::clone(&tokens),
    });
    let sup = Supervisor::new(vec![adapter]);
    let id = sup.start(&provider(), params()).unwrap();
    let caller = sup.mcp_caller(&id).unwrap();

    sup.clear(&id).unwrap();

    assert_eq!(
        *tokens.lock().unwrap(),
        [format!("hym_fixture.{caller}"), format!("hym_fixture.{caller}")],
    );
    sup.shutdown();
    crate::mcp_selection::set_hisyocode_endpoint(None);
}

#[test]
fn project_updates_are_delivered_once_and_user_history_keeps_the_original_text() {
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(home.path(), "課題".into(), "".into(), "最初の指示".into(), vec![]).unwrap();
    let (fake, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.path().to_owned());
    let rx = tap(&sup);
    let id = sup.start(&provider(), StartParams {
        project: Some(super::super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
        ..params()
    }).unwrap();
    let key = ThreadKey::for_runtime(provider().as_str(), &id.0);

    let send = |text: &str, expected: Option<&str>, multipart| {
        let parts = [super::super::super::PromptPart::Text(text.into())];
        if multipart {
            sup.send_prompt_with_options(&id, &parts, &super::super::super::TurnOptions::default()).unwrap();
        } else {
            sup.send(&id, text).unwrap();
        }
        let actual = match fake.calls().pop().unwrap() {
            FakeOp::Send(actual) => actual,
            FakeOp::SendPrompt(parts) => match &parts[0] {
                super::super::super::PromptPart::Text(text) => text.clone(),
                part => panic!("expected text, got {part:?}"),
            },
            op => panic!("expected a send, got {op:?}"),
        };
        if let Some(expected) = expected {
            assert!(actual.starts_with("<hisyocode_project>\n"));
            assert!(actual.contains(expected), "{actual}");
            assert_eq!(agent_projects::strip_prompt(&actual), text);
        } else {
            assert_eq!(actual, text);
        }
        let items = wait_until(&rx, |event| matches!(event.event, AgentEvent::Item { kind: super::super::super::ItemKind::UserMessage, .. }));
        assert!(matches!(&items.last().unwrap().event, AgentEvent::Item { text: saved, .. } if saved == text));
    };
    send("最初の依頼", Some("最初の指示"), false);
    send("次の依頼", None, true);
    agent_projects::update(home.path(), &project.id, |project| project.instructions = "更新した指示".into()).unwrap();
    send("/context", None, false);
    send("更新後の依頼", Some("更新した指示"), true);
    send("もう一度", None, false);
    let other = agent_projects::create(home.path(), "別の課題".into(), "".into(), "別の指示".into(), vec![]).unwrap();
    agent_projects::set_project(home.path(), &key, Some(other.id.clone())).unwrap();
    send("移動後の依頼", Some("別の指示"), false);
    agent_projects::set_project(home.path(), &key, None).unwrap();
    send("離れた後の依頼", Some("このプロジェクトから外れました"), false);
    send("最後の依頼", None, false);
    agent_projects::set_project(home.path(), &key, Some(other.id.clone())).unwrap();
    send("再参加後の依頼", Some("別の指示"), false);
    agent_projects::remove(home.path(), &other.id).unwrap();
    send("削除後の依頼", Some("このプロジェクトから外れました"), false);
    send("削除後の次の依頼", None, false);
    assert_eq!(sup.list()[0].prompt_title.as_deref(), Some("最初の依頼"));
    let events = crate::events::load(home.path(), &id.0).unwrap();
    assert!(events.iter().any(|event| matches!(&event.event,
        AgentEvent::Item { kind: super::super::super::ItemKind::UserMessage, text, .. } if text == "最初の依頼")));
    assert!(!events.iter().any(|event| matches!(&event.event,
        AgentEvent::Item { kind: super::super::super::ItemKind::UserMessage, text, .. } if text.contains("<hisyocode_project>"))));
}

#[test]
fn project_memory_delivers_headings_at_start_and_only_new_peer_notes_on_send() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "課題".into(), String::new(), "共通の指示".into(), vec![]).unwrap();
    let initial = memory::save(home, &project.id, None, "既存の判断".into(), "目次に載せない本文".into(), None).unwrap();
    let (fake, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.to_owned());
    let launch = StartParams {
        project: Some(super::super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
        ..params()
    };
    let author = sup.start(&provider(), launch.clone()).unwrap();
    let reader = sup.start(&provider(), StartParams {
        initial_prompt: Some("開始".into()),
        ..launch
    }).unwrap();
    let key = |id: &ThreadId| ThreadKey::for_runtime(provider().as_str(), &id.0);
    let start = fake.calls().into_iter().find_map(|op| match op {
        FakeOp::StartPrompt(prompt) => Some(prompt),
        _ => None,
    }).unwrap();
    assert!(start.contains("# 記憶\n"));
    assert!(start.contains(&format!("- 既存の判断 (id: {initial})")));
    assert!(start.contains("hisyocode_project_memory_read"));
    assert!(!start.contains("目次に載せない本文"));
    memory::save(home, &project.id, None, "自分の判断".into(), String::new(), Some(key(&reader))).unwrap();
    sup.send(&reader, "自分だけの更新").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("自分だけの更新".into())));

    let peer = memory::save(home, &project.id, None, "他のスレッドの判断".into(), "更新に載せない本文".into(), Some(key(&author))).unwrap();
    sup.send(&reader, "/context").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("/context".into())));
    sup.send(&reader, "更新後").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send(agent_projects::wrap_prompt(
        &format!("プロジェクトの指示は変わっていません。プロジェクトの記憶が増えました。\n\n# 記憶の更新\n- 他のスレッドの判断 (id: {peer})"), "更新後"
    ))));
    sup.send(&reader, "次の依頼").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("次の依頼".into())));

    memory::delete(home, &project.id, &peer).unwrap();
    sup.send(&reader, "削除後").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("削除後".into())));
}

#[test]
fn project_membership_and_delivery_survive_restoration_and_reset_on_clear() {
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(home.path(), "課題".into(), "".into(), "元の指示".into(), vec![]).unwrap();
    let (first, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.path().to_owned());
    let id = sup.start(&provider(), StartParams {
        project: Some(super::super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
        initial_prompt: Some("起動時の依頼".into()),
        ..params()
    }).unwrap();
    assert!(first.calls().into_iter().any(|op| matches!(op, FakeOp::StartPrompt(text) if text.contains("元の指示"))));
    sup.shutdown();

    let (fake, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.path().to_owned());
    sup.resume_owned(&provider(), StartParams {
        resume_native_id: Some("native-project".into()), ..params()
    }, id.clone(), 0).unwrap();
    let key = ThreadKey::for_runtime(provider().as_str(), &id.0);
    assert_eq!(agent_projects::project_of(home.path(), &key).unwrap(), Some(project.id.clone()));
    sup.send(&id, "再開後の依頼").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("再開後の依頼".into())));

    agent_projects::update(home.path(), &project.id, |project| project.instructions = "現在の指示".into()).unwrap();
    sup.clear(&id).unwrap();
    sup.send(&id, "やり直した依頼").unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("現在の指示")));
    assert_eq!(agent_projects::project_of(home.path(), &key).unwrap(), Some(project.id.clone()));
}

#[test]
fn project_membership_follows_a_native_conversation_to_its_owned_resume_key() {
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(home.path(), "Release".into(), String::new(), "Review".into(), vec![]).unwrap();
    let (fake, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.path().to_owned());
    let native = ThreadKey::for_runtime(provider().as_str(), "native-project");
    let id = ThreadId("h-imported-project".into());
    let owned = ThreadKey::for_runtime(provider().as_str(), &id.0);
    agent_projects::set_project(home.path(), &native, Some(project.id.clone())).unwrap();
    sup.resume_owned(&provider(), StartParams {
        resume_native_id: Some("native-project".into()), ..params()
    }, id.clone(), 0).unwrap();
    assert_eq!(agent_projects::project_of(home.path(), &owned).unwrap(), Some(project.id));
    sup.send(&id, "Continue").unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("# 指示\nReview")));
    sup.send(&id, "Again").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("Again".into())));
}

#[test]
fn project_fork_inherits_the_parents_delivery_revision() {
    let home = tempfile::tempdir().unwrap();
    let (fake, sup) = boot(FakeScript::new("native-project"));
    sup.subscribe_to_history(home.path().to_owned());
    let project = agent_projects::create(home.path(), "課題".into(), "".into(), "以前の指示".into(), vec![]).unwrap();
    let parent = sup.start(&provider(), StartParams {
        project: Some(super::super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
        initial_prompt: Some("起動時の依頼".into()),
        ..params()
    }).unwrap();
    let current = agent_projects::update(home.path(), &project.id, |project| project.instructions = "更新した指示".into()).unwrap();
    let fork = sup.fork_owned(home.path(), &provider(), StartParams {
        fork_from_native_id: Some("native-project".into()),
        ..params()
    }, parent, "分岐".into(), None).unwrap();

    let key = ThreadKey::for_runtime(provider().as_str(), &fork.0);
    let member = &agent_projects::members(home.path()).unwrap()[&key];
    assert_eq!(member.project.as_ref(), Some(&project.id));
    assert_eq!(member.delivered, Some(Delivered::from(&project)));
    sup.send(&fork, "分岐後の依頼").unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("更新した指示")));
    assert_eq!(agent_projects::members(home.path()).unwrap()[&key].delivered, Some(Delivered::from(&current)));
}

#[test]
fn account_switch_stops_the_idle_process_and_keeps_the_new_account() {
    let home = tempfile::tempdir().unwrap();
    let (_, sup) = boot(FakeScript::new("native-account"));
    let id = sup.start(&provider(), params()).unwrap();
    let switch = || sup.switch_account(home.path(), &id, Conversation {
        provider: "fake", location: &Location::Native, cwd: Path::new("."), native_id: "native-account",
    }, Some("work"), Some("work".into()), true);
    assert_eq!(switch().unwrap_err().to_string(), "会話の履歴を読めません");
    assert!(sup.status(&id).unwrap().is_exited());
    assert!(sup.start_meta(&id).unwrap().1.account_profile.is_none());
    let meta = event_replay::live_meta(&sup, &sup.list()[0]).unwrap();
    event_replay::save_meta(home.path(), &meta).unwrap();
    switch().unwrap();
    assert_eq!(event_replay::load_meta(home.path(), &id.0).unwrap().account_profile.as_deref(), Some("work"));
    assert_eq!(sup.start_meta(&id).unwrap().1.account_profile.as_deref(), Some("work"));
    assert_eq!(sup.list()[0].account_profile.as_deref(), Some("work"));
    sup.shutdown();
}

#[test]
fn an_event_saved_after_an_account_switch_keeps_the_new_account() {
    let home = tempfile::tempdir().unwrap();
    for target in [None, Some("work".to_owned())] {
        let event = |seq, event| ThreadEvent { thread_id: ThreadId("h-switched".into()), seq, at_ms: seq, event };
        let hint = |account: Option<&str>| event_replay::MetaHint {
            agent: "claude".into(), cwd: Some("/work".into()), account_profile: account.map(str::to_owned), ..Default::default()
        };
        let account = || event_replay::load_meta(home.path(), "h-switched").unwrap().account_profile;
        let started = |seq| event(seq, AgentEvent::Started { native_session_id: "native".into(), model: "opus".into() });
        event_replay::persist(home.path(), &started(1), Some(&hint(Some("old")))).unwrap();
        assert_eq!(account().as_deref(), Some("old"));

        let mut meta = event_replay::load_meta(home.path(), "h-switched").unwrap();
        meta.account_profile.clone_from(&target);
        event_replay::save_meta(home.path(), &meta).unwrap();
        event_replay::persist(home.path(), &event(2, AgentEvent::Exited { code: None }), Some(&hint(Some("old")))).unwrap();
        assert_eq!(account(), target);

        event_replay::persist(home.path(), &started(3), Some(&hint(target.as_deref()))).unwrap();
        assert_eq!(account(), target);
    }
}

#[test]
fn a_running_coordinator_receives_a_newer_guide_once() {
    let home = tempfile::tempdir().unwrap();
    let (fake, sup) = boot(FakeScript::new("native-guide"));
    sup.subscribe_to_history(home.path().to_owned());
    let project = agent_projects::create(home.path(), "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
    let id = sup.start(&provider(), StartParams {
        project: Some(super::super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: true }),
        initial_prompt: Some("起動時の依頼".into()),
        ..params()
    }).unwrap();
    let key = ThreadKey::for_runtime(provider().as_str(), &id.0);
    sup.send(&id, "続き").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("続き".into())));

    // What an earlier version recorded.
    agent_projects::update_member(home.path(), &key, |member| member.delivered.as_mut().unwrap().guide = 0).unwrap();
    sup.send(&id, "更新後").unwrap();
    assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("# 調整役") && text.ends_with("更新後")));
    sup.send(&id, "その次").unwrap();
    assert_eq!(fake.calls().last(), Some(&FakeOp::Send("その次".into())));
    sup.shutdown();
}

#[test]
fn a_slow_history_save_does_not_hold_up_an_account_switch() {
    let home = tempfile::tempdir().unwrap();
    let (_, sup) = boot(FakeScript::new("native-account"));
    let id = sup.start(&provider(), params()).unwrap();
    let meta = event_replay::live_meta(&sup, &sup.list()[0]).unwrap();
    event_replay::save_meta(home.path(), &meta).unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    sup.subscribe(Arc::new(move |event| {
        if matches!(event.event, AgentEvent::Exited { .. }) { let _ = held.lock().unwrap().recv(); }
    }));
    let started = Instant::now();
    sup.switch_account(home.path(), &id, Conversation {
        provider: "fake", location: &Location::Native, cwd: Path::new("."), native_id: "native-account",
    }, Some("work"), Some("work".into()), true).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(event_replay::load_meta(home.path(), &id.0).unwrap().account_profile.as_deref(), Some("work"));
    // The next start still joins the save.
    assert!(find(&sup.lock().sessions, &id).unwrap().pump.is_some());
    release.send(()).unwrap();
    sup.shutdown();
}

#[test]
fn failed_fresh_switch_anchor_keeps_meta_and_one_fatal_event() {
    let home = tempfile::tempdir().unwrap();
    let sup = Supervisor::new(vec![]);
    let meta = ThreadMeta {
        side_session: false,
        account_profile: Some("work".into()),
        thread_id: "h-failed".into(),
        agent: "claude".into(),
        cwd: Some("/work".into()),
        location: Some(Location::Native),
        title: Some("元の会話".into()),
        native_session_id: None,
        model: Some("model".into()),
        parent: None,
    };
    let before = now_ms();
    sup.persist_failed_fresh_switch_anchor(home.path(), &meta, "起動失敗".into()).unwrap();
    let mut later = meta.clone();
    later.title = Some("上書きしない".into());
    sup.persist_failed_fresh_switch_anchor(home.path(), &later, "別の失敗".into()).unwrap();

    assert_eq!(event_replay::load_meta(home.path(), &meta.thread_id), Some(meta.clone()));
    let records = events::load(home.path(), &meta.thread_id).unwrap();
    assert!(matches!(records.as_slice(), [ThreadEvent {
        thread_id, seq: 1, at_ms, event: AgentEvent::Error { message, fatal: true },
    }] if thread_id.0 == meta.thread_id && (before..=now_ms()).contains(at_ms) && message == "起動失敗"));
}
