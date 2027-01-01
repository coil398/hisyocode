use super::*;
use std::ops::ControlFlow::Break;

static NATIVE_WATCH_TESTS: Mutex<()> = Mutex::new(());

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(
            std::env::temp_dir()
                .join(format!("hisyocode-watch-{}-{nonce}", std::process::id())),
        )
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn claude_subagent_metadata_is_a_session_event() {
    let root = ScanRoot {
        path: PathBuf::from("/home/example/.claude/projects"),
        runtime: "claude".into(),
        kind: "jsonl".into(),
    };
    assert!(session_file(&root, &root.path.join("proj/parent/subagents/agent-a.meta.json")));
    assert!(!session_file(&root, &root.path.join("proj/agent-a.meta.json")));
}

#[test]
fn project_pending_tracks_paths_and_sets_overflow_after_limit() {
    use notify::event::ModifyKind;
    let mut pending = ProjectPending::default();
    for i in 0..=MAX_CHANGED_PATHS {
        pending.record(
            Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(PathBuf::from(format!("/tmp/file-{i}.rs"))),
        );
    }
    assert!(pending.take_if_ready(Duration::from_millis(350)).is_none());
    let drained = pending.take_if_ready(Duration::ZERO).unwrap();
    assert_eq!(drained.paths.len(), MAX_CHANGED_PATHS);
    assert!(drained.overflowed);
    assert!(pending.take_if_ready(Duration::ZERO).is_none());

    pending.record(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(PathBuf::from("/tmp/a.rs")));
    let single = pending.take_if_ready(Duration::ZERO).unwrap();
    assert_eq!(single.paths, vec![PathBuf::from("/tmp/a.rs")]);
    assert!(!single.overflowed);
}

#[test]
fn register_skips_noise_dirs() {
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    for path in [
        "ok/sub",
        "node_modules/x",
        "repo/.git/objects",
        "repo/.sai/runs",
        "repo/src",
    ] {
        std::fs::create_dir_all(home.0.join(path)).unwrap();
    }
    let mut monitor = Monitor::new(RecommendedWatcher::new(|_| {}, notify::Config::default()));
    let root = ScanRoot {
        path: home.0.clone(),
        runtime: "sai".into(),
        kind: "sai-runs".into(),
    };
    assert!(monitor.register(&root, &root.path));
    for path in ["", "ok", "ok/sub", "repo/.sai", "repo/.sai/runs"] {
        assert!(monitor.directories.contains(&home.0.join(path).canonicalize().unwrap()));
    }
    for path in ["node_modules", "repo/.git", "repo/src"] {
        assert!(!monitor.directories.contains(&home.0.join(path)));
    }
}

#[test]
fn session_file_events_rescan_once_then_stay_idle() {
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let codex = home.0.join(".codex/sessions");
    let claude = home.0.join(".claude/projects");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::create_dir_all(&claude).unwrap();
    let (scans, scanned) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let mut first = true;
    let _watcher = spawn(home.0.clone(), false, move |_, changed, _| {
        if scans.send((changed.clone(), Instant::now())).is_err() {
            return Break(());
        }
        if std::mem::take(&mut first) && resume.recv_timeout(Duration::from_secs(30)).is_err() {
            return Break(());
        }
        Continue(None)
    });

    let (initial, _) = scanned.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(initial, HashSet::from([codex.clone(), claude]));
    // 初回走査中の複数イベントも、後続の一回にまとめる。
    let written = Instant::now();
    std::fs::write(codex.join("session.jsonl"), "{}\n").unwrap();
    std::fs::write(codex.join("session.jsonl"), "{}\n{}\n").unwrap();
    release.send(()).unwrap();

    let (rescanned, at) = scanned.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(rescanned, HashSet::from([codex.clone()]));
    assert!(at.duration_since(written) >= DEBOUNCE);

    std::fs::write(codex.join("unrelated.txt"), "ignored").unwrap();
    assert_eq!(
        scanned.recv_timeout(Duration::from_secs(3)),
        Err(RecvTimeoutError::Timeout),
    );
}

#[test]
fn owned_thread_ids_use_relative_log_and_metadata_paths() {
    let root = Path::new("events");
    for (path, id) in [
        ("foo.jsonl", "foo"),
        ("foo.meta.json", "foo"),
        ("sub/dir/bar.jsonl", "sub/dir/bar"),
        ("sub/dir/bar.meta.json", "sub/dir/bar"),
        (r"sub\dir\bar.jsonl", "sub/dir/bar"),
    ] {
        assert_eq!(owned_thread_id_from_path(root, &root.join(path)).as_deref(), Some(id));
    }
    for path in [root.join("foo.tmp"), root.join("foo.json"), PathBuf::from("outside/foo.jsonl")] {
        assert_eq!(owned_thread_id_from_path(root, &path), None);
    }
}

