use super::{agy, session_hooks, session_prompts, FolderListing, Location, ProjectFile, ProjectFileListing, SessionHooks, WorkerResult};
use crate::backend::MemoryBackend;
use crate::{Loopback, RpcRequest};
use base64::{engine::general_purpose::STANDARD, Engine};
use hisyocode_core::agent::{
    AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule, FakeScript, RateLimitSnapshot,
    RateWindow, Supervisor,
};
use hisyocode_core::remote::transfer;
use serde_json::{json, Value};
use std::{fs, path::Path};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn request(id: &str, method: &str, body: Value) -> RpcRequest {
    RpcRequest {
        id: id.into(),
        method: method.into(),
        body,
    }
}

#[test]
fn transfer_git_rpc_summarizes_changes_and_only_deletes_new_branches() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let sub = repo.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let git = |args: &[&str]| {
        let output = hisyocode_core::sys::cmd("git").current_dir(&repo).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    git(&["init", "-b", "main"]);
    git(&["config", "core.hooksPath", ".git/hooks"]);
    git(&["config", "commit.gpgsign", "false"]);
    fs::write(repo.join("tracked"), "base\n").unwrap();
    fs::write(sub.join("kept"), "subfolder\n").unwrap();
    git(&["add", "tracked", "sub/kept"]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "initial"]);
    git(&["branch", "existing"]);
    fs::write(repo.join("tracked"), "changed\n").unwrap();
    fs::File::create(sub.join("large")).unwrap()
        .set_len(hisyocode_core::remote::transfer::MAX_TRANSFER_BYTES as u64 + 1).unwrap();
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    let call = |mut body: Value| {
        body["project"] = json!({"cwd": sub, "location": Location::Native});
        super::linked_git_in(Some(&supervisor), request("git", "agent.projectGit", body), temp.path())
    };

    let summary = call(json!({"op": "changesSummary"}));
    assert_eq!(summary.error, None);
    let summary = summary.body.unwrap();
    assert_eq!(summary["tracked_count"], 1);
    assert_eq!(summary["untracked_count"], 1);
    assert_eq!(summary["skipped_entries"], json!([]));
    assert_eq!(summary["base_branch"], "main");
    let same_tree = call(json!({"op": "sameWorkingTree", "other": {"cwd": repo, "location": Location::Native}}));
    assert_eq!(same_tree.body, Some(json!(true)));

    let (existing, _, _) = hisyocode_core::agent::delegate::prepare_worktree_in_checked(
        &temp.path().join(".hisyocode"), &Location::Native, &repo, "existing", Some("protected".into()), None,
    ).unwrap();
    let reused = call(json!({"op": "createWorktree", "branch": "protected", "title": "transfer"}));
    assert_eq!(reused.error, None);
    assert_eq!(reused.body.unwrap()["created"], false);
    let attempted = call(json!({"op": "cleanupWorktree", "path": existing, "deleteBranch": null}));
    assert!(attempted.error.unwrap().contains("今回作成した worktree"));
    assert!(existing.is_dir());

    let created = call(json!({"op": "createWorktree", "branch": "started", "title": "transfer"}));
    let started_tree: hisyocode_core::remote::transfer::CreatedWorktree = serde_json::from_value(created.body.unwrap()).unwrap();
    assert_eq!(started_tree.cwd, started_tree.worktree_root.join("sub"));
    let started = super::start(&supervisor, "start".into(), json!({
        "provider": "fake", "cwd": started_tree.cwd, "location": Location::Native
    }), false);
    assert_eq!(started.error, None);
    let cleanup = call(json!({"op": "cleanupWorktree", "path": started_tree.worktree_root}));
    assert!(cleanup.error.unwrap().contains("今回作成した worktree"));
    assert!(started_tree.cwd.is_dir());

    for (branch, branch_created) in [("new", true), ("existing", false)] {
        let created = call(json!({"op": "createWorktree", "branch": branch, "title": "transfer"}));
        assert_eq!(created.error, None);
        let tree: hisyocode_core::remote::transfer::CreatedWorktree = serde_json::from_value(created.body.unwrap()).unwrap();
        assert_eq!(tree.branch_created, branch_created);
        let attempted = call(json!({"op": "cleanupWorktree", "path": tree.worktree_root, "deleteBranch": "main"}));
        assert!(attempted.error.is_some());
        if !branch_created {
            let protected = call(json!({"op": "cleanupWorktree", "path": tree.worktree_root, "deleteBranch": branch}));
            assert!(protected.error.is_some());
            assert!(tree.worktree_root.is_dir());
        }
        let cleanup = call(json!({
            "op": "cleanupWorktree", "path": tree.worktree_root,
            "deleteBranch": branch_created.then_some(branch),
        }));
        assert_eq!(cleanup.error, None);
        assert!(!tree.worktree_root.is_dir());
        assert_eq!(!git(&["branch", "--list", branch]).is_empty(), !branch_created);
    }

    fs::remove_file(sub.join("large")).unwrap();
    let new_subdir = sub.join("new-app");
    fs::create_dir(&new_subdir).unwrap();
    fs::write(new_subdir.join("file"), "transferred").unwrap();
    let call_at = |cwd: &Path, mut body: Value| {
        body["project"] = json!({"cwd": cwd, "location": Location::Native});
        super::linked_git_in(Some(&supervisor), request("git", "agent.projectGit", body), temp.path())
    };
    let changes = call_at(&new_subdir, json!({"op": "captureChanges"}));
    assert_eq!(changes.error, None);
    let created = call_at(&new_subdir, json!({
        "op": "createWorktree", "title": "transfer", "branch": "new-app"
    }));
    assert_eq!(created.error, None);
    let tree: transfer::CreatedWorktree = serde_json::from_value(created.body.unwrap()).unwrap();
    assert_eq!(tree.relative_subdir.as_deref(), Some("sub/new-app"));
    assert_eq!(tree.cwd, tree.worktree_root);
    let applied = call_at(&tree.worktree_root, json!({
        "op": "applyChanges", "changes": changes.body.unwrap(), "resolveSubdir": tree.relative_subdir
    }));
    assert_eq!(applied.error, None);
    let report: transfer::ApplyChangesReport = serde_json::from_value(applied.body.unwrap()).unwrap();
    let cwd = tree.worktree_root.join("sub/new-app");
    assert_eq!(report.resolved_cwd.as_deref(), Some(cwd.as_path()));
    assert_eq!(fs::read(cwd.join("file")).unwrap(), b"transferred");
}

