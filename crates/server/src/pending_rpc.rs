//! オフライン中の後送キュー。`pending.list` / `pending.enqueue` / `pending.flush`。

use serde::Deserialize;
use serde_json::Value;

use hisyocode_core::pending::PendingOp;

use crate::backend::Backend;
use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
struct EnqueueBody {
    op: PendingOp,
}

pub fn list<B: Backend>(backend: &B, id: String, body: Value) -> RpcResponse {
    if !body.is_object() && !body.is_null() {
        return fail(id, "invalid request");
    }
    match backend.load_pending() {
        Ok(queue) => json_ok(id, queue),
        Err(_) => fail(id, "pending file"),
    }
}

pub fn enqueue<B: Backend>(backend: &mut B, id: String, body: Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<EnqueueBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let mut queue = match backend.load_pending() {
        Ok(queue) => queue,
        Err(_) => return fail(id, "pending file"),
    };
    let item_id = queue.enqueue(incoming.op, backend.now_ms());
    if backend.save_pending(&queue).is_err() {
        return fail(id, "pending file");
    }
    json_ok(id, serde_json::json!({ "id": item_id }))
}

pub fn flush<B: Backend>(backend: &mut B, id: String, body: Value) -> RpcResponse {
    if !body.is_object() && !body.is_null() {
        return fail(id, "invalid request");
    }
    let mut queue = match backend.load_pending() {
        Ok(queue) => queue,
        Err(_) => return fail(id, "pending file"),
    };
    let mut store = match backend.load_threads() {
        Ok(store) => store,
        Err(_) => return fail(id, "threads file"),
    };
    match queue.flush(&mut store, backend.now_ms()) {
        Ok(undos) => {
            if backend.save_threads(&store).is_err() {
                return fail(id, "threads file");
            }
            if backend.save_pending(&queue).is_err() {
                return fail(id, "pending file");
            }
            json_ok(
                id,
                serde_json::json!({
                    "applied": undos.len(),
                    "remaining": queue.items.len(),
                }),
            )
        }
        Err(error) => {
            let _ = backend.save_threads(&store);
            let _ = backend.save_pending(&queue);
            fail(id, error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MemoryBackend;
    use crate::{Loopback, RpcRequest};
    use hisyocode_core::threads::ThreadKey;

    fn call(loopback: &mut Loopback<MemoryBackend>, id: &str, method: &str, body: Value) -> crate::RpcResponse {
        loopback.call(RpcRequest {
            id: id.into(),
            method: method.into(),
            body,
        })
    }

    #[test]
    fn enqueue_then_flush_applies_to_the_store() {
        let mut loopback = Loopback::new(MemoryBackend::new());
        loopback.backend_mut().set_now(50);
        let enq = call(
            &mut loopback,
            "e",
            "pending.enqueue",
            serde_json::json!({
                "op": { "type": "pin", "key": "codex/s" }
            }),
        );
        assert_eq!(enq.error, None);
        assert_eq!(enq.body.unwrap()["id"], "p1");
        let flushed = call(&mut loopback, "f", "pending.flush", serde_json::json!({}));
        assert_eq!(flushed.error, None);
        let body = flushed.body.as_ref().unwrap();
        assert_eq!(body["applied"], 1);
        assert_eq!(body["remaining"], 0);
        let store = loopback.backend().threads();
        assert!(store.threads[&ThreadKey("codex/s".into())].pin.is_some());
        let listed = call(&mut loopback, "l", "pending.list", serde_json::json!({}));
        assert_eq!(listed.body.unwrap()["items"].as_array().unwrap().len(), 0);
    }
}
