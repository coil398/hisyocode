use super::*;
use hisyocode_core::agent::{
    FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase, LocatedLimit, ProjectLaunch,
    RateLimitSnapshot, RateWindow, UsageState,
};
use hisyocode_core::agent_projects::{runner::Runner, AgentProject, ProjectFolder};

struct Fixture {
    supervisor: Supervisor,
    home: tempfile::TempDir,
    project: AgentProject,
    coordinator: String,
}

impl Fixture {
    fn new(folders: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let project_folders = if folders {
            ["primary", "additional"].into_iter().map(|name| {
                let path = home.path().join(name);
                std::fs::create_dir(&path).unwrap();
                ProjectFolder {
                    path: path.to_string_lossy().into_owned(),
                    location: Location::Native,
                    remote: None,
                }
            }).collect()
        } else {
            Vec::new()
        };
        let project = agent_projects::create(
            home.path(), "課題".into(), "目標".into(), String::new(), project_folders,
        ).unwrap();
        let mut script = FakeScript::new("native-task");
        script.provider_id = Some("codex".into());
        script.rules = [
            ("/hold", None),
            ("/one", Some("最初の返答")),
            ("/two", Some("別の仕事の返答")),
            ("/next", Some("続きの返答")),
            ("/closed", Some("閉じている間の返答")),
        ].into_iter().map(|(text, reply)| {
            let mut events = vec![AgentEvent::TurnStarted { turn_id: text.into() }];
            if let Some(reply) = reply {
                events.push(AgentEvent::Item {
                    turn_id: text.into(), item_id: "reply".into(),
                    kind: ItemKind::AgentMessage, phase: ItemPhase::Completed,
                    text: reply.into(), exit_code: None, outcome: None,
                });
                events.push(AgentEvent::TurnCompleted {
                    turn_id: text.into(), outcome: TurnOutcome::Completed,
                });
            }
            FakeRule { text: text.into(), events }
        }).collect();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let mut fixture = Self { supervisor, home, project, coordinator: String::new() };
        let (thread, caller) = fixture.member(&fixture.project, true);
        fixture.supervisor.send(&thread, "/hold").unwrap();
        fixture.coordinator = caller;
        fixture
    }

