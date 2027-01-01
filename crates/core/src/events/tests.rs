use super::*;
use crate::agent::{bound, ItemKind, ItemPhase, ThreadId, BOUND_MARKER};
use std::time::{SystemTime, UNIX_EPOCH};

struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "hisyocode-events-{name}-{n}-{nanos}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn io_errors_name_the_cause() {
    use std::io::{Error, ErrorKind};
    #[cfg(unix)]
    assert_eq!(io(Error::from_raw_os_error(libc::ENOSPC)), FULL);
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL};

        for code in [ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL] {
            assert_eq!(io(Error::from_raw_os_error(code as i32)), FULL);
        }
    }
    assert_eq!(io(Error::from(ErrorKind::PermissionDenied)), DENIED);
    assert_eq!(io(Error::from(ErrorKind::ReadOnlyFilesystem)), READ_ONLY);
    assert_eq!(io(Error::from(ErrorKind::Other)), OTHER);
}

#[test]
fn invalid_utf8_reports_a_corrupt_file() {
    let tmp = Tmp::new("utf8");
    let path = log_path(&tmp.0, "bad").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"\xff\xfe\n").unwrap();
    assert_eq!(load(&tmp.0, "bad").unwrap_err(), CORRUPT);
}

#[test]
fn a_file_where_the_events_dir_should_be_is_named() {
    let tmp = Tmp::new("notdir");
    fs::create_dir_all(tmp.0.join(".hisyocode")).unwrap();
    fs::write(events_dir(&tmp.0), b"").unwrap();
    assert_eq!(append(&tmp.0, &ev("x", 1, 1, "a")).unwrap_err(), NOT_DIR);
}

fn ev(thread: &str, seq: u64, at: Timestamp, text: &str) -> ThreadEvent {
    ThreadEvent {
        thread_id: ThreadId(thread.to_string()),
        seq,
        at_ms: at,
        event: AgentEvent::Item {
            turn_id: "t".into(),
            item_id: "i".into(),
            phase: ItemPhase::Completed,
            kind: ItemKind::ToolCall,
            text: text.to_string(),
                exit_code: None,
                outcome: None,
            },
    }
}

fn turn_event(thread: &str, seq: u64, outcome: crate::agent::TurnOutcome) -> ThreadEvent {
    ThreadEvent {
        thread_id: ThreadId(thread.to_string()),
        seq,
        at_ms: seq,
        event: AgentEvent::TurnCompleted { turn_id: seq.to_string(), outcome },
    }
}

#[test]
fn load_after_stops_at_cursor_and_joins_long_lines() {
    let tmp = Tmp::new("read-after");
    let path = log_path(&tmp.0, "tail").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = File::create(path).unwrap();
    // An older event beyond the scan boundary would otherwise be returned.
    writeln!(file, "{}", serde_json::to_string(&ev("tail", 99, 0, "old")).unwrap()).unwrap();
    file.write_all(&vec![b'x'; 4 * 1024 * 1024]).unwrap();
    writeln!(file).unwrap();
    writeln!(file, "{}", serde_json::to_string(&ev("tail", 5, 5, "cursor")).unwrap()).unwrap();
    let long = ev("tail", 6, 6, &"長い行".repeat(8000));
    writeln!(file, "{}", serde_json::to_string(&long).unwrap()).unwrap();
    let last = ev("tail", 7, 7, "end");
    write!(file, "{}", serde_json::to_string(&last).unwrap()).unwrap();
    drop(file);
    assert_eq!(load_after(&tmp.0, "tail", 5).unwrap(), vec![long, last]);
    assert!(load_after(&tmp.0, "tail", 7).unwrap().is_empty());
}

#[test]
fn bounded_tail_respects_the_first_line_boundary_and_stops_at_a_match() {
    let tmp = Tmp::new("bounded-tail");
    let path = tmp.0.join("lines");
    let long = "先".repeat(12_000);
    for suffix in ["\n最後", "\n最後\n"] {
        let tail = format!("{long}{suffix}");
        fs::write(&path, format!("old\n{tail}")).unwrap();
        let read = |limit: usize| {
            let mut visited = Vec::new();
            find_in_log_tail(File::open(&path).unwrap(), limit as u64, |line| {
                if !line.is_empty() {
                    visited.push(std::str::from_utf8(line).unwrap().to_owned());
                }
                (line == long.as_bytes()).then_some(())
            }).unwrap();
            visited
        };
        assert_eq!(read(tail.len() + 4), ["最後", long.as_str()]);
        assert_eq!(read(tail.len()), ["最後", long.as_str()]);
        assert_eq!(read(tail.len() - 1), ["最後"]);
    }
}

