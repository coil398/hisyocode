use super::*;
use crate::backend::{fixture_session, MemoryBackend};
use hisyocode_core::session::{AgentKind, ApprovalRequest, TurnStatus};

#[test]
fn phone_projection_uses_each_work_block_time() {
    let mut session = session();
    let context = hisyocode_core::session::conversation_image::ImageContext::from(&session);
    let current = session.turns.last_mut().unwrap();
    current.status = TurnStatus::Running;
    current.items.extend([
        TurnItem::Reasoning { text: "思考".into() },
        TurnItem::AssistantMessage { text: "途中の返答".into() },
        TurnItem::OtherTool { name: "Search".into() },
    ]);
    current.item_times.extend([
        (3, hisyocode_core::session::ItemTime { started_at: 10_000, updated_at: 12_000 }),
        (4, hisyocode_core::session::ItemTime { started_at: 25_000, updated_at: 25_000 }),
        (5, hisyocode_core::session::ItemTime { started_at: 30_000, updated_at: 31_000 }),
    ]);
    let projection = turn(current, 0, None, true, "thread", &context, &crate::phone::phone_images::PhoneImages::default());
    assert_eq!(projection.work_log_times[&2].elapsed.as_deref(), Some("0:15"));
    assert_eq!(projection.work_log_times[&5].started_at, Some(30_000));
}

#[test]
fn huge_turn_is_paged_in_stable_parts_without_losing_items() {
    let mut session = session();
    let context = hisyocode_core::session::conversation_image::ImageContext::from(&session);
    let images = crate::phone::phone_images::PhoneImages::default();
    let index = session.turns[0].index;
    let row = &mut session.turns[0];
    row.items = (0..2_050).map(|n| TurnItem::AssistantMessage { text: format!("{n:05}{}", "あ".repeat(400)) }).collect();
    row.items.push(TurnItem::Command {
        command: "cat log".into(), context: Default::default(), exit_code: Some(0), end: Default::default(),
        output: Some("出力".repeat(1_000_000)),
    });
    let project = |row: &hisyocode_core::session::Turn, part| turn(row, part, None, true, "thread", &context, &images);
    let newest = page_turns(&session.turns, None, 0, true, project);
    assert!(serde_json::to_vec(&newest).unwrap().len() <= PAGE_BYTES + 1_000);
    let last = newest.last().unwrap();
    assert!(!last.continues && last.part == 20);
    let output = last.items.last().unwrap().detail.as_ref().unwrap();
    assert!(output.len() < OUTPUT_BYTES + 100 && output.contains("\n…\n"));

    let mut seen = Vec::new();
    let mut page = newest;
    loop {
        let first = (page[0].index, page[0].part);
        seen.splice(0..0, page.iter().flat_map(|row| &row.items).map(|item| item.text.chars().take(5).collect::<String>()));
        if first == (index, 0) { break; }
        page = page_turns(&session.turns, Some(first.0.into()), first.1, true, project);
    }
    assert_eq!(seen.len(), 2_051);
    assert!(seen[..2_050].iter().enumerate().all(|(n, text)| *text == format!("{n:05}")));

    let app = page_turns(&session.turns, None, 0, false, |row, part| turn(row, part, None, false, "thread", &context, &images));
    assert_eq!(app.len(), 1, "native apps receive one entry per turn");
    assert!(app[0].items.len() > PART_ITEMS / 2);
}

#[test]
fn phone_projection_omits_work_time_for_attachment_only_group() {
    let mut session = session();
    let context = hisyocode_core::session::conversation_image::ImageContext::from(&session);
    let current = session.turns.last_mut().unwrap();
    current.items = vec![TurnItem::Attachment { path: PathBuf::from("image.png") }];
    current.item_times.clear();
    current.item_times.insert(0, hisyocode_core::session::ItemTime { started_at: 10_000, updated_at: 10_000 });
    let projection = turn(current, 0, None, true, "thread", &context, &crate::phone::phone_images::PhoneImages::default());
    assert!(projection.work_log_times.is_empty());
}

fn session() -> Session {
    let mut session = fixture_session("hisyocode/1", "日本語のスレッド", AgentKind::Codex);
    session.cwd = Some(PathBuf::from("project"));
    session.updated_at = Some(704);
    session.model.model = Some("gpt-test".into());
    session.turns.push(hisyocode_core::session::Turn {
        index: 1,
        status: TurnStatus::WaitingApproval,
        started_at: Some(700),
        completed_at: None,
        items: vec![
            TurnItem::UserMessage {
                text: "テストを確認".into(),
            },
            TurnItem::AssistantMessage {
                text: "**確認中**\n\n```sh\ncargo test\n```".into(),
            },
            TurnItem::Command {
                command: "cargo test".into(),
                context: Default::default(),
                exit_code: None,
                output: Some("running 1 test".into()),
                end: Default::default(),
            },
        ],
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        usage: None,
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    });
    session.pending_approvals.push(ApprovalRequest {
        kind: hisyocode_core::session::ApprovalKind::Command,
        detail: "cargo test".into(),
        requested_at: Some(704),
        call_id: "approval-1".into(),
    });
    session
}

fn call(
    phone: &mut Phone,
    backend: &mut Loopback<MemoryBackend>,
    home: &Path,
    method: &str,
    body: Value,
) -> RpcResponse {
    phone.call(
        backend,
        home,
        "fixture-device",
        RpcRequest {
            id: method.into(),
            method: method.into(),
            body,
        },
    )
}

/// Prompts are sent on another thread, so their events can arrive after the call that sent them returns.
fn wait_for_event(
    events: &std::sync::mpsc::Receiver<hisyocode_core::agent::AgentEvent>,
    found: impl Fn(&hisyocode_core::agent::AgentEvent) -> bool,
) {
    while !found(&events.recv_timeout(std::time::Duration::from_secs(20)).expect("the expected event never arrived")) {}
}

fn live_fake(
    capabilities: hisyocode_core::agent::Capabilities,
) -> (Supervisor, ThreadId) {
    live_fake_with_events(
        capabilities,
        vec![hisyocode_core::agent::AgentEvent::TurnStarted {
            turn_id: "original".into(),
        }],
    )
}

fn live_fake_with_events(
    capabilities: hisyocode_core::agent::Capabilities,
    events: Vec<hisyocode_core::agent::AgentEvent>,
) -> (Supervisor, ThreadId) {
    use hisyocode_core::agent::{FakeAdapter, FakeRule, FakeScript, StartParams};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let mut script = FakeScript::new("phone-interrupt-test");
    script.capabilities = capabilities;
    script.rules.push(FakeRule {
        text: "working".into(),
        events,
    });
    let adapter = Arc::new(FakeAdapter::new(script));
    let supervisor = Supervisor::new(vec![adapter.clone()]);
    let thread = supervisor
        .handle()
        .start(
            &hisyocode_core::agent::ProviderId("fake".into()),
            StartParams {
                project: None,
                service_tier: None,
                side_session: false,
                account_profile: None,
                cwd: std::env::temp_dir(),
                additional_folders: Vec::new(),
                model: None,
                permission_mode: PermissionMode::Supervised,
                initial_prompt: None,
                resume_native_id: None,
                fork_from_native_id: None,
                effort: None,
                location: Location::Native,
            },
        )
        .unwrap();
    supervisor.handle().send(&thread, "working").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !matches!(supervisor.handle().status(&thread),
        Some(SessionStatus::Running | SessionStatus::WaitingApproval)) {
        assert!(Instant::now() < deadline, "fake thread did not start");
        std::thread::yield_now();
    }
    (supervisor, thread)
}

