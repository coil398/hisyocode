use super::*;

fn fixture() -> (tempfile::TempDir, Supervisor) {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some("codex".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    (home, supervisor)
}

fn launch_thread(supervisor: &Supervisor, home: &Path) -> String {
    call(supervisor, home, Scope::Full, "thread_launch", json!({
        "folder":home, "provider":"codex", "permission_mode":"supervised", "prompt":"hello"
    }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned()
}

#[test]
fn archive_tools_are_registered_as_supervised() {
    for name in ["thread_archive", "thread_unarchive", "thread_pin", "thread_unpin"] {
        assert_eq!(TOOLS.iter().find(|tool| tool.name == name).unwrap().scope, Scope::Supervised);
        assert_eq!(schema(name)["required"], json!(["thread_id"]));
    }
}

#[test]
fn local_archive_identifies_only_the_callers_own_thread() {
    use crate::phone::phone_sidebar::{Edit, PhoneSidebar};
    let (home, supervisor) = fixture();
    let target = launch_thread(&supervisor, home.path());
    let other = launch_thread(&supervisor, home.path());
    let caller = supervisor.mcp_caller(&ThreadId(target.clone())).unwrap();
    let other_caller = supervisor.mcp_caller(&ThreadId(other)).unwrap();
    let sidebar = PhoneSidebar::default();
    for (caller, expected) in [(Some(caller.as_str()), true), (Some(other_caller.as_str()), false), (None, false)] {
        std::thread::scope(|scope| {
            let request = scope.spawn(|| call_external(&supervisor, home.path(), Scope::Supervised,
                "thread_archive", json!({"thread_id":target}), None, || true, caller, Some(&sidebar)));
            while !request.is_finished() {
                sidebar.apply_edits(|key, edit, reply| {
                    assert_eq!(key, ThreadKey(format!("codex/{target}")));
                    assert!(matches!(edit, Edit::McpArchive { own_thread } if own_thread == expected));
                    reply.complete(Ok(()));
                    Ok(())
                });
                std::thread::park_timeout(Duration::from_millis(1));
            }
            assert_eq!(request.join().unwrap().unwrap(), json!({"ok":true}));
        });
    }
    supervisor.shutdown();
}

#[test]
fn archive_and_unarchive_round_trip() {
    use hisyocode_core::{agent::{FakeAdapter, FakeScript}, threads::Placement};
    use crate::phone::phone_sidebar::{Edit, PhoneSidebar};
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some("codex".into());
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let started = launch(&supervisor, home.path(), Scope::Full, parse(json!({
        "folder":home.path(), "provider":"codex", "permission_mode":"supervised", "prompt":"hello"
    })).unwrap(), None).unwrap();
    let id = started["thread_id"].as_str().unwrap().to_owned();
    let key = ThreadKey(format!("codex/{id}"));

    let sidebar = PhoneSidebar::default();
    let result = std::thread::scope(|scope| {
        let request = scope.spawn(|| call_linked(&supervisor, home.path(), json!({"scope":"supervised",
            "tool":"thread_archive", "arguments":{"thread_id":id}}), || true, Some(&sidebar)));
        while !request.is_finished() {
            sidebar.apply_edits(|received, edit, reply| {
                assert_eq!(received, key);
                assert!(matches!(edit, Edit::McpArchive { own_thread: false }));
                reply.complete(Ok(()));
                Ok(())
            });
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
        request.join().unwrap()
    });
    result.unwrap();
    let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert!(!matches!(store.threads.get(&key).map(|meta| &meta.placement), Some(Placement::Archived { .. })));
    assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read", "tool":"thread_archive",
        "arguments":{"thread_id":id}}), || true, Some(&sidebar)).unwrap_err(), "権限がありません");
    assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"supervised", "tool":"thread_archive",
        "arguments":{"thread_id":"h-missing"}}), || true, Some(&sidebar)).unwrap_err(), "スレッドが見つかりません");
    let after_rejections = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(after_rejections.threads, store.threads);

    hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
        let undo = store.archive(key.clone(), 1);
        ((), store.threads.get(&key) != undo.previous.as_ref())
    }).unwrap();
    call(&supervisor, home.path(), Scope::Supervised, "thread_unarchive", json!({"thread_id":id}), || true, None).unwrap();
    let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(store.threads[&key].placement, Placement::Active);
    assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_unarchive", json!({"thread_id":id}), || true, None).is_err());

    let before = store.threads.len();
    assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_archive", json!({"thread_id":"h-missing"}), || true, None).is_err());
    let after = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(after.threads.len(), before);
    supervisor.shutdown();
}

