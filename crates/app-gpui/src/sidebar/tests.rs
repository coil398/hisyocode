use super::*;
use hisyocode_core::session::{
    AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnStatus,
};

#[test]
fn writer_applies_archives_before_reporting_finish_archive_notices() {
    let home = tempfile::tempdir().unwrap();
    let finished = session("finished", "finished", TurnStatus::Completed);
    let inactive = session("inactive", "inactive", TurnStatus::Completed);
    let finished_key = ThreadKey::of(&finished);
    let inactive_key = ThreadKey::of(&inactive);
    let mut sidebar = Sidebar::load_from(home.path().to_owned());
    sidebar.pending.enqueue(PendingOp::Pin { key: ThreadKey("codex/unsaved-pin".into()) }, 1);
    let expected_pending = sidebar.pending.clone();
    expected_pending.save(home.path()).unwrap();
    sidebar.start_background_saves();

    for (session, key, finished_reply) in [
        (&finished, &finished_key, true),
        (&inactive, &inactive_key, false),
    ] {
        let candidate = AutoPlacementCandidate::new(key.clone(), session, &sidebar.store);
        assert!(sidebar.apply_auto_placement(&[candidate], true, false, finished_reply).is_empty());
        assert!(!threads::is_archived(sidebar.store.threads.get(key)));
    }
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let (archived, noticed) = loop {
        if let Some(result) = sidebar.poll_auto_placement() {
            break result;
        }
        assert!(std::time::Instant::now() < until, "archive writer did not finish");
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert_eq!(archived, [inactive_key.clone()]);
    assert_eq!(noticed, [finished_key.clone()]);
    assert_eq!(PendingQueue::load(home.path()).unwrap(), expected_pending);
    for key in [&finished_key, &inactive_key] {
        assert!(threads::is_archived(sidebar.store.threads.get(key)));
        assert!(threads::is_archived(MetaStore::load(home.path()).unwrap().threads.get(key)));
    }
}

#[test]
fn finish_archive_toast_keeps_its_display_time_while_hidden() {
    let mut sidebar = Sidebar { now_ms: 100, ..Default::default() };
    let key = ThreadKey("codex/finished".into());
    sidebar.show_finish_archive_toast("archived".into(), key, true);
    sidebar.now_ms = 20_000;
    assert!(sidebar.visible_toast().is_some());
    sidebar.sync_finish_toast_visibility(false);
    sidebar.now_ms += 9_999;
    assert!(sidebar.visible_toast().is_some());
    sidebar.now_ms += 1;
    assert!(sidebar.visible_toast().is_none());
}

#[test]
fn absorb_disk_picks_up_a_length_change_at_the_same_mtime() {
    let home = tempfile::tempdir().unwrap();
    let base = home.path();
    let path = threads::threads_path(base);
    let mut disk = MetaStore::default();
    disk.save(base).unwrap();
    let mut sidebar = Sidebar::load_from(base.to_owned());
    let original = sidebar.disk_stamp.unwrap();
    assert!(!sidebar.absorb_disk());

    let key = ThreadKey("codex/external-edit".into());
    disk.set_title(key.clone(), "別のウィンドウで編集", sidebar.now_ms);
    disk.save(base).unwrap();
    std::fs::File::options().write(true).open(&path).unwrap()
        .set_modified(original.modified).unwrap();

    assert_eq!(DiskStamp::read(base).unwrap().modified, original.modified);
    assert!(sidebar.absorb_disk());
    assert_eq!(sidebar.store.threads[&key].title.as_deref(), Some("別のウィンドウで編集"));
    assert!(!sidebar.absorb_disk());
}

#[test]
fn archive_remains_after_undoing_a_title_edit() {
    let home = tempfile::tempdir().unwrap();
    let key = ThreadKey("codex/h-undo".into());
    let mut sidebar = Sidebar::load_from(home.path().to_owned());
    let before = sidebar.store.set_title(key.clone(), "元の名前", sidebar.now_ms);
    sidebar.persist_undos(vec![before], Vec::new());
    let rename = sidebar.store.set_title(key.clone(), "新しい名前", sidebar.now_ms);
    sidebar.commit_all(vec![rename], Vec::new(), "名前を変更");
    let candidate = AutoPlacementCandidate::new(key.clone(), &session("h-undo", "元の名前", TurnStatus::Completed), &sidebar.store);
    assert_eq!(sidebar.apply_auto_placement(&[candidate], true, false, false), [key.clone()]);
    sidebar.undo().unwrap();
    let saved = MetaStore::load(home.path()).unwrap();
    assert!(threads::is_archived(saved.threads.get(&key)));
    assert_eq!(saved.threads[&key].title.as_deref(), Some("元の名前"));
}

#[test]
fn host_pin_uses_latest_saved_rank_and_can_be_undone() {
    for background in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let sessions = [
            session("phone-pin", "phone", TurnStatus::Completed),
            session("host-pin", "host", TurnStatus::Completed),
        ];
        let phone = ThreadKey::of(&sessions[0]);
        let host = ThreadKey::of(&sessions[1]);
        let mut sidebar = Sidebar::load_from(home.path().to_owned());
        if background {
            sidebar.start_background_saves();
        }
        MetaStore::update_pin(home.path(), phone.clone(), threads::ThreadPin::Pin, 1).unwrap();
        assert!(sidebar.store.threads.is_empty());
        sidebar.pin(&sessions, &host).unwrap();
        drop(sidebar.take_writer());

        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&phone].pin, Some(0));
        assert_eq!(saved.threads[&host].pin, Some(1));

        sidebar.undo().unwrap();
        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&phone].pin, Some(0));
        assert!(saved.threads.get(&host).is_none_or(|meta| meta.pin.is_none()));
    }
}

