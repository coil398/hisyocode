use super::*;
use hisyocode_core::agent::{CodexSpeed, PromptPart, TurnOptions};
use std::sync::Mutex;

struct PermissionAdapter {
    provider: ProviderId,
    inner: hisyocode_core::agent::FakeAdapter,
    last_turn_options: Arc<Mutex<TurnOptions>>,
}

impl PermissionAdapter {
    fn new(script: hisyocode_core::agent::FakeScript) -> Self {
        Self {
            provider: ProviderId(script.provider_id.clone().unwrap_or_else(|| "fake".into())),
            inner: hisyocode_core::agent::FakeAdapter::new(script),
            last_turn_options: Arc::default(),
        }
    }
}

impl hisyocode_core::agent::Adapter for PermissionAdapter {
    fn id(&self) -> ProviderId { self.provider.clone() }
    fn capabilities(&self) -> hisyocode_core::agent::Capabilities { self.inner.capabilities() }
    fn probe(&self) -> hisyocode_core::agent::Availability { self.inner.probe() }
    fn start(
        &self,
        params: hisyocode_core::agent::StartParams,
        events: std::sync::mpsc::Sender<AgentEvent>,
    ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError> {
        self.inner.start(params, events)
            .map(|live| Box::new(PermissionLive(live, self.last_turn_options.clone())) as _)
    }
}

struct PermissionLive(Box<dyn hisyocode_core::agent::Live>, Arc<Mutex<TurnOptions>>);

impl hisyocode_core::agent::Live for PermissionLive {
    fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
    fn send(&self, text: &str) -> Result<(), hisyocode_core::agent::AgentError> {
        *self.1.lock().unwrap() = TurnOptions::default();
        self.0.send(text)
    }
    fn send_prompt_with_options(&self, parts: &[PromptPart], options: &TurnOptions) -> Result<(), hisyocode_core::agent::AgentError> {
        *self.1.lock().unwrap() = options.clone();
        self.0.send_prompt(parts)
    }
    fn steer(&self, text: &str) -> Result<(), hisyocode_core::agent::AgentError> { self.0.steer(text) }
    fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> { self.0.interrupt() }
    fn respond(&self, id: &str, decision: hisyocode_core::agent::ApprovalDecision) -> Result<(), hisyocode_core::agent::AgentError> {
        self.0.respond(id, decision)
    }
    fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> { self.0.stop() }
    fn set_permission_mode(&self, _mode: &PermissionMode) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
}

fn codex_supervisor(home: &Path) -> (Supervisor, Arc<PermissionAdapter>) {
    use hisyocode_core::agent::FakeScript;
    let mut script = FakeScript::new("codex-native");
    script.provider_id = Some("codex".into());
    script.model = "reported".into();
    let adapter = Arc::new(PermissionAdapter::new(script));
    let supervisor = Supervisor::new(vec![adapter.clone()]);
    event_replay::persist_supervised(home.to_owned(), &supervisor);
    (supervisor, adapter)
}

fn fixture() -> (tempfile::TempDir, Supervisor) {
    let home = tempfile::tempdir().unwrap();
    let (supervisor, _) = codex_supervisor(home.path());
    (home, supervisor)
}

fn launch_thread(supervisor: &Supervisor, home: &Path, title: Option<&str>) -> String {
    let mut args = json!({"folder":home, "provider":"codex", "permission_mode":"supervised", "prompt":"hello"});
    if let Some(title) = title { args["title"] = json!(title); }
    call(supervisor, home, Scope::Full, "thread_launch", args, || true, None).unwrap()["thread_id"]
        .as_str().unwrap().to_owned()
}

#[test]
fn codex_launch_uses_the_callers_model_and_keeps_explicit_choices() {
    use hisyocode_core::threads::MetaStore;
    let (home, supervisor) = fixture();
    let home = home.path();
    let parent = ThreadId(launch_thread(&supervisor, home, None));
    let (_, params, _) = supervisor.start_meta(&parent).unwrap();
    assert_eq!((params.model, params.effort), (None, None));
    let caller = supervisor.mcp_caller(&parent).unwrap();
    let launch = |mut request: Value| {
        request["folder"] = json!(home);
        request["provider"] = json!("codex");
        request["prompt"] = json!("work");
        let result = call_external(&supervisor, home, Scope::Supervised, "thread_launch", request,
            None, || true, Some(&caller), None).unwrap();
        let id = ThreadId(result["thread_id"].as_str().unwrap().into());
        let (_, params, _) = supervisor.start_meta(&id).unwrap();
        assert_eq!(params.permission_mode, PermissionMode::Supervised);
        (params.model, params.effort)
    };
    // 親にモデルの上書きがなくても、実際に起動したモデルを使う。
    assert_eq!(launch(json!({"effort":"persistent"})), (Some("reported".into()), Some("persistent".into())));
    MetaStore::edit_saved(home, |store| {
        let meta = store.threads.get_mut(&ThreadKey::for_runtime("codex", &parent.0)).unwrap();
        meta.model_override = Some("selected".into());
        meta.effort = Some("persistent".into());
        ((), true)
    }).unwrap();
    assert_eq!(launch(json!({})), (Some("selected".into()), Some("persistent".into())));
    assert_eq!(launch(json!({"parent_thread_id":parent,"effort":"high"})), (Some("selected".into()), Some("high".into())));
    assert_eq!(launch(json!({"model":"other"})), (Some("other".into()), None));
    assert_eq!(launch(json!({"model":"other","effort":"low"})), (Some("other".into()), Some("low".into())));
    supervisor.shutdown();
}

#[test]
fn codex_launch_selection_is_shown_and_sent_without_a_speed_even_after_restart() {
    use hisyocode_core::threads::MetaStore;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let (first, adapter) = codex_supervisor(home);
    let started = call(&first, home, Scope::Full, "thread_launch", json!({
        "folder":home,"provider":"codex","model":"selected","effort":"persistent",
        "permission_mode":"full_access","prompt":"begin"
    }), || true, None).unwrap();
    let id = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
    let key = ThreadKey::for_runtime("codex", &id.0);
    let saved = MetaStore::load(home).unwrap();
    assert_eq!(saved.threads[&key].model_override.as_deref(), Some("selected"));
    assert_eq!(saved.threads[&key].effort.as_deref(), Some("persistent"));
    assert_eq!(saved.threads[&key].service_tier, None);
    let check = |supervisor: &Supervisor, adapter: &PermissionAdapter, model: &str, effort: Option<&str>| {
        let listed = call(supervisor, home, Scope::Read, "thread_list", json!({}), || true, None).unwrap();
        let read = call(supervisor, home, Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
        assert_eq!(listed["threads"][0]["model"], model);
        assert_eq!(read["model"]["model"], model);
        assert_eq!(listed["threads"][0]["effort"], json!(effort));
        assert_eq!(read["effort"], json!(effort));
        call(supervisor, home, Scope::Full, "thread_send", json!({"thread_id":id,"prompt":"continue"}), || true, None).unwrap();
        let sent = adapter.last_turn_options.lock().unwrap();
        assert_eq!(sent.model.as_deref(), Some(model));
        assert_eq!(sent.effort.as_deref(), effort);
        assert_eq!(sent.service_tier, None);
    };
    check(&first, &adapter, "selected", Some("persistent"));
    first.shutdown();
    let (after, adapter) = codex_supervisor(home);
    check(&after, &adapter, "selected", Some("persistent"));
    let (_, params, _) = after.start_meta(&id).unwrap();
    assert_eq!(params.resume_native_id.as_deref(), Some("codex-native"));
    assert_eq!(params.permission_mode, PermissionMode::FullAccess);
    assert_eq!(params.model.as_deref(), Some("selected"));
    assert_eq!(params.effort.as_deref(), Some("persistent"));
    MetaStore::edit_saved(home, |store| {
        let meta = store.threads.get_mut(&key).unwrap();
        meta.model_override = Some("switched".into());
        meta.effort = None;
        ((), true)
    }).unwrap();
    check(&after, &adapter, "switched", None);
    after.shutdown();
}

fn assert_mcp_send_uses_saved_codex_speed(resume: bool) {
    use hisyocode_core::threads::MetaStore;
    let home = tempfile::tempdir().unwrap();
    let (first, adapter) = codex_supervisor(home.path());
    let id = ThreadId(launch_thread(&first, home.path(), None));
    let key = ThreadKey::for_runtime("codex", id.as_str());
    let reset_speed = || {
        MetaStore::edit_saved(home.path(), |store| {
            let meta = store.threads.get_mut(&key).unwrap();
            meta.model_override = Some("codex-selected".into());
            meta.effort = Some("persistent".into());
            meta.service_tier = None;
            ((), true)
        }).unwrap();
    };
    reset_speed();
    let (supervisor, adapter) = if resume {
        first.shutdown();
        codex_supervisor(home.path())
    } else {
        (first, adapter)
    };
    call(&supervisor, home.path(), Scope::Supervised, "thread_set_speed",
        json!({"thread_id":id,"speed":"priority"}), || true, None).unwrap();
    let send = || {
        call(&supervisor, home.path(), Scope::Full, "thread_send",
            json!({"thread_id":id,"prompt":"続き"}), || true, None).unwrap();
    };
    send();
    if resume {
        let (_, params, _) = supervisor.start_meta(&id).unwrap();
        assert_eq!(params.resume_native_id.as_deref(), Some("codex-native"));
        assert_eq!(params.service_tier, Some(CodexSpeed::Priority));
        assert_eq!(params.model.as_deref(), Some("codex-selected"));
        assert_eq!(params.effort.as_deref(), Some("persistent"));
    }
    let sent = adapter.last_turn_options.lock().unwrap().clone();
    assert_eq!(sent.service_tier, Some(CodexSpeed::Priority));
    assert_eq!(sent.model.as_deref(), Some("codex-selected"));
    assert_eq!(sent.effort.as_deref(), Some("persistent"));
    let args = json!({"thread_id":id,"speed":"normal"});
    assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read","tool":"thread_set_speed","arguments":args}),
        || true, None).unwrap_err(), "権限がありません");
    let updated = call(&supervisor, home.path(), Scope::Supervised, "thread_set_speed", args, || true, None).unwrap();
    assert_eq!(updated, json!({"thread_id":id,"speed":"normal"}));
    let saved = MetaStore::load(home.path()).unwrap();
    assert_eq!(saved.threads[&key].model_override.as_deref(), Some("codex-selected"));
    assert_eq!(saved.threads[&key].effort.as_deref(), Some("persistent"));
    let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
    assert_eq!(listed["threads"][0]["speed"], "normal");
    let read = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(read["speed"], "normal");
    send();
    assert_eq!(adapter.last_turn_options.lock().unwrap().service_tier, Some(CodexSpeed::Normal));
    reset_speed();
    send();
    assert_eq!(*adapter.last_turn_options.lock().unwrap(), TurnOptions {
        model: Some("codex-selected".into()), effort: Some("persistent".into()), ..Default::default()
    });
    supervisor.shutdown();
}

