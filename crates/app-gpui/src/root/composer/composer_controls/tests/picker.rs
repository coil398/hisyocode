use super::*;

#[test]
fn wsl_refresh_keeps_selected_codex_while_agy_is_ready() {
    let mut root = RootView::with_sessions(Vec::new());
    let place = Location::Wsl { distro: "Ubuntu".into() };
    root.new_thread.open = true;
    root.new_thread.location = place.clone();
    root.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut root, "agy", place.clone(), vec![model("other", "Other", true)]);
    catalog(&mut root, "codex", place, vec![model("gpt", "GPT", true)]);
    for (state, failure) in [(ModelState::Loading, None), (ModelState::Unavailable, Some("location".into()))] {
        let entry = root.models.entries.last_mut().unwrap();
        entry.state = state;
        entry.failure = failure;
        assert_eq!(root.composer_provider(), Some(ProviderId("codex".into())));
    }
}

#[test]
fn deepseek_supports_live_model_options() {
    assert!(live_model_options("deepseek"));
}

/// 前回の Claude アカウントはテスト間で共有するホームに保存されるので、選び直すテストは順に流す。
static CLAUDE_ACCOUNT_CHOICE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn worktree_setup_failure_can_be_retried_after_the_action_is_fixed() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).current_dir(repo.path()).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo.path().join("README"), "test").unwrap();
    std::fs::write(repo.path().join(".env"), "secret").unwrap();
    std::fs::write(repo.path().join(".worktreeinclude"), ".env\n").unwrap();
    git(&["add", "README", ".worktreeinclude"]);
    git(&["commit", "-qm", "initial"]);
    let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), hisyocode_core::agent::location::Location::Native).unwrap();
    let action = hisyocode_core::project::project_actions::add(repo.path(), "準備", "sh", vec!["-c".into(), format!("test ! -f '{}/.fail'", repo.path().display())]).unwrap();
    hisyocode_core::project::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
    hisyocode_core::project::project_actions::set_permission(home.path(), &project, true).unwrap();
    std::fs::write(repo.path().join(".fail"), "fail").unwrap();
    let failure = hisyocode_core::agent::delegate::prepare_worktree_with_setup_in(
        home.path(), &project.location, repo.path(), "retry", Some("retry".into()), None,
    ).unwrap_err();
    let hisyocode_core::agent::delegate::WorktreePrepareError::Setup(failure) = failure else { panic!("setup action should fail") };
    let worktree = failure.worktree_path;
    assert_eq!(std::fs::read_to_string(worktree.join(".env")).unwrap(), "secret");
    std::fs::remove_file(repo.path().join(".fail")).unwrap();
    let worktree_project = hisyocode_core::terminal::ProjectDirectory::new(&worktree, project.location.clone()).unwrap();
    hisyocode_core::git::worktrees::run_worktree_setup(home.path(), &project, &worktree_project).unwrap();
    assert_eq!(std::fs::read_to_string(worktree.join(".env")).unwrap(), "secret");
    assert!(worktree.is_dir());
    let _ = hisyocode_core::git::worktrees::remove_managed(&home.path().join(".hisyocode"), &worktree);
}

#[test]
fn dropped_images_files_and_folders_follow_provider_support() {
    let home = tempfile::tempdir().unwrap();
    let image = home.path().join("image.png");
    let pdf = home.path().join("document.pdf");
    let folder = home.path().join("folder");
    std::fs::write(&image, b"image").unwrap();
    std::fs::write(&pdf, b"pdf").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let paths = vec![image.clone(), pdf.clone(), folder.clone()];

    let supported = RootView::check_attachment_paths(paths.clone(), true, true);
    assert_eq!(supported.attachments.len(), 3);
    assert!(supported.error.is_none());
    assert_eq!(supported.attachments.iter().map(|item| item.path.clone()).collect::<Vec<_>>(), paths);
    assert!(supported.attachments[2].is_dir);

    let unsupported = RootView::check_attachment_paths(vec![image.clone(), pdf.clone(), folder.clone()], false, true);
    assert_eq!(unsupported.attachments.len(), 2);
    assert_eq!(unsupported.attachments.iter().map(|item| item.path.clone()).collect::<Vec<_>>(), [pdf, folder]);
    assert!(unsupported.attachments[1].is_dir);
    assert_eq!(unsupported.error.as_deref(), Some(hisyocode_core::agent::IMAGE_UNSUPPORTED));
}

pub(super) fn complete_model_picker_fixture(root: &mut RootView, prefs: ModelPrefs) {
    root.refresh.frame.model_prefs = Some((root.settings.data_generation, Arc::new(prefs)));
    let source = root.model_rows_source().unwrap();
    let (_, rows) = source.filter.rows(root.composer_catalog(), &source.prefs);
    root.picker.model_source = Some(source);
    root.picker.rows = Arc::new(rows);
    root.picker.rows_list = root.shown_model_list();
}

#[test]
fn attachment_jobs_apply_in_request_order_and_do_not_touch_a_replaced_draft() {
    let target = |epoch| AttachmentTarget {
        scope: super::super::super::file_preview::FileTabScope::Unselected,
        location: Location::Native, remote: None, epoch, queue_edit: None,
    };
    let make = |name: &str| AttachmentResult {
        attachments: vec![Attachment { path: name.into(), bytes: 1, is_dir: false }],
        ..Default::default()
    };
    let mut jobs = AttachmentJobs::default();
    let first = jobs.begin(target(1));
    let second = jobs.begin(target(1));
    assert!(jobs.finish(second, &target(1), make("second")).is_empty());
    let ordered = jobs.finish(first, &target(1), make("first"));
    assert_eq!(ordered.into_iter().map(|outcome| outcome.attachments[0].path.clone()).collect::<Vec<_>>(),
        [PathBuf::from("first"), PathBuf::from("second")]);
    let previous = jobs.begin(target(1));
    let current = jobs.begin(target(2));
    assert!(jobs.finish(previous, &target(2), make("obsolete")).is_empty());
    let outcome = jobs.finish(current, &target(2), make("current"));
    assert_eq!(outcome[0].attachments[0].path, PathBuf::from("current"));
}

#[gpui::test]
fn send_waits_for_earlier_attachment_validation(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("instruction.txt");
    std::fs::write(&path, "detail").unwrap();
    let view = cx.new(|_| {
        let row = super::super::super::tests::session("attach-and-send", "添付", TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.composer.set_draft("添付を読んでください");
        root
    });
    view.update(cx, |root, cx| {
        let path = path.clone();
        root.schedule_attachment(cx, move || RootView::check_attachment_paths(vec![path], true, false));
        root.dispatch("composer.send").unwrap();
        assert!(root.queue_items().is_empty());
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        let items = root.queue_items();
        assert_eq!(items.len(), 1);
        assert!(items[0].text.contains(path.to_str().unwrap()));
        assert!(root.composer.attachments.is_empty());
    });
}

#[gpui::test]
fn model_picker_only_activates_rows_from_the_current_query(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor();
    let view = cx.new(|_| {
        let mut root = RootView::new();
        catalog(&mut root, "codex", Location::Native, vec![
            model("first-model", "First Model", true),
            model("second-model", "Second Model", false),
        ]);
        root.open_model_picker();
        root
    });
    view.update(cx, |root, cx| {
        root.set_picker_query("first".into());
        root.sync_settings_data(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| root.sync_model_picker(cx));
    cx.run_until_parked();
    clock.advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    let old = view.update(cx, |root, cx| {
        let rows = root.current_model_rows();
        assert_eq!(rows.len(), 1);
        root.set_picker_query("second".into());
        assert!(!root.model_rows_current(&rows));
        root.handle_key("ctrl-1").unwrap();
        assert!(root.composer.model.is_none());
        root.sync_model_picker(cx);
        rows
    });
    cx.run_until_parked();
    clock.advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert!(!root.model_rows_current(&old));
        root.handle_key("ctrl-1").unwrap();
        assert_eq!(root.composer.model.as_deref(), Some("second-model"));
    });
}

#[gpui::test]
fn model_rows_stay_visible_and_clickable_while_the_catalog_reloads(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        catalog(&mut root, "codex", Location::Native, vec![
            model("first-model", "First Model", true),
            model("second-model", "Second Model", false),
        ]);
        root.open_model_picker();
        root.picker.tab = Some(ProviderId("codex".into()));
        root
    });
    cx.simulate_resize(gpui::size(px(1024.), px(720.)));
    view.update(cx, |root, cx| {
        complete_model_picker_fixture(root, ModelPrefs::default());
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("picker-row-1").is_some());

    view.update(cx, |root, cx| {
        root.models.revision += 1;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| assert!(root.picker.model_job.is_some()));
    let row = cx.debug_bounds("picker-row-1").expect("前の行").center();
    cx.simulate_click(row, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.composer.model.as_deref(), Some("second-model")));
}