#[test]
fn last_turn_error_uses_the_last_turn_outcome() {
    let tmp = Tmp::new("last-turn-error");
    append(tmp.0.as_path(), &turn_event("failed", 1, crate::agent::TurnOutcome::Failed { message: "broken".into() })).unwrap();
    assert_eq!(last_turn_error(&tmp.0, "failed").as_deref(), Some("broken"));

    append(tmp.0.as_path(), &turn_event("failed", 2, crate::agent::TurnOutcome::Completed)).unwrap();
    assert_eq!(last_turn_error(&tmp.0, "failed"), None);
}

#[test]
fn last_turn_error_reads_a_long_log_tail() {
    let tmp = Tmp::new("last-turn-error-long");
    let text = "x".repeat(1024);
    for seq in 0..320 {
        append(tmp.0.as_path(), &ev("long", seq, seq, &text)).unwrap();
    }
    append(tmp.0.as_path(), &turn_event("long", 321, crate::agent::TurnOutcome::Failed { message: "tail failure".into() })).unwrap();
    let path = log_path(&tmp.0, "long").unwrap();
    assert!(fs::metadata(path).unwrap().len() > 300 * 1024);
    assert_eq!(last_turn_error(&tmp.0, "long").as_deref(), Some("tail failure"));
}

#[test]
fn logged_activity_ignores_exit_and_falls_back_to_the_first_event() {
    let tmp = Tmp::new("activity");
    let notice = |thread: &str, seq, at_ms, event| ThreadEvent { thread_id: ThreadId(thread.into()), seq, at_ms, event };
    append(&tmp.0, &ev("used", 1, 10, "work")).unwrap();
    append(&tmp.0, &notice("used", 2, 90, AgentEvent::Exited { code: Some(0) })).unwrap();
    assert_eq!(logged_activity_at(&tmp.0, "used"), Some(10));

    append(&tmp.0, &notice("fresh", 1, 20, AgentEvent::Started { native_session_id: "n".into(), model: "m".into() })).unwrap();
    append(&tmp.0, &notice("fresh", 2, 80, AgentEvent::Exited { code: Some(0) })).unwrap();
    assert_eq!(logged_activity_at(&tmp.0, "fresh"), Some(20));

    // 末尾 256KB に会話がなければ、最初の行の時刻を使う。
    append(&tmp.0, &notice("long", 0, 30, AgentEvent::Started { native_session_id: "n".into(), model: "m".into() })).unwrap();
    for seq in 1..320 {
        append(&tmp.0, &notice("long", seq, 100 + seq, AgentEvent::Warning { message: "x".repeat(1024) })).unwrap();
    }
    assert!(fs::metadata(log_path(&tmp.0, "long").unwrap()).unwrap().len() > 300 * 1024);
    assert_eq!(logged_activity_at(&tmp.0, "long"), Some(30));
}

#[test]
fn concurrent_appends_preserve_every_json_line() {
    let tmp = Tmp::new("concurrent");
    let base = tmp.0.as_path();
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for worker in 0..8 {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for step in 0..16 {
                    let seq = step * 8 + worker;
                    append(base, &ev("shared", seq, seq, "message")).unwrap();
                }
            });
        }
    });
    let ids: Vec<_> = load(base, "shared").unwrap().into_iter().map(|e| e.seq).collect();
    assert_eq!(ids, (0..128).collect::<Vec<_>>());
}

#[test]
fn concurrent_prune_preserves_appended_events() {
    let tmp = Tmp::new("prune-concurrent");
    let base = tmp.0.as_path();
    let now = 2 * DAY_MS;
    let retention = Retention { days: 1 };
    let barrier = std::sync::Barrier::new(2);
    for thread in ["expired", "mixed"] {
        for seq in 0..64 {
            append(base, &ev(thread, seq, 1, "old")).unwrap();
        }
    }
    append(base, &ev("mixed", 64, now, "kept")).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            barrier.wait();
            for seq in 65..129 {
                for thread in ["expired", "mixed"] {
                    append(base, &ev(thread, seq, now, "new")).unwrap();
                }
            }
        });
        barrier.wait();
        assert_eq!(prune(base, now, retention).unwrap(), 128);
    });
    for (thread, first) in [("expired", 65), ("mixed", 64)] {
        let ids: Vec<_> = load(base, thread).unwrap().into_iter().map(|event| event.seq).collect();
        assert_eq!(ids, (first..129).collect::<Vec<_>>());
    }
}