#[test]
fn mcp_send_uses_saved_speed_for_a_live_codex_thread() {
    assert_mcp_send_uses_saved_codex_speed(false);
}

#[test]
fn mcp_send_uses_saved_speed_for_a_stopped_codex_thread() {
    assert_mcp_send_uses_saved_codex_speed(true);
}

#[test]
fn mcp_thread_rename_tool_is_supervised_and_requires_thread_id_and_title() {
    assert_eq!(TOOLS.iter().find(|tool| tool.name == "thread_rename").unwrap().scope, Scope::Supervised);
    assert_eq!(schema("thread_rename")["required"], json!(["thread_id", "title"]));
    assert_eq!(schema("thread_rename")["properties"]["title"]["maxLength"], 200);
}

#[test]
fn full_send_repairs_a_live_runtime_that_lost_its_saved_mode() {
    let (home, supervisor) = fixture();
    let id = ThreadId(launch_thread(&supervisor, home.path(), None));
    call(&supervisor, home.path(), Scope::Full, "thread_set_permission",
        json!({"thread_id":id,"permission_mode":"auto_review"}), || true, None).unwrap();
    supervisor.set_permission_mode(&id, &PermissionMode::Supervised).unwrap();
    let mode = || supervisor.start_meta(&id).unwrap().1.permission_mode;
    assert_eq!(mode(), PermissionMode::Supervised);
    let send = |scope| call(&supervisor, home.path(), scope, "thread_send", json!({"thread_id":id,"prompt":"続き"}), || true, None);
    assert!(send(Scope::Supervised).is_err());
    assert_eq!(mode(), PermissionMode::Supervised);
    send(Scope::Full).unwrap();
    assert_eq!(mode(), PermissionMode::AutoReview);
    supervisor.shutdown();
}