pub(super) fn model(id: &str, name: &str, is_default: bool) -> Model {
    Model {
        id: id.into(),
        name: name.into(),
        is_default,
        resolved_id: None,
        efforts: vec!["low".into(), "high".into()],
        default_effort: None,
        ..Model::default()
    }
}

#[test]
fn saved_thread_permission_reaches_queue_sends_and_reconnects() {
    use hisyocode_core::session::{AgentKind, SessionId};
    let mut session = hisyocode_core::event_replay::session_from_events("h-agy", None, &[]);
    session.id = SessionId("h-agy".into());
    session.agent = AgentKind::Other("agy".into());
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session.clone()]);
    // アプリを起動し直した直後: turn_options も前回の起動情報も無い。
    assert!(root.turn_options.get(&key).is_none());
    root.save_thread_permission(key.clone(), PermissionMode::FullAccess);
    assert_eq!(root.thread_turn_options(&key).permission_mode, Some(PermissionMode::FullAccess));
    assert_eq!(root.session_permission(&session), PermissionMode::FullAccess);
}

#[test]
fn reopened_claude_session_restores_effort_and_keeps_explicit_permission() {
    use hisyocode_core::{session::{AgentKind, SessionId}, ui_prefs::NewThreadChoice};
    let mut session = hisyocode_core::event_replay::session_from_events("h-claude", None, &[]);
    session.id = SessionId("h-claude".into());
    session.agent = AgentKind::Claude;
    let key = ThreadKey::of(&session);
    let mut before = RootView::with_sessions(vec![session.clone()]);
    before.save_thread_model_effort(key.clone(), Some("opus".into()), Some("high".into()));
    before.save_thread_permission(key.clone(), PermissionMode::Supervised);
    let saved = serde_json::to_string(&before.sidebar.store).unwrap();

    let mut after = RootView::with_sessions(vec![session]);
    after.list.select(0);
    after.fill.prefs.new_thread = Some(NewThreadChoice {
        account_profile: None, location: Location::Native, remote: None,
        provider: Some(ProviderId("claude".into())), model: None, effort: None, service_tier: None, ultracode: false,
        permission: PermissionMode::Auto,
    });
    assert_eq!(after.current_permission(), PermissionMode::Auto);
    assert_eq!(after.thread_turn_options(&key).permission_mode, Some(PermissionMode::Auto));

    after.sidebar.store = serde_json::from_str(&saved).unwrap();
    assert_eq!(after.current_permission(), PermissionMode::Supervised);
    assert_eq!(after.current_model_id().as_deref(), Some("opus"));
    assert_eq!(after.chosen_effort().as_deref(), Some("high"));
    assert_eq!(after.thread_turn_options(&key).effort.as_deref(), Some("high"));
}

#[test]
fn reopened_wsl_model_uses_the_catalog_display_name() {
    use hisyocode_core::session::{AgentKind, SessionId};
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let mut session = hisyocode_core::event_replay::session_from_events("h-model", None, &[]);
    session.id = SessionId("h-model".into());
    session.agent = AgentKind::Codex;
    session.location = Some(location.clone());
    session.model.model = Some("gpt-6.2-sol".into());
    let mut root = RootView::with_sessions(vec![session]);
    root.list.select(0);
    catalog(&mut root, "codex", location, vec![Model {
        id: "sol".into(), resolved_id: Some("gpt-6.2-sol".into()), name: "GPT-6.2-Sol".into(),
        is_default: false, efforts: Vec::new(),
        default_effort: None,
        ..Model::default()
    }]);
    assert_eq!(root.current_model_label().as_deref(), Some("GPT-6.2-Sol"));
    root.list.sessions[0].model.model = Some("unknown-model".into());
    assert_eq!(root.current_model_label().as_deref(), Some("unknown-model"));
}

#[test]
fn claude_alias_shows_its_resolved_version_in_the_composer_and_picker_model() {
    use hisyocode_core::session::{AgentKind, SessionId};
    let mut session =
        hisyocode_core::event_replay::session_from_events("h-claude-model", None, &[]);
    session.id = SessionId("h-claude-model".into());
    session.agent = AgentKind::Claude;
    session.model.model = Some("opus".into());
    let mut root = RootView::with_sessions(vec![session]);
    root.list.select(0);
    let opus = Model {
        id: "opus".into(),
        name: "Opus 5.5".into(),
        resolved_id: Some("claude-opus-5-5".into()),
        ..Model::default()
    };
    catalog(&mut root, "claude", Location::Native, vec![opus.clone()]);

    assert_eq!(root.current_model_label().as_deref(), Some("Opus 5.5"));
    assert_eq!(opus.display_name(), "Opus 5.5");
    assert_eq!(root.list.sessions[0].model.model.as_deref(), Some("opus"));
}

pub(super) fn catalog(root: &mut RootView, provider: &str, location: Location, models: Vec<Model>) {
    root.models.entries.push(ModelList {
        provider: provider.into(),
        location,
        models,
        state: ModelState::Ready,
        failure: None,
        fetched_at_ms: None,
    });
}

pub(super) fn fake_live() -> LivePanel {
    let mut script = FakeScript::new("native");
    script.provider_id = Some("codex".into());
    LivePanel::fake(script)
}

#[test]
fn sakana_can_be_selected_without_a_model() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    root.open_new_thread().unwrap();
    root.new_thread.cwd = "/tmp/example".into();
    root.composer.set_model(Some("previous-model".into()));
    root.composer.effort = Some(parse_reasoning_effort("high".into()));
    let sakana = ProviderId("sakana".into());
    catalog(&mut root, "sakana", Location::Native, Vec::new());
    root.open_model_picker();
    root.browse_provider(Some(sakana.clone()));
    root.picker.focus = PickerFocus::Providers;
    root.handle_key("enter").unwrap();
    let (provider, params) = root.fresh_start_params().unwrap();
    assert_eq!(provider, sakana);
    assert_eq!(params.model, None);
    assert_eq!(params.effort, None);
    assert_eq!(root.composer_menu, None);
}

#[gpui::test]
fn account_profile_picker_sets_launch_and_saved_thread(cx: &mut gpui::TestAppContext) {
    let _choice = CLAUDE_ACCOUNT_CHOICE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for (provider_name, selector) in [("codex", "codex-profile-2"), ("claude", "claude-profile-2")] {
        let home = hisyocode_core::sys::home_dir();
        let profiles = home.join(".hisyocode").join(format!("{provider_name}-profiles"));
        for name in ["personal", "work"] { std::fs::create_dir_all(profiles.join(name)).unwrap(); }
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            let mut script = FakeScript::new("native");
            script.provider_id = Some(provider_name.into());
            root.live = LivePanel::fake(script);
            root.open_new_thread().unwrap();
            root.new_thread.cwd = home.display().to_string();
            catalog(&mut root, provider_name, Location::Native, vec![model("ready", "Ready", true)]);
            root.open_model_picker();
            root.browse_provider(Some(ProviderId(provider_name.into())));
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| assert!(root.fresh_start_params().unwrap().1.account_profile.is_none()));
        let work = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(work.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            let (provider, params) = root.fresh_start_params().unwrap();
            let prefs_home = tempfile::tempdir().unwrap();
            hisyocode_core::ui_prefs::save(prefs_home.path(), &root.fill.prefs).unwrap();
            let prefs = hisyocode_core::ui_prefs::load(prefs_home.path());
            assert_eq!(prefs.new_thread.unwrap().account_profile, params.account_profile);
            assert_eq!(params.account_profile.as_deref(), Some("work"));
            let thread = ThreadId(format!("h-profile-{provider_name}"));
            let meta = RootView::fresh_thread_meta(&thread, &provider, &params);
            hisyocode_core::event_replay::save_meta(&home, &meta).unwrap();
            let session = root.provisional_session(&meta);
            let (restored, _, _) = hisyocode_core::event_replay::owned_restart_params(
                &home, &thread, &session, PermissionMode::Supervised,
            ).unwrap();
            assert_eq!(restored.account_profile, params.account_profile);
        });
        if provider_name == "claude" {
            assert_eq!(hisyocode_core::providers::account_profiles::last_claude(&home, &Location::Native).as_deref(), Some("work"));
            let normal = cx.debug_bounds("claude-profile-0").unwrap();
            cx.simulate_click(normal.center(), gpui::Modifiers::default());
            assert_eq!(hisyocode_core::providers::defaults::load(&home).providers["claude"].account.as_deref(), Some(""));
            assert_eq!(hisyocode_core::event_replay::load_meta(&home, "h-profile-claude").unwrap().account_profile.as_deref(), Some("work"));
        }
    }
}