#[test]
fn stream_updates_defer_sync_to_durability_boundaries() {
    use crate::agent::{DeltaStream, HookStatus, ItemKind, RateLimitSnapshot, RunStatus, TurnOutcome};
    use crate::session::{ContextWindow, HookContext, TokenUsage};

    let item = |phase, kind| AgentEvent::Item {
        turn_id: "turn".into(), item_id: "item".into(), phase,
        kind, text: "hello".into(), exit_code: None, outcome: None,
    };
    let hook = |phase, status| AgentEvent::Item {
        turn_id: "turn".into(), item_id: "hook".into(), phase,
        kind: ItemKind::Hook { event: "PreToolUse".into(), label: "hook".into(), status, source: None, duration_ms: None },
        text: String::new(), exit_code: None, outcome: None,
    };
    for event in [
        AgentEvent::Delta {
            turn_id: "turn".into(), item_id: "item".into(), stream: DeltaStream::Message, text: "hello".into(),
        },
        item(ItemPhase::Updated, ItemKind::AgentMessage),
        item(ItemPhase::Completed, ItemKind::AgentMessage),
        item(ItemPhase::Completed, ItemKind::ToolCall),
        item(ItemPhase::Started, ItemKind::UserMessage),
        item(ItemPhase::Updated, ItemKind::UserMessage),
        AgentEvent::Status { status: RunStatus::Running },
        AgentEvent::Usage { usage: TokenUsage::default() },
        AgentEvent::ReportedUsage { records: Vec::new() },
        AgentEvent::ContextWindow { context: ContextWindow { used: 1, max: None, auto_compact_threshold: None } },
        AgentEvent::RateLimits { snapshot: RateLimitSnapshot { windows: Vec::new(), plan: None } },
        AgentEvent::AvailableCommands { commands: Vec::new() },
        item(ItemPhase::Started, ItemKind::AgentMessage),
        hook(ItemPhase::Started, HookStatus::Running),
        hook(ItemPhase::Completed, HookStatus::Succeeded),
        HookContext { event: "SessionStart".into(), text: "context".into() }.into_event("turn", "context".into()),
    ] {
        assert!(!should_sync_event(&event), "{event:?}");
    }

    for event in [
        AgentEvent::Started { native_session_id: "native".into(), model: "model".into() },
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
        AgentEvent::TurnReverted { before_turn_id: "turn".into(), native_session_id: None },
        AgentEvent::ApprovalResolved { approval_id: "approval".into(), decision: None },
        AgentEvent::Title { title: "title".into() },
        AgentEvent::Error { message: "error".into(), fatal: true },
        AgentEvent::Exited { code: Some(0) },
        AgentEvent::OutputImages { turn_id: "turn".into(), item_id: "item".into(), images: Vec::new(), tool: false },
        item(ItemPhase::Completed, ItemKind::UserMessage),
    ] {
        assert!(should_sync_event(&event), "{event:?}");
    }
}

#[test]
fn syncing_one_thread_does_not_hold_back_another() {
    let tmp = Tmp::new("sync-unlocked");
    let base = tmp.0.as_path();
    std::thread::scope(|scope| {
        append_with(base, &turn_event("slow", 1, crate::agent::TurnOutcome::Completed), |file| {
            let (done, wait) = std::sync::mpsc::channel();
            scope.spawn(move || done.send(append(base, &ev("other", 1, 1, "written"))).unwrap());
            wait.recv_timeout(std::time::Duration::from_secs(5))
                .expect("another thread's append waits for the sync").unwrap();
            file.sync_all()
        }).unwrap();
    });
    assert_eq!(load(base, "slow").unwrap().len(), 1);
    assert_eq!(load(base, "other").unwrap().len(), 1);
}

#[test]
fn command_lists_leave_an_empty_row_in_the_journal() {
    let tmp = Tmp::new("commands");
    let commands = (0..300).map(|index| crate::agent::SlashCommand {
        name: format!("command-{index}"), description: "説明".repeat(100),
    }).collect();
    let mut event = ev("cmds", 1, 1, "");
    event.event = AgentEvent::AvailableCommands { commands };
    append(&tmp.0, &event).unwrap();
    assert!(fs::metadata(log_path(&tmp.0, "cmds").unwrap()).unwrap().len() < 1024);
    let rows = load(&tmp.0, "cmds").unwrap();
    assert_eq!((rows[0].seq, &rows[0].event), (1, &AgentEvent::AvailableCommands { commands: Vec::new() }));
}

