//! 保存したイベント履歴の差分購読。`threads.events`。

use serde::Deserialize;
use serde_json::Value;

use crate::backend::Backend;
use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsBody {
    thread_id: String,
    #[serde(default)]
    since_seq: u64,
}

pub fn dispatch<B: Backend>(backend: &B, id: String, body: Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<EventsBody>(body) {
        Ok(incoming) if !incoming.thread_id.is_empty() => incoming,
        _ => return fail(id, "invalid request"),
    };
    match backend.events_since(&incoming.thread_id, incoming.since_seq) {
        Ok(window) => json_ok(id, window),
        Err(_) => fail(id, "events file"),
    }
}

#[cfg(test)]
mod tests {
    use crate::backend::MemoryBackend;
    use crate::{Loopback, RpcRequest};
    use hisyocode_core::agent::{AgentEvent, ThreadEvent, ThreadId};

    fn ev(seq: u64) -> ThreadEvent {
        ThreadEvent {
            thread_id: ThreadId("codex/s".into()),
            seq,
            at_ms: seq * 10,
            event: AgentEvent::Warning {
                message: format!("n{seq}"),
            },
        }
    }

    #[test]
    fn threads_events_returns_the_tail_after_the_cursor() {
        let mut backend = MemoryBackend::new();
        backend.push_event(ev(1));
        backend.push_event(ev(2));
        backend.push_event(ev(3));
        let mut loopback = Loopback::new(backend);
        let response = loopback.call(RpcRequest {
            id: "e".into(),
            method: "threads.events".into(),
            body: serde_json::json!({ "threadId": "codex/s", "sinceSeq": 1 }),
        });
        assert_eq!(response.error, None);
        let body = response.body.as_ref().unwrap();
        let events = body["events"].as_array().cloned().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["seq"], 2);
        assert_eq!(events[1]["seq"], 3);
        assert_eq!(body["truncated"], false);
    }

    #[test]
    fn threads_events_rejects_a_missing_id() {
        let mut loopback = Loopback::new(MemoryBackend::new());
        let response = loopback.call(RpcRequest {
            id: "e".into(),
            method: "threads.events".into(),
            body: serde_json::json!({}),
        });
        assert_eq!(response.error.as_deref(), Some("invalid request"));
    }
}