#[test]
fn repeated_account_picks_run_only_the_last_one_after_the_current_switch() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    root.desktop_services = true;
    root.picker.thread_account = Some(ThreadAccount {
        thread: ThreadId("h-missing".into()), provider: ProviderId("codex".into()), location: Location::Native,
        cwd: "/work".into(), native_id: "native".into(), current: None,
    });
    let pick = |root: &mut RootView, name: Option<&str>| root.switch_thread_account(name.map(str::to_owned)).unwrap();
    let finish = |root: &mut RootView| {
        let (name, run) = root.manual_jobs.pop_front().unwrap();
        assert_eq!(name, "thread.account");
        let apply = run().ok().unwrap();
        apply(root)
    };
    pick(&mut root, None);
    assert!(root.manual_jobs.is_empty() && root.switching_account().is_none());

    for name in ["work", "work", "spare", "sub", "sub"] { pick(&mut root, Some(name)); }
    assert_eq!(root.manual_jobs.len(), 1);
    assert_eq!(root.switching_account(), Some(Some("sub")));
    // 途中の失敗は出さず、最後に選んだ方へ進む。
    finish(&mut root).unwrap();
    assert_eq!(root.manual_jobs.len(), 1);
    assert_eq!(root.switching_account(), Some(Some("sub")));

    // 元のアカウントに戻したら、続きは無い。
    pick(&mut root, None);
    assert_eq!(root.switching_account(), Some(None));
    let _ = finish(&mut root);
    assert!(root.manual_jobs.is_empty() && root.switching_account().is_none());
    assert_eq!(root.picker.thread_account.as_ref().unwrap().current, None);
}

#[test]
fn provider_switch_restores_saved_account_for_the_selected_provider() {
    use hisyocode_core::ui_prefs::NewThreadChoice;

    let home = tempfile::tempdir().unwrap();
    let mut root = RootView::with_startup(
        vec![], Default::default(), Settings::with_pairing_file(home.path().join(".hisyocode/pairing")),
    );
    root.load_phone_test_home(home.path().to_path_buf());
    root.live = fake_live();
    root.live.providers.push(hisyocode_core::agent::ProviderInfo {
        id: ProviderId("claude".into()),
        ..root.live.providers[0].clone()
    });
    root.fill.prefs.new_thread = Some(NewThreadChoice {
        service_tier: None,
        account_profile: Some("work".into()),
        location: Location::Native,
        remote: None,
        provider: Some(ProviderId("codex".into())),
        model: Some("gpt".into()),
        effort: Some("medium".into()),
        ultracode: false,
        permission: PermissionMode::Auto,
    });
    root.refresh.frame.defaults.providers.insert("codex".into(), hisyocode_core::providers::defaults::ProviderDefaults {
        account: Some("other".into()),
        ..Default::default()
    });
    root.open_new_thread().unwrap();
    assert_eq!(root.new_thread.account_profile.as_deref(), Some("work"));
    root.new_thread.cwd = home.path().display().to_string();
    catalog(&mut root, "claude", Location::Native, vec![model("opus", "Opus", true)]);
    catalog(&mut root, "codex", Location::Native, vec![model("gpt", "GPT", true)]);
    root.open_model_picker();

    assert!(root.activate_model_row(0, PickerRow::Model(ModelRow {
        provider: ProviderId("claude".into()),
        model: model("opus", "Opus", true),
        favorite: false,
        recent_rank: None,
        recent_order_rank: None,
    })));
    assert_eq!(root.new_thread.account_profile, None);
    assert!(root.activate_model_row(0, PickerRow::Model(ModelRow {
        provider: ProviderId("codex".into()),
        model: model("gpt", "GPT", true),
        favorite: false,
        recent_rank: None,
        recent_order_rank: None,
    })));
    assert_eq!(root.new_thread.account_profile.as_deref(), Some("work"));
}

#[gpui::test]
fn account_picker_moves_an_existing_conversation_to_another_account(cx: &mut gpui::TestAppContext) {
    let _choice = CLAUDE_ACCOUNT_CHOICE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    use hisyocode_core::session::AgentKind;
    let home = hisyocode_core::sys::home_dir();
    let profiles = home.join(".hisyocode/claude-profiles");
    for name in ["personal", "work"] { std::fs::create_dir_all(profiles.join(name)).unwrap(); }
    hisyocode_core::providers::account_profiles::AccountHome::for_location(&home, &Location::Native).unwrap()
        .set_label("claude", Some("work"), "仕事用").unwrap();
    let native = "7d1c2f4e-5a6b-4c8d-9e0f-1a2b3c4d5e6f";
    let cwd = home.join("switch-account-project");
    let project: String = cwd.to_string_lossy().chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let claude = hisyocode_core::providers::provider_paths::ProviderPaths::native(&home).claude().to_owned();
    let transcript = claude.join("projects").join(&project).join(format!("{native}.jsonl"));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();
    let thread = ThreadId("h-switch-account".into());
    let meta = hisyocode_core::event_replay::ThreadMeta {
        side_session: false,
        account_profile: None, thread_id: thread.0.clone(), agent: "claude".into(),
        cwd: Some(cwd.to_string_lossy().into_owned()), location: Some(Location::Native), title: None,
        native_session_id: Some(native.into()), model: None, parent: None,
    };
    hisyocode_core::event_replay::save_meta(&home, &meta).unwrap();
    let mut session = hisyocode_core::event_replay::session_from_events(&thread.0, Some(&meta), &[]);
    session.id.0 = thread.0.clone();
    session.agent = AgentKind::Claude;
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session.clone()]);
        let mut script = FakeScript::new(native);
        script.provider_id = Some("claude".into());
        root.live = LivePanel::fake(script);
        root.list.select(0);
        catalog(&mut root, "claude", Location::Native, vec![model("ready", "Ready", true)]);
        root.open_model_picker();
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };
    draw(cx);
    view.read_with(cx, |root, _| assert_eq!(root.account_label("claude", Some("work")), "仕事用"));
    let work = cx.debug_bounds("claude-profile-2").expect("accounts in an existing thread");
    cx.simulate_click(work.center(), gpui::Modifiers::default());
    let saved = hisyocode_core::event_replay::load_meta(&home, &thread.0).unwrap();
    assert_eq!(saved.account_profile.as_deref(), Some("work"));
    let copied = profiles.join("work/projects").join(&project).join(format!("{native}.jsonl"));
    assert_eq!(std::fs::read(&copied).unwrap(), std::fs::read(&transcript).unwrap());
    let (params, _) = hisyocode_core::event_replay::owned_start_params(
        &home, &thread, &session, PermissionMode::Supervised, &Default::default(), true,
    ).unwrap();
    assert_eq!(params.account_profile.as_deref(), Some("work"));
    assert_eq!(params.resume_native_id.as_deref(), Some(native));

    // The next send resumes with the new account. Switching back stops that process first.
    view.update(cx, |root, _| {
        root.live.resume_session_with_options(&home, &session, &Default::default(), PermissionMode::Supervised).unwrap();
        let supervisor = root.live.supervisor_handle().unwrap();
        assert_eq!(supervisor.start_meta(&thread).unwrap().1.account_profile.as_deref(), Some("work"));
        assert_eq!(root.picker.thread_account.as_ref().unwrap().current.as_deref(), Some("work"));
    });
    draw(cx);
    let default = cx.debug_bounds("claude-profile-0").unwrap();
    cx.simulate_click(default.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        let supervisor = root.live.supervisor_handle().unwrap();
        assert!(supervisor.status(&thread).unwrap().is_exited());
        assert!(supervisor.start_meta(&thread).unwrap().1.account_profile.is_none());
        assert!(root.live.thread_info(&thread.0).is_some_and(|row| !row.status.is_exited()));
        assert!(root.last_error.is_none());
    });
    view.update(cx, |root, _| {
        assert_eq!(root.live.resume_session_with_options(
            &home, &session, &Default::default(), PermissionMode::Supervised,
        ).unwrap(), thread);
        assert!(!root.live.supervisor_handle().unwrap().status(&thread).unwrap().is_exited());
    });
    assert!(hisyocode_core::event_replay::load_meta(&home, &thread.0).unwrap().account_profile.is_none());

    // A missing record keeps the account.
    std::fs::remove_file(&transcript).unwrap();
    std::fs::remove_file(&copied).unwrap();
    let work = cx.debug_bounds("claude-profile-2").unwrap();
    cx.simulate_click(work.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert_eq!(root.last_error.as_deref(), Some("Claude の会話ファイルが見つかりません"));
    });
    assert!(hisyocode_core::event_replay::load_meta(&home, &thread.0).unwrap().account_profile.is_none());
}