#[test]
fn pin_and_unpin_share_the_desktop_pin_state() {
    let (home, supervisor) = fixture();
    let id = launch_thread(&supervisor, home.path());
    let other = launch_thread(&supervisor, home.path());
    let key = ThreadKey(format!("codex/{id}"));
    let other_key = ThreadKey(format!("codex/{other}"));
    let pinned = |id: &str| call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None)
        .unwrap()["pinned"].as_bool().unwrap();

    assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"supervised", "tool":"thread_pin",
        "arguments":{"thread_id":id}}), || true, None).unwrap(), json!({"ok":true}));
    assert!(pinned(&id));
    call(&supervisor, home.path(), Scope::Supervised, "thread_unpin", json!({"thread_id":id}), || true, None).unwrap();
    assert!(!pinned(&id));
    assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read", "tool":"thread_pin",
        "arguments":{"thread_id":id}}), || true, None).unwrap_err(), "権限がありません");
    assert!(!pinned(&id));

    call(&supervisor, home.path(), Scope::Supervised, "thread_pin", json!({"thread_id":id}), || true, None).unwrap();
    call(&supervisor, home.path(), Scope::Supervised, "thread_pin", json!({"thread_id":id}), || true, None).unwrap();
    let first = hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].pin;
    assert!(first.is_some());
    // デスクトップで付けたピンも MCP から外せる。
    hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
        store.change_pin(other_key.clone(), hisyocode_core::threads::ThreadPin::Pin, 1);
        ((), true)
    }).unwrap();
    assert!(pinned(&other));
    let rows = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
    assert!(rows["threads"].as_array().unwrap().iter().all(|row| row["pinned"] == true));
    call_linked(&supervisor, home.path(), json!({"scope":"supervised", "tool":"thread_unpin",
        "arguments":{"thread_id":other}}), || true, None).unwrap();
    let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert_eq!(store.threads[&key].pin, first);
    assert_eq!(store.threads[&other_key].pin, None);

    let before = store.threads.len();
    assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_pin", json!({"thread_id":"h-missing"}), || true, None).is_err());
    assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads.len(), before);
    supervisor.shutdown();
}

#[test]
fn list_and_read_report_pin_archive_and_filter_archived_threads() {
    let (home, supervisor) = fixture();
    let pinned_id = launch_thread(&supervisor, home.path());
    let archived_id = launch_thread(&supervisor, home.path());
    let pinned_key = ThreadKey(format!("codex/{pinned_id}"));
    let archived_key = ThreadKey(format!("codex/{archived_id}"));
    hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
        store.pin(pinned_key.clone(), 1);
        store.archive(archived_key.clone(), 1);
        ((), true)
    }).unwrap();

    for args in [json!({}), json!({"include_archived":false})] {
        let threads = call(&supervisor, home.path(), Scope::Read, "thread_list", args, || true, None).unwrap();
        let rows = threads["threads"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["thread_id"], pinned_id);
        assert_eq!(rows[0]["pinned"], true);
        assert_eq!(rows[0]["archived"], false);
    }
    let threads = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({"include_archived":true}), || true, None).unwrap();
    let rows = threads["threads"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let archived = rows.iter().find(|row| row["thread_id"] == archived_id).unwrap();
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["pinned"], false);

    for (id, pinned, archived) in [(&pinned_id, true, false), (&archived_id, false, true)] {
        let result = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
        assert_eq!(result["pinned"], pinned);
        assert_eq!(result["archived"], archived);
    }
    supervisor.shutdown();
}