#[test]
fn pin_move_from_stale_sidebar_keeps_phone_unpin_and_title() {
    use threads::ThreadPin;

    let home = tempfile::tempdir().unwrap();
    let sessions = [session("a", "A", TurnStatus::Completed), session("b", "B", TurnStatus::Completed)];
    let [a, b] = sessions.each_ref().map(ThreadKey::of);
    let mut disk = MetaStore::default();
    disk.set_pins(&[a, b.clone()], 1);
    disk.set_title(b.clone(), "古いタイトル", 1);
    disk.save(home.path()).unwrap();
    let mut sidebar = Sidebar::load_from(home.path().to_owned());
    sidebar.now_ms = 3;
    let mut disk = MetaStore::load(home.path()).unwrap();
    disk.set_title(b.clone(), "スマホで変更したタイトル", 2);
    disk.save(home.path()).unwrap();
    MetaStore::update_pin(home.path(), b.clone(), ThreadPin::Unpin, 2).unwrap();

    sidebar.move_pin(&sessions, &b, -1).unwrap();
    sidebar.persist_now();
    let saved = MetaStore::load(home.path()).unwrap();
    assert_eq!(saved.threads[&b].pin, None);
    assert_eq!(saved.threads[&b].title.as_deref(), Some("スマホで変更したタイトル"));
}

fn session(id: &str, title: &str, status: TurnStatus) -> Session {
    let mut session = Session {
        id: SessionId(id.to_string()),
        agent: AgentKind::Codex,
        title: Some(title.to_string()),
        title_from_provider: false,
        cwd: None,
        location: None,
        git: None,
        parent: None,
        model: ModelSelection {
            model: None,
            effort: None,
            service_tier: None,
            provider: None,
        },
        turns: Vec::new(),
        pending_approvals: Vec::new(),
        usage: TokenUsage {
            input: 0,
            cached_input: 0,
            cache_write: 0,
            output: 0,
            reasoning: 0,
        },
        context: None,
        goal: None,
        context_updated_at: None,
        compacting_since: None,
        started_at: None,
        updated_at: Some(10),
    };
    session.turns.push(Turn {
        index: 0,
        status,
        started_at: None,
        completed_at: None,
        items: Vec::new(),
        usage: None,
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    });
    session
}