#[test]
fn owned_changes_accumulate_ids_and_keep_full_refresh_requests() {
    use notify::event::{AccessKind, Flag, ModifyKind};

    let root = Path::new("events");
    let mut pending = OwnedChanges::default();
    for event in [
        Event::new(EventKind::Access(AccessKind::Read)).add_path(root.join("ignored.jsonl")),
        Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("ignored.tmp")),
    ] {
        collect_owned_changes(root, Ok(event), &mut pending);
    }
    assert_eq!(pending, OwnedChanges::default());

    for result in [
        Err(notify::Error::generic("watch failed")),
        Ok(Event::new(EventKind::Access(AccessKind::Any)).set_flag(Flag::Rescan)),
        Ok(Event::new(EventKind::Modify(ModifyKind::Any))),
        Ok(Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("dir.jsonl"))),
        Ok(Event::new(EventKind::Remove(RemoveKind::Any)).add_path(root.join("sub/dir"))),
    ] {
        collect_owned_changes(root, result, &mut pending);
        let event = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(root.join("foo.jsonl"))
            .add_path(root.join("foo.meta.json"))
            .add_path(root.join("sub/bar.jsonl"));
        collect_owned_changes(root, Ok(event), &mut pending);
        assert_eq!(std::mem::take(&mut pending), OwnedChanges {
            full: true, ids: BTreeSet::from(["foo".into(), "sub/bar".into()]),
        });
    }
}

#[test]
fn owned_metadata_save_ignores_atomic_temp_file_events() {
    use notify::event::{ModifyKind, RenameMode};

    let root = Path::new("events");
    let mut pending = OwnedChanges::default();
    let temp = root.join("sub/.events.42.7.tmp");
    for event in [
        Event::new(EventKind::Create(CreateKind::File)).add_path(temp.clone()),
        Event::new(EventKind::Remove(RemoveKind::File)).add_path(temp),
        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(root.join("sub/thread.meta.json")),
    ] {
        collect_owned_changes(root, Ok(event), &mut pending);
    }
    assert_eq!(pending, OwnedChanges { full: false, ids: BTreeSet::from(["sub/thread".into()]) });
}

#[test]
fn owned_event_watcher_publishes_only_the_appended_thread_id() {
    use std::io::Write;

    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let root = crate::events::events_dir(&home.0);
    let log = root.join("sub/dir/changed.jsonl");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(root.join("other.jsonl"), "{}\n").unwrap();
    std::fs::write(&log, "{}\n").unwrap();

    let (published, updates) = mpsc::channel();
    let _watcher = start_owned_changes(home.0.clone(), move |changes| (published.send(changes).is_ok(), None)).unwrap();
    let timeout = Duration::from_secs(5);
    assert_eq!(updates.recv_timeout(Duration::from_secs(30)).unwrap(), OwnedChanges { full: true, ids: BTreeSet::new() });
    // macOS は監視を始める直前に作ったファイルの通知を遅れて届ける。
    while updates.recv_timeout(Duration::from_secs(1)).is_ok() {}

    std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"{}\n").unwrap();
    assert_eq!(updates.recv_timeout(timeout).unwrap(), OwnedChanges {
        full: false, ids: BTreeSet::from(["sub/dir/changed".into()]),
    });
    std::fs::write(log.with_extension("lease"), b"").unwrap();
    assert_eq!(updates.recv_timeout(timeout).unwrap(), OwnedChanges {
        full: false, ids: BTreeSet::from(["sub/dir/changed".into()]),
    });
}

#[test]
fn selected_detail_can_drain_changes_while_the_list_holds_the_batch_lock() {
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let watcher = start_owned_changes(home.0.clone(), |_| (true, None)).unwrap();
    let notify = watcher.change_notifier();
    let ids = BTreeSet::from(["opened".to_owned()]);
    for _ in 0..2 {
        notify(OwnedChanges { ids: ids.clone(), full: false });
    }
    let _held = watcher.pending.lock().unwrap();
    assert_eq!(watcher.take_recent_ids(), ids);
    assert!(watcher.take_recent_ids().is_empty());
}

