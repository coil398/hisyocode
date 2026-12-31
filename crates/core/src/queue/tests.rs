use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let path = std::env::temp_dir().join(format!("hisyocode-queue-{n}-{nanos}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn key(name: &str) -> ThreadKey {
    ThreadKey(name.into())
}

fn ids(store: &QueueStore, thread: &ThreadKey) -> Vec<String> {
    store.list(thread).into_iter().map(|item| item.id).collect()
}

#[test]
fn queue_updates_retain_rpc_item_and_deduplicate_guest_reply() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let key = ThreadKey("codex/thread".into());
    let (in_update, entered) = std::sync::mpsc::channel();
    let (release, finish) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let rpc_key = &key;
        let rpc = scope.spawn(move || {
            QueueStore::update(home, |queue| {
                queue.enqueue(rpc_key.clone(), "RPC item", 10)?;
                in_update.send(()).unwrap();
                finish.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                Ok(())
            }).unwrap();
        });
        entered.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let lease = fs::OpenOptions::new().read(true).write(true)
            .open(home.join(".hisyocode/queue.lease")).unwrap();
        assert!(matches!(lease.try_lock(), Err(fs::TryLockError::WouldBlock)));
        let guest = scope.spawn(|| {
            QueueStore::update(home, |queue| {
                queue.enqueue_guest_reply("reply", key.clone(), "Guest reply", 11)
            }).unwrap().0
        });
        release.send(()).unwrap();
        rpc.join().unwrap();
        let queue = guest.join().unwrap();
        let (retry, ()) = QueueStore::update(home, |queue| {
            queue.enqueue_guest_reply("reply", key.clone(), "Guest reply", 12)
        }).unwrap();
        assert_eq!(retry, queue);
        assert_eq!(QueueStore::load(home).unwrap(), queue);
        let items = queue.list(&key);
        assert_eq!(items.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["RPC item", "Guest reply"]);
        assert_ne!(items[0].id, items[1].id);
    });
}

fn take_next(store: &mut QueueStore, thread: &ThreadKey, state: ThreadState) -> Option<QueueItem> {
    let next = store.next_to_send(thread, state)?;
    store.remove(&next.id).ok()
}

#[test]
fn queue_round_trips_an_image_only_prompt() {
    let key = ThreadKey("image-thread".into());
    let mut store = QueueStore::default();
    let images = vec![PathBuf::from("shot.png")];
    let item = store.enqueue_prompt(key.clone(), "", images.clone(), 1).unwrap();
    store.edit(&item.id, "").unwrap();
    let mut restored: QueueStore = serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
    let prompt = take_next(&mut restored, &key, ThreadState::Idle).unwrap();
    assert!(prompt.text.is_empty());
    assert_eq!(prompt.images, images);
}

#[test]
fn enqueue_rejects_empty_whitespace_long_and_full() {
    let mut store = QueueStore::default();
    let thread = key("codex/a");
    assert_eq!(store.next_id, 0);

    assert_eq!(store.enqueue(thread.clone(), "", 1).unwrap_err(), "内容を入力してください");
    assert_eq!(store.enqueue(thread.clone(), " \n\t ", 1).unwrap_err(), "内容を入力してください");
    assert_eq!(store.next_id, 0);
    assert!(store.list(&thread).is_empty());

    let wide = "あ".repeat(20_001);
    assert_eq!(store.enqueue(thread.clone(), &wide, 1).unwrap_err(), "長すぎる（2万字まで）");
    assert_eq!(store.next_id, 0);

    let exact = "あ".repeat(20_000);
    let item = store.enqueue(thread.clone(), &format!("\n{exact}\t"), 2).unwrap();
    assert_eq!(item.text.chars().count(), 20_000);
    assert_eq!(item.text, exact);
    assert_eq!(item.created_at, 2);
    assert!(!item.front);
    store.remove(&item.id).unwrap();
    assert_eq!(store.next_id, 1);

    let slash = store.enqueue(thread.clone(), "  /compact  ", 3).unwrap();
    assert_eq!(slash.text, "/compact");
    assert_eq!(slash.id, "q1");
    store.remove(&slash.id).unwrap();

    for n in 0..50 {
        store.enqueue(thread.clone(), &format!("m{n}"), n as u64).unwrap();
    }
    let before = store.next_id;
    assert_eq!(store.list(&thread).len(), 50);
    assert_eq!(store.enqueue(thread.clone(), "overflow", 9).unwrap_err(), "キューは50件まで");
    assert_eq!(store.list(&thread).len(), 50);
    assert_eq!(store.next_id, before);

    let other = key("claude/b");
    let extra = store.enqueue(other.clone(), "ok", 10).unwrap();
    assert_eq!(extra.id, format!("q{before}"));
    assert_eq!(store.list(&other).len(), 1);
    assert_eq!(store.list(&thread).len(), 50);
}