#[test]
fn mcp_thread_set_permission_is_registered_and_checks_scope_and_arguments() {
    assert_eq!(TOOLS.iter().find(|tool| tool.name == "thread_set_permission").unwrap().scope, Scope::Supervised);
    assert_eq!(schema("thread_set_permission")["required"], json!(["thread_id", "permission_mode"]));
    let (home, supervisor) = fixture();
    let id = launch_thread(&supervisor, home.path(), None);
    let args = json!({"thread_id":id,"permission_mode":"supervised"});
    assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read","tool":"thread_set_permission","arguments":args.clone()}), || true, None).unwrap_err(), "権限がありません");
    assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", json!({"thread_id":id}), || true, None).unwrap_err(), "引数を確認してください: missing field `permission_mode`");
    let result = call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", args, || true, None).unwrap();
    assert_eq!(result["permission_mode"], "supervised");
    supervisor.shutdown();
}

#[test]
fn mcp_thread_set_permission_applies_to_live_claude_even_when_saved_mode_matches() {
    use hisyocode_core::agent::FakeScript;
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![Arc::new(PermissionAdapter::new(script))]);
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let id = call(&supervisor, home.path(), Scope::Full, "thread_launch", json!({
        "folder":home.path(), "provider":"claude", "permission_mode":"auto", "prompt":"hello"
    }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
    let key = ThreadKey(format!("claude/{id}"));
    let set_full_access = || call(&supervisor, home.path(), Scope::Full, "thread_set_permission", json!({
        "thread_id":id, "permission_mode":"full_access"
    }), || true, None).unwrap();

    let result = set_full_access();
    let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(store.threads[&key].permission_mode, Some(PermissionMode::FullAccess));
    assert_eq!(supervisor.start_meta(&ThreadId(id.clone())).unwrap().1.permission_mode, PermissionMode::FullAccess);
    assert_eq!(result["permission_mode"], "full_access");
    assert_eq!(result["applied_live"], true);

    supervisor.set_permission_mode(&ThreadId(id.clone()), &PermissionMode::Auto).unwrap();
    assert_eq!(supervisor.start_meta(&ThreadId(id.clone())).unwrap().1.permission_mode, PermissionMode::Auto);
    let result = set_full_access();
    assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].permission_mode, Some(PermissionMode::FullAccess));
    assert_eq!(supervisor.start_meta(&ThreadId(id)).unwrap().1.permission_mode, PermissionMode::FullAccess);
    assert_eq!(result["permission_mode"], "full_access");
    assert_eq!(result["applied_live"], true);
    supervisor.shutdown();
}

