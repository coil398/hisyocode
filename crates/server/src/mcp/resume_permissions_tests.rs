use super::*;

#[test]
fn cold_send_checks_saved_auto_before_starting_a_manual_process() {
    let auto = &PermissionMode::Auto;
    assert!(check_send_permission(Scope::Supervised, auto, None).is_err());
    assert!(check_send_permission(Scope::Supervised, auto, Some(&PermissionMode::AutoReview)).is_err());
    assert!(check_send_permission(Scope::Supervised, auto, Some(auto)).is_ok());
    assert!(check_send_permission(Scope::Supervised, auto, Some(&PermissionMode::FullAccess)).is_ok());
    assert!(check_send_permission(Scope::Supervised, &PermissionMode::Supervised, None).is_ok());
    assert!(check_send_permission(Scope::Full, auto, None).is_ok());
}

#[test]
fn cold_mcp_send_preserves_auto_after_a_manual_connector_attempt() {
    assert_cold_mcp_send_preserves_permission("auto", PermissionMode::Auto);
}

#[test]
fn cold_mcp_send_preserves_claude_full_access_after_a_manual_connector_attempt() {
    assert_cold_mcp_send_preserves_permission("full_access", PermissionMode::FullAccess);
}

fn assert_cold_mcp_send_preserves_permission(launch_mode: &str, mode: PermissionMode) {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let make_supervisor = || {
        let mut script = FakeScript::new("native");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        supervisor
    };
    let first = make_supervisor();
    let started = call(&first, home.path(), Scope::Full, "thread_launch", json!({
        "folder":home.path(), "provider":"claude", "permission_mode":launch_mode, "prompt":"before"
    }), || true, None).unwrap();
    let id = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
    first.shutdown();
    let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(store.threads[&ThreadKey(format!("claude/{}", id.0))].permission_mode.as_ref(), Some(&mode));
    let mut meta = event_replay::load_meta(home.path(), &id.0).unwrap();
    meta.native_session_id = Some("resume-fixture".into());
    event_replay::save_meta(home.path(), &meta).unwrap();

    let after = make_supervisor();
    let args = json!({"thread_id":id,"prompt":"after"});
    let error = call(&after, home.path(), Scope::Supervised, "thread_send", args.clone(), || true, None).unwrap_err();
    assert!(error.contains("承認は手動"), "{error}");
    assert!(after.list().is_empty(), "the denied send must not start a manual process");
    call(&after, home.path(), Scope::Full, "thread_send", args, || true, None).unwrap();
    assert_eq!(after.start_meta(&id).unwrap().1.permission_mode, mode);
}

#[test]
fn auto_review_launch_requires_full_scope_and_persists_the_codex_selection() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some("codex".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let args = json!({"folder": home.path(), "provider": "codex", "permission_mode": "auto_review", "prompt": "hello"});
    assert!(launch(&supervisor, home.path(), Scope::Supervised, parse(args.clone()).unwrap(), None).is_err());
    let started = launch(&supervisor, home.path(), Scope::Full, parse(args).unwrap(), None).unwrap();
    let id = started["thread_id"].as_str().unwrap();
    let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(store.threads[&ThreadKey(format!("codex/{id}"))].permission_mode, Some(PermissionMode::AutoReview));
}

#[test]
fn explicit_launch_permission_is_filtered_by_provider_support() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let launch_for = |provider: &str, permission_mode: &str| {
        let mut script = FakeScript::new("native");
        script.provider_id = Some(provider.into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let started = launch(&supervisor, home.path(), Scope::Full, parse(json!({
            "folder":home.path(), "provider":provider, "permission_mode":permission_mode, "prompt":"hello"
        })).unwrap(), None).unwrap();
        let id = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
        let mode = supervisor.start_meta(&id).unwrap().1.permission_mode;
        supervisor.shutdown();
        mode
    };

    assert_eq!(launch_for("grok", "auto"), PermissionMode::Supervised);
    assert_eq!(launch_for("claude", "full_access"), PermissionMode::FullAccess);
}