#[test]
fn order_stays_inside_each_thread() {
    let mut store = QueueStore::default();
    let a = key("codex/a");
    let b = key("claude/b");
    let a0 = store.enqueue(a.clone(), "a0", 1).unwrap();
    let b0 = store.enqueue(b.clone(), "b0", 2).unwrap();
    let a1 = store.enqueue(a.clone(), "a1", 3).unwrap();
    assert_eq!(ids(&store, &a), vec![a0.id.clone(), a1.id.clone()]);
    assert_eq!(ids(&store, &b), vec![b0.id.clone()]);
    assert_eq!(store.list(&a)[0].text, "a0");
    assert_eq!(store.list(&a)[1].text, "a1");
    assert!(store.list(&key("none")).is_empty());
}

#[test]
fn edit_keeps_position_and_id() {
    let mut store = QueueStore::default();
    let thread = key("codex/a");
    let first = store.enqueue(thread.clone(), "one", 1).unwrap();
    let second = store.enqueue(thread.clone(), "two", 2).unwrap();
    let third = store.enqueue(thread.clone(), "three", 3).unwrap();

    assert_eq!(store.edit(&second.id, "  ").unwrap_err(), "内容を入力してください");
    assert_eq!(store.edit(&second.id, &"x".repeat(20_001)).unwrap_err(), "長すぎる（2万字まで）");
    assert_eq!(store.list(&thread)[1].text, "two");
    assert_eq!(store.edit("q9", "nope").unwrap_err(), "unknown item");

    store.edit(&second.id, "  edited  ").unwrap();
    let items = store.list(&thread);
    assert_eq!(items[1].id, second.id);
    assert_eq!(items[1].text, "edited");
    assert_eq!(items[1].created_at, 2);
    assert!(!items[1].front);
    assert_eq!(items[0].id, first.id);
    assert_eq!(items[2].id, third.id);
    assert_eq!(store.next_id, 3);
}

#[test]
fn remove_returns_the_item() {
    let mut store = QueueStore::default();
    let thread = key("codex/a");
    let first = store.enqueue(thread.clone(), "one", 1).unwrap();
    let second = store.enqueue(thread.clone(), "two", 2).unwrap();
    assert_eq!(store.remove("missing").unwrap_err(), "unknown item");
    let gone = store.remove(&first.id).unwrap();
    assert_eq!(gone, first);
    assert_eq!(ids(&store, &thread), vec![second.id]);
    assert_eq!(store.next_id, 2);
}

#[test]
fn move_up_and_down_stop_at_the_ends() {
    let mut store = QueueStore::default();
    let thread = key("codex/a");
    let a = store.enqueue(thread.clone(), "a", 1).unwrap();
    let b = store.enqueue(thread.clone(), "b", 2).unwrap();
    let c = store.enqueue(thread.clone(), "c", 3).unwrap();

    store.move_up(&a.id).unwrap();
    store.move_down(&c.id).unwrap();
    assert_eq!(ids(&store, &thread), vec![a.id.clone(), b.id.clone(), c.id.clone()]);

    store.move_up(&b.id).unwrap();
    assert_eq!(ids(&store, &thread), vec![b.id.clone(), a.id.clone(), c.id.clone()]);
    store.move_down(&a.id).unwrap();
    assert_eq!(ids(&store, &thread), vec![b.id.clone(), c.id.clone(), a.id.clone()]);
    assert_eq!(store.move_up("nope").unwrap_err(), "unknown item");
    assert_eq!(store.move_down("nope").unwrap_err(), "unknown item");
    assert!(store.list(&thread).iter().all(|item| !item.front));
}