#[test]
fn pin_settle_snooze_archive_and_undo() {
    let sessions = vec![
        session("s", "one", TurnStatus::Completed),
        session("run", "two", TurnStatus::Running),
    ];
    let mut sidebar = Sidebar::empty();
    sidebar.now_ms = 1_000;
    let key = ThreadKey::of(&sessions[0]);
    sidebar.pin(&sessions, &key).unwrap();
    assert_eq!(sidebar.sections(&sessions).pinned, vec![key.clone()]);
    sidebar.settle(&sessions, &key).unwrap();
    assert_eq!(sidebar.sections(&sessions).settled, vec![key.clone()]);
    sidebar.undo().unwrap();
    assert_eq!(sidebar.sections(&sessions).pinned, vec![key.clone()]);
    sidebar.snooze(&sessions, &key).unwrap();
    assert_eq!(sidebar.sections(&sessions).snoozed, vec![key.clone()]);
    sidebar.wake(&sessions, &key).unwrap();
    assert_eq!(sidebar.sections(&sessions).pinned, vec![key.clone()]);
    sidebar.archive(&sessions, &key).unwrap();
    assert!(sidebar.sections(&sessions).pinned.is_empty());
    assert!(sidebar.sections(&sessions).active.is_empty() || !sidebar.sections(&sessions).pinned.contains(&key));
    sidebar.unarchive(&sessions, &key).unwrap();
    let sections = sidebar.sections(&sessions);
    assert!(sections.pinned.contains(&key) || sections.active.contains(&key));
    assert_eq!(sidebar.sections(&sessions).working[0], ThreadKey::of(&sessions[1]));
}

#[test]
fn unknown_thread_is_rejected() {
    let mut sidebar = Sidebar::empty();
    let err = sidebar.pin(&[], &ThreadKey("codex/missing".into())).unwrap_err();
    assert_eq!(err, "スレッドが見つかりません");
}

#[test]
fn toast_is_visible_for_five_seconds_then_expires() {
    let sessions = vec![session("s", "one", TurnStatus::Completed)];
    let mut sidebar = Sidebar::empty();
    sidebar.now_ms = 1_000;
    let key = ThreadKey::of(&sessions[0]);
    sidebar.pin(&sessions, &key).unwrap();
    let toast = sidebar.visible_toast().expect("toast");
    assert_eq!(toast.message, "ピン留め");
    assert_eq!(toast.expires_at, 1_000 + TOAST_MS);
    sidebar.now_ms = 1_000 + TOAST_MS - 1;
    assert!(sidebar.visible_toast().is_some());
    sidebar.now_ms = 1_000 + TOAST_MS;
    assert!(sidebar.visible_toast().is_none());
}

#[test]
fn drop_and_range_settle_can_be_undone() {
    let sessions = vec![
        session("a", "one", TurnStatus::Completed),
        session("b", "two", TurnStatus::Completed),
        session("c", "three", TurnStatus::Completed),
    ];
    let mut sidebar = Sidebar::empty();
    sidebar.now_ms = 1_000;
    let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
    sidebar
        .drop_keys(
            &sessions,
            &keys[0..2],
            DropTarget::Section("pinned".into()),
        )
        .unwrap();
    assert_eq!(sidebar.sections(&sessions).pinned, keys[0..2]);
    sidebar
        .drop_keys(
            &sessions,
            &[keys[1].clone()],
            DropTarget::Index {
                section: "pinned".into(),
                index: 0,
            },
        )
        .unwrap();
    assert_eq!(
        sidebar.sections(&sessions).pinned,
        vec![keys[1].clone(), keys[0].clone()]
    );
    sidebar.settle_range(&sessions, &keys[0..2]).unwrap();
    assert_eq!(sidebar.sections(&sessions).settled.len(), 2);
    sidebar.undo().unwrap();
    assert_eq!(
        sidebar.sections(&sessions).pinned,
        vec![keys[1].clone(), keys[0].clone()]
    );
    assert!(sidebar.visible_toast().is_none());
}