fn live_session(thread: &ThreadId) -> Session {
    let mut row = session();
    row.id = SessionId(thread.0.clone());
    row.pending_approvals.clear();
    row.turns[0].status = TurnStatus::Running;
    row
}


#[test]
fn phone_archive_status_reports_activity_and_git_inspection_before_archiving() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "init"],
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    ] {
        let output = hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    let worktree = hisyocode_core::git::worktrees::create_worktree(&repo, "archive", &home.path().join(".hisyocode")).unwrap();
    let mut row = session();
    row.cwd = Some(worktree.clone());
    row.turns[0].status = TurnStatus::Running;
    row.pending_approvals.clear();
    let key = ThreadKey::of(&row);
    let mut waiting = row.clone();
    waiting.id.0 = "waiting".into();
    waiting.turns[0].status = TurnStatus::WaitingApproval;
    let waiting_key = ThreadKey::of(&waiting);
    let mut backend = MemoryBackend::default();
    backend.insert_session(row);
    backend.insert_session(waiting);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();

    let mut status = |key: &ThreadKey| {
        let result = call(&mut phone, &mut backend, home.path(), "phone.archiveStatus", json!({ "key": key }));
        assert_eq!(result.error, None);
        result.body.unwrap()["warnings"].clone()
    };
    assert!(Phone::is_slow("phone.archiveStatus"));
    assert_eq!(status(&key), json!(["作業中", "未コミットの変更と未プッシュのコミットはありません"]));
    let commit = hisyocode_core::sys::cmd("git").args([
        "-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "local",
    ]).current_dir(&worktree).output().unwrap();
    assert!(commit.status.success(), "{}", String::from_utf8_lossy(&commit.stderr));
    std::fs::write(worktree.join("unsaved.txt"), "changes").unwrap();
    assert_eq!(status(&waiting_key), json!(["確認を待っています", "未コミットの変更 1 件", "未プッシュのコミット 1 件"]));
    std::fs::remove_file(worktree.join(".git")).unwrap();
    assert_eq!(status(&key), json!(["作業中", "変更の有無を確認できませんでした"]));
    let archived = call(&mut phone, &mut backend, home.path(), "phone.archive", json!({ "key": key }));
    assert_eq!(archived.error, None);
}

#[test]
fn phone_set_permission_saves_only_modes_allowed_by_the_provider() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    let session = fixture_session("hisyocode/1", "スレッド", AgentKind::Claude);
    let key = ThreadKey::of(&session);
    backend.insert_session(session);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();

    let changed = call(&mut phone, &mut backend, home.path(), "phone.setPermission",
        json!({ "key": key, "mode": "FullAccess" }));
    assert_eq!(changed, json_ok("phone.setPermission".into(), ok()));
    let rejected = call(&mut phone, &mut backend, home.path(), "phone.setPermission",
        json!({ "key": key, "mode": "AutoReview" }));
    assert_eq!(rejected.error.as_deref(), Some("この承認方法は選べません"));

    let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }));
    assert_eq!(detail.body.unwrap()["permissionMode"], "FullAccess");
    assert_eq!(ui_prefs::load(home.path()).last_permission("claude"), Some(PermissionMode::FullAccess));
}

#[test]
fn phone_detail_includes_provider_permissions_and_prefer_steer() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    let session = fixture_session("hisyocode/1", "スレッド", AgentKind::Claude);
    let key = ThreadKey::of(&session);
    backend.insert_session(session);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();

    let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
        .body.unwrap();
    assert_eq!(detail["permissions"], json!(["Supervised", "AutoEdits", "Auto", "FullAccess"]));
    assert_eq!(detail["permissionLabels"]["FullAccess"], "確認なし");
    assert_eq!(detail["preferSteer"], false);

    hisyocode_core::ui_prefs::save(home.path(), &hisyocode_core::ui_prefs::UiPrefs {
        prefer_steer: true,
        ..Default::default()
    }).unwrap();
    let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
        .body.unwrap();
    assert_eq!(detail["preferSteer"], true);
}

#[test]
fn phone_detail_reports_current_progress_and_observed_limits() {
    use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};
    use hisyocode_core::usage::usage_history::LimitCache;

    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    let session = session();
    let key = ThreadKey::of(&session);
    backend.insert_session(session);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let now = backend.backend.now_ms();
    let mut limits = LimitCache::default();
    for (provider, account, used_percent) in [
        ("codex", None, 23.5), ("claude", None, 99.0), ("codex", Some("work"), 98.0),
    ] {
        limits.merge(None, &Location::default(), provider, account, &UsageState::Known {
            snapshot: RateLimitSnapshot {
                plan: None,
                windows: vec![
                    RateWindow { label: "5h".into(), used_percent, window_minutes: Some(300), resets_at_ms: Some(now + 60_000) },
                    RateWindow { label: "Expired".into(), used_percent, window_minutes: None, resets_at_ms: Some(now) },
                ],
            },
            at_ms: now,
        });
    }
    limits.save(home.path()).unwrap();
    let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
        .body.unwrap();
    assert_eq!(detail["progress"]["phase"], "waitingApproval");
    assert_eq!(detail["progress"]["approvalCount"], 1);
    assert_eq!(detail["progress"]["commands"], 1);
    assert!(detail["progress"]["startedAtMs"].is_u64());
    assert_eq!(detail["limits"], json!([{ "label": "5h", "remainingPercent": 76.5, "resetsAtMs": now + 60_000 }]));
}

#[test]
fn live_activity_waits_for_the_first_desktop_snapshot() {
    use crate::backend::{CoreBackend, IsolatedHome};
    use crate::phone::phone_sidebar::PhoneSidebar;

    let _isolated = IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let device = crate::phone::phone_auth::issue(&home, "iPhone".into(), "PC".into(), DeviceKind::App).unwrap();
    let key = "codex/missing";
    crate::phone::phone_auth::register_activity(&home, &device.device_id, key.into(), Some("af".repeat(32))).unwrap();
    std::fs::write(home.join(".hisyocode/phone-apns.json"), "{}").unwrap();
    let sidebar = PhoneSidebar::default();
    let mut backend = CoreBackend::with_supervisor(Supervisor::new(vec![])).with_phone_sidebar(sidebar.clone());
    let mut phone = Phone::default();

    phone.tick(&mut backend);
    assert!(!phone.activities.contains_key(key));
    assert!(crate::phone::phone_auth::get(&home, &device.device_id).unwrap().live_activities.contains_key(key));

    sidebar.publish(SidebarSnapshot {
        sections: Vec::new(),
        host_pins: false,
        collapsed_sections: Default::default(),
        groups: Vec::new(),
        projects: Vec::new(),
        sessions: Default::default(),
        thread_keys: Default::default(),
        project_boards: Default::default(),
        history: None,
    });
    phone.tick(&mut backend);
    assert_eq!(phone.activities[key].phase, "none");
}