#[test]
fn send_now_moves_to_front_and_sets_the_flag() {
    let mut store = QueueStore::default();
    let thread = key("codex/a");
    let a = store.enqueue(thread.clone(), "a", 1).unwrap();
    let b = store.enqueue(thread.clone(), "b", 2).unwrap();
    let c = store.enqueue(thread.clone(), "/compact", 3).unwrap();

    assert_eq!(store.send_now("missing").unwrap_err(), "unknown item");
    store.send_now(&c.id).unwrap();
    let items = store.list(&thread);
    assert_eq!(ids(&store, &thread), vec![c.id.clone(), a.id.clone(), b.id.clone()]);
    assert!(items[0].front);
    assert_eq!(items[0].text, "/compact");
    assert!(!items[1].front);
    assert!(!items[2].front);

    store.send_now(&b.id).unwrap();
    let items = store.list(&thread);
    assert_eq!(ids(&store, &thread), vec![b.id.clone(), c.id.clone(), a.id]);
    assert!(items[0].front);
    assert!(items[1].front);
    assert!(!items[2].front);
}

#[test]
fn send_next_keeps_send_order_ahead_of_waiting_items() {
    let mut store = QueueStore::default();
    let thread = key("claude/a");
    let waiting = store.enqueue(thread.clone(), "あとで", 1).unwrap();
    let first = store.enqueue(thread.clone(), "一つ目", 2).unwrap();
    store.send_next(&first.id).unwrap();
    let second = store.enqueue(thread.clone(), "二つ目", 3).unwrap();
    store.send_next(&second.id).unwrap();

    assert_eq!(store.send_next("missing").unwrap_err(), "unknown item");
    assert_eq!(ids(&store, &thread), vec![first.id.clone(), second.id, waiting.id]);
    assert!(store.list(&thread)[..2].iter().all(|item| item.front));
    assert_eq!(store.next_to_send(&thread, ThreadState::Busy).unwrap().id, first.id);
}

#[test]
fn hold_resume_and_hold_all_keep_order() {
    let mut store = QueueStore::default();
    let a = key("codex/a");
    let b = key("claude/b");
    let a0 = store.enqueue(a.clone(), "a0", 1).unwrap();
    let a1 = store.enqueue(a.clone(), "a1", 2).unwrap();
    let b0 = store.enqueue(b.clone(), "b0", 3).unwrap();

    store.hold(&a);
    assert!(store.threads[&a].held);
    assert!(!store.threads[&b].held);
    assert_eq!(ids(&store, &a), vec![a0.id.clone(), a1.id.clone()]);
    assert_eq!(store.next_to_send(&a, ThreadState::Idle), None);
    assert_eq!(store.next_to_send(&b, ThreadState::Idle).unwrap().id, b0.id);

    store.resume(&a);
    assert!(!store.threads[&a].held);
    assert_eq!(store.next_to_send(&a, ThreadState::Idle).unwrap().id, a0.id);

    store.hold(&key("missing"));
    assert!(store.threads.get(&key("missing")).is_none());

    store.hold_all();
    assert!(store.threads[&a].held);
    assert!(store.threads[&b].held);
    assert_eq!(ids(&store, &a), vec![a0.id, a1.id]);
    assert_eq!(ids(&store, &b), vec![b0.id]);
    assert_eq!(store.next_to_send(&a, ThreadState::Idle), None);
    assert_eq!(store.next_to_send(&b, ThreadState::Busy), None);

    store.resume(&a);
    assert!(!store.threads[&a].held);
    assert!(store.threads[&b].held);
    assert!(store.next_to_send(&a, ThreadState::Idle).is_some());
    assert_eq!(store.next_to_send(&b, ThreadState::Idle), None);
}

#[test]
fn next_to_send_follows_held_idle_busy_front_and_slash() {
    let mut store = QueueStore::default();
    let thread = key("codex/a");
    let plain = store.enqueue(thread.clone(), "hello", 1).unwrap();
    let slash = store.enqueue(thread.clone(), "/compact", 2).unwrap();

    assert_eq!(store.next_to_send(&thread, ThreadState::Busy), None);
    assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().id, plain.id);

    store.send_now(&plain.id).unwrap();
    assert_eq!(store.next_to_send(&thread, ThreadState::Busy).unwrap().id, plain.id);
    assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().id, plain.id);

    store.send_now(&slash.id).unwrap();
    let head = store.list(&thread);
    assert_eq!(head[0].id, slash.id);
    assert!(head[0].front);
    assert!(head[1].front);
    assert_eq!(store.next_to_send(&thread, ThreadState::Busy), None);
    assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().text, "/compact");

    store.hold(&thread);
    assert_eq!(store.next_to_send(&thread, ThreadState::Idle), None);
    store.resume(&thread);
    assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().id, slash.id);
    assert_eq!(store.next_to_send(&key("none"), ThreadState::Idle), None);
}