fn script() -> FakeScript {
    let mut script = FakeScript::new("native-1");
    script.after_start = vec![AgentEvent::RateLimits {
        snapshot: RateLimitSnapshot {
            windows: vec![RateWindow {
                label: "5h".into(),
                used_percent: 40.0,
                window_minutes: Some(300),
                resets_at_ms: None,
            }],
            plan: Some("plus".into()),
        },
    }];
    script.rules.push(FakeRule {
        text: "hello".into(),
        events: vec![
            AgentEvent::Approval {
                request: ApprovalRequest {
                    id: "ap-1".into(),
                    turn_id: "t1".into(),
                    item_id: None,
                    kind: ApprovalKind::Command {
                        command: "ls".into(),
                        cwd: "/tmp/example".into(),
                    },
                    detail: Some("ls".into()), reason: None, diff: None,
                },
            },
        ],
    });
    script
}

fn loopback() -> Loopback<MemoryBackend> {
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    Loopback::new(MemoryBackend::with_supervisor(supervisor))
}

fn remote_panel_thread(provider: &str, cwd: &Path, native: &str) -> (Loopback<MemoryBackend>, String) {
    let mut script = FakeScript::new(native);
    script.provider_id = Some(provider.into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let mut rpc = Loopback::new(MemoryBackend::with_supervisor(supervisor));
    let started = rpc.call(request("start", "agent.start", json!({"provider": provider, "cwd": cwd})));
    assert_eq!(started.error, None);
    let thread = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
    assert_eq!(wait_native(&mut rpc, &thread)["nativeSessionId"], native);
    (rpc, thread)
}

#[test]
fn threads_pin_saves_managed_native_id_under_host_key() {
    let _isolated = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let native = "managed-native";
    let (mut rpc, thread) = remote_panel_thread("codex", &home, native);
    rpc.backend_mut().phone_home = Some(home);
    let session = crate::backend::fixture_session(native, "Managed", hisyocode_core::session::AgentKind::Codex);
    rpc.backend_mut().insert_session(session);
    let host_key = format!("codex/{thread}");

    let sections = rpc.call(request("list", "threads.list", json!({}))).body.unwrap();
    assert_eq!(sections["sections"]["active"][0]["key"], host_key);
    assert_eq!(sections["sections"]["active"][0]["id"], native);
    let pin = rpc.call(request("pin", "threads.pin", json!({"key": "codex/managed-native"})));
    assert_eq!(pin.error, None);
    assert_eq!(pin.body.unwrap()["undo"]["key"], host_key);
    let stored = rpc.backend().threads();
    assert_eq!(stored.threads.len(), 1);
    assert_eq!(stored.threads[&hisyocode_core::threads::ThreadKey(host_key.clone())].pin, Some(0));

    let sections = rpc.call(request("list", "threads.list", json!({}))).body.unwrap();
    assert_eq!(sections["sections"]["pinned"][0]["key"], host_key);
    assert_eq!(sections["sections"]["pinned"][0]["pin"], 0);
    let agents = rpc.call(request("agents", "agent.list", json!({}))).body.unwrap();
    assert_eq!(agents[0]["sidebar"]["key"], host_key);
    assert_eq!(agents[0]["sidebar"]["pin"], 0);

    let unpin = rpc.call(request("unpin", "threads.unpin", json!({"key": host_key})));
    assert_eq!(unpin.error, None);
    let sections = rpc.call(request("list", "threads.list", json!({}))).body.unwrap();
    assert_eq!(sections["sections"]["pinned"], json!([]));
}

#[test]
fn remote_folders_browse_the_host_tree() {
    let root = std::env::temp_dir().join(format!("hisyocode-folders-{}", uuid::Uuid::new_v4()));
    let project = root.join("project");
    fs::create_dir_all(project.join(".git")).unwrap();
    fs::write(root.join("file.txt"), "not a folder").unwrap();
    let mut rpc = loopback();
    let mut browse = |path: &Path| -> Option<FolderListing> {
        let response = rpc.call(request("folders", "agent.folders", json!({
            "path": path, "location": Location::Native,
        })));
        assert_eq!(response.error, None);
        serde_json::from_value(response.body.unwrap()).unwrap()
    };
    let listing = browse(&root).unwrap();
    let child = &listing.rows[1];
    assert_eq!(child.name, "project");
    assert!(child.git);
    assert_eq!(listing.rows.len(), 2);
    let listing = browse(Path::new(&child.path)).unwrap();
    assert_eq!(listing.rows[0].name, "..");
    assert_eq!(Path::new(&listing.rows[0].path).canonicalize().unwrap(), root.canonicalize().unwrap());
    assert_eq!(listing.breadcrumbs.last().unwrap().1, listing.path);
    assert!(browse(&root.join("file.txt")).is_none());
    assert!(browse(Path::new("relative")).is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_project_files_are_scoped_to_the_thread_cwd() {
    let base = std::env::temp_dir().join(format!("hisyocode-files-{}", uuid::Uuid::new_v4()));
    let project = base.join("project");
    let sibling = base.join("project-backup");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let file = project.join("src/hello.rs");
    let contents = "fn main() {\n    println!(\"こんにちは\");\n}\n";
    fs::write(&file, contents).unwrap();
    fs::write(sibling.join("other.rs"), "outside").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&sibling, project.join("escape")).unwrap();
        std::os::unix::fs::symlink(sibling.join("other.rs"), project.join("other.rs")).unwrap();
    }
    let (mut rpc, thread) = remote_panel_thread("fake", &project, "remote-project-files");
    let listed = rpc.call(request("list", "agent.projectFiles", json!({
        "threadId": thread, "directories": ["", "src", "../project-backup", "escape"], "search": true,
    })));
    assert_eq!(listed.error, None);
    let listed: ProjectFileListing = serde_json::from_value(listed.body.unwrap()).unwrap();
    assert_eq!(Path::new(&listed.root).canonicalize().unwrap(), project.canonicalize().unwrap());
    assert!(listed.listings[0].as_ref().unwrap().iter().any(|row| row.path == "src" && row.directory));
    assert_eq!(listed.listings[1].as_ref().unwrap()[0].path, "src/hello.rs");
    assert!(listed.listings[2..].iter().all(Result::is_err));
    let index = listed.index.unwrap();
    assert!(index.files.iter().any(|path| path == "src/hello.rs"));
    assert!(!index.files.iter().any(|path| path.starts_with("escape/")));

    let mut read = |path: &Path| rpc.call(request("read", "agent.projectFile", json!({
        "threadId": thread, "path": path,
    })));
    for path in [Path::new("src/hello.rs"), &file] {
        let response = read(path);
        assert_eq!(response.error, None);
        let opened: ProjectFile = serde_json::from_value(response.body.unwrap()).unwrap();
        assert_eq!(opened.path.canonicalize().unwrap(), file.canonicalize().unwrap());
        assert_eq!(opened.text, contents);
    }
    for (name, contents) in [("report.csv", "Name,Count\r\nMay,42\r\n"), ("report.tsv", "Name\tCount\nMay\t42\n")] {
        fs::write(project.join(name), contents).unwrap();
        let response = read(Path::new(name));
        assert_eq!(response.error, None);
        let opened: ProjectFile = serde_json::from_value(response.body.unwrap()).unwrap();
        assert_eq!(opened.text, contents);
        assert!(!opened.html);
    }
    for path in [Path::new("../project-backup/other.rs"), &sibling.join("other.rs")] {
        assert_eq!(read(path).error.as_deref(), Some("作業フォルダの外は開けません"));
    }
    #[cfg(unix)]
    for path in ["other.rs", "escape/other.rs"] {
        assert_eq!(read(Path::new(path)).error.as_deref(), Some("作業フォルダの外は開けません"));
    }
    drop(rpc);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn remote_panel_reads_grok_rules() {
    let root = std::env::temp_dir().join(format!("hisyocode-grok-rules-{}", uuid::Uuid::new_v4()));
    let rules = root.join(".grok/rules");
    fs::create_dir_all(&rules).unwrap();
    let path = rules.join("project.md");
    fs::write(&path, "Project rule").unwrap();
    let (mut rpc, thread) = remote_panel_thread("grok", &root, "remote-grok");
    let response = rpc.call(request("prompts", "agent.sessionPrompts", json!({"threadId": thread})));
    assert_eq!(response.error, None);
    let prompts: session_prompts::Prompts = serde_json::from_value(response.body.unwrap()).unwrap();
    assert!(prompts.instructions.iter().any(|file| Path::new(&file.source) == path && &*file.text == "Project rule"));
    assert!(prompts.turns.is_empty());
    drop(rpc);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_panel_reads_project_mcp_configuration() {
    use hisyocode_core::mcp_selection::{SessionServer, Source};

    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join(".mcp.json"),
        r#"{"mcpServers":{"fixture-mcp":{"command":"fixture"}}}"#).unwrap();
    let (mut rpc, thread) = remote_panel_thread("claude", project.path(), "remote-mcp");
    let response = rpc.call(request("mcp", "agent.sessionMcp", json!({"threadId": thread})));
    assert_eq!(response.error, None);
    let rows: Vec<SessionServer> = serde_json::from_value(response.body.unwrap()).unwrap();
    assert!(rows.iter().any(|row| row.server.source == Source::Project && row.server.name == "fixture-mcp"));

    // 名前付きアカウントで動くスレッドは、そのアカウントの設定を返す。
    let _isolated = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let account = home.join(".hisyocode/claude-profiles/work");
    fs::create_dir_all(&account).unwrap();
    fs::write(account.join(".claude.json"), r#"{"mcpServers":{"work-mcp":{"command":"fixture"}}}"#).unwrap();
    hisyocode_core::providers::account_profiles::remember_claude(&home, &Location::Native, Some("work")).unwrap();
    let (mut rpc, thread) = remote_panel_thread("claude", project.path(), "remote-mcp-work");
    let response = rpc.call(request("mcp", "agent.sessionMcp", json!({"threadId": thread})));
    assert_eq!(response.error, None);
    let rows: Vec<SessionServer> = serde_json::from_value(response.body.unwrap()).unwrap();
    assert!(rows.iter().any(|row| row.server.name == "work-mcp"));
}

#[test]
fn remote_panel_reads_project_hooks_and_recorded_prompts() {
    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let native = uuid::Uuid::new_v4().to_string();
    let cwd = home.join(format!("panel-project-{native}"));
    let transcript_dir = std::env::var_os("CLAUDE_CONFIG_DIR").map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".claude")).join("projects").join(&native);
    fs::create_dir_all(&transcript_dir).unwrap();
    fs::create_dir_all(cwd.join(".claude")).unwrap();
    fs::write(
        cwd.join(".claude/settings.json"),
        r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"bash ./guard.sh","timeout":3}]}]}}"#,
    ).unwrap();
    fs::write(cwd.join("guard.sh"), "#!/bin/bash\n# Check the project\nexit 0\n").unwrap();
    fs::write(cwd.join("CLAUDE.md"), "Project instructions").unwrap();
    fs::write(
        transcript_dir.join(format!("{native}.jsonl")),
        concat!(
            r#"{"type":"user","message":{"role":"user","content":"typed question"}}"#, "\n",
            r#"{"type":"system","subtype":"hook_response","hook_event":"UserPromptSubmit","exit_code":0,"stdout":"{\"hookSpecificOutput\":{\"additionalContext\":\"recorded context\",\"hookEventName\":\"UserPromptSubmit\"}}"}"#, "\n",
        )
    ).unwrap();
    let (mut rpc, thread) = remote_panel_thread("claude", &cwd, &native);

    let response = rpc.call(request("hooks", "agent.sessionHooks", json!({"threadId": thread})));
    assert_eq!(response.error, None);
    let configuration: SessionHooks = serde_json::from_value(response.body.unwrap()).unwrap();
    let entry = configuration.hooks.iter().find(|entry| entry.hook.scope == session_hooks::Scope::Project).unwrap();
    assert_eq!(entry.hook.source, cwd.join(".claude/settings.json"));
    assert_eq!(entry.hook.matcher.as_deref(), Some("Bash"));
    assert_eq!(entry.hook.timeout, Some(3.into()));
    assert_eq!(entry.description.as_deref(), Some("Check the project"));

    let response = rpc.call(request("prompts", "agent.sessionPrompts", json!({"threadId": thread})));
    assert_eq!(response.error, None);
    let prompts: session_prompts::Prompts = serde_json::from_value(response.body.unwrap()).unwrap();
    assert!(prompts.instructions.iter().any(|file| &*file.text == "Project instructions"));
    assert!(prompts.turns.iter().flat_map(|turn| &turn.context).any(|prompt| {
        matches!(prompt, session_prompts::InjectedPrompt::Hook(context)
            if context.event == "UserPromptSubmit" && context.text == "recorded context")
    }));
    assert!(rpc.call(request("missing", "agent.sessionHooks", json!({"threadId": native}))).error.is_some());
    fs::remove_dir_all(transcript_dir).unwrap();
}