#[test]
fn live_activity_rpc_registers_rotates_ends_and_skips_unconfigured_apns() {
    let home = tempfile::tempdir().unwrap();
    let device = crate::phone::phone_auth::issue(home.path(), "iPhone".into(), "PC".into(), DeviceKind::App).unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let row = session();
    let key = ThreadKey::of(&row);
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let request = |token: Value| RpcRequest {
        id: "liveActivity".into(),
        method: "phone.liveActivity".into(),
        body: json!({ "key": key, "token": token }),
    };
    let token = "af".repeat(32);
    assert_eq!(phone.call(&mut backend, home.path(), &device.device_id, request(json!(token))).body.unwrap()["registered"], false);
    assert!(crate::phone::phone_auth::get(home.path(), &device.device_id).unwrap().live_activities.is_empty());
    // The RPC tracks activity tokens independently of the signing key.
    std::fs::write(home.path().join(".hisyocode/phone-apns.json"), "{}").unwrap();
    assert!(phone.call(&mut backend, home.path(), &device.device_id, request(json!("bad"))).error.is_some());
    for token in [token, "fe".repeat(32)] {
        assert_eq!(phone.call(&mut backend, home.path(), &device.device_id, request(json!(token))).body.unwrap()["registered"], true);
        let stored = crate::phone::phone_auth::get(home.path(), &device.device_id).unwrap();
        assert_eq!(stored.live_activities[&key.0].token, token);
    }
    phone.tick(&mut backend.backend);
    assert_eq!(phone.activities[&key.0].phase, "waitingApproval");
    assert_eq!(phone.call(&mut backend, home.path(), &device.device_id, request(Value::Null)).body.unwrap()["registered"], false);
    assert!(crate::phone::phone_auth::get(home.path(), &device.device_id).unwrap().live_activities[&key.0].ending);
}

#[test]
fn overlap_respects_the_sessions_wsl_distribution() {
    let mut row = session();
    row.cwd = Some(PathBuf::from("/work/project/subdir"));
    row.location = Some(Location::Wsl { distro: "PhoneTestDistro".into() });
    #[cfg(windows)]
    {
        assert!(session_in_repo(&row, Path::new(r"\\wsl.localhost\PhoneTestDistro\work\project")));
        assert!(!session_in_repo(&row, Path::new(r"\\wsl.localhost\OtherDistro\work\project")));
    }
    #[cfg(not(windows))]
    {
        let local = std::env::var("WSL_DISTRO_NAME").is_ok_and(|name| name.eq_ignore_ascii_case("PhoneTestDistro"));
        assert_eq!(session_in_repo(&row, Path::new("/work/project")), local);
        row.location = None;
        assert!(session_in_repo(&row, Path::new("/work/project")));
    }
}

#[test]
fn web_turn_diff_uses_the_saved_turn_instead_of_the_current_worktree() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = hisyocode_core::sys::cmd("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    git(&["init", "-q"]);
    let write = |path, contents| std::fs::write(repo.path().join(path), contents).unwrap();
    write("edit[1].txt", "before\n");
    write("existing.txt", "already dirty\n");
    let mut row = session();
    row.cwd = Some(repo.path().to_owned());
    row.turns[0].status = TurnStatus::Completed;
    let mut phone = Phone::default();
    let snapshot = begin_snapshot(&[], repo.path(), &Location::Native, &row.id, 1)
        .unwrap();
    let temporary_ref = snapshot.baseline.git_ref.clone();
    phone.record_snapshot(row.id.clone(), Some(snapshot), true);
    write("edit[1].txt", "after\n");
    phone.sessions.push(row.clone());
    phone.finish_snapshots();
    assert!(phone.snapshots.is_empty());
    assert!(git(&["for-each-ref", &temporary_ref]).is_empty());
    write("edit[1].txt", "later edit\n");
    write("unrelated.txt", "later untracked\n");

    let mut backend = MemoryBackend::new();
    backend.insert_session(row.clone());
    let mut backend = Loopback::new(backend);
    let mut get = |fields| {
        call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.turnDiff",
            fields,
        )
    };
    let key = ThreadKey::of(&row);
    let listing = get(json!({ "key": key, "turn": 1 })).body.unwrap();
    assert_eq!(
        listing,
        json!({ "captured": true, "files": [
        { "path": "edit[1].txt", "added": 1, "removed": 1, "patch": null }
    ] })
    );
    let selected = get(json!({ "key": key, "turn": 1, "path": "edit[1].txt" }))
        .body
        .unwrap();
    let patch = selected["files"][0]["patch"].as_str().unwrap();
    assert!(patch.contains("@@ -1 +1 @@\n-before\n+after\n"));
    assert!(!patch.contains("later"));
    assert_eq!(
        get(json!({ "key": key, "turn": 1, "path": ":(glob)*" }))
            .body
            .unwrap()["files"],
        json!([])
    );
    assert!(get(json!({ "key": key, "turn": 99 })).error.is_some());
}

#[test]
fn web_turn_diff_without_checkpoints_keeps_reported_files_and_unknown_counts() {
    let mut row = session();
    row.cwd = None;
    row.turns[0].items.push(TurnItem::FileChange {
        path: "edited.rs".into(),
        additions: None,
        deletions: Some(1),
    });
    assert_eq!(
        turn_diff(&row, &json!({ "turn": 1 })).unwrap(),
        json!({
            "captured": false, "files": [{ "path": "edited.rs", "added": null, "removed": 1, "patch": null }]
        })
    );
}