#[test]
fn effort_is_blank_when_the_model_reports_no_default() {
    let mut root = RootView::with_sessions(vec![]);
    root.open_new_thread().unwrap();
    root.new_thread.provider = Some(ProviderId("claude".into()));
    // Claude はモデルの既定の思考量を返さない。
    catalog(&mut root, "claude", Location::Native, vec![model("opus", "Opus 5.5", true)]);
    assert_eq!(root.current_effort(), None);
    assert_eq!(root.displayed_effort().as_deref(), Some(""));
    root.composer.effort = Some(parse_reasoning_effort("high".into()));
    assert_eq!(root.displayed_effort().as_deref(), Some("high"));
    let mut root = RootView::with_sessions(vec![]);
    root.open_new_thread().unwrap();
    root.new_thread.provider = Some(ProviderId("claude".into()));
    catalog(&mut root, "claude", Location::Native, vec![Model { efforts: Vec::new(), ..model("haiku", "Haiku", true) }]);
    assert_eq!(root.displayed_effort(), None);
}

#[test]
fn wsl_account_follows_the_selected_location_into_start_and_resume() {
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    root.open_new_thread().unwrap();
    root.set_fresh_target(None, location.clone());
    root.new_thread.cwd = "/home/me/work".into();
    root.new_thread.provider = Some(ProviderId("codex".into()));
    root.new_thread.account_profile = Some("work".into());
    catalog(&mut root, "codex", location.clone(), vec![model("ready", "Ready", true)]);
    let (provider, params) = root.fresh_start_params().unwrap();
    assert_eq!(params.location, location);
    assert_eq!(params.account_profile.as_deref(), Some("work"));
    let thread = ThreadId("h-wsl-account".into());
    let meta = RootView::fresh_thread_meta(&thread, &provider, &params);
    let home = tempfile::tempdir().unwrap();
    hisyocode_core::event_replay::save_meta(home.path(), &meta).unwrap();
    let session = root.provisional_session(&meta);
    let (restored, _, _) = hisyocode_core::event_replay::owned_restart_params(
        home.path(), &thread, &session, PermissionMode::Supervised,
    ).unwrap();
    assert_eq!(restored.location, location);
    assert_eq!(restored.account_profile, params.account_profile);
    root.set_fresh_target(None, Location::Wsl { distro: "Debian".into() });
    assert!(root.new_thread.account_profile.is_none());
}

#[gpui::test]
fn test_window_raw_handles_are_reported_as_unsupported(cx: &mut gpui::TestAppContext) {
    let (_view, cx) = cx.add_window_view(|_, _| RootView::new());
    let (window_handle, display_handle) = cx.update(|window, _| {
        (
            raw_window_handle::HasWindowHandle::window_handle(window).err(),
            raw_window_handle::HasDisplayHandle::display_handle(window).err(),
        )
    });

    assert!(matches!(window_handle, Some(raw_window_handle::HandleError::NotSupported)));
    assert!(matches!(display_handle, Some(raw_window_handle::HandleError::NotSupported)));
}

#[gpui::test]
fn provider_rows_keep_equal_height_below_location_in_light_and_dark(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        let location = Location::Wsl { distro: "Ubuntu-with-a-long-name".into() };
        root.new_thread.location = location.clone();
        catalog(&mut root, "codex", location.clone(), vec![model("ready", "Ready", true)]);
        for provider in ["agy", "claude"] {
            root.models.entries.push(ModelList {
                provider: provider.into(),
                location: location.clone(),
                models: Vec::new(),
                state: ModelState::Unavailable,
                failure: Some("not_installed".into()),
                fetched_at_ms: None,
            });
        }
        root.open_model_picker();
        root
    });
    for (light, width) in [(false, 1024.), (true, 520.)] {
        cx.simulate_resize(gpui::size(px(width), px(720.)));
        view.update(cx, |root, _| root.settings.light = light);
        let control_height = cx.update(|window, cx| {
            window.draw(cx).clear();
            crate::theme::CONTROL_H.to_pixels(window.rem_size())
        });
        let place = cx.debug_bounds("model-picker-place").unwrap();
        let mut rows = ["picker-provider-agy", "picker-provider-claude", "picker-provider-codex"]
            .map(|id| cx.debug_bounds(id).unwrap());
        rows.sort_by(|a, b| a.top().partial_cmp(&b.top()).unwrap());
        for row in rows {
            assert_eq!(row.size.height, control_height);
            assert!(row.top() >= place.bottom());
        }
        assert!(rows.windows(2).all(|pair| pair[0].bottom() <= pair[1].top()));
    }
}