#[test]
fn fresh_codex_full_access_is_saved_for_an_authorized_resume() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let make_supervisor = |native_id| {
        let mut script = FakeScript::new(native_id);
        script.provider_id = Some("codex".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        supervisor
    };
    let launch_full = |supervisor: &Supervisor| {
        let args = json!({
            "folder": home.path(), "provider": "codex",
            "permission_mode": "full_access", "prompt": "hello"
        });
        let started = call(supervisor, home.path(), Scope::Full, "thread_launch", args, || true, None).unwrap();
        ThreadId(started["thread_id"].as_str().unwrap().into())
    };
    let stop = |supervisor: &Supervisor, id: &ThreadId| {
        let (exited, wait_for_exit) = mpsc::channel();
        let target = id.clone();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if event.thread_id == target && matches!(event.event, AgentEvent::Exited { .. }) {
                let _ = exited.send(());
            }
        }));
        call(supervisor, home.path(), Scope::Supervised, "thread_stop", json!({"thread_id": id}), || true, None).unwrap();
        wait_for_exit.recv_timeout(Duration::from_secs(3)).unwrap();
        supervisor.unsubscribe(subscription);
    };

    let first = make_supervisor("target-native");
    let target = launch_full(&first);
    stop(&first, &target);
    first.shutdown();

    let supervisor = make_supervisor("caller-native");
    let saved_mode = || {
        let saved = event_replay::replay_with_supervisor(home.path(), &target.0, Some(&supervisor)).unwrap();
        visible_thread_permission(home.path(), &saved, Some(&target)).unwrap()
    };
    assert_eq!(saved_mode(), Some(PermissionMode::FullAccess));
    let sender = launch_full(&supervisor);
    let caller = supervisor.mcp_caller(&sender).unwrap();
    let send = |scope, caller| {
        // The message label is independent of the caller key.
        let args = json!({"thread_id": target, "prompt": "resume", "from": "PM"});
        call(&supervisor, home.path(), scope, "thread_send", args, || true, caller)
    };

    let error = send(Scope::Supervised, None).unwrap_err();
    assert!(error.contains("承認は手動"), "{error}");
    assert!(supervisor.start_meta(&target).is_none());
    send(Scope::Supervised, Some(&caller)).unwrap();
    let (_, params, _) = supervisor.start_meta(&target).unwrap();
    assert_eq!(params.resume_native_id.as_deref(), Some("target-native"));
    assert_eq!(params.permission_mode, PermissionMode::FullAccess);

    stop(&supervisor, &target);
    send(Scope::Full, None).unwrap();
    assert_eq!(supervisor.start_meta(&target).unwrap().1.permission_mode, PermissionMode::FullAccess);
    assert_eq!(saved_mode(), Some(PermissionMode::FullAccess));

    // Recreate a process left in manual mode with a still-saved full-access selection.
    stop(&supervisor, &target);
    let saved = event_replay::replay_with_supervisor(home.path(), &target.0, Some(&supervisor)).unwrap();
    let (params, seq) = event_replay::owned_start_params(
        home.path(), &target, &saved, PermissionMode::Supervised, &Default::default(), true,
    ).unwrap();
    supervisor.resume_owned(&ProviderId("codex".into()), params, target.clone(), seq).unwrap();
    let restricted_caller = supervisor.mcp_caller(&target).unwrap();
    let args = json!({"thread_id": sender, "prompt": "send from the resumed thread"});
    let error = call(&supervisor, home.path(), Scope::Supervised, "thread_send", args, || true, Some(&restricted_caller)).unwrap_err();
    assert!(error.contains("承認は手動"), "{error}");
}

#[test]
fn supervised_caller_inherits_permission_for_launch_and_send() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let provider = ProviderId("claude".into());
    let parent = supervisor.start(&provider, StartParams {
        project: None,
        side_session: false, account_profile: None, cwd: home.path().to_owned(), location: Location::Native,
        additional_folders: Vec::new(), model: None, effort: None,
        permission_mode: PermissionMode::Auto, initial_prompt: None, resume_native_id: None,
        service_tier: None, fork_from_native_id: None,
    }).unwrap();
    let project = hisyocode_core::agent_projects::create(
        home.path(), "課題".into(), "".into(), "共通の指示".into(), vec![],
    ).unwrap();
    let parent_key = ThreadKey::for_runtime(provider.as_str(), &parent.0);
    hisyocode_core::agent_projects::set_project(home.path(), &parent_key, Some(project.id.clone())).unwrap();
    let caller = supervisor.mcp_caller(&parent).unwrap();
    let launch_args = |permission_mode| {
        let mut args = json!({"folder":home.path(), "provider":"claude", "prompt":"hello"});
        if let Some(mode) = permission_mode { args["permission_mode"] = json!(mode); }
        args
    };
    let started = call(&supervisor, home.path(), Scope::Supervised, "thread_launch", launch_args(None), || true, Some(&caller)).unwrap();
    let child = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
    assert_eq!(supervisor.start_meta(&child).unwrap().1.permission_mode, PermissionMode::Auto);
    let child_key = ThreadKey::for_runtime(provider.as_str(), &child.0);
    assert_eq!(hisyocode_core::agent_projects::project_of(home.path(), &child_key).unwrap(), Some(project.id));
    let launched_by = |key: &ThreadKey| hisyocode_core::threads::MetaStore::load(home.path()).unwrap()
        .threads.get(key).and_then(|meta| meta.launched_by.clone());
    assert_eq!(launched_by(&child_key), Some(parent_key));
    let info = live_thread(&supervisor, &child).unwrap();
    assert!(info.parent.is_none() && !info.delegated);
    let standalone = call(&supervisor, home.path(), Scope::Supervised, "thread_launch", launch_args(None), || true, None).unwrap();
    let standalone = ThreadId(standalone["thread_id"].as_str().unwrap().to_owned());
    assert_eq!(supervisor.start_meta(&standalone).unwrap().1.permission_mode, PermissionMode::Supervised);
    let standalone_key = ThreadKey::for_runtime(provider.as_str(), &standalone.0);
    assert_eq!(hisyocode_core::agent_projects::project_of(home.path(), &standalone_key).unwrap(), None);
    assert_eq!(launched_by(&standalone_key), None);
    assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_launch", launch_args(Some("full_access")), || true, Some(&caller)).is_err());
    assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_send", json!({"thread_id":child,"prompt":"again"}), || true, Some(&caller)).is_ok());
}