#[test]
fn phone_project_orders_tasks_by_board_status_then_recent_activity() {
    use hisyocode_core::agent::ProviderId;

    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "開発".into(), "動作確認".into(), String::new(), vec![]).unwrap();
    let mut board = tasks::Board {
        delivery_error: Some("報告先が応答しません".into()),
        ..Default::default()
    };
    let entries = [
        ("終了", tasks::TaskState::Closed, 60, None),
        ("古い提案", tasks::TaskState::Proposed, 10, None),
        ("報告", tasks::TaskState::Open, 50, Some(tasks::ReportOutcome::Completed)),
        ("待機", tasks::TaskState::Open, 70, None),
        ("新しい提案", tasks::TaskState::Proposed, 20, None),
        ("要対応", tasks::TaskState::Open, 5, Some(tasks::ReportOutcome::Failed)),
    ];
    for (title, state, updated_at, outcome) in entries {
        let mut task = tasks::propose(home, &project.id, tasks::TaskRequest {
            title: title.into(),
            prompt: "確認してください".into(),
            launch: tasks::TaskLaunch {
                provider: ProviderId("codex".into()), account: None, auto_account: false,
                model: None, effort: None, permission: PermissionMode::Supervised,
                location: Location::Native, folder: home.to_owned(),
                additional_folders: vec![], worktree: false,
            },
        }).unwrap();
        task.state = state;
        task.updated_at = updated_at;
        if let Some(outcome) = outcome {
            task.reports.push(tasks::Report { seq: 1, at_ms: updated_at, outcome, body: String::new() });
        }
        board.tasks.push(task);
    }
    let path = home.join(".hisyocode/agent-projects").join(project.id.to_string()).join("tasks.json");
    std::fs::write(path, serde_json::to_vec(&board).unwrap()).unwrap();

    let mut phone = Phone::default();
    let mut backend = Loopback::new(MemoryBackend::default());
    let response = call(&mut phone, &mut backend, home, "phone.project", json!({ "id": project.id }));
    assert!(response.error.is_none(), "{:?}", response.error);
    let response = response.body.unwrap();
    assert_eq!(response["name"], "開発");
    assert_eq!(response["goal"], "動作確認");
    assert_eq!(response["coordinator"], Value::Null);
    assert_eq!(response["deliveryError"], "報告先が応答しません");
    let rows = response["tasks"].as_array().unwrap();
    let titles: Vec<_> = rows.iter().map(|row| row["title"].as_str().unwrap()).collect();
    assert_eq!(titles, ["要対応", "新しい提案", "古い提案", "報告", "待機", "終了"]);
    assert_eq!(rows[0]["status"], "attention");
    assert_eq!(rows[1]["prompt"], "確認してください");
    assert_eq!(rows[1]["agent"], "Codex");
    assert_eq!(rows[1]["updatedAt"], 20);
    assert!(rows[3].get("prompt").is_none());
}

#[test]
fn phone_start_records_project_membership_and_coordinator() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let project = agent_projects::create(home, "開発".into(), String::new(), String::new(),
        [&first, &second].into_iter().map(|folder| agent_projects::ProjectFolder {
            location: Location::Native, remote: None, path: folder.path().to_str().unwrap().into(),
        }).collect(),
    ).unwrap();
    agent_projects::update(home, &project.id, |project| project.folders.insert(0, agent_projects::ProjectFolder {
        location: Location::Native, remote: Some("other-pc".into()), path: "/other-pc/project".into(),
    })).unwrap();
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("phone-project-test")))]);
    hisyocode_core::event_replay::persist_supervised(home.to_owned(), &supervisor);
    let mut backend = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
    let mut phone = Phone::default();

    let mut launch = |coordinator| {
        let response = call(&mut phone, &mut backend, home, "phone.start", json!({
            "provider": "fake", "cwd": second.path(), "project": project.id, "coordinator": coordinator,
        }));
        assert!(response.error.is_none(), "{:?}", response.error);
        let response = response.body.unwrap();
        let id = response["threadId"].as_str().unwrap();
        assert_eq!(supervisor.start_meta(&ThreadId(id.into())).unwrap().1.cwd, first.path());
        ThreadKey::for_runtime("fake", id)
    };

    let member = launch(false);
    assert_eq!(agent_projects::project_of(home, &member).unwrap(), Some(project.id.clone()));
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, None);

    let coordinator = launch(true);
    let members = agent_projects::members(home).unwrap();
    assert!(!members[&member].coordinator);
    assert_eq!(members[&coordinator].project.as_ref(), Some(&project.id));
    assert!(members[&coordinator].coordinator);
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(coordinator));
}

#[test]
fn web_launch_options_and_first_prompt_use_the_supervisor() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new(
        "phone-test",
    )))]);
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    let mut row = session();
    row.cwd = Some(folder.path().to_owned());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let options = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.options",
        json!({}),
    );
    assert_eq!(
        options.body.unwrap(),
        json!([
            { "id": "fake", "images": false, "accounts": [], "permissions": ["Supervised"],
              "permissionLabels": {"Supervised": "毎回確認"} }
        ])
    );
    let launch = call(&mut phone, &mut backend, home.path(), "phone.options", json!({ "cwd": folder.path() }));
    assert_eq!(launch.body.unwrap()[0]["defaultPermission"], "Supervised");
    let body = json!({
        "provider": "fake", "cwd": folder.path(), "model": "selected-model", "effort": "high",
        "parts": [{ "type": "text", "text": "最初のメッセージ" }],
    });
    assert!(!account_profiles::supported("fake"));
    let started = phone.call_for_device(
        &mut backend,
        home.path(),
        "fixture-device",
        RpcRequest { id: "start".into(), method: "phone.start".into(), body },
        DeviceKind::Web,
    );
    assert!(started.error.is_none(), "{:?}", started.error);
    assert_eq!(ui_prefs::load(home.path()).last_permission("fake"), Some(PermissionMode::Supervised));
    let started = started.body.unwrap();
    assert!(started.get("sendError").is_none());
    let id = ThreadId(started["threadId"].as_str().unwrap().into());
    let (_, params, _) = supervisor.start_meta(&id).unwrap();
    assert_eq!(params.model.as_deref(), Some("selected-model"));
    assert_eq!(params.effort.as_deref(), Some("high"));
    assert_eq!(
        supervisor.list()[0].prompt_title.as_deref(),
        Some("最初のメッセージ")
    );

    let started = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.start",
        json!({
            "provider": "fake", "cwd": folder.path(), "parts": [], "accountProfile": null
        }),
    );
    assert!(started.error.is_none(), "{:?}", started.error);
    let id = ThreadId(started.body.unwrap()["threadId"].as_str().unwrap().into());
    let (_, params, _) = supervisor.start_meta(&id).unwrap();
    assert_eq!(params.account_profile, None);

    let additional = tempfile::tempdir().unwrap();
    assert!(hisyocode_core::sys::cmd("git").args(["init", "-q"])
        .current_dir(additional.path()).status().unwrap().success());
    hisyocode_core::project::project_repos::add_root(folder.path(), additional.path().to_str().unwrap()).unwrap();
    let extra = ProjectDirectory::new(additional.path(), Location::Native).unwrap();
    let root = project_git::branches(&extra).unwrap().unwrap().root;
    let started = call(&mut phone, &mut backend, home.path(), "phone.start", json!({
        "provider": "fake", "cwd": folder.path(), "repository": root,
    }));
    assert!(started.error.is_none(), "{:?}", started.error);
    let id = ThreadId(started.body.unwrap()["threadId"].as_str().unwrap().into());
    let (_, params, _) = supervisor.start_meta(&id).unwrap();
    assert_eq!(params.cwd, root);

    let unrelated = tempfile::tempdir().unwrap();
    let rejected = call(&mut phone, &mut backend, home.path(), "phone.start", json!({
        "provider": "fake", "cwd": folder.path(), "repository": unrelated.path(),
    }));
    assert!(rejected.error.is_some());
}

