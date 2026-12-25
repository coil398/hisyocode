//! オフライン中の後送キュー。`pending.list` / `pending.enqueue` / `pending.flush`。

use serde::Deserialize;
use serde_json::Value;

use hisyocode_core::queue::pending::PendingOp;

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
    let now = backend.now_ms();
    let result = match backend.edit_threads(|store| {
        let before = queue.items.len();
        let result = queue.flush(store, now);
        (result, queue.items.len() != before)
    }) {
        Ok(result) => result,
        Err(_) => return fail(id, "threads file"),
    };
    if backend.save_pending(&queue).is_err() {
        return fail(id, "pending file");
    }
    match result {
        Ok(undos) => json_ok(id, serde_json::json!({
            "applied": undos.len(),
            "remaining": queue.items.len(),
        })),
        Err(error) => fail(id, error),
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
    fn pin_rpc_and_pending_flush_rank_after_a_concurrent_host_pin() {
        use crate::backend::fixture_session;
        use hisyocode_core::session::{AgentKind, Session};
        use hisyocode_core::threads::{MetaStore, ThreadPin};

        struct InterleavedBackend {
            home: tempfile::TempDir,
            host_pins: usize,
            queue: hisyocode_core::queue::pending::PendingQueue,
        }

        impl Backend for InterleavedBackend {
            fn sessions(&self) -> Vec<Session> {
                vec![fixture_session("rpc", "RPC", AgentKind::Codex)]
            }

            fn send(&mut self, _: hisyocode_core::send::SendReq) -> Result<String, String> { unreachable!() }
            fn decide(&mut self, _: hisyocode_core::permit::DecideReq) -> Result<String, String> { unreachable!() }

            fn load_pending(&self) -> Result<hisyocode_core::queue::pending::PendingQueue, &'static str> {
                Ok(self.queue.clone())
            }

            fn save_pending(&mut self, queue: &hisyocode_core::queue::pending::PendingQueue) -> Result<(), &'static str> {
                self.queue.clone_from(queue);
                Ok(())
            }

            fn edit_threads<T>(&mut self, edit: impl FnOnce(&mut MetaStore) -> (T, bool)) -> Result<T, &'static str> {
                let host = ThreadKey(format!("codex/host-{}", self.host_pins));
                self.host_pins += 1;
                MetaStore::update_pin(self.home.path(), host, ThreadPin::Pin, 1)?;
                MetaStore::edit_saved(self.home.path(), edit)
            }
        }

        let mut loopback = Loopback::new(InterleavedBackend {
            home: tempfile::tempdir().unwrap(), host_pins: 0, queue: Default::default(),
        });
        let mut call = |method: &str, body| {
            let reply = loopback.call(RpcRequest { id: method.into(), method: method.into(), body });
            assert_eq!(reply.error, None);
            reply.body.unwrap()
        };
        let undo = call("threads.pin", serde_json::json!({"key": "codex/rpc"}));
        assert!(undo["undo"]["previous"].is_null());
        call("pending.enqueue", serde_json::json!({"op": {"type": "pin", "key": "codex/queued"}}));
        assert_eq!(call("pending.flush", serde_json::json!({}))["applied"], 1);

        let saved = MetaStore::load(loopback.backend().home.path()).unwrap();
        for (rank, key) in ["codex/host-0", "codex/rpc", "codex/host-1", "codex/queued"].into_iter().enumerate() {
            assert_eq!(saved.threads[&ThreadKey(key.into())].pin, Some(rank as u32));
        }
        assert!(loopback.backend().queue.items.is_empty());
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