#[test]
fn owned_event_watcher_publishes_metadata_changes() {
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let base = home.0.clone();
    let (published, updates) = mpsc::channel();
    let watcher = start_owned_changes(home.0.clone(), move |_| {
        let title = crate::event_replay::load_meta(&base, "owned-meta-thread")
            .and_then(|meta| meta.title);
        (published.send(title).is_ok(), None)
    }).unwrap();
    let events = crate::events::events_dir(&home.0);
    assert_eq!(watcher.root(), events);
    assert_eq!(updates.recv_timeout(Duration::from_secs(30)).unwrap(), None);

    crate::event_replay::save_meta(&home.0, &crate::event_replay::ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: "owned-meta-thread".into(),
        agent: "claude".into(),
        native_session_id: None,
        parent: None,
        cwd: None,
        location: None,
        title: Some("metadata notification observed".into()),
        model: None,
    }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let title = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let title = updates.recv_timeout(remaining).unwrap();
        if let Some(title) = title {
            break title;
        }
    };
    assert_eq!(title, "metadata notification observed");
}

#[cfg(unix)]
#[test]
fn session_watch_rescans_when_a_link_target_changes() {
    use std::os::unix::fs::symlink;
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let root = home.0.join(".codex/sessions");
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(&root).unwrap();
    symlink(outside.path(), root.join("linked")).unwrap();
    symlink(&root, outside.path().join("cycle")).unwrap();
    let (scans, scanned) = mpsc::channel();
    let _watcher = spawn(home.0.clone(), false, move |_, changed, _| {
        if scans.send(changed.clone()).is_ok() { Continue(None) } else { Break(()) }
    });
    assert!(scanned.recv_timeout(Duration::from_secs(30)).unwrap().contains(&root));
    std::fs::write(outside.path().join("rollout.jsonl"), "{}\n").unwrap();
    let expected = HashSet::from([root.clone()]);
    assert_eq!(scanned.recv_timeout(Duration::from_secs(5)).unwrap(), expected);
    let next = tempfile::tempdir().unwrap();
    let replacement = home.0.join("replacement");
    symlink(next.path(), &replacement).unwrap();
    std::fs::rename(replacement, root.join("linked")).unwrap();
    assert_eq!(scanned.recv_timeout(Duration::from_secs(5)).unwrap(), expected);
    std::fs::write(next.path().join("rollout.jsonl"), "{}\n").unwrap();
    assert_eq!(scanned.recv_timeout(Duration::from_secs(5)).unwrap(), expected);
}

#[test]
fn opencode_watch_matches_only_the_configured_database_and_its_wal() {
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let root = ScanRoot {
        path: home.0.join("custom.sqlite"),
        runtime: "opencode".into(),
        kind: "opencode-file".into(),
    };
    std::fs::create_dir_all(&home.0).unwrap();
    std::fs::write(&root.path, "fixture").unwrap();
    let mut monitor = Monitor::new(RecommendedWatcher::new(|_| {}, notify::Config::default()));
    assert!(monitor.register(&root, &root.path));
    let mut changed = HashSet::new();
    let wal = scan::wal_path(&root.path);
    let event = Event::new(EventKind::Any)
        .add_path(wal.parent().unwrap().canonicalize().unwrap().join(wal.file_name().unwrap()));
    assert!(monitor.change(std::slice::from_ref(&root), event, &mut changed));
    assert_eq!(changed, HashSet::from([root.clone().path]));
    assert!(!session_file(&root, &home.0.join("opencode.db-wal")));
}

fn write_claude_log(path: &Path, id: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = serde_json::json!({
        "type": "user", "sessionId": id, "cwd": "/proj",
        "message": {"role": "user", "content": format!("prompt {id}")},
    });
    std::fs::write(path, format!("{row}\n")).unwrap();
}

fn write_claude_record(path: &Path, pid: u32, start: &str, id: &str, status: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = serde_json::json!({
        "pid": pid, "sessionId": id, "procStart": start, "status": status,
    });
    std::fs::write(path, record.to_string()).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn claude_sessions_event_updates_status_without_scanning_projects() {
    let home = TestHome::new();
    let projects = home.0.join(".claude/projects");
    write_claude_log(&projects.join("main.jsonl"), "main");
    let pid = std::process::id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap();
    let record = home.0.join(format!(".claude/sessions/{pid}.json"));
    write_claude_record(&record, pid, start, "main", "idle");

    let (tx, rx) = mpsc::channel();
    let mut snapshot = ScanSnapshot::default();
    let _watcher = spawn(home.0.clone(), true, move |roots, selected, claude| {
        let agents = snapshot.external_sessions(roots, selected, claude);
        let statuses: Vec<_> = agents.into_iter().map(|agent| (agent.session_id, agent.status)).collect();
        if tx.send((selected.clone(), statuses)).is_ok() { Continue(None) } else { Break(()) }
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap(), (
        HashSet::from([projects]),
        vec![("main".into(), "idle".into())],
    ));
    write_claude_record(&record, pid, start, "main", "busy");
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), (
        HashSet::new(),
        vec![("main".into(), "running".into())],
    ));
}