#[test]
fn phone_options_include_recent_new_thread_choice_for_matching_provider() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new(
        "phone-test",
    )))]);
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    let mut row = session();
    row.cwd = Some(folder.path().to_owned());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut prefs = hisyocode_core::ui_prefs::UiPrefs::default();
    prefs.new_thread = Some(hisyocode_core::ui_prefs::NewThreadChoice {
        project: None,
        account_profile: None,
        location: Location::Native,
        remote: None,
        provider: Some(hisyocode_core::agent::ProviderId("fake".into())),
        model: Some("m1".into()),
        effort: Some("high".into()),
        service_tier: None,
        ultracode: false,
        permission: hisyocode_core::session::PermissionMode::Supervised,
    });
    hisyocode_core::ui_prefs::save(home.path(), &prefs).unwrap();

    let result = call(
        &mut Phone::default(),
        &mut backend,
        home.path(),
        "phone.options",
        json!({ "cwd": folder.path() }),
    );
    assert_eq!(result.body.unwrap()[0]["recent"], json!({ "model": "m1", "effort": "high" }));

    prefs.new_thread = None;
    assert!(prefs.remember_permission("fake", PermissionMode::Supervised));
    ui_prefs::save(home.path(), &prefs).unwrap();
    let result = call(
        &mut Phone::default(),
        &mut backend,
        home.path(),
        "phone.options",
        json!({ "cwd": folder.path() }),
    );
    assert_eq!(result.body.unwrap()[0]["lastPermission"], "Supervised");
}

#[test]
fn phone_detail_and_queue_now_offer_both_actions_for_steer_and_mid_turn_providers() {
    use hisyocode_core::agent::{AgentEvent, Capabilities, TurnOutcome};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    for capabilities in [
        Capabilities { steer: true, ..Capabilities::all() },
        Capabilities { steer: false, mid_turn_prompt: true, ..Capabilities::all() },
    ] {
        let home = tempfile::tempdir().unwrap();
        let (supervisor, thread) = live_fake(capabilities);
        let (tx, events) = std::sync::mpsc::channel();
        supervisor.handle().subscribe(Arc::new(move |record| {
            let _ = tx.send(record.event.clone());
        }));
        let row = live_session(&thread);
        let key = ThreadKey::of(&row).0;
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();

        let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
            .body.unwrap();
        assert_eq!(detail["canSendDuringTurn"], true);
        assert_eq!(detail["canInterrupt"], true);

        let first = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "parts": [{ "type": "text", "text": "先の項目" }]
        })).body.unwrap();
        let urgent = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "parts": [{ "type": "text", "text": "中断後の項目" }]
        })).body.unwrap();
        let moved = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
            "id": urgent["id"], "interrupt": true
        }));
        assert!(moved.error.is_none(), "{:?}", moved.error);
        assert_eq!(phone.queue.front().unwrap().id, urgent["id"]);
        let deadline = Instant::now() + Duration::from_secs(3);
        while supervisor.handle().status(&thread) != Some(SessionStatus::Idle) {
            assert!(Instant::now() < deadline, "fake thread did not return to idle");
            std::thread::yield_now();
        }
        wait_for_event(&events, |event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
        phone.tick(&mut backend.backend);
        wait_for_event(&events, |event| matches!(event,
            AgentEvent::Item { text, .. } if text == "中断後の項目"));
        assert_eq!(phone.queue.front().unwrap().id, first["id"]);
    }
}

#[test]
fn phone_now_prioritizes_queued_prompts_without_interrupting() {
    use hisyocode_core::agent::{AgentEvent, Capabilities, TurnOutcome};
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let (supervisor, thread) = live_fake(Capabilities {
        steer: false, mid_turn_prompt: false, interrupt: true, ..Capabilities::all()
    });
    let (tx, events) = std::sync::mpsc::channel();
    supervisor.handle().subscribe(Arc::new(move |event| {
        let _ = tx.send(event.event.clone());
    }));
    let row = live_session(&thread);
    let key = ThreadKey::of(&row).0;
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();

    let first = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
        "key": key, "parts": [{ "type": "text", "text": "先の項目" }]
    })).body.unwrap();
    let urgent = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
        "key": key, "now": true, "parts": [{ "type": "text", "text": "優先する項目" }]
    })).body.unwrap();
    assert_eq!(urgent["queued"], true);
    assert_eq!(supervisor.handle().status(&thread), Some(SessionStatus::Running));
    assert_eq!(phone.queue.front().unwrap().id, urgent["id"]);

    let moved = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
        "id": first["id"]
    }));
    assert!(moved.error.is_none(), "{:?}", moved.error);
    assert_eq!(phone.queue.len(), 2);
    assert_eq!(phone.queue.front().unwrap().id, first["id"]);
    assert_eq!(supervisor.handle().status(&thread), Some(SessionStatus::Running));
    assert!(!events.try_iter().any(|event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })));
}

#[test]
fn phone_send_interrupt_queues_first_and_interrupt_on_idle_sends_directly() {
    use hisyocode_core::agent::{AgentEvent, Capabilities, TurnOutcome};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let home = tempfile::tempdir().unwrap();
    let (supervisor, thread) = live_fake(Capabilities::all());
    let (tx, events) = std::sync::mpsc::channel();
    supervisor.handle().subscribe(Arc::new(move |record| {
        let _ = tx.send(record.event.clone());
    }));
    let row = live_session(&thread);
    let key = ThreadKey::of(&row).0;
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let first = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
        "key": key, "parts": [{ "type": "text", "text": "先の項目" }]
    })).body.unwrap();
    let urgent = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
        "key": key, "interrupt": true, "parts": [{ "type": "text", "text": "中断して送信" }]
    }));
    assert!(urgent.error.is_none(), "{:?}", urgent.error);
    let urgent = urgent.body.unwrap();
    assert_eq!(urgent["queued"], true);
    assert_eq!(phone.queue.front().unwrap().id, urgent["id"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while supervisor.handle().status(&thread) != Some(SessionStatus::Idle) {
        assert!(Instant::now() < deadline, "fake thread did not return to idle");
        std::thread::yield_now();
    }
    wait_for_event(&events, |event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
    phone.tick(&mut backend.backend);
    wait_for_event(&events, |event| matches!(event,
        AgentEvent::Item { text, .. } if text == "中断して送信"));
    assert_eq!(phone.queue.front().unwrap().id, first["id"]);

    let mut idle = session();
    idle.pending_approvals.clear();
    idle.turns[0].status = TurnStatus::Completed;
    let mut idle_backend = MemoryBackend::new();
    idle_backend.insert_session(idle.clone());
    let result = Phone::default().send(&mut idle_backend, home.path(), &idle, None, json!({
        "interrupt": true, "parts": [{ "type": "text", "text": "待機中の送信" }]
    })).unwrap();
    assert_eq!(result["queued"], false);
}

#[test]
fn phone_queue_now_can_interrupt_a_waiting_approval_but_default_still_rejects() {
    use hisyocode_core::agent::{AgentEvent, ApprovalKind, Capabilities, RunStatus, TurnOutcome};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let home = tempfile::tempdir().unwrap();
    let request = hisyocode_core::agent::ApprovalRequest {
        id: "approval-live".into(),
        turn_id: "original".into(),
        item_id: None,
        kind: ApprovalKind::Command { command: "cargo test".into(), cwd: std::env::temp_dir().display().to_string() },
        detail: Some("cargo test".into()),
        reason: None,
        diff: None,
    };
    let (supervisor, thread) = live_fake_with_events(
        Capabilities::all(),
        vec![
            AgentEvent::TurnStarted { turn_id: "original".into() },
            AgentEvent::Status { status: RunStatus::WaitingApproval },
            AgentEvent::Approval { request: request.clone() },
        ],
    );
    let (tx, events) = std::sync::mpsc::channel();
    supervisor.handle().subscribe(Arc::new(move |record| {
        let _ = tx.send(record.event.clone());
    }));
    let approval_deadline = Instant::now() + Duration::from_secs(3);
    while supervisor.handle().status(&thread) != Some(SessionStatus::WaitingApproval) {
        assert!(Instant::now() < approval_deadline, "fake thread did not wait for approval");
        std::thread::yield_now();
    }
    let mut row = live_session(&thread);
    row.pending_approvals.push(ApprovalRequest {
        kind: hisyocode_core::session::ApprovalKind::Command,
        detail: "cargo test".into(),
        requested_at: Some(704),
        call_id: "approval-live".into(),
    });
    let key = ThreadKey::of(&row).0;
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let queued = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
        "key": key, "parts": [{ "type": "text", "text": "承認後の項目" }]
    })).body.unwrap();

    let rejected = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
        "id": queued["id"]
    }));
    assert_eq!(rejected.error.as_deref(), Some("承認に答えるまで送信できません"));
    let moved = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
        "id": queued["id"], "interrupt": true
    }));
    assert!(moved.error.is_none(), "{:?}", moved.error);
    assert_eq!(phone.queue.front().unwrap().id, queued["id"]);

    let deadline = Instant::now() + Duration::from_secs(3);
    while supervisor.handle().status(&thread) != Some(SessionStatus::Idle) {
        assert!(Instant::now() < deadline, "fake thread did not return to idle");
        std::thread::yield_now();
    }
    wait_for_event(&events, |event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
    phone.tick(&mut backend.backend);
    assert!(phone.queue.is_empty());
}