#[test]
fn remote_panel_worker_matches_the_local_reader() {
    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let native = uuid::Uuid::new_v4().to_string();
    let logs = home.join(".gemini/antigravity-cli/brain").join(&native).join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(
        logs.join("transcript.jsonl"),
        concat!(
            r#"{"step_index":0,"type":"PLANNER_RESPONSE","created_at":"2026-11-29T10:00:02Z","model":"gemini-pro-orchestrator-neon","tool_calls":[{"name":"exit_plan_mode","args":{"plan":"\"Run the tests\""}}]}"#, "\n",
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-29T10:00:10Z","model":"gemini-flash-worker-agy","input_tokens":20,"cache_read_tokens":30,"output_tokens":5,"tool_calls":[{"name":"update_steps","args":{"steps":"[{\"status\":\"done\",\"title\":\"Run the tests\"}]"}}]}"#, "\n",
        )
    ).unwrap();
    let (mut rpc, thread) = remote_panel_thread("agy", &home, &native);
    let response = rpc.call(request("worker", "agent.agyWorker", json!({"threadId": thread})));
    assert_eq!(response.error, None);
    let worker = serde_json::from_value::<WorkerResult>(response.body.unwrap()).unwrap().unwrap().unwrap();
    let local = agy::Reader::open(&home, &Location::Native, &native).unwrap().read_worker().unwrap().unwrap();
    assert_eq!(worker, local);
    assert_eq!(worker.current_role, Some(agy::WorkerRole::Worker));
    assert_eq!(worker.checklist[0].status, agy::StepStatus::Done);
    let tokens = worker.models.iter().find(|model| model.role == agy::WorkerRole::Worker).unwrap();
    assert_eq!((tokens.steps, tokens.input_tokens, tokens.cache_read_tokens, tokens.output_tokens), (1, 20, 30, 5));
}