#[test]
fn picker_search_ranks_exact_names_matches_provider_slug_and_all_tokens() {
    let rows = vec![
        ModelRow {
            provider: ProviderId("opencode".into()),
            model: model("openai/gpt-6-mini", "GPT 6 Mini", false),
            favorite: true,
        recent_rank: None,
        recent_order_rank: None,
        },
        ModelRow {
            provider: ProviderId("codex".into()),
            model: model("gpt-6", "GPT 6", true),
            favorite: false,
        recent_rank: None,
        recent_order_rank: None,
        },
        ModelRow {
            provider: ProviderId("opencode".into()),
            model: model("anthropic/sonnet", "Sonnet", true),
            favorite: false,
        recent_rank: None,
        recent_order_rank: None,
        },
    ];
    let ids = |query| {
        ranked_models(rows.clone(), query)
            .into_iter()
            .map(|row| row.model.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(" GPT 6 "), ["gpt-6", "openai/gpt-6-mini"]);
    assert_eq!(ids("opencode sonnet"), ["anthropic/sonnet"]);
    assert_eq!(ids("openai mini"), ["openai/gpt-6-mini"]);
    assert!(ids("sonnet missing").is_empty());
}

#[test]
fn picker_search_finds_codex_ultrafast_models_by_english_and_japanese_tier_name() {
    let rows = [
        ModelRow {
            provider: ProviderId("codex".into()),
            model: Model { service_tiers: vec![CodexSpeed::Priority, CodexSpeed::Ultrafast], ..model("gpt-6.2-astra", "GPT 6.2 Astra", true) },
            favorite: false, recent_rank: None, recent_order_rank: None,
        },
        ModelRow {
            provider: ProviderId("codex".into()),
            model: Model { service_tiers: vec![CodexSpeed::Priority], ..model("gpt-6.3-astra", "GPT 6.3 Astra", false) },
            favorite: false, recent_rank: None, recent_order_rank: None,
        },
        ModelRow {
            provider: ProviderId("claude".into()),
            model: model("claude-x", "Claude X", false),
            favorite: false, recent_rank: None, recent_order_rank: None,
        },
    ];
    for query in ["codex ultrafast", "超高速"] {
        let matches = ranked_models(rows.to_vec(), query);
        assert_eq!(matches.iter().map(|row| row.model.id.as_str()).collect::<Vec<_>>(), ["gpt-6.2-astra"]);
    }
    for query in ["fast", "高速"] {
        let matches = ranked_models(rows.to_vec(), query);
        assert_eq!(matches.iter().map(|row| row.model.id.as_str()).collect::<Vec<_>>(), ["gpt-6.2-astra", "gpt-6.3-astra"]);
    }
}

#[gpui::test]
fn unsupported_codex_ultrafast_is_visible_but_cannot_be_selected(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        catalog(&mut root, "codex", Location::Native, vec![Model {
            efforts: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"].map(str::to_owned).to_vec(),
            service_tiers: vec![CodexSpeed::Priority],
            ..model("gpt-6.3-astra", "GPT 6.3 Astra", true)
        }]);
        root.open_model_picker();
        root.picker.tab = Some(ProviderId("codex".into()));
        root
    });
    cx.simulate_resize(gpui::size(px(1024.), px(720.)));
    view.update(cx, |root, cx| { complete_model_picker_fixture(root, ModelPrefs::default()); cx.notify(); });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let initial_speed = view.read_with(cx, |root, _| root.chosen_speed());
    let effort_viewport = view.read_with(cx, |root, _| root.picker.effort_scroll.bounds());
    let ultrafast_bounds = cx.debug_bounds("codex-speed-2").expect("非対応の超高速行");
    assert!(ultrafast_bounds.top() >= effort_viewport.top());
    assert!(ultrafast_bounds.bottom() <= effort_viewport.bottom());
    let ultrafast = ultrafast_bounds.center();
    cx.simulate_click(ultrafast, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.chosen_speed(), initial_speed));
}

#[gpui::test]
fn supported_codex_ultrafast_can_be_selected_from_the_picker(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        catalog(&mut root, "codex", Location::Native, vec![Model {
            efforts: ["minimal", "low", "medium", "high", "xhigh", "max"].map(str::to_owned).to_vec(),
            service_tiers: vec![CodexSpeed::Priority, CodexSpeed::Ultrafast],
            ..model("gpt-6.2-astra", "GPT 6.2 Astra", true)
        }]);
        root.open_model_picker();
        root.picker.tab = Some(ProviderId("codex".into()));
        root
    });
    cx.simulate_resize(gpui::size(px(1024.), px(720.)));
    view.update(cx, |root, cx| { complete_model_picker_fixture(root, ModelPrefs::default()); cx.notify(); });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let effort_viewport = view.read_with(cx, |root, _| root.picker.effort_scroll.bounds());
    for selector in ["codex-speed-0", "codex-speed-1", "codex-speed-2"] {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} が表示されています"));
        assert!(bounds.top() >= effort_viewport.top(), "{selector} の上端が表示領域内です");
        assert!(bounds.bottom() <= effort_viewport.bottom(), "{selector} の下端が表示領域内です");
    }
    let ultrafast = cx.debug_bounds("codex-speed-2").expect("超高速行").center();
    cx.simulate_click(ultrafast, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.chosen_speed(), Some(CodexSpeed::Ultrafast)));
}

#[test]
fn picker_provider_shortcuts_skip_disabled_and_model_keys_skip_group_headings() {
    let codex = ProviderId("codex".into());
    let opencode = ProviderId("opencode".into());
    let devin = ProviderId("devin".into());
    let tabs = vec![
        ProviderTab {
            id: codex.clone(),
            disabled: None,
            missing: false,
            in_scope: true,
        },
        ProviderTab {
            id: devin,
            disabled: Some("利用できません".into()),
            missing: false,
            in_scope: true,
        },
        ProviderTab {
            id: opencode.clone(),
            disabled: None,
            missing: false,
            in_scope: true,
        },
    ];
    assert_eq!(
        adjacent_provider(&tabs, Some(&codex), true),
        Some(opencode.clone())
    );
    assert_eq!(adjacent_provider(&tabs, Some(&codex), false), None);
    assert_eq!(
        adjacent_provider(&tabs, None, false),
        Some(opencode.clone())
    );
    let rows = vec![
        PickerRow::Group("openai".into(), true, 1),
        PickerRow::Model(ModelRow {
            provider: opencode,
            model: model("openai/gpt-6", "GPT 6", false),
            favorite: false,
        recent_rank: None,
        recent_order_rank: None,
        }),
    ];
    assert_eq!(jump_row(&rows, 1), Some(1));
    assert_eq!(jump_row(&rows, 0), None);
    assert_eq!(jump_row(&rows, 2), None);
}

#[test]
fn picker_fresh_can_switch_and_existing_thread_keeps_provider_and_location() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    let codex = ProviderId("codex".into());
    let opencode = ProviderId("opencode".into());
    let info = root.live.providers[0].clone();
    root.live
        .providers
        .push(hisyocode_core::agent::ProviderInfo {
            id: opencode.clone(),
            ..info
        });
    root.open_new_thread().unwrap();
    assert!(root
        .composer_provider_tabs()
        .iter()
        .any(|tab| tab.id.as_str() == "devin" && tab.disabled.is_some()));
    catalog(
        &mut root,
        "Codex",
        Location::Native,
        vec![model("gpt-6", "GPT 6", true)],
    );
    catalog(
        &mut root,
        "OpenCode",
        Location::Native,
        vec![model("openai/gpt-6", "GPT 6", true)],
    );
    root.toggle_composer_menu(ComposerMenu::Model);
    root.handle_key("ctrl-shift-down").unwrap();
    assert_eq!(root.picker.tab.as_ref(), Some(&opencode));
    assert_eq!(root.composer_provider().as_ref(), Some(&codex));
    root.type_text("opencode");
    complete_model_picker_fixture(&mut root, ModelPrefs::default());
    root.handle_key("ctrl-1").unwrap();
    assert_eq!(root.composer_provider().as_ref(), Some(&opencode));
    assert_eq!(root.focus, Focus::Composer);
    assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
    root.close_new_thread();

    root.live.cwd = "/tmp/example".into();
    root.live.start().unwrap();
    root.live.select_thread(0);
    root.toggle_composer_menu(ComposerMenu::Model);
    root.type_text("opencode");
    let tabs = root.composer_provider_tabs();
    assert!(tabs
        .iter()
        .any(|tab| tab.id == opencode && tab.disabled.is_some()));
    assert!(root.picker_rows(&tabs, &ModelPrefs::default()).is_empty());
    assert_eq!(root.composer_provider().as_ref(), Some(&codex));
    assert_eq!(root.composer_location(), Location::Native);
}

#[test]
fn provider_switch_picker_opens_confirmation_from_an_existing_local_thread() {
    let home = tempfile::tempdir().unwrap();
    let session = super::super::super::tests::session("base", "会話", hisyocode_core::session::TurnStatus::Completed);
    let mut root = RootView::with_sessions(vec![session]);
    root.term_base = Some(home.path().to_owned());
    root.list.select(0);
    root.live = fake_live();
    let provider = ProviderId("claude".into());
    let info = root.live.providers[0].clone();
    root.live.providers.push(hisyocode_core::agent::ProviderInfo { id: provider.clone(), ..info });
    catalog(&mut root, "claude", Location::Native, vec![model("sonnet", "Sonnet", true)]);

    root.open_provider_switch_picker().unwrap();
    assert_eq!(root.picker.tab.as_ref(), Some(&provider));
    let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
    let (index, row) = rows.into_iter().enumerate()
        .find(|(_, row)| matches!(row, PickerRow::Model(model) if model.provider == provider)).unwrap();
    assert!(root.activate_model_row(index, row));
    assert_eq!(root.composer_provider().unwrap().as_str(), "codex");
    assert!(root.pending_provider_switch().is_none());
    root.handle_key("enter").unwrap();
    assert_eq!(root.composer_provider().as_ref(), Some(&provider));
    assert_eq!(root.current_model_id().as_deref(), Some("sonnet"));
}