#[test]
fn phone_send_now_sends_mid_turn_without_interrupting_when_the_provider_takes_prompts() {
    use hisyocode_core::agent::{
        AgentEvent, Capabilities, FakeAdapter, FakeRule, FakeScript, SessionStatus, StartParams,
        TurnOutcome,
    };
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("phone-mid-turn");
    script.capabilities = Capabilities { steer: false, mid_turn_prompt: true, ..Capabilities::all() };
    script.rules.push(FakeRule {
        text: "working".into(),
        events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
    });
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let (tx, events) = mpsc::channel();
    supervisor.handle().subscribe(Arc::new(move |record| {
        let _ = tx.send(record.event.clone());
    }));
    let thread = supervisor.handle().start(&hisyocode_core::agent::ProviderId("fake".into()), StartParams {
        project: None,
        service_tier: None,
        side_session: false,
        account_profile: None,
        cwd: std::env::temp_dir(),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        fork_from_native_id: None,
        effort: None,
        location: hisyocode_core::agent::location::Location::Native,
    }).unwrap();
    supervisor.handle().send(&thread, "working").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !matches!(events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap(), AgentEvent::TurnStarted { .. }) {}
    assert_eq!(supervisor.handle().status(&thread), Some(SessionStatus::Running));

    let mut row = session();
    row.id = hisyocode_core::session::SessionId(thread.0.clone());
    row.pending_approvals.clear();
    row.turns[0].status = TurnStatus::Running;
    let key = ThreadKey::of(&row).0;
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let result = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.send",
        json!({
            "key": key, "threadId": thread.0, "now": true,
            "parts": [{"type": "text", "text": "方向を変えて"}]
        }),
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(result.body.unwrap()["queued"], false);
    assert!(phone.queue.is_empty());
    loop {
        let event = events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
        if matches!(&event, AgentEvent::Item { text, .. } if text == "方向を変えて") {
            break;
        }
    }
}

#[test]
fn claude_phone_and_mcp_share_only_explicit_new_account_choices() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let location = Location::Native;
    let profiles = account_profiles::AccountHome::for_location(home.path(), &location).unwrap();
    profiles.create("claude", "work").unwrap();
    let mut script = FakeScript::new("account-test");
    script.provider_id = Some("claude".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    let mut row = session();
    row.cwd = Some(folder.path().to_owned());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let mut start = |name: Option<&str>, remember: bool| {
        let mut body = json!({"provider":"claude", "cwd":folder.path()});
        if remember || name.is_some() {
            body["accountProfile"] = json!(name);
            body["rememberAccount"] = json!(remember);
        }
        let response = call(&mut phone, &mut backend, home.path(), "phone.start", body);
        ThreadId(response.body.expect("phone start")["threadId"].as_str().unwrap().into())
    };
    let account = |id: &ThreadId| supervisor.start_meta(id).unwrap().1.account_profile;
    let mcp = || {
        let request = json!({"scope":"full", "tool":"thread_launch", "arguments":{
            "provider":"claude", "folder":folder.path(), "prompt":"hello", "permission_mode":"auto"
        }});
        let result = crate::mcp::call_linked(&supervisor, home.path(), request, || true, None).unwrap();
        ThreadId(result["thread_id"].as_str().unwrap().into())
    };
    assert_eq!(account(&mcp()), None);
    let original = start(Some("work"), true);
    assert_eq!(account(&mcp()).as_deref(), Some("work"));
    assert_eq!(account(&start(None, false)).as_deref(), Some("work"));
    assert_eq!(account(&start(None, true)), None);
    assert_eq!(hisyocode_core::providers::defaults::load(home.path()).providers["claude"].account.as_deref(), Some(""));
    assert_eq!(account(&start(Some("work"), false)).as_deref(), Some("work"));
    assert_eq!(account(&mcp()), None);
    assert_eq!(account(&original).as_deref(), Some("work"));
}

#[test]
fn web_push_uses_phone_notice_transitions_without_apns() {
    let home = tempfile::tempdir().unwrap();
    let paired = crate::phone::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), crate::phone::phone_auth::DeviceKind::Web).unwrap();
    crate::phone::web_push::register(
        home.path(), &paired.device_id,
        &json!({ "subscription": crate::phone::web_push::test_subscription() }),
    ).unwrap();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_owned());
    let mut row = session();
    row.pending_approvals.clear();
    row.turns[0].status = TurnStatus::Running;
    let key = ThreadKey::of(&row);
    backend.insert_session(row);
    let mut phone = Phone::default();
    assert!(phone.tick(&mut backend).is_empty());

    let mut reads = ThreadReads::default();
    reads.0.entry(key.clone()).or_default().observed = Some((704, 9));
    reads.save(home.path()).unwrap();
    let unread = phone.tick(&mut backend);
    assert_eq!(unread.len(), 1);
    assert_eq!((unread[0].status, &unread[0].key), ("unread", &key.0));
    assert!(phone.tick(&mut backend).is_empty());

    let approval = session();
    phone.sessions = vec![approval.clone()];
    let waiting = phone.tick(&mut backend);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].status, "waitingApproval");
    assert!(phone.tick(&mut backend).is_empty());

    let mut completed = approval;
    completed.pending_approvals.clear();
    completed.turns[0].status = TurnStatus::Completed;
    phone.sessions = vec![completed];
    let notices = phone.tick(&mut backend);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].status, "completed");
    assert!(phone.tick(&mut backend).is_empty());
}

