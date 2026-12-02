//! 所有しているプロバイダプロセス向けの RPC。
//!
//! 既存の `send` / `permit.decide` / `threads.*` は観察型のセッション向け。
//! こちらは `Supervisor` が起動した子プロセスを操作する。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};

use hisyocode_core::agent::location::{list_location_choices, HostOs, Location};
use hisyocode_core::agent::{
    AgentError, ApprovalDecision, PromptPart, ProviderId, StartParams, Supervisor, ThreadId,
    UsageState,
};
use hisyocode_core::session::PermissionMode;

use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStartBody {
    #[serde(alias = "codexProfile")]
    pub account_profile: Option<String>,
    pub provider: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub additional_folders: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "supervised")]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub resume_native_id: Option<String>,
    #[serde(default)]
    pub fork_from_native_id: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub service_tier: Option<hisyocode_core::agent::CodexSpeed>,
    #[serde(default)]
    pub location: Location,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentResumeBody {
    #[serde(alias = "codexProfile")]
    pub account_profile: Option<String>,
    pub provider: String,
    pub resume_native_id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "supervised")]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub service_tier: Option<hisyocode_core::agent::CodexSpeed>,
    #[serde(default)]
    pub location: Location,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentThreadBody {
    pub thread_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSendBody {
    pub thread_id: String,
    pub text: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApproveBody {
    pub thread_id: String,
    pub approval_id: String,
    pub decision: ApprovalDecision,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentPromptBody {
    pub(crate) thread_id: String,
    pub(crate) parts: Vec<AgentPromptPart>,
    #[serde(default)]
    pub(crate) options: hisyocode_core::agent::TurnOptions,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum AgentPromptPart {
    Text {
        text: String,
    },
    Image {
        name: String,
        #[serde(rename = "dataBase64")]
        data_base64: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentAnswerInputBody {
    thread_id: String,
    approval_id: String,
    answers: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentSetGoalBody {
    thread_id: String,
    objective: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentRevertBody {
    thread_id: String,
    before_turn_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentSetNameBody {
    thread_id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEventsBody {
    pub thread_id: String,
    #[serde(default)]
    pub since_seq: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThreadStarted {
    thread_id: ThreadId,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocationsBody {
    host: HostLabel,
    computer_name: String,
    locations: Vec<Location>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum HostLabel {
    Unix,
    Windows,
}

fn supervised() -> PermissionMode {
    PermissionMode::Supervised
}

#[derive(Deserialize)]
struct AgentModelsBody {
    after: Option<u64>,
    #[serde(default)]
    refresh: bool,
}

trait ModelDiscovery {
    fn request(&self, refresh: bool);
    fn snapshot(&self, after: Option<u64>) -> Option<hisyocode_core::model_catalog::ModelCatalog>;
}

struct CatalogDiscovery;

impl ModelDiscovery for CatalogDiscovery {
    fn request(&self, refresh: bool) {
        hisyocode_core::model_catalog::request_refresh(refresh);
    }

    fn snapshot(&self, after: Option<u64>) -> Option<hisyocode_core::model_catalog::ModelCatalog> {
        hisyocode_core::model_catalog::snapshot(after)
    }
}

fn models(id: String, body: serde_json::Value, discovery: &impl ModelDiscovery) -> RpcResponse {
    let params: AgentModelsBody = match serde_json::from_value(body) {
        Ok(params) => params,
        Err(_) => return fail(id, "invalid agent.models body"),
    };
    discovery.request(params.refresh);
    json_ok(id, discovery.snapshot(params.after))
}

pub fn dispatch(
    supervisor: Option<&Supervisor>,
    id: String,
    method: &str,
    body: serde_json::Value,
) -> RpcResponse {
    let Some(supervisor) = supervisor else {
        return fail(id, "no agent");
    };
    match method {
        "agent.providers" => json_ok(id, supervisor.providers()),
        "agent.models" => models(id, body, &CatalogDiscovery),
        "agent.locations" => locations(id),
        "agent.start" => start(supervisor, id, body, false),
        "agent.delegate" => delegate(supervisor, id, body),
        "agent.resume" => resume(supervisor, id, body),
        "agent.send" => send(supervisor, id, body),
        "agent.sendPrompt" => send_prompt(supervisor, id, body),
        "agent.setPermissionMode" => set_permission_mode(supervisor, id, body),
        "agent.answerInput" => answer_input(supervisor, id, body),
        "agent.setGoal" => set_goal(supervisor, id, body),
        "agent.compactAfterCacheExpiry" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct CacheCompactBody {
                thread_id: String,
                idle_cutoff_ms: u64,
            }
            let Ok(incoming) = serde_json::from_value::<CacheCompactBody>(body) else {
                return fail(id, "invalid request");
            };
            match supervisor.compact_after_cache_expiry(&ThreadId(incoming.thread_id), incoming.idle_cutoff_ms) {
                Ok(cursor) => json_ok(id, serde_json::json!({ "cursor": cursor })),
                Err(err) => fail(id, agent_error(&err)),
            }
        }
        "agent.compact" => thread_op(supervisor, id, body, |sup, tid| sup.compact(tid)),
        "agent.revert" => revert(supervisor, id, body),
        "agent.setName" => set_name(supervisor, id, body),
        "agent.clear" => thread_op(supervisor, id, body, |sup, tid| sup.clear(tid)),
        "agent.approve" => approve(supervisor, id, body),
        "agent.stop" => thread_op(supervisor, id, body, |sup, tid| sup.stop(tid)),
        "agent.interrupt" => thread_op(supervisor, id, body, |sup, tid| sup.interrupt(tid)),
        "agent.list" => json_ok(id, supervisor.list()),
        "agent.usage" => usage(supervisor, id),
        "agent.events" => events(supervisor, id, body),
        _ => fail(id, "unknown method"),
    }
}

const MAX_REMOTE_IMAGE: usize = 10 * 1024 * 1024;

fn decode_image(name: &str, data: &str) -> Result<(String, Vec<u8>), &'static str> {
    let ext = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|ext| matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"))
        .ok_or("画像形式を確認")?;
    if data.len() > MAX_REMOTE_IMAGE.div_ceil(3) * 4 {
        return Err("画像は 10MB まで");
    }
    let bytes = STANDARD.decode(data).map_err(|_| "画像データを読めません")?;
    if bytes.len() > MAX_REMOTE_IMAGE {
        return Err("画像は 10MB まで");
    }
    Ok((ext, bytes))
}

fn send_prompt(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(incoming) = serde_json::from_value::<AgentPromptBody>(body) else {
        return fail(id, "invalid request");
    };
    match deliver_prompt(supervisor, incoming, false) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(error) => fail(id, error),
    }
}

pub(crate) fn deliver_prompt(supervisor: &Supervisor, incoming: AgentPromptBody, steer: bool) -> Result<(), String> {
    let thread_id = ThreadId(incoming.thread_id);
    let dir = hisyocode_core::sys::home_dir()
        .join(".hisyocode")
        .join("remote-images")
        .join(&thread_id.0);
    let mut parts = Vec::with_capacity(incoming.parts.len());
    let mut images = Vec::new();
    for part in incoming.parts {
        match part {
            AgentPromptPart::Text { text } => parts.push(PromptPart::Text(text)),
            AgentPromptPart::Image { name, data_base64 } => {
                let (ext, bytes) = decode_image(&name, &data_base64)?;
                let path = dir.join(format!("{}.{}", uuid::Uuid::new_v4(), ext));
                images.push((path.clone(), bytes));
                parts.push(PromptPart::LocalImage { path });
            }
        }
    }
    let mut created = Vec::new();
    if !images.is_empty() {
        // 保存先には Supervisor が発行したスレッド ID だけを使う。
        if supervisor.start_meta(&thread_id).is_none() {
            return Err(agent_error(&AgentError::NotFound { what: thread_id.0 }));
        }
        if std::fs::create_dir_all(&dir).is_err() {
            return Err("画像を保存できません".into());
        }
        let saved = images.iter().try_for_each(|(path, bytes)| {
            let mut file = std::fs::File::create_new(path)?;
            created.push(path);
            file.write_all(bytes)
        });
        if saved.is_err() {
            for path in created {
                let _ = std::fs::remove_file(path);
            }
            return Err("画像を保存できません".into());
        }
    }
    let result = if steer {
        supervisor.steer_prompt(&thread_id, &parts)
    } else {
        supervisor.send_prompt_with_options(&thread_id, &parts, &incoming.options)
    };
    if result.is_err() {
        for path in created {
            let _ = std::fs::remove_file(path);
        }
    }
    result.map_err(|error| agent_error(&error))
}

fn answer_input(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentAnswerInputBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.answer_input(&ThreadId(req.thread_id), &req.approval_id, &req.answers) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn set_goal(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentSetGoalBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.set_goal(&ThreadId(req.thread_id), &req.objective) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn revert(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentRevertBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.revert(&ThreadId(req.thread_id), &req.before_turn_id) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn set_name(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentSetNameBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.set_name(&ThreadId(req.thread_id), &req.name) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn set_permission_mode(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Request {
        thread_id: String,
        mode: hisyocode_core::session::PermissionMode,
    }
    let Ok(req) = serde_json::from_value::<Request>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.set_permission_mode(&ThreadId(req.thread_id), &req.mode) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentDelegateBody {
    parent_thread_id: String,
    provider: String,
    task: String,
    #[serde(default)] model: Option<String>,
    #[serde(default)] location: Option<Location>,
    #[serde(default)] cwd: Option<PathBuf>,
    #[serde(default)] worktree: bool,
    #[serde(default)] branch: Option<String>,
}

fn delegate(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentDelegateBody>(body) else { return fail(id, "invalid request"); };
    let parent = ThreadId(req.parent_thread_id);
    let Some((_, parent_params, _)) = supervisor.start_meta(&parent) else { return fail(id, "親スレッドが見つかりません"); };
    let cwd = req.cwd.unwrap_or(parent_params.cwd);
    match hisyocode_core::agent::delegate::delegate(supervisor, hisyocode_core::agent::delegate::DelegateRequest {
        parent, provider: ProviderId(req.provider), task: req.task, model: req.model,
        location: req.location.unwrap_or(parent_params.location), cwd,
        worktree: req.worktree.then_some(hisyocode_core::agent::delegate::WorktreeChoice { branch: req.branch }),
    }) {
        Ok(out) => json_ok(id, serde_json::json!({"threadId":out.child,"cwd":out.cwd,"branch":out.branch})),
        Err(err) => fail(id, err),
    }
}

fn locations(id: String) -> RpcResponse {
    let host = HostOs::current();
    json_ok(
        id,
        LocationsBody {
            host: match host {
                HostOs::Unix => HostLabel::Unix,
                HostOs::Windows => HostLabel::Windows,
            },
            computer_name: hisyocode_core::sys::computer_name(),
            locations: list_location_choices(host),
        },
    )
}

fn start(supervisor: &Supervisor, id: String, body: serde_json::Value, resume_only: bool) -> RpcResponse {
    let has_account = body.get("accountProfile").is_some() || body.get("codexProfile").is_some();
    let mut params = match serde_json::from_value::<AgentStartBody>(body) {
        Ok(params) => params,
        Err(_) => return fail(id, "invalid request"),
    };
    if resume_only && params.resume_native_id.as_ref().map(|s| s.is_empty()).unwrap_or(true) {
        return fail(id, "invalid request");
    }
    if params.provider == "claude" && params.account_profile.is_none()
        && params.resume_native_id.is_none() && params.fork_from_native_id.is_none()
        && !has_account
    {
        params.account_profile = hisyocode_core::account_profiles::last_claude(
            &hisyocode_core::sys::home_dir(), &params.location,
        );
    }
    launch(supervisor, id, params)
}

fn resume(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentResumeBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    if incoming.resume_native_id.is_empty() {
        return fail(id, "invalid request");
    }
    launch(
        supervisor,
        id,
        AgentStartBody {
            account_profile: incoming.account_profile,
            provider: incoming.provider,
            cwd: incoming.cwd,
            additional_folders: Vec::new(),
            model: incoming.model,
            permission_mode: incoming.permission_mode,
            initial_prompt: incoming.initial_prompt,
            resume_native_id: Some(incoming.resume_native_id),
            service_tier: incoming.service_tier,
            fork_from_native_id: None,
            effort: incoming.effort,
            location: incoming.location,
        },
    )
}

fn launch(supervisor: &Supervisor, id: String, body: AgentStartBody) -> RpcResponse {
    if body.cwd.as_os_str().is_empty() {
        return fail(id, "invalid request");
    }
    let provider = ProviderId(body.provider);
    let mut params = StartParams {
        account_profile: body.account_profile,
        cwd: body.cwd,
        additional_folders: body.additional_folders,
        model: body.model,
        permission_mode: body.permission_mode,
        initial_prompt: body.initial_prompt,
        resume_native_id: body.resume_native_id,
        fork_from_native_id: body.fork_from_native_id,
        effort: body.effort,
        service_tier: body.service_tier,
        location: body.location,
    };
    if let Some(native_id) = params.resume_native_id.as_ref().or(params.fork_from_native_id.as_ref()) {
        use hisyocode_core::event_replay;
        let home = hisyocode_core::sys::home_dir();
        if let Some(thread_id) = event_replay::thread_id_for(&home, native_id) {
            if let Some(meta) = event_replay::load_meta(&home, &thread_id).filter(|meta| meta.agent == provider.0) {
                params.account_profile = meta.account_profile;
                if let Ok(saved) = event_replay::replay(&home, &thread_id) {
                    if let Some(location) = saved.location {
                        params.location = location;
                    }
                    if let Some(cwd) = saved.cwd {
                        params.cwd = cwd;
                    }
                }
            }
        }
    }
    match supervisor.start(&provider, params) {
        Ok(thread_id) => json_ok(id, ThreadStarted { thread_id }),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn send(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentSendBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    if incoming.text.is_empty() {
        return fail(id, "empty text");
    }
    let thread_id = ThreadId(incoming.thread_id);
    match supervisor.send(&thread_id, &incoming.text) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn approve(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentApproveBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let thread_id = ThreadId(incoming.thread_id);
    match supervisor.approve(&thread_id, &incoming.approval_id, incoming.decision) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn thread_op(
    supervisor: &Supervisor,
    id: String,
    body: serde_json::Value,
    op: impl FnOnce(&Supervisor, &ThreadId) -> Result<(), AgentError>,
) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentThreadBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let thread_id = ThreadId(incoming.thread_id);
    match op(supervisor, &thread_id) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn events(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentEventsBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let thread_id = ThreadId(incoming.thread_id);
    match supervisor.events_since(&thread_id, incoming.since_seq) {
        Ok(window) => json_ok(id, window),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn usage(supervisor: &Supervisor, id: String) -> RpcResponse {
    json_ok(id, usage_body(supervisor.usage()))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageRow {
    provider: ProviderId,
    #[serde(default)]
    account: Option<String>,
    state: UsageState,
}

fn usage_body(rows: Vec<(ProviderId, Option<String>, UsageState)>) -> Vec<UsageRow> {
    rows.into_iter()
        .map(|(provider, account, state)| UsageRow { provider, account, state })
        .collect()
}

fn agent_error(err: &AgentError) -> String {
    err.to_string()
}

#[cfg(test)]
mod tests {
    use crate::backend::MemoryBackend;
    use crate::{Loopback, RpcRequest};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use hisyocode_core::agent::{
        AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule, FakeScript, RateLimitSnapshot,
        RateWindow, Supervisor,
    };
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn request(id: &str, method: &str, body: Value) -> RpcRequest {
        RpcRequest {
            id: id.into(),
            method: method.into(),
            body,
        }
    }

    fn script() -> FakeScript {
        let mut script = FakeScript::new("native-1");
        script.after_start = vec![AgentEvent::RateLimits {
            snapshot: RateLimitSnapshot {
                windows: vec![RateWindow {
                    label: "5h".into(),
                    used_percent: 40.0,
                    window_minutes: Some(300),
                    resets_at_ms: None,
                }],
                plan: Some("plus".into()),
            },
        }];
        script.rules.push(FakeRule {
            text: "hello".into(),
            events: vec![
                AgentEvent::Approval {
                    request: ApprovalRequest {
                        id: "ap-1".into(),
                        turn_id: "t1".into(),
                        item_id: None,
                        kind: ApprovalKind::Command {
                            command: "ls".into(),
                            cwd: "/tmp/example".into(),
                        },
                        detail: Some("ls".into()),
                    },
                },
            ],
        });
        script
    }

    fn loopback() -> Loopback<MemoryBackend> {
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        Loopback::new(MemoryBackend::with_supervisor(supervisor))
    }

    fn start_body() -> Value {
        json!({
            "provider": "fake",
            "cwd": "/tmp/example",
            "location": { "type": "native" }
        })
    }

    fn wait_native(loopback: &mut Loopback<MemoryBackend>, thread_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let listed = loopback.call(request("l", "agent.list", json!({})));
            assert_eq!(listed.error, None, "{listed:?}");
            let rows = listed.body.as_ref().and_then(|b| b.as_array()).cloned().unwrap_or_default();
            if let Some(row) = rows.iter().find(|row| row["threadId"] == thread_id) {
                if row["nativeSessionId"].as_str().is_some() {
                    return row.clone();
                }
            }
            if Instant::now() >= deadline {
                panic!("native session id missing: {rows:?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn memory_backend_without_supervisor_is_no_agent() {
        let mut loopback = Loopback::new(MemoryBackend::new());
        let response = loopback.call(request("p", "agent.providers", json!({})));
        assert_eq!(response.error.as_deref(), Some("no agent"));
    }

    #[test]
    fn agent_models_returns_host_and_wsl_catalog_with_revision() {
        use super::Location;
        use hisyocode_core::model_catalog::{Model, ModelCatalog, ModelList, ModelState};

        struct Fixture(ModelCatalog);
        impl super::ModelDiscovery for Fixture {
            fn request(&self, _: bool) {}
            fn snapshot(&self, after: Option<u64>) -> Option<ModelCatalog> {
                (after != Some(self.0.revision)).then(|| self.0.clone())
            }
        }
        let model = Model { id: "opus".into(), name: "Claude Opus".into(), is_default: true, resolved_id: None, efforts: vec![], default_effort: None, ..Model::default() };
        let native = ModelList {
            provider: "Claude".into(), location: Location::Native, state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(123), models: vec![model],
        };
        let wsl = ModelList {
            location: Location::Wsl { distro: "Ubuntu".into() }, state: ModelState::Loading,
            failure: None,
            fetched_at_ms: None, models: vec![], ..native.clone()
        };
        let fixture = Fixture(ModelCatalog { revision: 7, refreshing: true, entries: vec![native, wsl] });
        let response = super::models("m".into(), json!({}), &fixture);
        let body = response.body.unwrap();
        assert_eq!(body["revision"], 7);
        assert_eq!(body["entries"][0]["models"][0]["id"], "opus");
        assert_eq!(body["entries"][1]["location"], json!({"type":"wsl","distro":"Ubuntu"}));
        assert_eq!(body["entries"][1]["models"], json!([]));
        assert_eq!(super::models("same".into(), json!({"after":7}), &fixture).body, Some(Value::Null));

        let invalid = loopback().call(request("invalid", "agent.models", json!({"after":"wrong"})));
        assert_eq!(invalid.error.as_deref(), Some("invalid agent.models body"));
    }

    #[test]
    fn locations_include_native() {
        let mut loopback = loopback();
        let response = loopback.call(request("loc", "agent.locations", json!({})));
        assert_eq!(response.error, None);
        let body = response.body.expect("body");
        let host = body["host"].as_str().unwrap();
        assert!(host == "unix" || host == "windows", "{body:?}");
        assert_eq!(body["locations"][0], json!({ "type": "native" }));
        if host == "unix" {
            assert_eq!(body["locations"].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn send_prompt_rejects_unsupported_image_extension() {
        let response = loopback().call(request(
            "image",
            "agent.sendPrompt",
            json!({
                "threadId": "h-image",
                "parts": [{ "type": "image", "name": "photo.svg", "dataBase64": "AA==" }],
            }),
        ));
        assert_eq!(response.error.as_deref(), Some("画像形式を確認"));
    }

    #[test]
    fn send_prompt_rejects_an_image_larger_than_ten_mib() {
        let data = STANDARD.encode(vec![0; super::MAX_REMOTE_IMAGE + 1]);
        let response = loopback().call(request(
            "image",
            "agent.sendPrompt",
            json!({
                "threadId": "h-image",
                "parts": [{ "type": "image", "name": "photo.png", "dataBase64": data }],
            }),
        ));
        assert_eq!(response.error.as_deref(), Some("画像は 10MB まで"));
    }

    #[test]
    fn delegate_requires_an_owned_parent_thread() {
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        let response = super::dispatch(Some(&supervisor), "d".into(), "agent.delegate", json!({
            "parentThreadId": "h-missing", "provider": "fake", "task": "確認"
        }));
        assert_eq!(response.error.as_deref(), Some("親スレッドが見つかりません"));
    }

    #[test]
    fn start_send_approve_stop_and_usage() {
        let mut loopback = loopback();
        let started = loopback.call(request("s", "agent.start", start_body()));
        assert_eq!(started.error, None, "{started:?}");
        let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap().to_string();
        assert!(thread_id.starts_with("h-"));
        let row = wait_native(&mut loopback, &thread_id);
        assert_eq!(row["provider"], "fake");
        assert_eq!(row["nativeSessionId"], "native-1");
        assert_eq!(row["location"], json!({ "type": "native" }));

        let usage = loopback.call(request("u", "agent.usage", json!({})));
        let rows = usage.body.as_ref().unwrap().as_array().unwrap();
        let fake = rows.iter().find(|row| row["provider"] == "fake").unwrap();
        assert_eq!(fake["state"]["type"], "known");
        assert_eq!(fake["state"]["snapshot"]["plan"], "plus");
        assert_eq!(fake["state"]["snapshot"]["windows"][0]["label"], "5h");

        let sent = loopback.call(request(
            "snd",
            "agent.send",
            json!({ "threadId": thread_id, "text": "hello" }),
        ));
        assert_eq!(sent.error, None, "{sent:?}");

        let deadline = Instant::now() + Duration::from_secs(2);
        let events = loop {
            let ev = loopback.call(request(
                "ev",
                "agent.events",
                json!({ "threadId": thread_id, "sinceSeq": 0 }),
            ));
            let evs = ev.body.as_ref().unwrap()["events"].as_array().cloned().unwrap_or_default();
            if evs.iter().any(|e| e["event"]["type"] == "approval") || Instant::now() >= deadline {
                break evs;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            events.iter().any(|e| e["event"]["type"] == "approval"
                && e["event"]["request"]["id"] == "ap-1"),
            "{events:?}"
        );

        let approved = loopback.call(request(
            "ap",
            "agent.approve",
            json!({
                "threadId": thread_id,
                "approvalId": "ap-1",
                "decision": "accept"
            }),
        ));
        assert_eq!(approved.error, None, "{approved:?}");

        let stopped = loopback.call(request(
            "st",
            "agent.stop",
            json!({ "threadId": thread_id }),
        ));
        assert_eq!(stopped.error, None, "{stopped:?}");
    }

    #[test]
    fn resume_starts_with_native_id() {
        let mut loopback = loopback();
        let started = loopback.call(request(
            "r",
            "agent.resume",
            json!({
                "provider": "fake",
                "cwd": "/tmp/example",
                "resumeNativeId": "native-1"
            }),
        ));
        assert_eq!(started.error, None, "{started:?}");
        let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap().to_string();
        let row = wait_native(&mut loopback, &thread_id);
        assert_eq!(row["nativeSessionId"], "native-1");
    }

    #[test]
    fn claude_remote_fresh_start_inherits_but_resume_and_fork_keep_their_account() {
        use hisyocode_core::{account_profiles, agent::{location::Location, ThreadId}};
        let _isolation = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let accounts = account_profiles::AccountHome::for_location(&home, &Location::Native).unwrap();
        accounts.create("claude", "work").unwrap();
        account_profiles::remember_claude(&home, &Location::Native, Some("work")).unwrap();
        let mut claude = script();
        claude.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![
            Arc::new(FakeAdapter::new(claude)), Arc::new(FakeAdapter::new(script())),
        ]);
        let mut backend = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
        for (method, provider, extra, expected) in [
            ("agent.start", "claude", json!({}), Some("work")),
            ("agent.start", "fake", json!({}), None),
            ("agent.resume", "claude", json!({"resumeNativeId":"original"}), None),
            ("agent.start", "claude", json!({"forkFromNativeId":"original"}), None),
            ("agent.start", "claude", json!({"accountProfile": null}), None),
            ("agent.start", "claude", json!({}), Some("work")),
        ] {
            let mut body = json!({"provider":provider, "cwd":home});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let response = backend.call(request("test", method, body));
            assert!(response.error.is_none(), "{response:?}");
            let id = ThreadId(response.body.unwrap()["threadId"].as_str().unwrap().into());
            assert_eq!(supervisor.start_meta(&id).unwrap().1.account_profile.as_deref(), expected);
        }
    }

    #[test]
    fn resume_without_id_is_invalid() {
        let mut loopback = loopback();
        let response = loopback.call(request(
            "r",
            "agent.resume",
            json!({ "provider": "fake", "cwd": "/tmp/example" }),
        ));
        assert_eq!(response.error.as_deref(), Some("invalid request"));
    }

    #[test]
    fn wsl_start_respects_the_host_platform() {
        let mut loopback = loopback();
        let response = loopback.call(request(
            "s",
            "agent.start",
            json!({
                "provider": "fake",
                "cwd": "/tmp/example",
                "location": { "type": "wsl", "distro": "Ubuntu" }
            }),
        ));
        if cfg!(windows) {
            assert_eq!(response.error, None, "{response:?}");
            let thread = response.body.as_ref().unwrap()["threadId"].as_str().unwrap();
            let row = wait_native(&mut loopback, thread);
            assert_eq!(row["location"], json!({ "type": "wsl", "distro": "Ubuntu" }));
        } else {
            let error = response.error.as_deref().unwrap_or("");
            assert!(error.starts_with("WSL が起動していません（WSL2 Ubuntu）"), "{response:?}");
        }
    }

    #[test]
    fn providers_include_fake() {
        let mut loopback = loopback();
        let response = loopback.call(request("p", "agent.providers", json!({})));
        assert_eq!(response.error, None);
        let rows = response.body.unwrap();
        assert_eq!(rows[0]["id"], "fake");
        assert_eq!(rows[0]["availability"]["type"], "ready");
        assert_eq!(rows[0]["capabilities"]["resume"], true);
    }

    #[test]
    fn empty_send_is_rejected() {
        let mut loopback = loopback();
        let started = loopback.call(request("s", "agent.start", start_body()));
        let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap();
        let response = loopback.call(request(
            "snd",
            "agent.send",
            json!({ "threadId": thread_id, "text": "" }),
        ));
        assert_eq!(response.error.as_deref(), Some("empty text"));
    }
}