#[test]
fn drop_rejects_unknown_thread_and_target() {
    let sessions = vec![session("s", "one", TurnStatus::Completed)];
    let mut sidebar = Sidebar::empty();
    let err = sidebar
        .drop_keys(
            &sessions,
            &[ThreadKey("codex/missing".into())],
            DropTarget::Section("pinned".into()),
        )
        .unwrap_err();
    assert_eq!(err, "スレッドが見つかりません");
    let key = ThreadKey::of(&sessions[0]);
    let err = sidebar
        .drop_keys(&sessions, &[key], DropTarget::Section("nope".into()))
        .unwrap_err();
    assert_eq!(err, "移動先が見つかりません");
}

#[test]
fn archive_pin_undo_preserves_an_unpin_saved_after_the_move() {
    for background in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let sessions = [
            session("first", "first", TurnStatus::Completed),
            session("second", "second", TurnStatus::Completed),
        ];
        let first = ThreadKey::of(&sessions[0]);
        let second = ThreadKey::of(&sessions[1]);
        let mut sidebar = Sidebar::load_from(home.path().to_owned());
        sidebar.pin(&sessions, &first).unwrap();
        sidebar.pin(&sessions, &second).unwrap();
        sidebar.move_pin(&sessions, &second, -1).unwrap();
        assert_eq!(sidebar.store.threads[&first].pin, Some(1));

        MetaStore::update_pin(home.path(), first.clone(), threads::ThreadPin::Unpin, sidebar.now_ms + 1).unwrap();
        if background {
            sidebar.start_background_saves();
        }
        sidebar.undo().unwrap();
        drop(sidebar.take_writer());
        let saved = MetaStore::load(home.path()).unwrap();
        assert!(saved.threads.get(&first).is_none_or(|meta| meta.pin.is_none()));
    }
}

#[test]
fn writer_persists_metadata_changes_and_undo_in_submission_order() {
    let home = tempfile::tempdir().unwrap();
    let sessions = [
        session("first", "first", TurnStatus::Completed),
        session("second", "second", TurnStatus::Completed),
    ];
    let first = ThreadKey::of(&sessions[0]);
    let second = ThreadKey::of(&sessions[1]);
    let mut sidebar = Sidebar::load_from(home.path().to_owned());
    sidebar.now_ms = 10;
    sidebar.start_background_saves();
    sidebar.pin(&sessions, &first).unwrap();
    sidebar.archive(&sessions, &second).unwrap();
    sidebar.undo().unwrap();
    drop(sidebar.take_writer());
    let stored = MetaStore::load(home.path()).unwrap();
    assert_eq!(stored.threads, sidebar.store.threads);
    assert!(stored.threads[&first].pin.is_some());
    assert!(!stored.threads.contains_key(&second));
}