#[test]
fn phone_contract_matches_swift_fixtures() {
    use hisyocode_core::providers::model_catalog::{Model, ModelCatalog, ModelList, ModelState};
    let home = tempfile::tempdir().unwrap();
    let session = session();
    let key = ThreadKey::of(&session);
    let mut reads = ThreadReads::default();
    reads.0.entry(key.clone()).or_default().observed = Some((704, 9));
    reads.save(home.path()).unwrap();
    let mut backend = MemoryBackend::new();
    backend.insert_session(session);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let list = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.list",
        json!({}),
    );
    let detail = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.detail",
        json!({ "key": key }),
    );
    let missing = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.detail",
        json!({ "key": "missing" }),
    );
    let status = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.status",
        json!({}),
    );
    let model = |id: &str, efforts: Vec<String>| Model {
        id: id.into(),
        name: id.into(),
        group: None,
        is_default: true,
        resolved_id: None,
        efforts,
        default_effort: None,
        service_tiers: Vec::new(),
        effort_labels: BTreeMap::new(),
        options: Vec::new(),
    };
    let models = json_ok(
        "agent.models".into(),
        Some(ModelCatalog {
            revision: 3,
            refreshing: false,
            entries: vec![ModelList {
                provider: "codex".into(),
                location: Location::Native,
                state: ModelState::Ready,
                failure: None,
                fetched_at_ms: Some(704),
                models: vec![
                    model("gpt-test", vec!["high".into()]),
                    model("default", vec![]),
                ],
            }],
        }),
    );
    let diff = diff_file(
        project_git::FileDiff {
            path: "main.rs".into(),
            deleted: false,
            untracked: false,
            added: 1,
            removed: 1,
            summary: Vec::new(),
            hunks: vec![project_git::Hunk {
                header: "@@ -1 +1 @@".into(),
                lines: vec![
                    project_git::Line {
                        old: Some(1),
                        new: None,
                        mark: '-',
                        text: "old".into(),
                    },
                    project_git::Line {
                        old: None,
                        new: Some(1),
                        mark: '+',
                        text: "new".into(),
                    },
                ],
            }],
        },
        true,
    );
    let actual = json!({
        "pair": crate::phone::phone_auth::Paired {
            device_id: "fixture-device".into(), computer_name: "開発 PC".into(), token: "fixture-only-token".into(),
        },
        "list": list, "detail": detail, "error": missing, "status": status, "models": models,
        "diff": json_ok("phone.diff".into(), vec![diff]),
        "noModelUpdate": json_ok("agent.models".into(), Option::<ModelCatalog>::None),
    });
    let mut expected: Value = serde_json::from_str(include_str!(
        "../../../../../phone/HisyocodeKit/Tests/HisyocodeKitTests/Fixtures/contract.json"
    ))
    .unwrap();
    for project in expected["list"]["body"].as_array_mut().unwrap() {
        for thread in project["threads"].as_array_mut().unwrap() {
            thread["pin"] = Value::Null;
        }
    }
    let detail = &mut expected["detail"]["body"];
    detail["thread"]["pin"] = Value::Null;
    detail["permissions"] = json!(["Supervised", "AutoEdits", "AutoReview", "Auto", "FullAccess"]);
    detail["permissionLabels"] = json!({
        "Supervised": "毎回確認", "AutoEdits": "編集は自動", "AutoReview": "自動審査",
        "Auto": "自動判定", "FullAccess": "確認なし",
    });
    detail["preferSteer"] = json!(false);
    detail["canSendDuringTurn"] = json!(false);
    assert_eq!(actual, expected);
}

#[test]
fn phone_prefers_generated_titles_and_keeps_manual_titles() {
    let home = tempfile::tempdir().unwrap();
    let session = session();
    let key = ThreadKey::of(&session);
    let path = hisyocode_core::threads::threads_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, json!({
        "threads": { key.0.clone(): { "generated_title": { "attempted": "Refined", "title": "自動タイトル" } } }
    }).to_string()).unwrap();
    let titles = GeneratedTitles::load(home.path());
    let mut meta = MetaStore::default();
    let reads = ThreadReads::default();
    assert_eq!(
        summary(&session, ThreadKey::of(&session), &meta, &reads, &titles, None, 0).title,
        "自動タイトル"
    );
    meta.set_title(key, "手動タイトル", 1);
    assert_eq!(
        summary(&session, ThreadKey::of(&session), &meta, &reads, &titles, None, 0).title,
        "手動タイトル"
    );
}

#[test]
fn phone_mark_read_preserves_new_activity_and_desktop_updates() {
    let home = tempfile::tempdir().unwrap();
    let old = ThreadKey("codex/existing".into());
    let second = ThreadKey("codex/new".into());
    let mut base = ThreadReads::default();
    base.0.entry(old.clone()).or_default().observed = Some((704, 9));
    base.save(home.path()).unwrap();
    let mut changed = base.clone();
    changed.0.entry(second.clone()).or_default().observed = Some((710, 2));
    ThreadReads::mark_from_remote(home.path(), old.clone(), Some((704, 9)), false).unwrap();
    changed.save_changes(home.path(), &base).unwrap();
    let saved = ThreadReads::load(home.path());
    assert!(!saved.0[&old].unread());
    assert!(saved.0[&second].unread());
    ThreadReads::mark_from_remote(home.path(), second.clone(), Some((704, 9)), false).unwrap();
    assert!(ThreadReads::load(home.path()).0[&second].unread());
}

#[test]
fn slow_delivery_is_accepted_shown_and_kept_when_it_fails() {
    let home = tempfile::tempdir().unwrap();
    let mut row = session();
    row.pending_approvals.clear();
    row.turns[0].status = TurnStatus::Completed;
    let key = ThreadKey::of(&row).0;
    let id = row.id.clone();
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let item = |name: &str| Queued {
        id: name.into(), key: key.clone(), thread_id: None, options: Default::default(), error: None,
        parts: vec![AgentPromptPart::Text { text: name.into() }],
    };
    let (tx, order) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let first = tx.clone();
    let started = Instant::now();
    phone.dispatch(home.path(), id.clone(), item("first"), Job::Later(Box::new(move || {
        gate.recv().unwrap();
        first.send("first").unwrap();
        (None, Err("届きませんでした".into()))
    }))).map_err(|error| error.message).unwrap();
    phone.dispatch(home.path(), id, item("second"), Job::Later(Box::new(move || {
        tx.send("second").unwrap();
        (None, Ok(()))
    }))).map_err(|error| error.message).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));

    let detail = |phone: &mut Phone, backend: &mut Loopback<MemoryBackend>| call(phone, backend, home.path(),
        "phone.detail", json!({ "key": key, "web": true })).body.unwrap()["queue"].clone();
    let rows = detail(&mut phone, &mut backend);
    assert_eq!(rows[0]["id"], "first");
    assert_eq!(rows[0]["sending"], true);
    assert_eq!(rows[1]["id"], "second");
    let later = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
        "key": key, "sendId": "third", "parts": [{ "type": "text", "text": "third" }]
    })).body.unwrap();
    assert_eq!(later, json!({ "queued": true, "id": "third" }));
    phone.tick(&mut backend.backend);
    assert_eq!(phone.queue.len(), 1, "a later prompt must wait for the ones on their way");
    let saved = Phone::load(Some(home.path()));
    assert_eq!(saved.queue.iter().map(|item| (item.id.as_str(), item.error.as_deref())).collect::<Vec<_>>(),
        [("first", Some(DELIVERY_LOST)), ("second", Some(DELIVERY_LOST)), ("third", None)]);

    release.send(()).unwrap();
    assert_eq!(order.recv_timeout(Duration::from_secs(3)), Ok("first"));
    assert_eq!(order.recv_timeout(Duration::from_secs(3)), Ok("second"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !phone.delivering.is_empty() {
        assert!(Instant::now() < deadline, "deliveries did not finish");
        phone.collect_deliveries(home.path());
    }
    let rows = detail(&mut phone, &mut backend);
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["id"], "first");
    assert_eq!(rows[0]["error"], "届きませんでした");
    assert_eq!(rows[1]["id"], "third");
}