#[test]
fn claude_timer_rechecks_busy_pids_and_polls_unwatched_status_dirs() {
    for watched in [true, false] {
        let home = TestHome::new();
        let projects = home.0.join(".claude/projects");
        let sessions = home.0.join(".claude/sessions");
        let proc_root = home.0.join("proc");
        let stat = proc_root.join("123/stat");
        std::fs::create_dir_all(stat.parent().unwrap()).unwrap();
        std::fs::write(&stat, format!("123 (claude) code) S {} 4321 0\n", "0 ".repeat(18))).unwrap();
        write_claude_log(&projects.join("main.jsonl"), "main");
        write_claude_log(&projects.join("other.jsonl"), "other");
        write_claude_record(&sessions.join("123.json"), 123, "4321", "main", "busy");
        let provider_paths = HashSet::from([projects.clone()]);
        let roots = [ScanRoot { path: projects.clone(), runtime: "claude".into(), kind: "jsonl".into() }];
        let status_roots = scan::claude_status_roots(&roots);
        let fallback = if watched { HashSet::new() } else { HashSet::from([sessions.clone()]) };

        let now = Instant::now();
        let mut claude = ClaudeStatuses::new(now);
        let mut snapshot = ScanSnapshot::default();
        let no_roots = HashSet::new();
        let refresh = |claude: &mut ClaudeStatuses, at| {
            claude.refresh(&status_roots, &no_roots, &fallback, at, |_| Some(proc_root.clone()))
        };
        assert!(refresh(&mut claude, now));
        let initial = snapshot.external_sessions(&roots, &provider_paths, &claude);
        assert_eq!(initial.iter().find(|agent| agent.session_id == "main").unwrap().status, "running");

        std::fs::remove_file(&stat).unwrap();
        write_claude_record(&sessions.join("124.json"), 124, "5432", "other", "idle");
        write_claude_log(&projects.join("unseen.jsonl"), "unseen");
        let due = claude.deadline().unwrap();
        assert!(due - now <= Duration::from_secs(30));
        assert!(!refresh(&mut claude, due - Duration::from_millis(1)));
        assert!(refresh(&mut claude, due));
        let after = snapshot.external_sessions(&roots, &no_roots, &claude);
        assert_eq!(after.len(), 2);
        assert_eq!(after.iter().find(|agent| agent.session_id == "main").unwrap().status, "idle");
        assert_eq!(after.iter().find(|agent| agent.session_id == "other").unwrap().status,
            if watched { "running" } else { "idle" });
    }
}