#[test]
fn append_recovers_a_removed_directory() {
    let tmp = Tmp::new("recreate");
    let event = ev("nested/s", 1, 10, "small");
    append(&tmp.0, &event).unwrap();
    fs::remove_dir_all(events_dir(&tmp.0)).unwrap();

    append(&tmp.0, &event).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = log_path(&tmp.0, "nested/s").unwrap();
        assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        append(&tmp.0, &event).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(load(&tmp.0, "nested/s").unwrap(), vec![event]);

    fs::remove_dir_all(tmp.0.join(".hisyocode")).unwrap();
    let event = ev("nested/s", 2, 20, "recreated");
    append(&tmp.0, &event).unwrap();
    assert_eq!(load(&tmp.0, "nested/s").unwrap(), vec![event]);
}

#[test]
fn append_round_trip_and_caps_tool_output() {
    let tmp = Tmp::new("cap");
    let long = "a".repeat(ITEM_TEXT_MAX_BYTES + 32);
    append(tmp.0.as_path(), &ev("codex/s1", 1, 10, &long)).unwrap();
    let window = since(tmp.0.as_path(), "codex/s1", 0).unwrap();
    assert_eq!(window.events.len(), 1);
    assert!(!window.truncated);
    let AgentEvent::Item { text, .. } = &window.events[0].event else {
        panic!("item");
    };
    assert_eq!(*text, bound(&long, ITEM_TEXT_MAX_BYTES));
    assert!(text.ends_with(BOUND_MARKER));
    assert!(text.len() <= ITEM_TEXT_MAX_BYTES);
    let path = log_path(tmp.0.as_path(), "codex/s1").unwrap();
    assert!(path.ends_with("events/codex/s1.jsonl"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn since_marks_truncation_when_the_window_is_exceeded() {
    let tmp = Tmp::new("window");
    let total = EVENT_RING + 3;
    for seq in 1..=total as u64 {
        append(tmp.0.as_path(), &ev("h-1", seq, seq, "ok")).unwrap();
    }
    let window = since(tmp.0.as_path(), "h-1", 0).unwrap();
    assert!(window.truncated);
    assert_eq!(window.events.len(), EVENT_RING);
    assert_eq!(window.events[0].seq, (total as u64) - EVENT_RING as u64 + 1);
    let tail = since(tmp.0.as_path(), "h-1", total as u64 - 2).unwrap();
    assert!(!tail.truncated);
    assert_eq!(tail.events.len(), 2);
}

#[test]
fn prune_drops_rows_older_than_retention() {
    let tmp = Tmp::new("prune");
    let now = 100 * DAY_MS;
    append(tmp.0.as_path(), &ev("s", 1, now - 91 * DAY_MS, "old")).unwrap();
    append(tmp.0.as_path(), &ev("s", 2, now - 10 * DAY_MS, "new")).unwrap();
    let dropped = prune(tmp.0.as_path(), now, Retention::default()).unwrap();
    assert_eq!(dropped, 1);
    let window = since(tmp.0.as_path(), "s", 0).unwrap();
    assert_eq!(window.events.len(), 1);
    assert_eq!(window.events[0].seq, 2);
}

#[test]
fn prune_leaves_recent_journals_without_waiting_for_writers() {
    let tmp = Tmp::new("prune-recent");
    let now = 100 * DAY_MS;
    append(&tmp.0, &ev("s", 1, now - 10 * DAY_MS, "new")).unwrap();
    let _writer = write_lease(&tmp.0).unwrap();
    let base = tmp.0.clone();
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let _ = done.send(prune(&base, now, Retention::default())); });
    assert_eq!(wait.recv_timeout(std::time::Duration::from_secs(5)), Ok(Ok(0)));
}

#[test]
fn rejects_escaping_thread_ids_and_skips_corrupt_lines() {
    assert_eq!(log_path(Path::new("/tmp"), "../x"), Err(INVALID));
    assert_eq!(log_path(Path::new("/tmp"), "a/../b"), Err(INVALID));
    let tmp = Tmp::new("corrupt");
    append(tmp.0.as_path(), &ev("ok", 1, 1, "one")).unwrap();
    let path = log_path(tmp.0.as_path(), "ok").unwrap();
    let mut raw = fs::read_to_string(&path).unwrap();
    raw.push_str("{not json}\n");
    fs::write(&path, raw).unwrap();
    append(tmp.0.as_path(), &ev("ok", 2, 2, "two")).unwrap();
    let window = since(tmp.0.as_path(), "ok", 0).unwrap();
    assert_eq!(
        window.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
}
