//! `threads.handoff`: 予算付き抜粋とフォーク方針。

use serde::Deserialize;
use serde_json::Value;

use hisyocode_core::agent::Capabilities;
use hisyocode_core::session::handoff::{self, Budget};
use hisyocode_core::threads::ThreadKey;

use crate::backend::Backend;
use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Body {
    key: String,
    provider: String,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    fork: Option<bool>,
}

pub fn dispatch<B: Backend>(backend: &B, id: String, body: Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<Body>(body) {
        Ok(incoming) if !incoming.key.is_empty() && !incoming.provider.is_empty() => incoming,
        _ => return fail(id, "invalid request"),
    };
    let key = ThreadKey(incoming.key);
    let Some(session) = backend
        .sessions()
        .into_iter()
        .find(|session| ThreadKey::of(session) == key)
    else {
        return fail(id, "unknown thread");
    };
    let mut caps = Capabilities::none();
    match incoming.fork {
        Some(true) => caps.fork = true,
        Some(false) => caps.fork = false,
        None => {
            if let Some(supervisor) = backend.supervisor() {
                if let Some(info) = supervisor
                    .providers()
                    .into_iter()
                    .find(|info| info.id.0 == incoming.provider)
                {
                    caps = info.capabilities;
                }
            }
        }
    }
    let budget = Budget {
        max_bytes: incoming.max_bytes.unwrap_or(Budget::default().max_bytes),
    };
    let plan = handoff::plan(&session, &incoming.provider, caps, budget);
    json_ok(
        id,
        serde_json::json!({
            "kind": match plan.kind {
                handoff::ForkKind::Native => "native",
                handoff::ForkKind::Handoff => "handoff",
            },
            "provider": plan.provider,
            "parent": plan.parent.0,
            "cwd": plan.cwd,
            "location": plan.location,
            "forkFromNativeId": plan.fork_from_native_id,
            "initialPrompt": plan.initial_prompt,
            "truncated": plan.excerpt.truncated,
        }),
    )
}

#[cfg(test)]
mod tests {
    use crate::backend::{fixture_session, MemoryBackend};
    use crate::{Loopback, RpcRequest};
    use hisyocode_core::session::AgentKind;

    #[test]
    fn handoff_plan_is_handoff_when_fork_is_not_declared() {
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "fix typo", AgentKind::Codex));
        let mut loopback = Loopback::new(backend);
        let response = loopback.call(RpcRequest {
            id: "h".into(),
            method: "threads.handoff".into(),
            body: serde_json::json!({ "key": "codex/s1", "provider": "codex" }),
        });
        assert_eq!(response.error, None);
        let body = response.body.unwrap();
        assert_eq!(body["kind"], "handoff");
        assert_eq!(body["parent"], "codex/s1");
        assert_eq!(body["forkFromNativeId"], serde_json::Value::Null);
    }

    #[test]
    fn handoff_plan_respects_explicit_fork_false() {
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "fix typo", AgentKind::Codex));
        let mut loopback = Loopback::new(backend);
        let response = loopback.call(RpcRequest {
            id: "h-false".into(),
            method: "threads.handoff".into(),
            body: serde_json::json!({
                "key": "codex/s1",
                "provider": "codex",
                "fork": false
            }),
        });
        assert_eq!(response.error, None);
        let body = response.body.unwrap();
        assert_eq!(body["kind"], "handoff");
        assert_eq!(body["forkFromNativeId"], serde_json::Value::Null);
    }
}