fn start_body() -> Value {
    json!({
        "provider": "fake",
        "cwd": "/tmp/example",
        "location": { "type": "native" }
    })
}

fn wait_native(loopback: &mut Loopback<MemoryBackend>, thread_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let listed = loopback.call(request("l", "agent.list", json!({})));
        assert_eq!(listed.error, None, "{listed:?}");
        let rows = listed.body.as_ref().and_then(|b| b.as_array()).cloned().unwrap_or_default();
        if let Some(row) = rows.iter().find(|row| row["threadId"] == thread_id) {
            if row["nativeSessionId"].as_str().is_some() {
                return row.clone();
            }
        }
        if Instant::now() >= deadline {
            panic!("native session id missing: {rows:?}");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn memory_backend_without_supervisor_is_no_agent() {
    let mut loopback = Loopback::new(MemoryBackend::new());
    let response = loopback.call(request("p", "agent.providers", json!({})));
    assert_eq!(response.error.as_deref(), Some("no agent"));
}

#[test]
fn agent_models_returns_host_and_wsl_catalog_with_revision() {
    use super::Location;
    use hisyocode_core::providers::model_catalog::{Model, ModelCatalog, ModelList, ModelState};

    struct Fixture(ModelCatalog);
    impl super::ModelDiscovery for Fixture {
        fn request(&self, _: bool) {}
        fn snapshot(&self, after: Option<u64>) -> Option<ModelCatalog> {
            (after != Some(self.0.revision)).then(|| self.0.clone())
        }
    }
    let model = Model { id: "opus".into(), name: "Claude Opus".into(), is_default: true, resolved_id: None, efforts: vec![], default_effort: None, ..Model::default() };
    let native = ModelList {
        provider: "Claude".into(), location: Location::Native, state: ModelState::Ready,
        failure: None,
        fetched_at_ms: Some(123), models: vec![model],
    };
    let wsl = ModelList {
        location: Location::Wsl { distro: "Ubuntu".into() }, state: ModelState::Loading,
        failure: None,
        fetched_at_ms: None, models: vec![], ..native.clone()
    };
    let fixture = Fixture(ModelCatalog { revision: 7, refreshing: true, entries: vec![native, wsl] });
    let response = super::models("m".into(), json!({}), &fixture);
    let body = response.body.unwrap();
    assert_eq!(body["revision"], 7);
    assert_eq!(body["entries"][0]["models"][0]["id"], "opus");
    assert_eq!(body["entries"][1]["location"], json!({"type":"wsl","distro":"Ubuntu"}));
    assert_eq!(body["entries"][1]["models"], json!([]));
    assert_eq!(super::models("same".into(), json!({"after":7}), &fixture).body, Some(Value::Null));

    let invalid = loopback().call(request("invalid", "agent.models", json!({"after":"wrong"})));
    assert_eq!(invalid.error.as_deref(), Some("invalid agent.models body"));
}

#[test]
fn locations_include_native() {
    let mut loopback = loopback();
    let response = loopback.call(request("loc", "agent.locations", json!({})));
    assert_eq!(response.error, None);
    let body = response.body.expect("body");
    let host = body["host"].as_str().unwrap();
    assert!(host == "unix" || host == "windows", "{body:?}");
    assert_eq!(body["locations"][0], json!({ "type": "native" }));
    if host == "unix" {
        assert_eq!(body["locations"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn send_prompt_rejects_unsupported_image_extension() {
    let response = loopback().call(request(
        "image",
        "agent.sendPrompt",
        json!({
            "threadId": "h-image",
            "parts": [{ "type": "image", "name": "photo.svg", "dataBase64": "AA==" }],
        }),
    ));
    assert_eq!(response.error.as_deref(), Some("画像形式を確認"));
}

#[test]
fn send_prompt_passes_the_remote_send_id_and_saves_the_image_on_the_host() {
    let _isolated = crate::backend::IsolatedHome::new();
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    let (tx, rx) = std::sync::mpsc::channel();
    supervisor.subscribe(Arc::new(move |record| {
        let _ = tx.send(record.event.clone());
    }));
    let mut rpc = Loopback::new(MemoryBackend::with_supervisor(supervisor));
    let started = rpc.call(request("start", "agent.start", start_body()));
    assert_eq!(started.error, None);
    let thread_id = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
    let send_id = uuid::Uuid::new_v4().to_string();
    let sent = rpc.call(request("send", "agent.sendPrompt", json!({
        "threadId": thread_id,
        "parts": [
            {"type": "text", "text": "hello"},
            {"type": "image", "name": "client.png", "dataBase64": STANDARD.encode(b"image")},
        ],
        "options": {"sendId": send_id},
    })));
    assert_eq!(sent.error, None);

    let mut echoed = false;
    let mut stored = None;
    while !echoed || stored.is_none() {
        match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            AgentEvent::Item { kind: hisyocode_core::agent::ItemKind::UserMessage, item_id, text, .. } => {
                assert_eq!(text, "hello");
                assert_eq!(item_id, format!("hisyocode-send:{send_id}"));
                echoed = true;
            }
            AgentEvent::Attachment { path } => stored = Some(path),
            _ => {}
        }
    }
    let path = stored.unwrap();
    assert_eq!(path.parent().unwrap().file_name().unwrap(), thread_id.as_str());
    assert_ne!(path.file_name().unwrap(), "client.png");
    assert_eq!(fs::read(path).unwrap(), b"image");
}

#[test]
fn send_prompt_rejects_an_image_larger_than_ten_mib() {
    let data = STANDARD.encode(vec![0; super::MAX_REMOTE_IMAGE + 1]);
    let response = loopback().call(request(
        "image",
        "agent.sendPrompt",
        json!({
            "threadId": "h-image",
            "parts": [{ "type": "image", "name": "photo.png", "dataBase64": data }],
        }),
    ));
    assert_eq!(response.error.as_deref(), Some("画像は 10MB まで"));
}

#[test]
fn send_prompt_resumes_the_same_delegated_thread() {
    let mut rpc = loopback();
    let parent = rpc.call(request("start", "agent.start", start_body()));
    let parent = parent.body.unwrap()["threadId"].as_str().unwrap().to_owned();
    let delegated = rpc.call(request("delegate", "agent.delegate", json!({
        "parentThreadId": parent, "provider": "fake", "task": "確認",
    })));
    assert_eq!(delegated.error, None);
    let child = delegated.body.unwrap()["threadId"].as_str().unwrap().to_owned();
    let stopped = rpc.call(request("stop", "agent.stop", json!({ "threadId": child })));
    assert_eq!(stopped.error, None);
    let reply = rpc.call(request("followup", "agent.sendPrompt", json!({
        "threadId": child, "resumeChild": true,
        "parts": [{ "type": "text", "text": "追記" }],
        "options": { "planMode": true },
    })));
    assert_eq!(reply.error, None);
    let listed = rpc.call(request("list", "agent.list", json!({}))).body.unwrap();
    let info = listed.as_array().unwrap().iter().find(|info| info["threadId"] == child).unwrap();
    assert_eq!(info["parent"], parent);
    assert_eq!(info["delegated"], true);
    assert_ne!(info["status"]["type"], "exited");
}

#[test]
fn remote_child_delegation_resumes_the_same_thread_after_stop() {
    let mut rpc = loopback();
    let mut body = start_body();
    body["initialPrompt"] = json!("read the files");
    let started = rpc.call(request("start", "agent.startRemoteChild", body));
    assert_eq!(started.error, None);
    let child = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
    let row = wait_native(&mut rpc, &child);
    assert_eq!(row["delegated"], true);
    assert!(row["parent"].is_null());

    let stopped = rpc.call(request("stop", "agent.stop", json!({"threadId": child})));
    assert_eq!(stopped.error, None);
    let reply = rpc.call(request("followup", "agent.sendPrompt", json!({
        "threadId": child, "resumeChild": true,
        "parts": [{ "type": "text", "text": "follow up" }],
    })));
    assert_eq!(reply.error, None);
    let row = wait_native(&mut rpc, &child);
    assert_eq!(row["delegated"], true);
    assert!(row["parent"].is_null());
    assert_ne!(row["status"]["type"], "exited");
}

#[test]
fn remote_delegation_resumes_historical_parent_under_its_owned_id() {
    use hisyocode_core::agent::ThreadId;
    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    hisyocode_core::event_replay::persist_supervised(home.clone(), &supervisor);
    let mut rpc = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
    let mut body = start_body();
    body["initialPrompt"] = json!("parent task");
    body["model"] = json!("parent-model");
    let started = rpc.call(request("start", "agent.start", body));
    let parent = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
    wait_native(&mut rpc, &parent);
    let stopped = rpc.call(request("stop", "agent.stop", json!({"threadId": parent})));
    assert_eq!(stopped.error, None);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !supervisor.status(&ThreadId(parent.clone())).is_some_and(|status| status.is_exited()) {
        assert!(Instant::now() < deadline, "parent did not stop");
        thread::sleep(Duration::from_millis(10));
    }
    let resumed = rpc.call(request("resume", "agent.resumeThread", json!({"threadId": parent})));
    assert_eq!(resumed.error, None);
    assert_eq!(resumed.body.unwrap()["threadId"], parent);
    let params = supervisor.start_meta(&ThreadId(parent)).unwrap().1;
    assert!(params.initial_prompt.is_none());
    assert_eq!(params.resume_native_id.as_deref(), Some("native-1"));
}

#[test]
fn delegate_requires_an_owned_parent_thread() {
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    let response = super::dispatch(Some(&supervisor), "d".into(), "agent.delegate", json!({
        "parentThreadId": "h-missing", "provider": "fake", "task": "確認"
    }));
    assert_eq!(response.error.as_deref(), Some("親スレッドが見つかりません"));
}

#[test]
fn goal_rpc_pauses_resumes_and_clears_owned_goal() {
    use hisyocode_core::agent::{EventWindow, ThreadId};
    use hisyocode_core::session::GoalStatus;
    let mut fake = script();
    fake.capabilities.goal_pause = true;
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(fake))]);
    let mut loopback = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
    let created = loopback.call(request("start", "agent.start", start_body()));
    let id = created.body.as_ref().unwrap()["threadId"].as_str().unwrap();
    wait_native(&mut loopback, id);
    let mut cursor = 0;
    for (method, status) in [
        ("agent.setGoal", Some(GoalStatus::Active)),
        ("agent.pauseGoal", Some(GoalStatus::Paused)),
        ("agent.resumeGoal", Some(GoalStatus::Active)),
        ("agent.clearGoal", None),
    ] {
        let mut body = json!({"threadId": id});
        if method == "agent.setGoal" {
            body["objective"] = json!("ship the recap");
        }
        let response = loopback.call(request(method, method, body));
        assert_eq!(response.error, None, "{response:?}");
        assert_eq!(response.body, Some(json!({"ok": true})));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let EventWindow { events, .. } = supervisor.events_since(&ThreadId(id.into()), cursor).unwrap();
            cursor = events.last().map_or(cursor, |event| event.seq);
            if events.iter().any(|event| match &event.event {
                AgentEvent::GoalUpdated { goal } => Some(goal.status) == status && goal.objective == "ship the recap",
                AgentEvent::GoalCleared => status.is_none(),
                _ => false,
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "missing goal event for {method}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn start_send_approve_stop_and_usage() {
    let mut loopback = loopback();
    let started = loopback.call(request("s", "agent.start", start_body()));
    assert_eq!(started.error, None, "{started:?}");
    let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap().to_string();
    assert!(thread_id.starts_with("h-"));
    let row = wait_native(&mut loopback, &thread_id);
    assert_eq!(row["provider"], "fake");
    assert_eq!(row["nativeSessionId"], "native-1");
    assert_eq!(row["location"], json!({ "type": "native" }));

    let usage = loopback.call(request("u", "agent.usage", json!({})));
    let rows = usage.body.as_ref().unwrap().as_array().unwrap();
    let fake = rows.iter().find(|row| row["provider"] == "fake").unwrap();
    assert_eq!(fake["state"]["type"], "known");
    assert_eq!(fake["state"]["snapshot"]["plan"], "plus");
    assert_eq!(fake["state"]["snapshot"]["windows"][0]["label"], "5h");

    let sent = loopback.call(request(
        "snd",
        "agent.send",
        json!({ "threadId": thread_id, "text": "hello" }),
    ));
    assert_eq!(sent.error, None, "{sent:?}");

    let deadline = Instant::now() + Duration::from_secs(2);
    let events = loop {
        let ev = loopback.call(request(
            "ev",
            "agent.eventsBatch",
            json!({ "threads": [{ "threadId": thread_id, "sinceSeq": 0 }] }),
        ));
        let evs = ev.body.as_ref().unwrap()[&thread_id]["window"]["events"]
            .as_array().unwrap().clone();
        if evs.iter().any(|e| e["event"]["type"] == "approval") || Instant::now() >= deadline {
            break evs;
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert!(
        events.iter().any(|e| e["event"]["type"] == "approval"
            && e["event"]["request"]["id"] == "ap-1"),
        "{events:?}"
    );

    let approved = loopback.call(request(
        "ap",
        "agent.approve",
        json!({
            "threadId": thread_id,
            "approvalId": "ap-1",
            "decision": "accept"
        }),
    ));
    assert_eq!(approved.error, None, "{approved:?}");

    let stopped = loopback.call(request(
        "st",
        "agent.stop",
        json!({ "threadId": thread_id }),
    ));
    assert_eq!(stopped.error, None, "{stopped:?}");
}

#[test]
fn resume_starts_with_native_id() {
    let mut loopback = loopback();
    let started = loopback.call(request(
        "r",
        "agent.resume",
        json!({
            "provider": "fake",
            "cwd": "/tmp/example",
            "resumeNativeId": "native-1"
        }),
    ));
    assert_eq!(started.error, None, "{started:?}");
    let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap().to_string();
    let row = wait_native(&mut loopback, &thread_id);
    assert_eq!(row["nativeSessionId"], "native-1");
}

#[test]
fn agent_first_reply_reads_saved_turn_before_later_messages() {
    use super::first_reply;
    use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, ThreadId, TurnOutcome, delegate::FirstReplyResult};

    let home = tempfile::tempdir().unwrap();
    let thread = ThreadId("h-0000000000000045".into());
    let packet = json!({"threadId": thread});
    let supervisor = Supervisor::new(Vec::new());
    let append = |seq, event| {
        hisyocode_core::events::append(home.path(), &ThreadEvent {
            thread_id: thread.clone(), seq, at_ms: 0, event,
        }).unwrap();
    };
    let message = |text: &str| AgentEvent::Item {
        turn_id: "1".into(), item_id: text.into(), phase: ItemPhase::Completed,
        kind: ItemKind::AgentMessage, text: text.into(), exit_code: None, outcome: None,
    };
    append(1, AgentEvent::TurnStarted { turn_id: "1".into() });
    append(2, message("最初の結果"));
    assert_eq!(first_reply("running".into(), packet.clone(), home.path(), &supervisor).body, Some(Value::Null));
    append(3, AgentEvent::TurnCompleted { turn_id: "1".into(), outcome: TurnOutcome::Completed });
    append(4, message("あとから届いた結果"));
    let reply = first_reply("done".into(), packet, home.path(), &supervisor);
    assert_eq!(reply.error, None);
    assert_eq!(serde_json::from_value::<FirstReplyResult>(reply.body.unwrap()).unwrap(),
        FirstReplyResult::Completed("最初の結果".into()));
}

#[test]
fn claude_remote_fresh_start_inherits_but_resume_and_fork_keep_their_account() {
    use hisyocode_core::{providers::account_profiles, agent::{location::Location, ThreadId}};
    let _isolation = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let accounts = account_profiles::AccountHome::for_location(&home, &Location::Native).unwrap();
    accounts.create("claude", "work").unwrap();
    account_profiles::remember_claude(&home, &Location::Native, Some("work")).unwrap();
    let mut claude = script();
    claude.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![
        Arc::new(FakeAdapter::new(claude)), Arc::new(FakeAdapter::new(script())),
    ]);
    let mut backend = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
    for (method, provider, extra, expected) in [
        ("agent.start", "claude", json!({}), Some("work")),
        ("agent.start", "fake", json!({}), None),
        ("agent.resume", "claude", json!({"resumeNativeId":"original"}), None),
        ("agent.start", "claude", json!({"forkFromNativeId":"original"}), None),
        ("agent.start", "claude", json!({"accountProfile": null}), None),
        ("agent.start", "claude", json!({}), Some("work")),
    ] {
        let mut body = json!({"provider":provider, "cwd":home});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let response = backend.call(request("test", method, body));
        assert!(response.error.is_none(), "{response:?}");
        let id = ThreadId(response.body.unwrap()["threadId"].as_str().unwrap().into());
        assert_eq!(supervisor.start_meta(&id).unwrap().1.account_profile.as_deref(), expected);
    }
}

#[test]
fn resume_without_id_is_invalid() {
    let mut loopback = loopback();
    let response = loopback.call(request(
        "r",
        "agent.resume",
        json!({ "provider": "fake", "cwd": "/tmp/example" }),
    ));
    assert_eq!(response.error.as_deref(), Some("invalid request"));
}

#[test]
fn wsl_start_respects_the_host_platform() {
    let mut loopback = loopback();
    let response = loopback.call(request(
        "s",
        "agent.start",
        json!({
            "provider": "fake",
            "cwd": "/tmp/example",
            "location": { "type": "wsl", "distro": "Ubuntu" }
        }),
    ));
    if cfg!(windows) {
        assert_eq!(response.error, None, "{response:?}");
        let thread = response.body.as_ref().unwrap()["threadId"].as_str().unwrap();
        let row = wait_native(&mut loopback, thread);
        assert_eq!(row["location"], json!({ "type": "wsl", "distro": "Ubuntu" }));
    } else {
        let error = response.error.as_deref().unwrap_or("");
        assert!(error.starts_with("WSL が起動していません（WSL2 Ubuntu）"), "{response:?}");
    }
}

#[test]
fn providers_include_fake() {
    let mut loopback = loopback();
    let response = loopback.call(request("p", "agent.providers", json!({})));
    assert_eq!(response.error, None);
    let rows = response.body.unwrap();
    assert_eq!(rows[0]["id"], "fake");
    assert_eq!(rows[0]["availability"]["type"], "ready");
    assert_eq!(rows[0]["capabilities"]["resume"], true);
}

#[test]
fn empty_send_is_rejected() {
    let mut loopback = loopback();
    let started = loopback.call(request("s", "agent.start", start_body()));
    let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap();
    let response = loopback.call(request(
        "snd",
        "agent.send",
        json!({ "threadId": thread_id, "text": "" }),
    ));
    assert_eq!(response.error.as_deref(), Some("empty text"));
}