#[test]
fn picker_previews_catalog_efforts_and_stays_open_when_selecting() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    let claude = ProviderId("claude".into());
    root.live.providers.push(hisyocode_core::agent::ProviderInfo {
        id: claude.clone(),
        ..root.live.providers[0].clone()
    });
    root.open_new_thread().unwrap();
    let codex_levels = ["low", "medium", "high", "xhigh", "max", "ultra"];
    let opus_levels = ["low", "medium", "high", "xhigh", "max"];
    let sonnet_levels = ["low", "medium", "high", "max"];
    let fixture = |id, levels: &[&str], default: Option<&str>| Model {
        efforts: levels.iter().map(|level| (*level).into()).collect(),
        default_effort: default.map(str::to_owned),
        ..model(id, id, false)
    };
    catalog(&mut root, "codex", Location::Native, vec![
        fixture("gpt-6-sol", &codex_levels, Some("medium")),
    ]);
    catalog(&mut root, "claude", Location::Native, vec![
        fixture("opus", &opus_levels, Some("high")),
        fixture("sonnet", &sonnet_levels, Some("medium")),
        fixture("no-effort", &[], None),
    ]);
    root.open_model_picker();
    root.browse_provider(Some(ProviderId("codex".into())));
    complete_model_picker_fixture(&mut root, ModelPrefs::default());
    root.handle_key("down").unwrap();
    root.handle_key("enter").unwrap();
    assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
    assert_eq!(root.current_model_id().as_deref(), Some("gpt-6-sol"));
    assert_eq!(root.current_effort().as_deref(), Some("medium"));
    root.handle_key("tab").unwrap();
    assert!(root.picker.focus == PickerFocus::Effort);
    root.handle_key("u").unwrap();
    root.handle_key("enter").unwrap();
    assert_eq!(root.chosen_effort().as_deref(), Some("ultra"));

    let preview = |root: &RootView| {
        let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
        let (_, row) = root.picker_effort_model(&rows).unwrap();
        (row.model.id.clone(), row.model.efforts.clone())
    };
    assert_eq!(preview(&root), ("gpt-6-sol".into(), codex_levels.map(str::to_owned).to_vec()));
    root.browse_provider(Some(claude));
    complete_model_picker_fixture(&mut root, ModelPrefs::default());
    assert_eq!(preview(&root), ("opus".into(), opus_levels.map(str::to_owned).to_vec()));
    assert_eq!(root.current_model_id().as_deref(), Some("gpt-6-sol"));
    root.handle_key("enter").unwrap();
    assert_eq!(root.chosen_effort().as_deref(), Some("high"));
    root.handle_key("down").unwrap();
    assert_eq!(preview(&root), ("sonnet".into(), sonnet_levels.map(str::to_owned).to_vec()));
    root.handle_key("enter").unwrap();
    assert_eq!(root.current_model_id().as_deref(), Some("sonnet"));
    assert_eq!(root.chosen_effort().as_deref(), Some("high"));
    assert_eq!(root.composer_menu, Some(ComposerMenu::Model));

    root.handle_key("down").unwrap();
    assert_eq!(preview(&root), ("no-effort".into(), vec![]));
    root.handle_key("tab").unwrap();
    assert!(root.picker.focus == PickerFocus::Search);
    root.handle_key("enter").unwrap();
    assert!(root.chosen_effort().is_none());
    root.handle_key("escape").unwrap();
    assert_eq!(root.composer_menu, None);
}

#[test]
fn codex_speed_is_restored_for_the_addressed_thread() {
    let mut codex = hisyocode_core::event_replay::session_from_events("c", None, &[]);
    codex.agent = AgentKind::Codex;
    let mut claude = codex.clone();
    claude.agent = AgentKind::Claude;
    let codex_key = ThreadKey::of(&codex);
    let claude_key = ThreadKey::of(&claude);
    let sessions = vec![codex, claude];
    let mut root = RootView::with_sessions(sessions.clone());
    root.save_thread_speed(codex_key.clone(), CodexSpeed::Priority);
    let saved = serde_json::to_vec(&root.sidebar.store).unwrap();
    let mut reopened = RootView::with_sessions(sessions);
    reopened.sidebar.store = serde_json::from_slice(&saved).unwrap();
    assert_eq!(reopened.thread_turn_options(&codex_key).service_tier, Some(CodexSpeed::Priority));
    assert_eq!(reopened.thread_turn_options(&claude_key).service_tier, None);
}

#[test]
fn codex_speed_picker_is_independent_and_provider_scoped() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    root.live.providers.push(hisyocode_core::agent::ProviderInfo {
        id: ProviderId("claude".into()), ..root.live.providers[0].clone()
    });
    root.open_new_thread().unwrap();
    root.new_thread.cwd = "/tmp".into();
    let supported = Model {
        efforts: vec!["high".into()], default_effort: Some("high".into()),
        service_tiers: vec![CodexSpeed::Priority, CodexSpeed::Ultrafast],
        ..model("supported", "Supported", true)
    };
    catalog(&mut root, "codex", Location::Native, vec![supported.clone(), model("plain", "Plain", false)]);
    catalog(&mut root, "claude", Location::Native, vec![supported.clone()]);
    root.open_model_picker();
    for (provider, id) in [("codex", "supported"), ("codex", "plain"), ("claude", "supported")] {
        root.browse_provider(Some(ProviderId(provider.into())));
        complete_model_picker_fixture(&mut root, ModelPrefs::default());
        let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
        let (index, row) = rows.iter().enumerate().find_map(|(index, row)| match row {
            PickerRow::Model(row) if row.model.id == id => Some((index, row.clone())),
            _ => None,
        }).unwrap();
        assert!(root.activate_model_row(index, PickerRow::Model(row.clone())));
        if provider == "codex" && id == "supported" { root.pick_model_effort(index, &row, 0); }
        for speed in [CodexSpeed::Normal, CodexSpeed::Priority, CodexSpeed::Ultrafast] {
            root.pick_speed(index, &row, speed);
            let (_, params) = root.fresh_start_params().unwrap();
            assert_eq!(params.model.as_deref(), Some(id));
            if provider == "codex" && id == "supported" {
                assert_eq!(params.service_tier, Some(speed));
                assert_eq!(params.effort.as_deref(), Some("high"));
                assert_eq!(root.fill.prefs.new_thread.as_ref().unwrap().service_tier, Some(speed));
            } else {
                assert_eq!(params.service_tier, None);
            }
        }
    }
}

#[test]
fn ultracode_is_a_toggle_kept_across_effort_changes_on_claude_xhigh_models() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    let claude = ProviderId("claude".into());
    root.live.providers.push(hisyocode_core::agent::ProviderInfo {
        id: claude.clone(),
        ..root.live.providers[0].clone()
    });
    root.open_new_thread().unwrap();
    let fixture = |id, levels: &[&str]| Model {
        efforts: levels.iter().map(|level| (*level).into()).collect(),
        default_effort: Some("high".into()),
        ..model(id, id, false)
    };
    catalog(&mut root, "claude", Location::Native, vec![
        fixture("opus", &["low", "medium", "high", "xhigh", "max"]),
        fixture("sonnet", &["low", "medium", "high", "max"]),
    ]);
    root.open_model_picker();
    root.browse_provider(Some(claude));
    complete_model_picker_fixture(&mut root, ModelPrefs::default());
    let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
    let (index, row) = rows.iter().enumerate().find_map(|(index, row)| match row {
        PickerRow::Model(row) if row.model.id == "opus" => Some((index, row.clone())),
        _ => None,
    }).unwrap();
    assert!(!row.model.efforts.contains(&"ultracode".into()));

    root.toggle_model_ultracode(index, &row);
    assert_eq!(root.current_model_id().as_deref(), Some("opus"));
    assert!(root.displayed_ultracode());
    root.pick_model_effort(index, &row, 4);
    assert_eq!(root.chosen_effort().as_deref(), Some("max"));
    assert!(root.displayed_ultracode(), "思考量を変えても ultracode は保つ");
    assert_eq!(root.fresh_ultracode(), Some(true));
    assert_eq!(root.fill.prefs.new_thread.as_ref().map(|choice| choice.ultracode), Some(true));

    let sonnet = rows.iter().enumerate().find_map(|(index, row)| match row {
        PickerRow::Model(row) if row.model.id == "sonnet" => Some((index, row.clone())),
        _ => None,
    }).unwrap();
    root.activate_model_row(sonnet.0, PickerRow::Model(sonnet.1));
    assert!(!root.ultracode_available());
    assert!(!root.displayed_ultracode());
    assert_eq!(root.fresh_ultracode(), None);

    root.activate_model_row(index, PickerRow::Model(row.clone()));
    root.toggle_model_ultracode(index, &row);
    assert!(!root.displayed_ultracode());
}