#[test]
fn mcp_thread_set_permission_saves_while_stopped_and_full_send_resumes_with_selection() {
    use hisyocode_core::agent::FakeScript;
    let home = tempfile::tempdir().unwrap();
    let make_supervisor = || {
        let mut script = FakeScript::new("native");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(PermissionAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        supervisor
    };
    let first = make_supervisor();
    let id = call(&first, home.path(), Scope::Full, "thread_launch", json!({
        "folder":home.path(), "provider":"claude", "permission_mode":"auto", "prompt":"before"
    }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
    first.shutdown();
    let mut meta = event_replay::load_meta(home.path(), &id).unwrap();
    meta.native_session_id = Some("resume-fixture".into());
    event_replay::save_meta(home.path(), &meta).unwrap();

    let supervisor = make_supervisor();
    let result = call(&supervisor, home.path(), Scope::Full, "thread_set_permission", json!({
        "thread_id":id, "permission_mode":"full_access"
    }), || true, None).unwrap();
    let key = ThreadKey(format!("claude/{id}"));
    assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].permission_mode, Some(PermissionMode::FullAccess));
    assert_eq!(result["permission_mode"], "full_access");
    assert_eq!(result["applied_live"], false);
    call(&supervisor, home.path(), Scope::Full, "thread_send", json!({"thread_id":id,"prompt":"after"}), || true, None).unwrap();
    assert_eq!(supervisor.start_meta(&ThreadId(id)).unwrap().1.permission_mode, PermissionMode::FullAccess);
    supervisor.shutdown();
}

#[test]
fn mcp_thread_set_permission_enforces_modes_and_provider_support() {
    let (home, supervisor) = fixture();
    let target = launch_thread(&supervisor, home.path(), None);
    let caller = launch_thread(&supervisor, home.path(), None);
    let caller_key = supervisor.mcp_caller(&ThreadId(caller)).unwrap();
    let target_key = ThreadKey(format!("codex/{target}"));
    let full = json!({"thread_id":target,"permission_mode":"full_access"});
    assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", full.clone(), || true, None).unwrap_err(), "この承認方法には「すべて許可」権限が必要です");
    assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&target_key].permission_mode, Some(PermissionMode::Supervised));
    assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", full.clone(), || true, Some(&caller_key)).unwrap_err(), "この承認方法（確認なし）は、このスレッド（毎回確認）より広いため使えません");
    let same = json!({"thread_id":target,"permission_mode":"supervised"});
    assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", same, || true, Some(&caller_key)).is_ok());
    let mut claude_script = hisyocode_core::agent::FakeScript::new("native");
    claude_script.provider_id = Some("claude".into());
    let claude = Supervisor::new(vec![Arc::new(PermissionAdapter::new(claude_script))]);
    let claude_id = call(&claude, home.path(), Scope::Full, "thread_launch", json!({"folder":home.path(),"provider":"claude","permission_mode":"supervised","prompt":"hello"}), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
    let bad = json!({"thread_id":claude_id,"permission_mode":"auto_review"});
    assert_eq!(call(&claude, home.path(), Scope::Full, "thread_set_permission", bad, || true, None).unwrap_err(), "このスレッドでは選べない承認方法です");
    assert!(call(&supervisor, home.path(), Scope::Full, "thread_set_permission", json!({"thread_id":"h-missing","permission_mode":"supervised"}), || true, None).is_err());
    supervisor.shutdown();
    claude.shutdown();
}