#[test]
fn take_next_removes_and_requeue_front_holds() {
    let mut store = QueueStore::default();
    let thread = key("codex/a");
    let first = store.enqueue(thread.clone(), "one", 1).unwrap();
    let second = store.enqueue(thread.clone(), "two", 2).unwrap();
    store.send_now(&first.id).unwrap();

    assert!(take_next(&mut store, &thread, ThreadState::Busy).is_some());
    assert_eq!(ids(&store, &thread), vec![second.id.clone()]);

    let taken = take_next(&mut store, &thread, ThreadState::Idle).unwrap();
    assert_eq!(taken.id, second.id);
    assert!(store.list(&thread).is_empty());
    assert!(take_next(&mut store, &thread, ThreadState::Idle).is_none());

    store.requeue_front(taken.clone());
    let items = store.list(&thread);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, second.id);
    assert!(!items[0].front);
    assert!(store.threads[&thread].held);
    assert_eq!(store.next_to_send(&thread, ThreadState::Idle), None);
    assert_eq!(store.next_id, 2);

    store.requeue_front(first.clone());
    let items = store.list(&thread);
    assert_eq!(ids(&store, &thread), vec![first.id.clone(), second.id.clone()]);
    assert!(!items[0].front);
    assert_eq!(store.next_id, 2);

    store.resume(&thread);
    let again = take_next(&mut store, &thread, ThreadState::Idle).unwrap();
    assert_eq!(again.id, first.id);
    store.requeue_front(again);
    assert_eq!(ids(&store, &thread), vec![first.id, second.id]);
    assert!(store.threads[&thread].held);
}

#[test]
fn finish_delivery_keeps_edits_saved_during_send() {
    for sent in [true, false] {
        for edit_text in [true, false] {
            let home = Tmp::new();
            let thread = key("codex/a");
            let (_, in_flight) = QueueStore::update(home.path(), |queue| {
                queue.enqueue(thread.clone(), "original", 1)
            }).unwrap();
            let (edited, other) = QueueStore::update(home.path(), |queue| {
                if edit_text {
                    queue.edit(&in_flight.id, "edited")?;
                } else {
                    queue.edit_prompt(&in_flight.id, "original", vec![PathBuf::from("shot.png")])?;
                }
                let other = queue.enqueue(thread.clone(), "other", 2)?;
                queue.move_down(&in_flight.id)?;
                Ok(other)
            }).unwrap();
            let expected = edited.threads[&thread].items[1].clone();
            QueueStore::update(home.path(), |queue| {
                queue.finish_delivery(in_flight, sent);
                Ok(())
            }).unwrap();

            let latest = QueueStore::load(home.path()).unwrap();
            assert_eq!(latest.threads[&thread].held, !sent);
            if sent {
                assert_eq!(latest.list(&thread), vec![other, expected]);
            } else {
                assert_eq!(latest.list(&thread), vec![expected, other]);
            }
        }
    }
}

#[test]
fn finish_delivery_removes_sent_or_holds_failed_unedited_item() {
    for sent in [true, false] {
        let mut queue = QueueStore::default();
        let thread = key("codex/a");
        let item = queue.enqueue(thread.clone(), "original", 1).unwrap();
        queue.send_now(&item.id).unwrap();
        let in_flight = queue.next_to_send(&thread, ThreadState::Busy).unwrap();
        let other = queue.enqueue(thread.clone(), "other", 2).unwrap();
        queue.move_down(&item.id).unwrap();

        queue.finish_delivery(in_flight, sent);

        assert_eq!(queue.threads[&thread].held, !sent);
        if sent {
            assert_eq!(queue.list(&thread), vec![other]);
        } else {
            assert_eq!(queue.list(&thread), vec![item, other]);
        }
    }
}