#[test]
fn send_during_a_turn_that_just_ended_starts_the_next_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut row = session();
    row.pending_approvals.clear();
    row.turns[0].status = TurnStatus::Completed;
    let key = ThreadKey::of(&row).0;
    let mut backend = MemoryBackend::new();
    backend.insert_session(row);
    let mut backend = Loopback::new(backend);
    let reply = call(&mut Phone::default(), &mut backend, home.path(), "phone.send", json!({
        "key": key, "now": true, "parts": [{ "type": "text", "text": "続けて" }]
    }));
    assert_eq!(reply.body, Some(json!({ "queued": false })), "{:?}", reply.error);
    assert_eq!(backend.backend.recorded_sends().len(), 1);
}

#[test]
fn retried_send_returns_original_reply_and_delivers_or_enqueues_once() {
    let home = tempfile::tempdir().unwrap();
    for queued in [false, true] {
        let mut row = session();
        if !queued {
            row.pending_approvals.clear();
            row.turns[0].status = TurnStatus::Completed;
        }
        let body = json!({
            "key": ThreadKey::of(&row), "sendId": "same-draft",
            "parts": [{"type": "text", "text": "次のタスク"}]
        });
        let mut backend = MemoryBackend::new();
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let first = call(&mut phone, &mut backend, home.path(), "phone.send", body.clone()).body.unwrap();
        let retry = call(&mut phone, &mut backend, home.path(), "phone.send", body).body.unwrap();
        assert_eq!(first["queued"], queued);
        assert_eq!(retry, first);
        assert_eq!(phone.queue.len(), usize::from(queued));
        assert_eq!(backend.backend.recorded_sends().len(), usize::from(!queued));
    }
}

#[test]
fn queued_prompt_restores_photos_and_options_until_removed() {
    let home = tempfile::tempdir().unwrap();
    let mut backend = MemoryBackend::new();
    let live = ThreadInfo {
        parent: None,
        delegated: false,
        account_profile: None,
        thread_id: ThreadId("thread-1".into()),
        provider: hisyocode_core::agent::ProviderId("codex".into()),
        native_session_id: None,
        status: SessionStatus::WaitingApproval,
        pending_approvals_count: 1,
        started_at_ms: 10,
        location: Location::Native,
        supports_images: true,
        prompt_title: None,
        available_commands: None, sidebar: None,
        last_outcome: None,
    };
    let mut phone = Phone::load(Some(home.path()));
    let parts = json!([
        {"type": "text", "text": "写真を確認"},
        {"type": "image", "name": "photo.jpg", "dataBase64": "YWJj"}
    ]);
    let result = phone.send(&mut backend, home.path(), &session(), Some(&live), json!({
        "parts": parts, "options": {"model": "selected", "effort": "high"}
    })).unwrap();
    drop(phone);

    let mut restored = Phone::load(Some(home.path()));
    let item = &restored.queue[0];
    assert_eq!(restored.queue.len(), 1);
    assert_eq!(item.id, result["id"]);
    assert_eq!(item.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(item.key, ThreadKey::of(&session()).0);
    assert_eq!(json!(item.parts), parts);
    assert_eq!(item.options.model.as_deref(), Some("selected"));
    assert_eq!(item.options.effort.as_deref(), Some("high"));
    restored.edit_queue(&mut backend, home.path(), "phone.queueRemove", &result).unwrap();
    assert!(Phone::load(Some(home.path())).queue.is_empty());
}

#[test]
fn queue_save_failure_leaves_draft_unaccepted_and_corrupt_file_intact() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".hisyocode");
    std::fs::write(&dir, "blocked").unwrap();
    let mut backend = MemoryBackend::new();
    let row = session();
    let body = json!({"parts": [{"type": "text", "text": "次のタスク"}]});
    let mut phone = Phone::default();
    assert_eq!(phone.send(&mut backend, home.path(), &row, None, body.clone()).unwrap_err(), "キューを保存できません");
    assert!(phone.queue.is_empty());

    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("phone-queue.json");
    std::fs::write(&path, "[").unwrap();
    let mut phone = Phone::load(Some(home.path()));
    assert!(phone.send(&mut backend, home.path(), &row, None, body).is_err());
    assert!(phone.queue.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), b"[");
}

#[test]
fn phone_queue_delivers_after_approval_and_stops_after_send_failure() {
    let home = tempfile::tempdir().unwrap();
    let mut session = session();
    let key = ThreadKey::of(&session).0;
    let mut backend = MemoryBackend::new();
    backend.phone_home = Some(home.path().to_path_buf());
    backend.insert_session(session.clone());
    let mut backend = Loopback::new(backend);
    let mut phone = Phone::default();
    let result = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.send",
        json!({
            "key": key, "parts": [{"type": "text", "text": "次のタスク"}]
        }),
    );
    assert_eq!(result.body.unwrap()["queued"], true);
    phone.tick(&mut backend.backend);
    assert!(backend.backend.recorded_sends().is_empty());
    session.turns[0].status = TurnStatus::Completed;
    session.pending_approvals.clear();
    phone.sessions = vec![session];
    backend.backend.set_send_result(Err("busy".into()));
    phone.tick(&mut backend.backend);
    phone.tick(&mut backend.backend);
    assert_eq!(backend.backend.recorded_sends().len(), 1);
    let item = &phone.queue[0];
    assert_eq!(item.error.as_deref(), Some("busy"));
    assert_eq!(Phone::load(Some(home.path())).queue[0].error.as_deref(), Some("busy"));
    let id = item.id.clone();
    backend.backend.set_send_result(Ok("sent".into()));
    let result = call(
        &mut phone,
        &mut backend,
        home.path(),
        "phone.queueNow",
        json!({ "id": id }),
    );
    assert!(result.error.is_none());
    assert_eq!(backend.backend.recorded_sends()[1].text, "次のタスク");
    assert!(phone.queue.is_empty());
    assert!(Phone::load(Some(home.path())).queue.is_empty());
}