#[test]
fn list_stays_in_the_callers_project_even_from_an_outside_folder() {
    use hisyocode_core::agent_projects;
    let (home, supervisor) = fixture();
    let home = home.path();
    let start = |folder: &str| {
        let folder = home.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        call(&supervisor, home, Scope::Full, "thread_launch", json!({
            "folder":folder, "provider":"codex", "permission_mode":"supervised", "prompt":"hello"
        }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned()
    };
    let project = |name: &str, folder: &str| agent_projects::create(home, name.into(), "".into(), "".into(), vec![
        agent_projects::ProjectFolder { location: Location::Native, remote: None, path: home.join(folder).display().to_string() },
    ]).unwrap();
    let mut workspaces = hisyocode_core::project::workspaces::Workspaces::default();
    workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: home.join("plan").to_string_lossy().into_owned(), ..Default::default()
    });
    workspaces.save(home).unwrap();
    let (mine, other) = (project("企画", "plan"), project("別件", "other"));
    // 呼び出し元はプロジェクトのフォルダの外で動き、`stray` は同じフォルダにいるが所属がない。
    let (caller, member, outsider, stray) = (start("api"), start("plan"), start("other"), start("plan"));
    for (id, project) in [(&caller, &mine), (&member, &mine), (&outsider, &other)] {
        agent_projects::set_project(home, &ThreadKey(format!("codex/{id}")), Some(project.id.clone())).unwrap();
    }
    let list = |args: Value, from: Option<&String>| {
        let key = from.map(|id| supervisor.mcp_caller(&ThreadId(id.clone())).unwrap());
        let result = call(&supervisor, home, Scope::Read, "thread_list", args, || true, key.as_deref())?;
        Ok::<_, String>(result["threads"].as_array().unwrap().iter().map(|row| {
            (row["thread_id"].as_str().unwrap().to_owned(), row["project_name"].as_str().map(str::to_owned))
        }).collect::<std::collections::BTreeMap<_, _>>())
    };
    let rows = |threads: &[(&String, Option<&str>)]| threads.iter()
        .map(|(id, project)| ((*id).clone(), project.map(str::to_owned))).collect::<std::collections::BTreeMap<_, _>>();
    let in_mine = rows(&[(&caller, Some("企画")), (&member, Some("企画"))]);
    let everything = rows(&[(&caller, Some("企画")), (&member, Some("企画")), (&outsider, Some("別件")), (&stray, None)]);

    assert_eq!(list(json!({}), Some(&caller)).unwrap(), in_mine);
    assert_eq!(list(json!({"project":"all"}), Some(&caller)).unwrap(), everything);
    let (planned, unassigned) = ((&member, Some("企画")), (&stray, None));
    assert_eq!(list(json!({"workspace":1}), Some(&caller)).unwrap(), rows(&[planned]));
    assert_eq!(list(json!({"workspace":1,"project":"all"}), Some(&caller)).unwrap(), rows(&[planned, unassigned]));
    assert_eq!(list(json!({"project":"別件"}), Some(&caller)).unwrap(), rows(&[(&outsider, Some("別件"))]));
    assert_eq!(list(json!({"project":mine.id}), Some(&outsider)).unwrap(), in_mine);
    assert_eq!(list(json!({}), Some(&stray)).unwrap(), everything);
    assert_eq!(list(json!({}), None).unwrap(), everything);
    assert_eq!(list(json!({"project":"なし"}), Some(&caller)).unwrap_err(), "プロジェクト「なし」が見つかりません");
    supervisor.shutdown();
}

