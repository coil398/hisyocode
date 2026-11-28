//! スレッドごとの送信キュー。`hisyocode_core::queue` を RPC にする。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use hisyocode_core::queue::{QueueItem, QueueStore};
use hisyocode_core::session::Session;
use hisyocode_core::threads::ThreadKey;

use crate::backend::Backend;
use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
struct KeyBody {
    key: String,
}

#[derive(Debug, Deserialize)]
struct EnqueueBody {
    key: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct ItemBody {
    id: String,
}

#[derive(Debug, Deserialize)]
struct EditBody {
    id: String,
    text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct QueueItemRow {
    id: String,
    key: String,
    text: String,
    created_at: u64,
    front: bool,
}

#[derive(Debug, Serialize)]
struct ListBody {
    items: Vec<QueueItemRow>,
    held: bool,
}

#[derive(Debug, Serialize)]
struct AllListBody {
    threads: Vec<ThreadQueueRow>,
}

#[derive(Debug, Serialize)]
struct ThreadQueueRow {
    key: String,
    held: bool,
    items: Vec<QueueItemRow>,
}

pub fn dispatch<B: Backend>(
    backend: &mut B,
    sessions: &[Session],
    id: String,
    method: &str,
    body: Value,
) -> RpcResponse {
    match method {
        "queue.list" => list(backend, id, body),
        "queue.enqueue" => enqueue(backend, sessions, id, body),
        "queue.edit" => item_write(backend, id, body, |store, incoming: EditBody| {
            store.edit(&incoming.id, &incoming.text).map(|_| ())
        }),
        "queue.remove" => item_write(backend, id, body, |store, incoming: ItemBody| {
            store.remove(&incoming.id).map(|_| ())
        }),
        "queue.moveUp" => item_write(backend, id, body, |store, incoming: ItemBody| {
            store.move_up(&incoming.id)
        }),
        "queue.moveDown" => item_write(backend, id, body, |store, incoming: ItemBody| {
            store.move_down(&incoming.id)
        }),
        "queue.sendNow" => item_write(backend, id, body, |store, incoming: ItemBody| {
            store.send_now(&incoming.id)
        }),
        "queue.hold" => key_write(backend, sessions, id, body, |store, key| {
            store.hold(&key);
            Ok(())
        }),
        "queue.resume" => key_write(backend, sessions, id, body, |store, key| {
            store.resume(&key);
            Ok(())
        }),
        "queue.holdAll" => with_store(backend, id, |store, _| {
            store.hold_all();
            Ok(serde_json::json!({ "ok": true }))
        }),
        _ => fail(id, "unknown method"),
    }
}

fn list<B: Backend>(backend: &mut B, id: String, body: Value) -> RpcResponse {
    if !body.is_object() {
        return fail(id, "invalid request");
    }
    let key = match body.get("key") {
        None => None,
        Some(value) => match value.as_str() {
            Some(key) if !key.is_empty() => Some(ThreadKey(key.to_string())),
            _ => return fail(id, "invalid request"),
        },
    };
    match backend.load_queue() {
        Ok(store) => match key {
            Some(key) => {
                let held = store.threads.get(&key).is_some_and(|queue| queue.held);
                json_ok(
                    id,
                    ListBody {
                        items: store.list(&key).into_iter().map(row).collect(),
                        held,
                    },
                )
            }
            None => json_ok(
                id,
                AllListBody {
                    threads: store
                        .threads
                        .iter()
                        .map(|(key, queue)| ThreadQueueRow {
                            key: key.0.clone(),
                            held: queue.held,
                            items: queue.items.iter().cloned().map(row).collect(),
                        })
                        .collect(),
                },
            ),
        },
        Err(_) => fail(id, "queue file"),
    }
}

fn enqueue<B: Backend>(
    backend: &mut B,
    sessions: &[Session],
    id: String,
    body: Value,
) -> RpcResponse {
    let incoming = match serde_json::from_value::<EnqueueBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let key = ThreadKey(incoming.key);
    if !known_thread(sessions, &key) {
        return fail(id, "unknown thread");
    }
    let now = backend.now_ms();
    with_store(backend, id, |store, _| {
        let item = store.enqueue(key, &incoming.text, now)?;
        serde_json::to_value(row(item)).map_err(|_| "invalid request")
    })
}

fn item_write<B, T, F>(backend: &mut B, id: String, body: Value, op: F) -> RpcResponse
where
    B: Backend,
    T: for<'de> Deserialize<'de>,
    F: FnOnce(&mut QueueStore, T) -> Result<(), &'static str>,
{
    let incoming = match serde_json::from_value::<T>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    with_store(backend, id, |store, _| {
        op(store, incoming)?;
        Ok(serde_json::json!({ "ok": true }))
    })
}

fn key_write<B, F>(
    backend: &mut B,
    sessions: &[Session],
    id: String,
    body: Value,
    op: F,
) -> RpcResponse
where
    B: Backend,
    F: FnOnce(&mut QueueStore, ThreadKey) -> Result<(), &'static str>,
{
    let incoming = match serde_json::from_value::<KeyBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let key = ThreadKey(incoming.key);
    if !known_thread(sessions, &key) {
        return fail(id, "unknown thread");
    }
    with_store(backend, id, |store, _| {
        op(store, key)?;
        Ok(serde_json::json!({ "ok": true }))
    })
}

fn with_store<B: Backend>(
    backend: &mut B,
    id: String,
    op: impl FnOnce(&mut QueueStore, u64) -> Result<Value, &'static str>,
) -> RpcResponse {
    let now = backend.now_ms();
    let mut store = match backend.load_queue() {
        Ok(store) => store,
        Err(_) => return fail(id, "queue file"),
    };
    match op(&mut store, now) {
        Ok(body) => match backend.save_queue(&store) {
            Ok(()) => json_ok(id, body),
            Err(_) => fail(id, "queue file"),
        },
        Err(error) => fail(id, error),
    }
}

fn known_thread(sessions: &[Session], key: &ThreadKey) -> bool {
    sessions.iter().any(|session| ThreadKey::of(session) == *key)
}

fn row(item: QueueItem) -> QueueItemRow {
    QueueItemRow {
        id: item.id,
        key: item.thread.0,
        text: item.text,
        created_at: item.created_at,
        front: item.front,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, MemoryBackend};
    use crate::{Loopback, RpcRequest};
    use hisyocode_core::session::AgentKind;
    use serde_json::json;

    fn request(id: &str, method: &str, body: Value) -> RpcRequest {
        RpcRequest {
            id: id.into(),
            method: method.into(),
            body,
        }
    }

    fn loopback() -> Loopback<MemoryBackend> {
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s", "title", AgentKind::Codex));
        backend.set_now(100);
        Loopback::new(backend)
    }

    #[test]
    fn enqueue_list_edit_send_now_and_remove() {
        let mut loopback = loopback();
        let added = loopback.call(request(
            "e",
            "queue.enqueue",
            json!({ "key": "codex/s", "text": "first" }),
        ));
        assert_eq!(added.error, None, "{added:?}");
        assert_eq!(added.body.as_ref().unwrap()["id"], "q0");
        assert_eq!(added.body.as_ref().unwrap()["text"], "first");

        let second = loopback.call(request(
            "e2",
            "queue.enqueue",
            json!({ "key": "codex/s", "text": "second" }),
        ));
        assert_eq!(second.error, None);

        let listed = loopback.call(request("l", "queue.list", json!({ "key": "codex/s" })));
        assert_eq!(listed.error, None);
        assert_eq!(listed.body.as_ref().unwrap()["items"][0]["id"], "q0");
        assert_eq!(listed.body.as_ref().unwrap()["held"], false);

        assert_eq!(
            loopback
                .call(request(
                    "ed",
                    "queue.edit",
                    json!({ "id": "q0", "text": "first-edited" })
                ))
                .error,
            None
        );
        assert_eq!(
            loopback
                .call(request("sn", "queue.sendNow", json!({ "id": "q1" })))
                .error,
            None
        );
        let after = loopback.call(request("l2", "queue.list", json!({ "key": "codex/s" })));
        let items = after.body.as_ref().unwrap()["items"].as_array().unwrap();
        assert_eq!(items[0]["id"], "q1");
        assert_eq!(items[0]["front"], true);
        assert_eq!(items[1]["text"], "first-edited");

        assert_eq!(
            loopback
                .call(request("h", "queue.hold", json!({ "key": "codex/s" })))
                .error,
            None
        );
        let held = loopback.call(request("l3", "queue.list", json!({ "key": "codex/s" })));
        assert_eq!(held.body.as_ref().unwrap()["held"], true);

        assert_eq!(
            loopback
                .call(request("rm", "queue.remove", json!({ "id": "q1" })))
                .error,
            None
        );
        let left = loopback.call(request("l4", "queue.list", json!({})));
        assert_eq!(left.body.as_ref().unwrap()["threads"][0]["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn enqueue_unknown_thread_is_rejected() {
        let mut loopback = loopback();
        let response = loopback.call(request(
            "e",
            "queue.enqueue",
            json!({ "key": "codex/missing", "text": "x" }),
        ));
        assert_eq!(response.error.as_deref(), Some("unknown thread"));
    }

    #[test]
    fn empty_text_is_rejected() {
        let mut loopback = loopback();
        let response = loopback.call(request(
            "e",
            "queue.enqueue",
            json!({ "key": "codex/s", "text": "  " }),
        ));
        assert_eq!(response.error.is_some(), true);
    }
}
