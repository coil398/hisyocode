use super::*;
use crate::agent::{AgentEvent, FakeAdapter, FakeOp, FakeScript, ThreadEvent};
use crate::event_replay::{self, MetaHint};
use std::sync::{Arc, Barrier};

const THREAD: &str = "h-2a970a3d00000001";
const NATIVE: &str = "secretary-native";

fn interrupted_thread(base: &Path) -> (Arc<FakeAdapter>, Supervisor) {
    let thread_id = ThreadId(THREAD.into());
    let hint = MetaHint {
        agent: "fake".into(),
        cwd: Some(base.to_string_lossy().into_owned()),
        ..Default::default()
    };
    for (seq, event) in [
        AgentEvent::Started {
            native_session_id: NATIVE.into(),
            model: "fake-model".into(),
        },
        AgentEvent::TurnStarted {
            turn_id: "interrupted".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        event_replay::persist(
            base,
            &ThreadEvent {
                thread_id: thread_id.clone(),
                seq: seq as u64 + 1,
                at_ms: 1,
                event,
            },
            Some(&hint),
        )
        .unwrap();
    }
    let adapter = Arc::new(FakeAdapter::new(FakeScript::new(NATIVE)));
    let supervisor = Supervisor::new(vec![adapter.clone()]);
    (adapter, supervisor)
}

fn write_inbox(home: &Path, op: &Value) {
    fs::write(home.join("inbox.jsonl"), format!("{op}\n")).unwrap();
}

fn pending_op(home: &Path) -> Value {
    let db = rusqlite::Connection::open(home.join("inbox.sqlite")).unwrap();
    let body: String = db
        .query_row("SELECT body FROM ops WHERE body IS NOT NULL", [], |row| {
            row.get(0)
        })
        .unwrap();
    serde_json::from_str(&body).unwrap()
}

fn restart_and_send(target: &str) {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let (adapter, supervisor) = interrupted_thread(home);
    assert!(supervisor.list().is_empty());
    let op =
        json!({"op": "send", "id": target, "text": "再開後の送信", "op_id": "restart-send"});
    write_inbox(home, &op);
    drain_secretary_batch(&supervisor, home, home).unwrap();
    let thread = ThreadId(THREAD.into());
    let (_, params, _) = supervisor.start_meta(&thread).unwrap();
    assert_eq!(params.resume_native_id.as_deref(), Some(NATIVE));
    assert_eq!(params.initial_prompt, None);
    let calls = adapter.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1],
        FakeOp::SendPrompt(vec![PromptPart::Text("再開後の送信".into())])
    );

    // Simulate a staged copy surviving a crash and a producer retrying the same ID.
    fs::write(home.join("inbox.draining.jsonl"), format!("{op}\n")).unwrap();
    write_inbox(home, &op);
    drain_secretary_batch(&supervisor, home, home).unwrap();
    assert_eq!(adapter.calls(), calls);
}

#[test]
fn secretary_send_resumes_a_persisted_interrupted_thread_once() {
    restart_and_send(THREAD);
}

#[test]
fn secretary_send_resume_uses_permission_saved_by_owned_thread_id() {
    use crate::session::PermissionMode;
    use crate::threads::{MetaStore, ThreadKey, ThreadMeta};

    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let thread_id = ThreadId(THREAD.into());
    let hint = MetaHint {
        agent: "claude".into(),
        cwd: Some(home.to_string_lossy().into_owned()),
        ..Default::default()
    };
    for (seq, event) in [
        AgentEvent::Started {
            native_session_id: NATIVE.into(),
            model: "claude-model".into(),
        },
        AgentEvent::TurnStarted {
            turn_id: "interrupted".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        event_replay::persist(
            home,
            &ThreadEvent {
                thread_id: thread_id.clone(),
                seq: seq as u64 + 1,
                at_ms: 1,
                event,
            },
            Some(&hint),
        )
        .unwrap();
    }
    let mut script = FakeScript::new(NATIVE);
    script.provider_id = Some("claude".into());
    let adapter = Arc::new(FakeAdapter::new(script));
    let supervisor = Supervisor::new(vec![adapter]);

    let session = event_replay::replay(home, THREAD).unwrap();
    assert_ne!(session.id.0, THREAD);
    let mut store = MetaStore::load(home).unwrap();
    store.threads.insert(
        ThreadKey::with_id(&session, THREAD),
        ThreadMeta {
            permission_mode: Some(PermissionMode::FullAccess),
            ..Default::default()
        },
    );
    store.save(home).unwrap();

    write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "再開"}));
    drain_secretary_batch(&supervisor, home, home).unwrap();
    assert_eq!(
        supervisor.start_meta(&thread_id).unwrap().1.permission_mode,
        PermissionMode::FullAccess
    );
}

#[test]
fn secretary_send_resumes_by_native_session_id() {
    restart_and_send(NATIVE);
}

#[test]
fn secretary_send_survives_a_failed_resume_attempt() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let (adapter, supervisor) = interrupted_thread(home);
    write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "再開"}));
    drain_secretary_batch(&Supervisor::new(vec![]), home, home).unwrap();
    assert_eq!(pending_op(home)["tries"], 1);
    drain_secretary_batch(&supervisor, home, home).unwrap();
    let calls = adapter.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1],
        FakeOp::SendPrompt(vec![PromptPart::Text("再開".into())])
    );
}

#[test]
fn concurrent_secretary_drains_keep_a_single_waiting_op() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let (adapter, supervisor) = interrupted_thread(home);
    let mut script = FakeScript::new(NATIVE);
    script.after_start.push(AgentEvent::TurnStarted {
        turn_id: "busy".into(),
    });
    let busy = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let thread = ThreadId(THREAD.into());
    let session = event_replay::replay(home, THREAD).unwrap();
    busy.resume_saved(
        home,
        thread,
        &session,
        crate::session::PermissionMode::Supervised,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(busy.list()[0].status, SessionStatus::Running);
    write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "待機"}));

    let lease = acquire_secretary_queue_lease(home).unwrap().unwrap();
    drain_secretary_batch(&busy, home, home).unwrap();
    assert!(home.join("inbox.jsonl").exists());
    assert!(!home.join("inbox.sqlite").exists());
    drop(lease);

    let start = Barrier::new(3);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let (start, busy) = (&start, &busy);
            scope.spawn(move || {
                start.wait();
                drain_secretary_batch(busy, home, home).unwrap();
            });
        }
        start.wait();
    });
    let db = rusqlite::Connection::open(home.join("inbox.sqlite")).unwrap();
    let count: u32 = db
        .query_row(
            "SELECT count(*) FROM ops WHERE body IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert!(pending_op(home)["tries"].is_null());
    drop(busy);
    drain_secretary_batch(&supervisor, home, home).unwrap();
    assert_eq!(adapter.calls().len(), 2);
}

#[cfg(unix)]
#[test]
fn secretary_queue_releases_lease_while_a_cloned_descriptor_is_alive() {
    let home_dir = tempfile::tempdir().unwrap();
    let home = home_dir.path();
    let (adapter, supervisor) = interrupted_thread(home);
    write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "fork"}));
    let lease = acquire_secretary_queue_lease(home).unwrap().unwrap();
    let inherited = lease.0.try_clone().unwrap();
    drop(lease);

    drain_secretary_batch(&supervisor, home, home).unwrap();
    assert_eq!(adapter.calls().len(), 2);
    drop(inherited);
}