#[test]
fn archive_tool_updates_default_and_inclusive_lists() {
    use crate::phone::phone_sidebar::{Edit, PhoneSidebar};
    let (home, supervisor) = fixture();
    let id = launch_thread(&supervisor, home.path());
    let key = ThreadKey(format!("codex/{id}"));
    let sidebar = PhoneSidebar::default();
    let result = std::thread::scope(|scope| {
        let request = scope.spawn(|| call_linked(&supervisor, home.path(), json!({"scope":"supervised",
            "tool":"thread_archive", "arguments":{"thread_id":id}}), || true, Some(&sidebar)));
        while !request.is_finished() {
            sidebar.apply_edits(|received, edit, reply| {
                assert_eq!(received, key);
                assert!(matches!(edit, Edit::McpArchive { own_thread: false }));
                hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
                    let undo = store.archive(key.clone(), 1);
                    ((), store.threads.get(&key) != undo.previous.as_ref())
                }).unwrap();
                reply.complete(Ok(()));
                Ok(())
            });
            std::thread::park_timeout(Duration::from_millis(1));
        }
        request.join().unwrap()
    });
    result.unwrap();
    let default = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
    assert!(default["threads"].as_array().unwrap().is_empty());
    let inclusive = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({"include_archived":true}), || true, None).unwrap();
    assert_eq!(inclusive["threads"][0]["thread_id"], id);
    assert_eq!(inclusive["threads"][0]["archived"], true);
    supervisor.shutdown();
}

#[test]
fn list_and_read_report_model_effort_and_account() {
    let (home, supervisor) = fixture();
    let id = launch_thread(&supervisor, home.path());
    supervisor.shutdown();
    let accounts = hisyocode_core::providers::account_profiles::AccountHome::for_location(home.path(), &Location::Native).unwrap();
    accounts.create("codex", "work").unwrap();
    accounts.set_label("codex", Some("work"), "仕事用").unwrap();
    hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
        store.threads.entry(ThreadKey(format!("codex/{id}"))).or_default().effort = Some("high".into());
        ((), true)
    }).unwrap();
    let (_, supervisor) = fixture();
    for (account, name) in [(None, "既定のアカウント"), (Some("work"), "仕事用")] {
        let mut meta = event_replay::load_meta(home.path(), &id).unwrap();
        meta.model = Some("gpt-6.3-astra".into());
        meta.account_profile = account.map(str::to_owned);
        event_replay::save_meta(home.path(), &meta).unwrap();
        let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
        let read = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
        assert_eq!(listed["threads"][0]["model"], "gpt-6.3-astra");
        assert_eq!(read["model"]["model"], "gpt-6.3-astra");
        for row in [&listed["threads"][0], &read] {
            assert_eq!(row["effort"], "high");
            assert_eq!(row["account"], json!(account));
            assert_eq!(row["account_name"], name);
        }
    }
    supervisor.shutdown();
}

#[test]
fn list_and_read_use_sidebar_title_precedence() {
    let (home, supervisor) = fixture();
    let manual_id = launch_thread(&supervisor, home.path());
    let generated_id = launch_thread(&supervisor, home.path());
    let manual_key = ThreadKey(format!("codex/{manual_id}"));
    let generated_key = ThreadKey(format!("codex/{generated_id}"));
    hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
        store.set_title(manual_key.clone(), "手動の名前", 1);
        store.threads.entry(generated_key.clone()).or_default().generated_title.title = Some("生成した名前".into());
        ((), true)
    }).unwrap();
    let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
    for (id, expected) in [(&manual_id, "手動の名前"), (&generated_id, "生成した名前")] {
        let row = listed["threads"].as_array().unwrap().iter().find(|row| row["thread_id"] == *id).unwrap();
        assert_eq!(row["title"], expected);
        let result = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
        assert_eq!(result["title"], expected);
    }
    supervisor.shutdown();
}