    fn member(&self, project: &AgentProject, coordinator: bool) -> (ThreadId, String) {
        let thread = self.supervisor.start(&ProviderId("codex".into()), StartParams {
            project: Some(ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator }),
            side_session: false, account_profile: Some("project-account".into()),
            cwd: self.home.path().to_owned(), location: Location::Native,
            additional_folders: Vec::new(), model: None, effort: None,
            permission_mode: PermissionMode::Supervised, initial_prompt: None,
            resume_native_id: None, service_tier: None, fork_from_native_id: None,
        }).unwrap();
        let caller = self.supervisor.mcp_caller(&thread).unwrap();
        (thread, caller)
    }

    fn invoke(&self, name: &str, caller: &str, args: Value) -> Result<Value, String> {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":format!("hisyocode_project_{name}"),"arguments":args
        }});
        let scope = if name == "status" { Scope::Read } else { Scope::Supervised };
        let auth = crate::mcp::mcp_auth::Authorization::memory();
        let remote: RemoteCall = Arc::new(|_, _, _, _, _| panic!("project tool was forwarded"));
        let (status, value) = rpc(
            Some(&self.supervisor), self.home.path(), scope, request.to_string().as_bytes(),
            Some(&remote), crate::mcp::mcp_settings::Context {
                auth: &auth, sidebar: None, now: std::time::SystemTime::now(),
            }, None, || true, Some(caller),
        ).unwrap();
        assert_eq!(status, 200);
        let result = &value["result"];
        if result["isError"] == true {
            Err(result["content"][0]["text"].as_str().unwrap().to_owned())
        } else {
            Ok(result["structuredContent"].clone())
        }
    }

    fn call(&self, name: &str, args: Value) -> Value {
        self.invoke(name, &self.coordinator, args).unwrap()
    }

    fn board(&self) -> tasks::Board {
        tasks::load(self.home.path(), &self.project.id).unwrap()
    }

    fn save_limits(&self, default: f32, work: f32, reset: u64) {
        LimitCache {
            local: [(None, default), (Some("work".to_owned()), work)].into_iter()
                .enumerate().map(|(index, (account, used_percent))| LocatedLimit {
                    location: Location::Native,
                    provider: ProviderId("codex".into()),
                    account,
                    state: UsageState::Known {
                        at_ms: hisyocode_core::sys::now_ms(),
                        snapshot: RateLimitSnapshot {
                            plan: None,
                            windows: vec![RateWindow {
                                label: "5h".into(), used_percent, window_minutes: Some(300),
                                resets_at_ms: Some(reset + index as u64),
                            }],
                        },
                    },
                }).collect(),
            ..Default::default()
        }.save(self.home.path()).unwrap();
    }

    fn runner(&self) -> Runner {
        Runner::start(self.home.path().to_owned(), &self.supervisor, Default::default()).unwrap()
    }

    fn wait_for(&self, ready: impl Fn(&tasks::Board) -> bool) -> tasks::Board {
        // Each step syncs files to disk, which takes seconds on a busy Windows runner.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let board = self.board();
            if ready(&board) {
                return board;
            }
            assert!(Instant::now() < deadline, "project board did not settle");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn mcp_starts_tasks_with_an_available_allowed_account() {
    let fixture = Fixture::new(false);
    let home = fixture.home.path();
    let config = agent_projects::update(home, &fixture.project.id, |project| {
        project.accounts.insert("codex".into(), vec![String::new(), "work".into()]);
        project.roles.push(hisyocode_core::agent_projects::ProjectRole {
            name: "実装".into(),
            provider: ProviderId("codex".into()),
            model: Some("role-model".into()),
            effort: Some("high".into()),
        });
    }).unwrap();
    assert_eq!(config.revision, fixture.project.revision + 1);
    assert_eq!(fixture.call("status", json!({}))["roles"][0], json!({
        "name":"実装","provider":"codex","model":"role-model","effort":"high"
    }));
    let reset = hisyocode_core::sys::now_ms() + 60_000;
    fixture.save_limits(100.0, 10.0, reset);
    assert_eq!(fixture.call("status", json!({}))["limited"], json!([]));

    let args = json!({"title":"仕事","prompt":"/hold","role":"実装"});
    let mut rejected = args.clone();
    rejected["account"] = json!("project-account");
    let error = fixture.invoke("task_start", &fixture.coordinator, rejected).unwrap_err();
    assert!(error.contains(r#"["","work"]"#), "{error}");

    let result = fixture.call("task_start", args.clone());
    let thread = ThreadId(result["thread_id"].as_str().unwrap().into());
    assert_eq!(fixture.supervisor.start_meta(&thread).unwrap().1.account_profile.as_deref(), Some("work"));
    let params = &fixture.supervisor.start_meta(&thread).unwrap().1;
    assert_eq!(params.model.as_deref(), Some("role-model"));
    assert_eq!(params.effort.as_deref(), Some("high"));
    assert_eq!(fixture.board().tasks[0].launch.provider.as_str(), "codex");
    assert_eq!(fixture.board().tasks[0].launch.account.as_deref(), Some("work"));

    let mut explicit = args.clone();
    explicit["model"] = json!("requested-model");
    explicit["effort"] = json!("low");
    let result = fixture.call("task_start", explicit);
    let thread = ThreadId(result["thread_id"].as_str().unwrap().into());
    let params = &fixture.supervisor.start_meta(&thread).unwrap().1;
    assert_eq!(params.model.as_deref(), Some("requested-model"));
    assert_eq!(params.effort.as_deref(), Some("low"));

    let missing_role = fixture.invoke("task_start", &fixture.coordinator, json!({
        "title":"不明な担当","prompt":"/hold","role":"未登録"
    })).unwrap_err();
    assert!(missing_role.contains("実装"), "{missing_role}");

    let mut explicit_default = args.clone();
    explicit_default["account"] = json!("");
    fixture.call("task_start", explicit_default);
    assert_eq!(fixture.board().tasks[2].launch.account, None);
    assert!(!fixture.board().tasks[2].launch.auto_account);

    fixture.save_limits(100.0, 100.0, reset);
    assert_eq!(fixture.call("status", json!({}))["limited"], json!([
        {"provider":"codex","resets_at_ms":reset}
    ]));
    let result = fixture.call("task_start", args);
    assert_eq!(result["state"], "Open");
    assert_eq!(fixture.board().tasks[3].launch.account, None);

    agent_projects::update(home, &fixture.project.id, |project| project.accounts.clear()).unwrap();
    assert_eq!(fixture.call("status", json!({}))["limited"], json!([]));
}

#[test]
fn mcp_proposal_chooses_account_when_started() {
    let fixture = Fixture::new(false);
    let home = fixture.home.path();
    assert_eq!(fixture.call("status", json!({}))["roles"], json!([]));
    agent_projects::update(home, &fixture.project.id, |project| {
        project.confirm_tasks = true;
        project.accounts.insert("codex".into(), vec![String::new(), "work".into()]);
    }).unwrap();
    let reset = hisyocode_core::sys::now_ms() + 60_000;
    fixture.save_limits(10.0, 100.0, reset);
    let result = fixture.call("task_start", json!({"title":"仕事","prompt":"/hold"}));
    assert_eq!(result["state"], "Proposed");
    let proposal = fixture.board().tasks.remove(0);
    assert!(proposal.launch.auto_account);
    assert_eq!(proposal.launch.account.as_deref(), Some("project-account"));

    fixture.save_limits(100.0, 10.0, reset);
    let task = tasks::start(&fixture.supervisor, home, &fixture.project.id, tasks::StartTask::Proposed(proposal.id)).unwrap();
    assert_eq!(task.state, tasks::TaskState::Open);
    let thread = task.thread.unwrap();
    assert_eq!(fixture.supervisor.start_meta(&thread).unwrap().1.account_profile.as_deref(), Some("work"));
    assert_eq!(fixture.board().tasks[0].launch.account.as_deref(), Some("work"));

    fixture.call("task_start", json!({"title":"次の仕事","prompt":"/hold"}));
    let proposal = fixture.board().tasks.remove(1);
    agent_projects::update(home, &fixture.project.id, |project| {
        project.accounts.get_mut("codex").unwrap().clear();
    }).unwrap();
    let task = tasks::start(&fixture.supervisor, home, &fixture.project.id, tasks::StartTask::Proposed(proposal.id)).unwrap();
    assert_eq!(task.launch.account.as_deref(), Some("project-account"));
}

#[test]
fn coordinator_starts_sends_and_closes_tasks_through_mcp() {
    let fixture = Fixture::new(true);
    agent_projects::update(fixture.home.path(), &fixture.project.id, |project| project.folders.insert(0,
        ProjectFolder {
            path: "/other-pc/project".into(),
            location: Location::Native,
            remote: Some("other-pc".into()),
        },
    )).unwrap();
    let _runner = fixture.runner();
    let one = fixture.call("task_start", json!({"title":"一件目","prompt":"/one","remote":"other"}));
    let two = fixture.call("task_start", json!({"title":"二件目","prompt":"/two","account":""}));
    let board = fixture.wait_for(|board| board.tasks.iter().all(|task| task.reports.len() == 1));
    assert_eq!(board.tasks.len(), 2);
    let spec = &board.tasks[0].launch;
    assert_eq!(spec.folder, PathBuf::from(&fixture.project.folders[0].path));
    assert_eq!(spec.location, Location::Native);
    assert_eq!(spec.additional_folders, [fixture.project.folders[1].path.clone()]);
    assert_eq!(spec.permission, PermissionMode::Supervised);
    assert_eq!(spec.account.as_deref(), Some("project-account"));
    assert_eq!(board.tasks[1].launch.account, None);
    assert_eq!(one["state"], "Open");
    assert_eq!(two["state"], "Open");

    fixture.call("task_send", json!({"id":one["id"],"prompt":"/next"}));
    fixture.call("task_close", json!({"id":two["id"]}));
    let board = fixture.wait_for(|board| board.tasks[0].reports.len() == 2);
    assert_eq!(board.tasks[0].reports[0].body, "最初の返答");
    assert_eq!(board.tasks[0].reports[1].body, "続きの返答");
    assert_eq!(board.tasks[1].state, tasks::TaskState::Closed);
    assert!(board.tasks[1].reports.is_empty());

    let status = fixture.call("status", json!({}));
    assert_eq!(status["name"], "課題");
    assert_eq!(status["goal"], "目標");
    assert_eq!(status["confirm_tasks"], false);
    assert_eq!(status["providers"], json!(["codex"]));
    assert_eq!(status["folders"], json!(fixture.project.folders.iter()
        .map(|folder| json!({"path":folder.path,"location":folder.location})).collect::<Vec<_>>()));
    assert_eq!(status["tasks"], json!([
        {
            "id":one["id"],"title":"一件目","state":"Open","provider":"codex",
            "account":"project-account","thread_id":one["thread_id"],"thread_state":"完了",
            "waiting_approval":false,"waiting_question":false,"last_reply":"続きの返答"
        },
        {
            "id":two["id"],"title":"二件目","state":"Closed","thread_id":two["thread_id"]
        }
    ]));
}

#[test]
fn project_status_keeps_other_rows_when_a_task_history_cannot_be_read() {
    let fixture = Fixture::new(false);
    let broken = fixture.call("task_start", json!({"title":"読めない仕事","prompt":"/hold"}));
    let other = fixture.call("task_start", json!({"title":"別の仕事","prompt":"/two"}));
    let other_thread = ThreadId(other["thread_id"].as_str().unwrap().into());
    let reply = wait(
        &fixture.supervisor, fixture.home.path(),
        Wait { thread_id: other_thread.0, after_seq: Some(0), timeout_ms: Some(5000) },
        || true,
    ).unwrap();
    assert_eq!(reply["reason"], "turn_end");

    let broken_id = broken["thread_id"].as_str().unwrap();
    let log = hisyocode_core::events::log_path(fixture.home.path(), broken_id).unwrap();
    if log.exists() {
        std::fs::remove_file(&log).unwrap();
    }
    std::fs::create_dir(&log).unwrap();
    let rows = fixture.call("status", json!({}))["tasks"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], broken["id"]);
    assert_eq!(rows[0]["title"], "読めない仕事");
    assert_eq!(rows[0]["provider"], "codex");
    assert_eq!(rows[0]["thread_id"], broken_id);
    assert_eq!(rows[0]["last_reply"], Value::Null);
    assert_eq!(rows[1]["id"], other["id"]);
    assert_eq!(rows[1]["last_reply"], "別の仕事の返答");

    fixture.call("task_close", json!({"id":broken["id"]}));
    assert_eq!(fixture.call("status", json!({}))["tasks"][0], json!({
        "id":broken["id"],"title":"読めない仕事","state":"Closed","thread_id":broken_id
    }));
}

#[test]
fn reopening_reports_only_the_new_reply_and_recloses_on_send_failure() {
    let fixture = Fixture::new(false);
    let _runner = fixture.runner();
    let started = fixture.call("task_start", json!({"title":"仕事","prompt":"/one"}));
    let args = |prompt| json!({"id":started["id"],"prompt":prompt});
    let board = fixture.wait_for(|board| board.tasks[0].reports.len() == 1);
    let task = &board.tasks[0];
    let thread = task.thread.as_ref().unwrap();
    assert_eq!(task.launch.folder, fixture.home.path());
    fixture.call("task_close", json!({"id":started["id"]}));
    fixture.supervisor.send(thread, "/closed").unwrap();
    let wait_after = |after_seq| wait(
        &fixture.supervisor, fixture.home.path(),
        Wait { thread_id: thread.0.clone(), after_seq: Some(after_seq), timeout_ms: Some(5000) },
        || true,
    ).unwrap();
    let closed_reply = wait_after(task.seen);
    assert_eq!(closed_reply["reason"], "turn_end");
    let cursor = closed_reply["next_seq"].as_u64().unwrap();
    fixture.supervisor.stop(thread).unwrap();
    assert_eq!(wait_after(cursor)["reason"], "exited");

    let error = fixture.invoke("task_send", &fixture.coordinator, args(" ")).unwrap_err();
    assert_eq!(error, "メッセージを入力");
    assert_eq!(fixture.board().tasks[0].state, tasks::TaskState::Closed);
    let resumed = fixture.call("task_send", args("/next"));
    assert_eq!(resumed["state"], "Open");
    assert_eq!(resumed["thread_id"], started["thread_id"]);
    let board = fixture.wait_for(|board| !board.tasks[0].reports.is_empty());
    assert_eq!(board.tasks[0].state, tasks::TaskState::Open);
    assert_eq!(board.tasks[0].reports.len(), 1);
    assert_eq!(board.tasks[0].reports[0].body, "続きの返答");
}

#[test]
fn proposals_and_project_boundaries_are_enforced_through_mcp() {
    let fixture = Fixture::new(false);
    agent_projects::update(fixture.home.path(), &fixture.project.id, |project| {
        project.confirm_tasks = true;
    }).unwrap();
    let before = fixture.supervisor.list().len();
    let proposal = fixture.call("task_start", json!({"title":"提案","prompt":"/one"}));
    assert_eq!(proposal["state"], "Proposed");
    assert!(proposal.get("thread_id").is_none());
    assert_eq!(fixture.supervisor.list().len(), before);
    let status = fixture.call("status", json!({}));
    assert_eq!(status["confirm_tasks"], true);
    assert_eq!(status["tasks"][0]["id"], proposal["id"]);
    assert_eq!(status["tasks"][0]["thread_state"], Value::Null);
    let send = json!({"id":proposal["id"],"prompt":"/next"});
    assert_eq!(fixture.invoke("task_send", &fixture.coordinator, send.clone()).unwrap_err(), "まだ始めていません");

    let (_, member) = fixture.member(&fixture.project, false);
    for (name, args) in [
        ("status", json!({})),
        ("task_start", json!({"title":"仕事","prompt":"/one"})),
        ("task_send", send.clone()),
        ("task_close", json!({"id":proposal["id"]})),
    ] {
        assert_eq!(fixture.invoke(name, &member, args).unwrap_err(), PROJECT_COORDINATOR_CALLER);
    }

    let other = agent_projects::create(
        fixture.home.path(), "別の課題".into(), String::new(), String::new(), vec![],
    ).unwrap();
    let (_, outsider) = fixture.member(&other, true);
    assert_eq!(fixture.invoke("status", &outsider, json!({})).unwrap()["tasks"], json!([]));
    for (name, args) in [("task_send", send), ("task_close", json!({"id":proposal["id"]}))] {
        assert_eq!(fixture.invoke(name, &outsider, args).unwrap_err(), "仕事が見つかりません");
    }
    assert_eq!(fixture.board().tasks[0].state, tasks::TaskState::Proposed);
}