#[test]
fn disk_check_skips_own_save_and_absorbs_external_changes() {
    fn wait_for(mut done: impl FnMut() -> bool, message: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{message}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn save_external(base: &Path, key: ThreadKey, stamp: std::time::SystemTime) {
        let mut disk = MetaStore::load(base).unwrap();
        disk.pin(key, 20);
        disk.save(base).unwrap();
        std::fs::File::options().write(true).open(threads::threads_path(base)).unwrap()
            .set_modified(stamp).unwrap();
    }

    let home = tempfile::tempdir().unwrap();
    let base = home.path();
    let sessions = [session("local", "local", TurnStatus::Completed)];
    let local_key = ThreadKey::of(&sessions[0]);
    let mut sidebar = Sidebar::load_from(base.to_owned());
    sidebar.now_ms = 10;
    sidebar.start_background_saves();
    sidebar.pin(&sessions, &local_key).unwrap();

    let writer = sidebar.writer.as_ref().unwrap().clone();
    let timeout = std::time::Duration::from_secs(3);
    wait_for(|| writer.done.load(Ordering::Acquire) == sidebar.sent, "local save did not finish");
    assert!(!sidebar.absorb_disk());
    assert!(sidebar.disk_stamp.is_some());
    assert!(sidebar.disk_check_pending);

    let own_check = writer.results.lock().unwrap().recv_timeout(timeout).unwrap();
    assert!(own_check.checked);
    assert_eq!(own_check.stamp, sidebar.disk_stamp);
    assert!(own_check.disk.is_none(), "the worker reloaded its own save");
    sidebar.disk_check_pending = false;

    let external_key = ThreadKey("codex/external".into());
    let external_stamp = own_check.stamp.unwrap().modified + std::time::Duration::from_secs(2);
    save_external(base, external_key.clone(), external_stamp);
    wait_for(|| sidebar.absorb_disk(), "external change was not absorbed");
    assert!(sidebar.store.threads[&external_key].pin.is_some());

    let interleaved_key = ThreadKey("codex/interleaved".into());
    save_external(base, interleaved_key.clone(), external_stamp + std::time::Duration::from_secs(2));
    sidebar.undo().unwrap();
    wait_for(|| sidebar.absorb_disk(), "external change preceding the undo was not absorbed");
    assert!(sidebar.store.threads[&interleaved_key].pin.is_some());
    assert!(!sidebar.store.threads.contains_key(&local_key));
}

#[test]
fn unreadable_store_survives_startup_and_saves_until_repaired() {
    for background in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let base = home.path();
        let sessions = [session("s", "one", TurnStatus::Completed)];
        let key = ThreadKey::of(&sessions[0]);
        let mut pending = PendingQueue::default();
        pending.enqueue(PendingOp::Pin { key: key.clone() }, 1);
        pending.save(base).unwrap();
        let path = threads::threads_path(base);
        std::fs::write(&path, b"broken").unwrap();

        let mut sidebar = Sidebar::load_from(base.to_owned());
        assert_eq!(sidebar.visible_toast().unwrap().message, "スレッド情報を読めません");
        if background {
            sidebar.start_background_saves();
        }
        sidebar.archive(&sessions, &key).unwrap();
        sidebar.persist_now();
        drop(sidebar);
        assert_eq!(std::fs::read(&path).unwrap(), b"broken");
        assert_eq!(PendingQueue::load(base).unwrap().items.len(), 2);

        MetaStore::default().save(base).unwrap();
        let reopened = Sidebar::load_from(base.to_owned());
        assert!(reopened.pending.items.is_empty());
        assert!(matches!(reopened.store.threads[&key].placement, threads::Placement::Archived { .. }));
    }
}

#[test]
fn persist_failure_enqueues_and_flush_on_load() {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let base = std::env::temp_dir().join(format!(
        "hisyocode-pending-{}-{n}",
        std::process::id()
    ));
    assert!(
        !base.starts_with("/tmp/emptyhome"),
        "outbox home must not be the cargo HOME sandbox"
    );
    std::fs::create_dir_all(&base).unwrap();
    let sessions = vec![session("s", "one", TurnStatus::Completed)];
    let key = ThreadKey::of(&sessions[0]);
    {
        let mut sidebar = Sidebar::load_from(base.clone());
        sidebar.now_ms = 10;
        let path = hisyocode_core::threads::threads_path(&base);
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(&path).unwrap();
        sidebar.pin(&sessions, &key).unwrap();
        assert!(sidebar.store.threads.get(&key).unwrap().pin.is_some());
        assert_eq!(sidebar.pending.items.len(), 1);
        std::fs::remove_dir(&path).unwrap();
    }
    let loaded = Sidebar::load_from(base.clone());
    assert_eq!(loaded.store.threads.get(&key).unwrap().pin, Some(0));
    assert!(loaded.pending.items.is_empty());
    let _ = std::fs::remove_dir_all(&base);
}