#[test]
fn mcp_thread_set_permission_allows_callers_auto_mode_and_rejects_full_access() {
    use hisyocode_core::agent::FakeScript;
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![Arc::new(PermissionAdapter::new(script))]);
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let launch_auto = || call(&supervisor, home.path(), Scope::Full, "thread_launch", json!({
        "folder":home.path(), "provider":"claude", "permission_mode":"auto", "prompt":"hello"
    }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
    let caller = launch_auto();
    let target = launch_auto();
    let caller_key = supervisor.mcp_caller(&ThreadId(caller)).unwrap();
    let args = json!({"thread_id":target,"permission_mode":"auto"});
    let result = call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", args, || true, Some(&caller_key)).unwrap();
    assert_eq!(result["permission_mode"], "auto");
    assert_eq!(result["applied_live"], true);
    let denied = call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", json!({
        "thread_id":target,"permission_mode":"full_access"
    }), || true, Some(&caller_key)).unwrap_err();
    assert_eq!(denied, "この承認方法（確認なし）は、このスレッド（自動判定）より広いため使えません");
    assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&ThreadKey(format!("claude/{target}"))].permission_mode, Some(PermissionMode::Auto));
    supervisor.shutdown();
}

#[test]
fn mcp_thread_rename_updates_list_read_and_saved_title_and_validates_input() {
    let (home, supervisor) = fixture();
    let id = launch_thread(&supervisor, home.path(), None);
    let key = ThreadKey(format!("codex/{id}"));
    let args = json!({"thread_id":id,"title":"  新しい題  "});
    assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read","tool":"thread_rename","arguments":args}), || true, None).unwrap_err(), "権限がありません");
    let result = call(&supervisor, home.path(), Scope::Supervised, "thread_rename", args, || true, None).unwrap();
    assert_eq!(result, json!({"thread_id":id,"title":"新しい題"}));
    let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
    assert!(listed["threads"].as_array().unwrap().iter().any(|row| row["thread_id"] == id && row["title"] == "新しい題"));
    let read = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(read["title"], "新しい題");
    assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].title.as_deref(), Some("新しい題"));
    assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_rename", json!({"thread_id":id,"title":"  "}), || true, None).unwrap_err(), "タイトルを入力してください");
    assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].title.as_deref(), Some("新しい題"));
    assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_rename", json!({"thread_id":"h-missing","title":"題"}), || true, None).is_err());
    supervisor.shutdown();
}

#[test]
fn mcp_launch_title_is_saved_and_blank_or_missing_title_is_ignored() {
    let (home, supervisor) = fixture();
    let titled = launch_thread(&supervisor, home.path(), Some("指定タイトル"));
    let blank = launch_thread(&supervisor, home.path(), Some("  \n "));
    let omitted = launch_thread(&supervisor, home.path(), None);
    let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
    assert!(listed["threads"].as_array().unwrap().iter().any(|row| row["thread_id"] == titled && row["title"] == "指定タイトル"));
    let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(store.threads[&ThreadKey(format!("codex/{titled}"))].title.as_deref(), Some("指定タイトル"));
    for id in [blank, omitted] {
        let meta = &store.threads[&ThreadKey(format!("codex/{id}"))];
        assert_eq!(meta.title, None);
        assert_eq!(meta.permission_mode, Some(PermissionMode::Supervised));
    }
    assert_eq!(store.threads[&ThreadKey(format!("codex/{titled}"))].permission_mode, Some(PermissionMode::Supervised));
    supervisor.shutdown();
}