#[test]
fn auto_resume_round_trip_and_legacy_json() {
    let tmp = Tmp::new();
    fs::create_dir_all(tmp.path().join(".hisyocode")).unwrap();
    fs::write(queue_path(tmp.path()), r#"{"version":1,"next_id":0,"threads":{}}"#).unwrap();
    let mut store = QueueStore::load(tmp.path()).unwrap();
    assert!(store.auto_resume.is_empty());

    fs::write(queue_path(tmp.path()), r#"{"version":1,"next_id":0,"threads":{},"auto_resume":{"claude/legacy":{"completed_at_ms":1,"reset_at_ms":2,"cancelled":false}}}"#).unwrap();
    store = QueueStore::load(tmp.path()).unwrap();
    assert!(!store.auto_resume[&key("claude/legacy")].estimated);

    for (name, cancelled, estimated) in [("claude/active", false, false), ("claude/cancelled", true, true)] {
        store.auto_resume.insert(key(name), AutoResume {
            completed_at_ms: 11, reset_at_ms: 22, cancelled, estimated,
        });
    }
    store.save(tmp.path()).unwrap();
    assert_eq!(QueueStore::load(tmp.path()).unwrap(), store);
}

#[test]
fn save_round_trip_drops_empty_and_keeps_corrupt_files() {
    let tmp = Tmp::new();
    let base = tmp.path();
    assert!(!queue_path(base).exists());
    let loaded = QueueStore::load(base).unwrap();
    assert_eq!(loaded, QueueStore::default());
    assert!(!queue_path(base).exists());

    let mut store = QueueStore::default();
    let kept = key("codex/kept");
    let gone = key("claude/gone");
    let held_empty = key("cursor/held");
    let first = store.enqueue(kept.clone(), "  hello  ", 4).unwrap();
    let second = store.enqueue(kept.clone(), "/compact", 5).unwrap();
    store.send_now(&second.id).unwrap();
    store.enqueue(gone.clone(), "temp", 6).unwrap();
    store.remove(&store.list(&gone)[0].id).unwrap();
    store.enqueue(held_empty.clone(), "soon", 7).unwrap();
    store.hold(&held_empty);
    store.remove(&store.list(&held_empty)[0].id).unwrap();
    assert!(store.threads[&held_empty].items.is_empty());
    assert!(store.threads[&held_empty].held);
    let next_id = store.next_id;

    store.save(base).unwrap();
    let loaded = QueueStore::load(base).unwrap();
    assert_eq!(loaded.version, 1);
    assert_eq!(loaded.next_id, next_id);
    assert!(loaded.threads.get(&gone).is_none());
    assert!(loaded.threads[&held_empty].items.is_empty());
    assert!(loaded.threads[&held_empty].held);
    let items = loaded.list(&kept);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, second.id);
    assert_eq!(items[0].text, "/compact");
    assert!(items[0].front);
    assert_eq!(items[0].created_at, 5);
    assert_eq!(items[0].thread, kept);
    assert_eq!(items[1].id, first.id);
    assert_eq!(items[1].text, "hello");
    assert!(!items[1].front);

    let hand = r#"{"version":1,"next_id":5,"threads":{"codex/empty":{"items":[],"held":false},"codex/kept":{"items":[{"id":"q1","thread":"codex/kept","text":"hi","created_at":1,"front":false}],"held":false}}}"#;
    let hand_base = Tmp::new();
    fs::create_dir_all(hand_base.path().join(".hisyocode")).unwrap();
    fs::write(queue_path(hand_base.path()), hand).unwrap();
    let hand_loaded = QueueStore::load(hand_base.path()).unwrap();
    assert!(hand_loaded.threads.get(&key("codex/empty")).is_none());
    assert_eq!(hand_loaded.list(&key("codex/kept"))[0].text, "hi");
    assert_eq!(hand_loaded.next_id, 5);
    assert_eq!(fs::read_to_string(queue_path(hand_base.path())).unwrap(), hand);
    hand_loaded.save(hand_base.path()).unwrap();
    let raw = fs::read_to_string(queue_path(hand_base.path())).unwrap();
    assert!(!raw.contains("codex/empty"));
    assert!(raw.contains("codex/kept"));

    let names: Vec<_> = fs::read_dir(base.join(".hisyocode"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("queue.json")]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = fs::metadata(queue_path(base)).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(base.join(".hisyocode")).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    let mut resumed = loaded;
    let added = resumed.enqueue(kept.clone(), "after", 8).unwrap();
    assert_eq!(added.id, format!("q{next_id}"));
    assert_ne!(added.id, first.id);
    assert_ne!(added.id, second.id);

    for body in [
        b"{".as_slice(),
        b"",
        b"{\"version\":2,\"next_id\":0,\"threads\":{}}",
        b"{\"version\":0,\"next_id\":0,\"threads\":{}}",
        &[0xff, 0xfe][..],
    ] {
        let dir = Tmp::new();
        fs::create_dir_all(dir.path().join(".hisyocode")).unwrap();
        fs::write(queue_path(dir.path()), body).unwrap();
        assert_eq!(QueueStore::load(dir.path()).unwrap_err(), "corrupt queue file");
        assert_eq!(fs::read(queue_path(dir.path())).unwrap(), body);
    }

    let blocked = Tmp::new();
    fs::create_dir_all(queue_path(blocked.path())).unwrap();
    assert_eq!(QueueStore::load(blocked.path()).unwrap_err(), "corrupt queue file");
    assert!(queue_path(blocked.path()).is_dir());

    let file_dir = Tmp::new();
    fs::write(file_dir.path().join(".hisyocode"), b"x").unwrap();
    assert_eq!(store.save(file_dir.path()).unwrap_err(), "queue file");
    assert_eq!(fs::read(file_dir.path().join(".hisyocode")).unwrap(), b"x");
}

#[test]
fn insert_item_preserves_id_advances_next_id_and_handles_external_collision() {
    let thread = ThreadKey("codex/t1".into());
    let other = ThreadKey("codex/t2".into());

    let mut store = QueueStore::default();
    let item = QueueItem {
        id: "q4".into(),
        thread: thread.clone(),
        text: "  hello  ".into(),
        images: Vec::new(),
        created_at: 10,
        front: false,
        scheduled: None,
    };
    store.insert_item(item.clone()).unwrap();
    assert_eq!(store.next_id, 5);
    assert_eq!(store.list(&thread).len(), 1);
    assert_eq!(store.list(&thread)[0].id, "q4");
    assert_eq!(store.list(&thread)[0].text, "hello");

    // Re-inserting an identical item is idempotent.
    store.insert_item(item).unwrap();
    assert_eq!(store.list(&thread).len(), 1);
    assert_eq!(store.next_id, 5);

    // Colliding ID with different content gets a fresh ID without dropping either item.
    let external = QueueItem {
        id: "q4".into(),
        thread: other.clone(),
        text: "external".into(),
        images: Vec::new(),
        created_at: 20,
        front: false,
        scheduled: None,
    };
    store.insert_item(external).unwrap();
    assert_eq!(store.next_id, 6);
    assert_eq!(store.list(&thread)[0].id, "q4");
    assert_eq!(store.list(&other).len(), 1);
    assert_eq!(store.list(&other)[0].id, "q5");
    assert_eq!(store.list(&other)[0].text, "external");

    // Enforces MAX_ITEMS per thread.
    let mut full = QueueStore::default();
    for i in 0..MAX_ITEMS {
        full.enqueue(thread.clone(), &format!("item-{i}"), i as u64).unwrap();
    }
    let overflow = QueueItem {
        id: "q999".into(),
        thread: thread.clone(),
        text: "overflow".into(),
        images: Vec::new(),
        created_at: 999,
        front: false,
        scheduled: None,
    };
    assert_eq!(full.insert_item(overflow).unwrap_err(), "キューは50件まで");
}

#[test]
fn insert_item_keeps_front_items_in_send_next_fifo_order() {
    let thread = ThreadKey("codex/front-fifo".into());
    let mut store = QueueStore::default();
    let old = store.enqueue(thread.clone(), "old front", 1).unwrap();
    store.send_next(&old.id).unwrap();

    for (id, text, created_at) in [("q20", "first now", 2), ("q21", "second now", 3)] {
        store.insert_item(QueueItem {
            id: id.into(),
            thread: thread.clone(),
            text: text.into(),
            images: Vec::new(),
            created_at,
            front: true,
            scheduled: None,
        }).unwrap();
    }

    let items = store.list(&thread);
    assert_eq!(items.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(),
        ["old front", "first now", "second now"]);
    assert!(items.iter().all(|item| item.front));
}