#[test]
fn alternating_provider_and_owned_updates_preserve_deduplication_and_links() {
    use crate::agent::{AgentEvent, ThreadEvent, ThreadId};
    use crate::event_replay::{self, ThreadMeta};
    use std::collections::BTreeMap;

    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let projects = home.0.join(".claude/projects");
    let events = crate::events::events_dir(&home.0);
    let shared_log = projects.join("shared.jsonl");
    write_claude_log(&shared_log, "shared");
    write_claude_log(&projects.join("provider-parent.jsonl"), "provider-parent");
    write_claude_log(&projects.join("owned-parent/subagents/agent-provider-child.jsonl"), "owned-parent");
    for (thread, native, parent) in [
        ("app-shared", "shared", None),
        ("app-parent", "owned-parent", None),
        ("app-child", "owned-child", Some("provider-parent")),
    ] {
        event_replay::save_meta(&home.0, &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: thread.into(), agent: "claude".into(), native_session_id: Some(native.into()),
            parent: parent.map(str::to_owned), cwd: None, location: None, title: None, model: None,
        }).unwrap();
        event_replay::append(&home.0, &ThreadEvent {
            thread_id: ThreadId(thread.into()), seq: 1, at_ms: 1,
            event: AgentEvent::Started { native_session_id: native.into(), model: "m".into() },
        }).unwrap();
    }

    let shared_event = event_replay::meta_path(&home.0, "app-shared").unwrap();
    let mut routing_monitor = Monitor::new(RecommendedWatcher::new(|_| {}, notify::Config::default()));
    let routing_roots = routing_monitor.refresh(&home.0, false);
    let initial_roots: HashSet<_> = routing_roots.iter().map(|root| root.path.clone()).collect();
    assert_eq!(initial_roots, HashSet::from([projects.clone(), events.clone()]));
    let mut snapshot = ScanSnapshot::default();
    let mut owned = Vec::new();
    let claude = ClaudeStatuses::new(Instant::now());
    let mut collect = |selected: &HashSet<PathBuf>| {
        let agents = snapshot.external_sessions(&routing_roots, selected, &claude);
        if selected.contains(&events) {
            owned = event_replay::list_sessions(&home.0);
        }
        let scanned = agents.iter().map(crate::session::from_agent).collect();
        let merged = event_replay::merge_sessions(scanned, owned.clone());
        merged.into_iter().map(|session| (session.id.0, session.parent.map(|id| id.0))).collect::<Vec<_>>()
    };
    let initial = collect(&initial_roots);
    let by_id: BTreeMap<_, _> = initial.iter().cloned().collect();
    assert_eq!(initial.len(), 5, "{initial:?}");
    assert_eq!(by_id.get("owned-child").unwrap().as_deref(), Some("provider-parent"));
    assert!(by_id.iter().any(|(id, parent)| id.contains("provider-child") && parent.as_deref() == Some("owned-parent")));
    assert_eq!(initial.iter().filter(|(id, _)| id == "shared").count(), 1);

    for _ in 0..2 {
        for (path, root) in [(&shared_event, &events), (&shared_log, &projects)] {
            use std::io::Write;
            let modified = path.metadata().unwrap().modified().unwrap();
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"\n").unwrap();
            file.set_modified(modified).unwrap();
            let event = Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(path.clone());
            let mut selected = HashSet::new();
            assert!(routing_monitor.change(&routing_roots, event, &mut selected));
            assert_eq!(selected, HashSet::from([root.clone()]));
            let rows = collect(&selected);
            assert_eq!(rows, initial);
        }
    }
}

#[test]
fn fallback_waits_sixty_seconds_after_scan_finishes() {
    let start = Instant::now();
    let mut fallback = Fallback::new(start);
    assert!(!fallback.is_due(start + Duration::from_millis(59_999)));
    assert!(fallback.is_due(start + Duration::from_secs(60)));
    let finished = start + Duration::from_secs(88);
    fallback.scanned(finished);
    assert!(!fallback.is_due(finished + Duration::from_millis(59_999)));
    assert!(fallback.is_due(finished + Duration::from_secs(60)));
}

#[test]
fn owned_event_watcher_rechecks_only_after_requested_delay() {
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let (published, updates) = mpsc::channel();
    let delay = Duration::from_millis(20);
    let mut next = Some(delay);
    let mut started = None;
    let watcher = start_owned_changes(home.0.clone(), move |changes| {
        let requested = started.get_or_insert_with(Instant::now);
        // Only a scheduled recheck has an empty batch. FSEvents can request an extra full scan.
        if changes == OwnedChanges::default() {
            next = None;
            return (published.send(requested.elapsed()).is_ok(), next);
        }
        (true, next)
    }).unwrap();
    watcher.change_notifier()(OwnedChanges { full: true, ..Default::default() });
    assert!(updates.recv_timeout(Duration::from_secs(5)).unwrap() >= delay);
    assert_eq!(updates.recv_timeout(Duration::from_millis(100)), Err(RecvTimeoutError::Timeout));
}

#[test]
fn owned_event_watcher_rechecks_a_released_writer_without_an_event() {
    let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
    let home = TestHome::new();
    let path = crate::events::log_path(&home.0, "writer-release").unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::File::create(&path).unwrap();
    let lease_path = path.with_extension("lease");
    let owner = std::fs::File::create(&lease_path).unwrap();
    owner.lock().unwrap();
    let base = home.0.clone();
    let (published, updates) = mpsc::channel();
    let delay = Duration::from_millis(20);
    let _watcher = start_owned_changes(home.0.clone(), move |changes| {
        if changes != OwnedChanges::default() {
            return (true, Some(delay));
        }
        let active = crate::agent::history_writer_active(
            &base, "writer-release", "codex", &crate::agent::location::Location::Native, "native-session",
        );
        (published.send(active).is_ok(), active.then_some(delay))
    }).unwrap();
    assert!(updates.recv_timeout(Duration::from_secs(5)).unwrap());
    owner.unlock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while updates.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {}
}