#[test]
fn thread_ultracode_is_saved_and_sent_with_every_turn() {
    let mut root = RootView::with_sessions(vec![]);
    let key = ThreadKey("t".into());
    root.save_thread_ultracode(key.clone(), true);
    assert_eq!(root.thread_turn_options(&key).ultracode, Some(true));
    root.turn_options.insert(key.clone(), TurnOptions { effort: Some("low".into()), ..TurnOptions::default() });
    assert_eq!(root.thread_turn_options(&key).ultracode, Some(true), "思考量を変えても保つ");
    assert_eq!(root.thread_turn_options(&key).effort.as_deref(), Some("low"));
    let saved = serde_json::to_string(&root.sidebar.store).unwrap();
    let mut after = RootView::with_sessions(vec![]);
    after.sidebar.store = serde_json::from_str(&saved).unwrap();
    assert_eq!(after.thread_turn_options(&key).ultracode, Some(true));
}

#[test]
fn favorite_models_stay_in_their_environment_and_are_first_in_their_provider() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    root.open_new_thread().unwrap();
    catalog(
        &mut root,
        "Codex",
        Location::Native,
        vec![
            model("gpt-6", "GPT 6", true),
            model("gpt-6-fast", "GPT 6 Fast", false),
            model("gpt-6-other", "GPT 6 Other", false),
        ],
    );
    root.toggle_composer_menu(ComposerMenu::Model);
    let provider = ProviderId("codex".into());
    root.browse_provider(Some(provider.clone()));
    let mut prefs = ModelPrefs::default();
    prefs
        .favorites
        .push(root.scoped_model(&provider, "gpt-6-fast"));
    prefs.favorites.push(FavoriteModel {
        remote: Some("other-pc".into()),
        ..root.scoped_model(&provider, "gpt-6-other")
    });
    let tabs = root.composer_provider_tabs();
    let ids = |rows: Vec<PickerRow>| {
        rows.into_iter()
            .filter_map(|row| match row {
                PickerRow::Model(row) => Some(row.model.id),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(root.picker_rows(&tabs, &prefs)),
        ["gpt-6-fast", "gpt-6", "gpt-6-other"]
    );
    root.browse_provider(None);
    assert_eq!(ids(root.picker_rows(&tabs, &prefs)), ["gpt-6-fast"]);
}

#[test]
fn recent_models_are_ranked_and_the_recent_tab_filters_to_recent_models() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    root.open_new_thread().unwrap();
    let provider = ProviderId("codex".into());
    catalog(&mut root, "codex", Location::Native, vec![model("a", "A", false), model("b", "B", false)]);
    root.toggle_composer_menu(ComposerMenu::Model);
    root.browse_provider(Some(provider.clone()));
    let a = root.scoped_model(&provider, "a");
    let b = root.scoped_model(&provider, "b");
    let mut prefs = ModelPrefs::default();
    prefs.recent = vec![b, a.clone()];
    root.picker.recent_order = prefs.recent.clone();
    let ids = |rows: Vec<PickerRow>| rows.into_iter().filter_map(|row| match row { PickerRow::Model(row) => Some(row.model.id), _ => None }).collect::<Vec<_>>();
    assert_eq!(ids(root.picker_rows(&root.composer_provider_tabs(), &prefs)), ["b", "a"]);
    root.picker.recent = true;
    assert_eq!(ids(root.picker_rows(&root.composer_provider_tabs(), &prefs)), ["b", "a"]);
    let row = root.picker_rows(&root.composer_provider_tabs(), &prefs).into_iter().find_map(|row| match row {
        PickerRow::Model(row) if row.model.id == "a" => Some(row), _ => None,
    }).unwrap();
    assert!(root.activate_model_row(0, PickerRow::Model(row)));
    assert_eq!(root.frame_data().model_prefs.as_ref().unwrap().1.recent[0], a);
}

#[test]
fn fast_toggle_sets_and_rejects_unsupported_tiers() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    root.open_new_thread().unwrap();
    let mut fast_model = model("gpt", "GPT", true);
    fast_model.service_tiers = vec![CodexSpeed::Priority, CodexSpeed::Ultrafast];
    catalog(&mut root, "codex", Location::Native, vec![fast_model]);
    root.new_thread.provider = Some(ProviderId("codex".into()));
    root.composer.set_model(Some("gpt".into()));
    root.toggle_or_set_fast_speed("").unwrap();
    assert_eq!(root.composer.service_tier, Some(CodexSpeed::Priority));
    assert_eq!(root.fill.status.as_deref(), Some("速度を高速にしました"));
    root.toggle_or_set_fast_speed("off").unwrap();
    assert_eq!(root.composer.service_tier, Some(CodexSpeed::Normal));
    root.toggle_or_set_fast_speed("fast").unwrap();
    assert_eq!(root.composer.service_tier, Some(CodexSpeed::Priority));
    root.toggle_or_set_fast_speed("ultrafast").unwrap();
    assert_eq!(root.composer.service_tier, Some(CodexSpeed::Ultrafast));
    root.dispatch_inner("composer.toggleFast").unwrap();
    assert_eq!(root.composer.service_tier, Some(CodexSpeed::Normal));

    let mut unsupported = RootView::with_sessions(vec![]);
    unsupported.live = fake_live();
    unsupported.open_new_thread().unwrap();
    catalog(&mut unsupported, "codex", Location::Native, vec![model("slow", "Slow", true)]);
    unsupported.new_thread.provider = Some(ProviderId("codex".into()));
    unsupported.composer.set_model(Some("slow".into()));
    let error = unsupported.toggle_or_set_fast_speed("").unwrap_err();
    assert!(error.contains("対応していません"), "{error}");
}

