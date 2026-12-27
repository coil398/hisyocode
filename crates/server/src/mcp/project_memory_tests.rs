use super::*;
use hisyocode_core::agent::{FakeAdapter, FakeScript};

#[test]
fn claude_and_codex_share_memory_only_inside_their_project() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let adapter = |provider: &str| {
        let mut script = FakeScript::new(provider);
        script.provider_id = Some(provider.into());
        Arc::new(FakeAdapter::new(script))
    };
    let supervisor = Supervisor::new(vec![adapter("claude"), adapter("codex")]);
    event_replay::persist_supervised(home.to_owned(), &supervisor);
    let project = agent_projects::create(home, "課題".into(), String::new(), String::new(), vec![]).unwrap();
    let start = |provider: &str, member: bool| {
        let id = supervisor.start(&ProviderId(provider.into()), StartParams {
            project: member.then(|| hisyocode_core::agent::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
            side_session: false, account_profile: None, cwd: home.to_owned(), location: Location::Native,
            additional_folders: Vec::new(), model: None, effort: None,
            permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
            service_tier: None, fork_from_native_id: None,
        }).unwrap();
        let caller = supervisor.mcp_caller(&id).unwrap();
        (id, caller)
    };
    let (claude, author) = start("claude", true);
    let (_, reader) = start("codex", true);
    let (_, outsider) = start("codex", false);
    let auth = crate::mcp::mcp_auth::Authorization::memory();
    let remote: RemoteCall = Arc::new(|_, _, _, _, _| panic!("project memory was forwarded"));
    let invoke = |name: &str, scope, caller, args: Value| {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":format!("hisyocode_project_memory_{name}"),"arguments":args
        }});
        let (status, value) = rpc(Some(&supervisor), home, scope, request.to_string().as_bytes(),
            Some(&remote), crate::mcp::mcp_settings::Context {auth: &auth, sidebar: None, now: std::time::SystemTime::now()}, None, || true, caller).unwrap();
        assert_eq!(status, 200);
        value["result"].clone()
    };
    let read = |args| invoke("read", Scope::Read, Some(reader.as_str()), args);
    assert_eq!(read(json!({}))["structuredContent"]["notes"], json!([]));
    let saved = invoke("save", Scope::Supervised, Some(author.as_str()), json!({
        "title":"  決定\r\n理由  ", "body":"今後のスレッドへの決定", "remote":"another-pc"
    }));
    assert_eq!(saved["isError"], false, "{saved}");
    let id = &saved["structuredContent"]["id"];
    let listed = &read(json!({}))["structuredContent"]["notes"][0];
    assert_eq!(listed["id"], *id);
    assert_eq!(listed["title"], "決定 理由");
    assert!(listed.get("body").is_none());
    let detail = &read(json!({"ids":[id]}))["structuredContent"]["notes"][0];
    assert_eq!(detail["body"], "今後のスレッドへの決定");
    assert_eq!(detail["thread_id"], json!(claude));
    assert!(detail["updated_at"].is_u64());

    for caller in [Some(outsider.as_str()), None] {
        let denied = invoke("read", Scope::Read, caller, json!({"ids":[id]}));
        assert_eq!(denied["isError"], true);
        assert_eq!(denied["content"][0]["text"], PROJECT_MEMORY_CALLER);
    }
    let no_change = invoke("save", Scope::Supervised, Some(reader.as_str()), json!({
        "id":id, "title":"決定 理由", "body":"今後のスレッドへの決定"
    }));
    assert_eq!(no_change["structuredContent"]["id"], *id);
    assert_eq!(memory::load(home, &project.id).unwrap().revision, 1);
    assert_eq!(read(json!({"ids":[id]}))["structuredContent"]["notes"][0]["thread_id"], json!(claude));

    let updated = invoke("save", Scope::Supervised, Some(reader.as_str()), json!({
        "id":id, "title":"決定 理由", "body":"更新した決定"
    }));
    assert_eq!(updated["structuredContent"]["id"], *id);
    assert_eq!(memory::load(home, &project.id).unwrap().revision, 2);
    assert_eq!(read(json!({"ids":[id]}))["structuredContent"]["notes"][0]["body"], "更新した決定");

    assert_eq!(invoke("delete", Scope::Read, Some(reader.as_str()), json!({"id":id}))["isError"], true);
    assert_eq!(invoke("delete", Scope::Supervised, Some(reader.as_str()), json!({"id":id}))["isError"], false);
    assert_eq!(read(json!({}))["structuredContent"]["notes"], json!([]));
    assert_eq!(read(json!({"ids":[id]}))["content"][0]["text"], "記憶が見つかりません");
}