#[test]
fn launch_without_mode_inherits_the_previous_thread_for_the_same_target_only() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("game");
    let other_folder = home.path().join("other");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::create_dir_all(&other_folder).unwrap();
    let make_supervisor = |provider: &str| {
        let mut script = FakeScript::new("native");
        script.provider_id = Some(provider.into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        supervisor
    };
    let launch_with = |supervisor: &Supervisor, scope, args: Value, caller: Option<&str>| {
        // 起動の順がイベントの時刻に表れるよう、同じミリ秒に重ねない。
        std::thread::sleep(Duration::from_millis(5));
        let started = call(supervisor, home.path(), scope, "thread_launch", args, || true, caller).unwrap();
        let id = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
        let mode = supervisor.start_meta(&id).unwrap().1.permission_mode;
        // 起動時のイベントが記録されてから次へ進む。「毎回確認」では最初の依頼のターンが終わるまで。
        let settled = |event: &AgentEvent| if mode == PermissionMode::Supervised {
            matches!(event, AgentEvent::TurnCompleted { .. })
        } else {
            matches!(event, AgentEvent::Started { .. })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !supervisor.events_since(&id, 0).unwrap().events.iter().any(|entry| settled(&entry.event)) {
            assert!(Instant::now() < deadline, "the launch events did not arrive");
            std::thread::sleep(Duration::from_millis(5));
        }
        (id, mode)
    };
    // 画面で承認方法を変えたときと同じく、スレッドの設定に保存する。
    let save_mode = |id: &ThreadId, mode: PermissionMode| {
        hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
            let meta = store.threads.entry(ThreadKey::for_runtime("claude", &id.0)).or_default();
            meta.permission_mode = Some(mode);
            meta.changed_at = hisyocode_core::storage::now_ms();
            ((), true)
        }).unwrap();
    };
    let claude = make_supervisor("claude");
    let args = |folder: &Path| json!({"folder":folder, "provider":"claude", "prompt":"hello"});

    // 前回がなければ既存の初期値。
    let (oldest, mode) = launch_with(&claude, Scope::Full, args(&folder), None);
    assert_eq!(mode, PermissionMode::Supervised);
    // 本人があとから全許可に変えたスレッドが前回値になる。
    save_mode(&oldest, PermissionMode::FullAccess);
    let (_, mode) = launch_with(&claude, Scope::Full, args(&folder), None);
    assert_eq!(mode, PermissionMode::FullAccess, "same target inherits the previous thread");

    // 明示した指定が前回値より優先される。
    let mut explicit = args(&folder);
    explicit["permission_mode"] = json!("supervised");
    assert_eq!(launch_with(&claude, Scope::Full, explicit, None).1, PermissionMode::Supervised);
    // 一番新しい1件だけを見る。古いスレッドの設定をあとから変えても、新しいスレッドが優先される。
    save_mode(&oldest, PermissionMode::Auto);
    assert_eq!(launch_with(&claude, Scope::Full, args(&folder), None).1, PermissionMode::Supervised,
        "the newest thread wins over an older edited one");

    let mut full = args(&folder);
    full["permission_mode"] = json!("full_access");
    assert_eq!(launch_with(&claude, Scope::Full, full, None).1, PermissionMode::FullAccess);
    // 古いスレッドがあとから終了しても、終了は会話の動きに数えない。
    call(&claude, home.path(), Scope::Full, "thread_stop", json!({"thread_id":oldest}), || true, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !claude.events_since(&oldest, 0).unwrap().events.iter()
        .any(|entry| matches!(entry.event, AgentEvent::Exited { .. }))
    {
        assert!(Instant::now() < deadline, "the old thread did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(launch_with(&claude, Scope::Full, args(&folder), None).1, PermissionMode::FullAccess,
        "an old thread that exits later stays older");
    // 古いスレッドを開き直しただけでは、会話が動いたことにならない。
    let saved = event_replay::replay_with_supervisor(home.path(), &oldest.0, Some(&claude)).unwrap();
    let (params, seq) = event_replay::owned_start_params(
        home.path(), &oldest, &saved, PermissionMode::Auto, &Default::default(), true,
    ).unwrap();
    claude.resume_owned(&ProviderId("claude".into()), params, oldest.clone(), seq).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(launch_with(&claude, Scope::Full, args(&folder), None).1, PermissionMode::FullAccess,
        "a reopened old thread stays older");

    // 別のフォルダ・アカウントには引き継がない。
    assert_eq!(launch_with(&claude, Scope::Full, args(&other_folder), None).1, PermissionMode::Supervised);
    let mut other_account = args(&folder);
    other_account["account"] = json!("work");
    assert_eq!(launch_with(&claude, Scope::Full, other_account, None).1, PermissionMode::Supervised);
    // 別の場所（WSL）はこの PC で起動できないので、解決だけを確かめる。
    assert_eq!(hisyocode_core::agent::launch::previous_permission(
        &claude, home.path(), "claude", &folder, &Location::Wsl { distro: "Ubuntu".into() }, None,
    ), None, "another machine location is isolated");
    assert_eq!(hisyocode_core::agent::launch::previous_permission(
        &claude, home.path(), "claude", &folder, &Location::Native, None,
    ), Some(PermissionMode::FullAccess));

    // 呼び出し元のスレッドがあれば、その承認方法が優先される。
    let start_parent = |mode: PermissionMode| claude.start(&ProviderId("claude".into()), StartParams {
        project: None, side_session: false, account_profile: None, cwd: other_folder.clone(), location: Location::Native,
        additional_folders: Vec::new(), model: None, effort: None,
        permission_mode: mode, initial_prompt: None, resume_native_id: None,
        service_tier: None, fork_from_native_id: None,
    }).unwrap();
    let parent = start_parent(PermissionMode::Auto);
    let caller = claude.mcp_caller(&parent).unwrap();
    assert_eq!(launch_with(&claude, Scope::Full, args(&folder), Some(&caller)).1, PermissionMode::Auto);
    // 他の PC へ送る起動には呼び出し元が届かないので、呼び出し元があれば「毎回確認」を付けて送る。
    let forwarded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent = forwarded.clone();
    let remote: RemoteCall = Arc::new(move |_, _, _, args| {
        sent.lock().unwrap().push(args["permission_mode"].clone());
        Ok(json!({"thread_id":"h-remote"}))
    });
    let remote_args = |mode: Option<&str>| {
        let mut args = json!({"remote":"pc", "folder":"/work", "provider":"claude", "prompt":"hello"});
        if let Some(mode) = mode { args["permission_mode"] = json!(mode); }
        args
    };
    for (mode, caller) in [(None, Some(caller.as_str())), (None, None), (Some("auto"), Some(caller.as_str()))] {
        call_external(&claude, home.path(), Scope::Full, "thread_launch", remote_args(mode), Some(&remote), || true, caller, None).unwrap();
    }
    assert_eq!(*forwarded.lock().unwrap(), vec![json!("supervised"), Value::Null, json!("auto")]);
    // 呼び出し元の全許可が実際には効いていないときは、前回の全許可も引き継がない。
    let withheld = start_parent(PermissionMode::Supervised);
    save_mode(&withheld, PermissionMode::FullAccess);
    let caller = claude.mcp_caller(&withheld).unwrap();
    assert_eq!(launch_with(&claude, Scope::Full, args(&folder), Some(&caller)).1, PermissionMode::Supervised);

    // 「操作（承認は手動）」の接続は全許可を引き継がず、エラーにもしない。
    let mut full = args(&folder);
    full["permission_mode"] = json!("full_access");
    launch_with(&claude, Scope::Full, full, None);
    assert_eq!(launch_with(&claude, Scope::Supervised, args(&folder), None).1, PermissionMode::Supervised);
    claude.shutdown();

    // 別のプロバイダーには引き継がない。
    let codex = make_supervisor("codex");
    let codex_args = json!({"folder":folder, "provider":"codex", "prompt":"hello"});
    assert_eq!(launch_with(&codex, Scope::Full, codex_args, None).1, PermissionMode::Supervised);
}