#[test]
fn provider_switch_routes_composer_options_to_the_active_segment() {
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};

    let home = tempfile::tempdir().unwrap();
    let anchor = super::super::super::tests::session("anchor", "会話", TurnStatus::Running);
    let key = ThreadKey::of(&anchor);
    let mut root = RootView::with_sessions(vec![anchor.clone()]);
    root.term_base = Some(home.path().into());
    root.live = fake_live();
    root.list.select(0);

    let mut claude = anchor.clone();
    claude.id.0 = "claude-segment".into();
    claude.agent = AgentKind::Claude;
    let claude_key = ThreadKey::of(&claude);
    root.list.push(claude);
    let segment = |key: &ThreadKey, provider: &str, model: Option<&str>| SwitchSegment {
        key: key.clone(), provider: provider.into(), model: model.map(str::to_owned), started_at: None,
    };
    root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
        anchor: key.clone(),
        segments: vec![segment(&key, "codex", None), segment(&claude_key, "claude", Some("opus"))],
        pending: None,
    });
    root.turn_options.entry(claude_key.clone()).or_default().ultracode = Some(true);
    root.set_ultracode(false);
    assert!(!root.chosen_ultracode());
    assert_eq!(root.thread_turn_options(&key).ultracode, Some(false));
    root.set_ultracode(true);
    assert!(root.chosen_ultracode());
    assert_eq!(root.sidebar.store.threads[&claude_key].ultracode, Some(true));

    let mut codex = anchor;
    codex.id.0 = "codex-segment".into();
    codex.model.model = Some("fast-model".into());
    let codex_key = ThreadKey::of(&codex);
    root.list.push(codex);
    root.provider_switch.store.chains.get_mut(&key).unwrap().segments
        .push(segment(&codex_key, "codex", Some("fast-model")));
    let mut fast_model = model("fast-model", "GPT", true);
    fast_model.service_tiers = vec![CodexSpeed::Priority, CodexSpeed::Ultrafast];
    catalog(&mut root, "codex", Location::Native, vec![fast_model.clone()]);

    root.composer.set_draft("/fast fast");
    root.send_composer().unwrap();
    assert_eq!(root.fill.status.as_deref(), Some("次のターンの速度を高速にしました"));
    assert_eq!(root.thread_turn_options(&key).service_tier, Some(CodexSpeed::Priority));
    let row = ModelRow {
        provider: ProviderId("codex".into()), model: fast_model, favorite: false,
        recent_rank: None, recent_order_rank: None,
    };
    root.pick_speed(0, &row, CodexSpeed::Ultrafast);
    assert_eq!(root.fill.status.as_deref(), Some("次のターンの速度を超高速にしました"));
    assert_eq!(root.chosen_speed(), Some(CodexSpeed::Ultrafast));
    assert_eq!(root.thread_turn_options(&key).service_tier, Some(CodexSpeed::Ultrafast));
    assert_eq!(root.sidebar.store.threads[&codex_key].service_tier, Some(CodexSpeed::Ultrafast));
    assert!(root.sidebar.store.threads.get(&key).is_none_or(|meta| {
        meta.ultracode.is_none() && meta.service_tier.is_none()
    }));
}

#[test]
fn uninstalled_provider_cannot_select_cached_models_at_that_location() {
    let mut root = RootView::with_sessions(Vec::new());
    root.live = fake_live();
    catalog(&mut root, "codex", Location::Native, vec![model("available-model", "Available", true)]);
    root.open_new_thread().unwrap();
    let entry = root.models.entries.iter_mut().find(|entry| entry.provider.eq_ignore_ascii_case("codex")).unwrap();
    entry.state = model_catalog::ModelState::Unavailable;
    entry.failure = Some("not_installed".into());
    root.toggle_composer_menu(ComposerMenu::Model);
    let tabs = root.composer_provider_tabs();
    let codex = tabs.iter().find(|tab| tab.id.as_str() == "codex").unwrap();
    assert_eq!(codex.disabled.as_deref(), Some("この PC には未導入"));
    assert!(root.visible_models(codex, &ModelPrefs::default()).is_empty());
    assert_ne!(adjacent_provider(&tabs, None, true), Some(codex.id.clone()));
    assert!(root.composer_menu_key("ctrl-1"));
    assert_ne!(root.composer_provider(), Some(codex.id.clone()));
}

#[test]
fn wsl_fresh_thread_still_requires_a_folder() {
    let mut root = RootView::with_sessions(Vec::new());
    root.live = fake_live();
    root.open_new_thread().unwrap();
    root.set_fresh_location(None, Location::Wsl { distro: "Ubuntu".into() });
    assert_eq!(root.fresh_start_params().unwrap_err(), "フォルダを選んでください");
}

fn cursor_model(id: &str, name: &str, options: &[(&str, &[&str])], efforts: &[&str]) -> Model {
    use hisyocode_core::providers::model_catalog::{ModelChoice, ModelOption};
    Model {
        efforts: efforts.iter().map(|level| (*level).into()).collect(),
        default_effort: efforts.last().map(|level| (*level).into()),
        options: options.iter().map(|(id, values)| ModelOption {
            id: (*id).into(), name: (*id).into(),
            choices: values.iter().map(|value| ModelChoice { value: (*value).into(), name: (*value).into() }).collect(),
            default: Some(values[0].into()),
        }).collect(),
        ..model(id, name, id == "grok-4.7")
    }
}

#[gpui::test]
fn cursor_model_options_are_picked_in_the_right_column(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        let cursor = ProviderId("cursor".into());
        root.live.providers.push(hisyocode_core::agent::ProviderInfo { id: cursor.clone(), ..root.live.providers[0].clone() });
        root.open_new_thread().unwrap();
        root.new_thread.cwd = "/tmp".into();
        root.new_thread.provider = Some(cursor.clone());
        catalog(&mut root, "cursor", Location::Native, vec![
            cursor_model("grok-4.7", "Grok 4.7", &[("context", &["256k", "500k"]), ("fast", &["true", "false"])], &["low", "high"]),
            cursor_model("composer-2.5", "Composer 2.5", &[("fast", &["true", "false"])], &[]),
        ]);
        // 前の版が保存した ID。
        root.composer.set_model(Some("grok-4.7[context=500k,reasoning_effort=high,fast=true]".into()));
        root.open_model_picker();
        root.picker.tab = Some(cursor);
        root
    });
    cx.simulate_resize(gpui::size(px(1024.), px(900.)));
    view.update(cx, |root, cx| {
        complete_model_picker_fixture(root, ModelPrefs::default());
        assert_eq!(root.current_model_label().as_deref(), Some("Grok 4.7"));
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        let row = root.current_model().unwrap();
        // モデル名、思考量の見出し、2 段、見出し、2 つ、見出し、2 つ。
        assert_eq!([0, 1, 2, 3, 4, 5].map(|index| super::super::picker::setting_child(row, index)), [2, 3, 5, 6, 8, 9]);
    });
    // 思考量 2 段の下に、コンテキスト 2 つ、Fast 2 つ。
    let off = cx.debug_bounds("model-option-5").expect("Fast オフ").center();
    assert!(cx.debug_bounds("model-option-6").is_none());
    cx.simulate_click(off, gpui::Modifiers::default());
    view.update(cx, |root, _| {
        let (_, params) = root.fresh_start_params().unwrap();
        assert_eq!(params.model.as_deref(), Some("grok-4.7[context=500k,fast=false]"));
        assert_eq!(root.fill.prefs.new_thread.as_ref().unwrap().model, params.model);

        // 同じ行を押しても選んだ項目は残り、別のモデルではそのモデルの既定になる。
        let rows = root.current_model_rows();
        let find = |id: &str| rows.iter().position(|row| matches!(row, PickerRow::Model(row) if row.model.id == id)).unwrap();
        let (grok, composer) = (find("grok-4.7"), find("composer-2.5"));
        root.activate_model_row(grok, rows[grok].clone());
        assert_eq!(root.composer.model.as_deref(), Some("grok-4.7[context=500k,fast=false]"));
        root.activate_model_row(composer, rows[composer].clone());
        assert_eq!(root.composer.model.as_deref(), Some("composer-2.5[fast=true]"));

        for key in ["tab", "down", "enter"] { root.handle_key(key).unwrap(); }
        let (_, params) = root.fresh_start_params().unwrap();
        assert_eq!(params.model.as_deref(), Some("composer-2.5[fast=false]"));
        assert_eq!(params.effort, None);
    });
}

#[test]
fn cursor_options_of_a_live_thread_are_saved_and_used_for_the_next_send() {
    let mut session = hisyocode_core::event_replay::session_from_events("cur", None, &[]);
    session.agent = AgentKind::Other("cursor".into());
    session.model.model = Some("grok-4.7[context=256k,fast=true]".into());
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.live = fake_live();
    root.list.select(0);
    let grok = cursor_model("grok-4.7", "Grok 4.7", &[("context", &["256k", "500k"]), ("fast", &["true", "false"])], &["low", "high"]);
    catalog(&mut root, "cursor", Location::Native, vec![grok.clone()]);
    let row = ModelRow {
        provider: ProviderId("cursor".into()), model: grok, favorite: false, recent_rank: None, recent_order_rank: None,
    };
    root.pick_model_setting(0, &row, 3);
    root.pick_model_setting(0, &row, 0);
    let options = root.thread_turn_options(&key);
    assert_eq!(options.model.as_deref(), Some("grok-4.7[context=500k,fast=true]"));
    assert_eq!(options.effort.as_deref(), Some("low"));
    assert_eq!(root.sidebar.store.threads[&key].model_override, options.model);
}
