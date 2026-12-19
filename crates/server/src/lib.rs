#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

pub mod agent_rpc;
pub mod backend;
pub mod e2e;
pub mod events_rpc;
pub mod handoff_rpc;
mod guest_web;
pub mod http;
mod automation_http;
pub mod launch;
pub mod mcp;
mod mcp_settings;
pub mod mcp_auth;
mod mcp_http;
pub mod queue_rpc;
pub mod search_rpc;
pub mod link;
pub mod link_identity;
pub mod pairing;
pub mod phone_auth;
mod phone_images;
mod phone_rpc;
pub mod phone_sidebar;
pub mod phone_push;
mod phone_web;
mod web_push;
pub mod pending_rpc;
pub mod port_tunnel;
pub mod terminal_tunnel;
pub mod workspace_rpc;
pub mod ws;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::link::{LinkError, RelayLink};
use hisyocode_core::agent::{SessionStatus, Supervisor};
use hisyocode_core::permit::DecideReq;
use hisyocode_core::provider_switch;
use hisyocode_core::send::SendReq;
use hisyocode_core::session::{Session, SessionId, TurnItem, TurnStatus};
use hisyocode_core::threads::{
    self, AutoSettle, AutoSettlePolicy, MetaStore, Placement, ThreadKey, Undo,
};

pub(crate) const RPC_METHODS: &[&str] = &[
    "sessions.list",
    "send",
    "permit.decide",
    "server.capabilities",
    "threads.list",
    "threads.pin",
    "threads.unpin",
    "threads.rename",
    "threads.settle",
    "threads.unsettle",
    "threads.snooze",
    "threads.wake",
    "threads.archive",
    "threads.unarchive",
    "threads.delete",
    "threads.autoSettle",
    "threads.undo",
    "agent.providers",
    "agent.models",
    "agent.locations",
    "agent.start",
    "agent.startRemoteChild",
    "agent.resumeThread",
    "agent.delegate",
    "agent.resume",
    "agent.send",
    "agent.sendPrompt",
    "agent.setPermissionMode",
    "agent.answerInput",
    "agent.setGoal",
    "agent.pauseGoal",
    "agent.resumeGoal",
    "agent.clearGoal",
    "agent.compact",
    "agent.compactAfterCacheExpiry",
    "agent.revert",
    "agent.setName",
    "agent.clear",
    "agent.approve",
    "agent.stop",
    "agent.interrupt",
    "agent.list",
    "agent.pinThread",
    "agent.setThreadRead",
    "agent.usage",
    "agent.eventsBatch",
    "agent.firstReply",
    "agent.sessionHooks",
    "agent.sessionMcp",
    "agent.sessionPrompts",
    "agent.agyWorker",
    "agent.projectPorts",
    "agent.folders",
    "agent.projectFiles",
    "agent.projectFile",
    "threads.events",
    "threads.handoff",
    "search",
    "queue.list",
    "queue.enqueue",
    "queue.edit",
    "queue.remove",
    "queue.moveUp",
    "queue.moveDown",
    "queue.sendNow",
    "queue.hold",
    "queue.resume",
    "queue.holdAll",
    "pending.list",
    "pending.enqueue",
    "pending.flush",
    "workspace.worktree",
    "workspace.scratch",
    "workspace.remove",
    "app.version",
    "app.update",
    DESKTOP_SHUTDOWN_WHEN_IDLE,
    SUPERVISOR_CALL,
];

pub const DESKTOP_SHUTDOWN_WHEN_IDLE: &str = "app.shutdownWhenIdle";
pub(crate) use hisyocode_core::agent::supervisor_rpc::METHOD as SUPERVISOR_CALL;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequest {
    pub id: String,
    pub method: String,
    pub body: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse {
    pub id: String,
    pub body: Option<serde_json::Value>,
    pub error: Option<String>,
}

pub struct Loopback<B> {
    backend: B,
    panel_readers: agent_rpc::PanelReaders,
}

impl<B> Loopback<B> {
    pub fn new(backend: B) -> Self {
        Self { backend, panel_readers: agent_rpc::PanelReaders::default() }
    }

    #[cfg(test)]
    pub(crate) fn backend(&self) -> &B {
        &self.backend
    }

    #[cfg(test)]
    pub(crate) fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }
}

impl<B: Backend> Loopback<B> {
    pub fn call(&mut self, request: RpcRequest) -> RpcResponse {
        let RpcRequest { id, method, body } = request;
        match method.as_str() {
            "sessions.list" => self.list(id),
            "send" => self.dispatch_send(id, body),
            "permit.decide" => self.dispatch_decide(id, body),
            "server.capabilities" => capabilities(id),
            "threads.list" => self.threads_list(id, body),
            "threads.undo" => self.threads_undo(id, body),
            "threads.pin"
            | "threads.unpin"
            | "threads.rename"
            | "threads.settle"
            | "threads.unsettle"
            | "threads.snooze"
            | "threads.wake"
            | "threads.archive"
            | "threads.unarchive"
            | "threads.delete"
            | "threads.autoSettle" => self.threads_mutate(id, &method, body),
            "agent.list" => self.agent_list(id),
            "agent.pinThread" | "agent.setThreadRead" => {
                let result = self.agent_sidebar_change(&method, body);
                hisyocode_core::dlog::ok_err(&method, &result);
                match result {
                    Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
                    Err(error) => fail(id, error),
                }
            }
            "agent.providers"
            | "agent.models"
            | "agent.locations"
            | "agent.folders"
            | "agent.projectFiles"
            | "agent.projectFile"
            | "agent.start"
            | "agent.startRemoteChild"
            | "agent.resumeThread"
            | "agent.delegate"
            | "agent.resume"
            | "agent.send"
            | "agent.sendPrompt"
            | "agent.setPermissionMode"
            | "agent.answerInput"
            | "agent.setGoal"
            | "agent.pauseGoal"
            | "agent.resumeGoal"
            | "agent.clearGoal"
            | "agent.compact"
            | "agent.compactAfterCacheExpiry"
            | "agent.revert"
            | "agent.setName"
            | "agent.clear"
            | "agent.approve"
            | "agent.stop"
            | "agent.interrupt"
            | "agent.usage"
            | "agent.eventsBatch"
            | "agent.firstReply" => {
                crate::agent_rpc::dispatch(self.backend.supervisor(), id, &method, body)
            }
            "agent.sessionHooks" | "agent.sessionMcp" | "agent.sessionPrompts" | "agent.agyWorker" | "agent.projectPorts" => {
                self.panel_readers.dispatch(self.backend.supervisor(), id, &method, body)
            }
            "search" => {
                let sessions = self.backend.sessions();
                let store = self.backend.load_threads().ok();
                crate::search_rpc::dispatch(
                    &sessions,
                    self.backend.now_ms(),
                    id,
                    body,
                    store.as_ref(),
                )
            }
            "queue.list"
            | "queue.enqueue"
            | "queue.edit"
            | "queue.remove"
            | "queue.moveUp"
            | "queue.moveDown"
            | "queue.sendNow"
            | "queue.hold"
            | "queue.resume"
            | "queue.holdAll" => {
                let sessions = self.backend.sessions();
                crate::queue_rpc::dispatch(&mut self.backend, &sessions, id, &method, body)
            }
            "threads.events" => crate::events_rpc::dispatch(&self.backend, id, body),
            "threads.handoff" => crate::handoff_rpc::dispatch(&self.backend, id, body),
            "workspace.worktree" | "workspace.scratch" | "workspace.remove" => {
                crate::workspace_rpc::dispatch(&self.backend, id, &method, body)
            }
            "pending.list" => crate::pending_rpc::list(&self.backend, id, body),
            "pending.enqueue" => crate::pending_rpc::enqueue(&mut self.backend, id, body),
            "pending.flush" => crate::pending_rpc::flush(&mut self.backend, id, body),
            "app.version" => json_ok(id, serde_json::json!({
                "version": hisyocode_core::version(),
                "updatable": hisyocode_core::release_update::supported() && !hisyocode_core::release_update::development(),
                "updateError": UPDATE_ERROR.lock().unwrap().clone(),
            })),
            "app.update" => app_update(id),
            DESKTOP_SHUTDOWN_WHEN_IDLE => fail(id, "desktop background only"),
            SUPERVISOR_CALL => fail(id, "desktop background HTTP only"),
            _ => fail(id, "unknown method"),
        }
    }

    fn agent_list(&self, id: String) -> RpcResponse {
        let Some(supervisor) = self.backend.supervisor() else {
            return crate::agent_rpc::dispatch(None, id, "agent.list", serde_json::Value::Null);
        };
        let mut listed = supervisor.list();
        if let Some(home) = self.backend.phone_home() {
            if let Ok(store) = self.backend.load_threads() {
                let reads = hisyocode_core::ui_prefs::ThreadReads::load(&home);
                let switches = hisyocode_core::provider_switch::load(&home);
                let now = self.backend.now_ms();
                let snapshot = self.backend.phone_sidebar().and_then(|sidebar| sidebar.snapshot());
                for info in &mut listed {
                    let key = switches.resolve_anchor(&ThreadKey::of_agent(info));
                    let needs_session = store.threads.get(&key).is_some_and(|meta| {
                        meta.pin.is_some() && matches!(threads::effective_placement(meta, now),
                            Placement::Snoozed { .. } | Placement::Settled { .. })
                    });
                    let cached = needs_session.then(|| {
                        snapshot.as_ref()?.sessions.iter().find(|session| ThreadKey::of(session) == key)
                    }).flatten();
                    let replayed = (needs_session && cached.is_none()).then(|| {
                        hisyocode_core::event_replay::replay_with_supervisor(&home, &info.thread_id.0, Some(supervisor)).ok()
                    }).flatten();
                    info.sidebar = Some(threads::ThreadSidebarState::new(key, &store, &reads, cached.or(replayed.as_ref()), now));
                }
            }
        }
        json_ok(id, listed)
    }

    fn agent_sidebar_change(&mut self, method: &str, body: serde_json::Value) -> Result<(), String> {
        use hisyocode_core::ui_prefs::{Marker, ThreadReads};
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Request {
            thread_id: hisyocode_core::agent::ThreadId,
            pin: Option<threads::ThreadPin>,
            unread: Option<bool>,
            observed: Option<Marker>,
        }
        let request: Request = serde_json::from_value(body).map_err(|_| "invalid request")?;
        let home = self.backend.phone_home().ok_or("設定が見つかりません")?;
        let info = self.backend.supervisor().and_then(|supervisor| {
            supervisor.list().into_iter().find(|row| row.thread_id == request.thread_id)
        }).ok_or("スレッドが見つかりません")?;
        let switches = hisyocode_core::provider_switch::load(&home);
        let key = switches.resolve_anchor(&ThreadKey::of_agent(&info));
        if method == "agent.pinThread" {
            let pin = match request.pin.ok_or("invalid request")? {
                threads::ThreadPin::Relative { target, after } => {
                    threads::ThreadPin::Relative { target: switches.resolve_anchor(&target), after }
                }
                pin => pin,
            };
            self.backend.update_thread_pin(key, pin).map_err(str::to_owned)
        } else {
            ThreadReads::mark_from_remote(&home, key, request.observed, request.unread.ok_or("invalid request")?)
        }
    }

    fn list(&self, id: String) -> RpcResponse {
        match serde_json::to_value(self.backend.sessions()) {
            Ok(body) => RpcResponse {
                id,
                body: Some(body),
                error: None,
            },
            Err(_) => fail(id, "invalid request"),
        }
    }

    fn dispatch_send(&mut self, id: String, body: serde_json::Value) -> RpcResponse {
        let req = match serde_json::from_value::<SendReq>(body) {
            Ok(req) => req,
            Err(_) => return fail(id, "invalid send"),
        };
        if self.target_deleted(&req) {
            return fail(id, "deleted");
        }
        if self.target_archived(&req) {
            return fail(id, "archived");
        }
        answered(id, self.backend.send(req))
    }

    fn dispatch_decide(&mut self, id: String, body: serde_json::Value) -> RpcResponse {
        let req = match serde_json::from_value::<DecideReq>(body) {
            Ok(req) => req,
            Err(_) => return fail(id, "invalid decide"),
        };
        answered(id, self.backend.decide(req))
    }

    fn thread_sessions(&self) -> (Vec<Session>, HashMap<ThreadKey, ThreadKey>) {
        use hisyocode_core::event_replay;

        let mut sessions = self.backend.sessions();
        let mut host_ids = HashMap::new();
        if let Some(home) = self.backend.phone_home() {
            for id in event_replay::list_thread_ids(&home) {
                let Some(meta) = event_replay::load_meta(&home, &id) else { continue };
                if let Some(native) = meta.native_session_id.or_else(|| event_replay::native_session_id(&home, &id)) {
                    host_ids.insert(ThreadKey::for_runtime(&meta.agent, &native), id);
                }
            }
        }
        if let Some(supervisor) = self.backend.supervisor() {
            for thread in supervisor.list() {
                if let Some(native) = thread.native_session_id {
                    host_ids.insert(ThreadKey::for_runtime(&thread.provider.0, &native), thread.thread_id.0);
                }
            }
        }
        let mut aliases = HashMap::new();
        let mut parent_ids = HashMap::new();
        for session in &mut sessions {
            let native = ThreadKey::of(session);
            if let Some(id) = host_ids.get(&native) {
                parent_ids.insert(session.id.clone(), SessionId(id.clone()));
                session.id.0.clone_from(id);
                aliases.insert(native, ThreadKey::of(session));
            }
        }
        if parent_ids.is_empty() {
            return (sessions, aliases);
        }
        for session in &mut sessions {
            if let Some(parent) = session.parent.as_mut() {
                if let Some(id) = parent_ids.get(parent) {
                    parent.clone_from(id);
                }
            }
            for item in session.turns.iter_mut().flat_map(|turn| &mut turn.items) {
                if let TurnItem::Subagent { child } = item {
                    if let Some(id) = parent_ids.get(child) {
                        child.clone_from(id);
                    }
                }
            }
        }
        (sessions, aliases)
    }

    fn threads_list(&mut self, id: String, body: serde_json::Value) -> RpcResponse {
        if !body.is_object() {
            return fail(id, "invalid request");
        }
        let (sessions, aliases) = self.thread_sessions();
        let now = self.backend.now_ms();
        let Ok(store) = self.backend.load_threads() else {
            return fail(id, "threads file");
        };
        let home = self.backend.phone_home();
        let policy = AutoSettlePolicy {
            enabled: home.as_ref().is_none_or(|home| {
                hisyocode_core::settings_layers::resolve_in(home, None).auto_settle.value
            }),
            ..AutoSettlePolicy::default()
        };
        let switches = home.as_ref().map(|home| provider_switch::load(home)).unwrap_or_default();
        let live = self.backend.supervisor().map_or_else(Vec::new, Supervisor::list);
        let candidates: Vec<_> = threads::due_for_settle(&sessions, &store, policy, now)
            .into_iter().filter_map(|key| {
                if switches.resolve_anchor(&key) != key {
                    return None;
                }
                if let Some(segment) = switches.active_segment(&key).filter(|segment| segment.key != key) {
                    let busy = live.iter().any(|info| ThreadKey::of_agent(info) == segment.key
                        && matches!(info.status, SessionStatus::Running | SessionStatus::WaitingApproval))
                        || sessions.iter().any(|session| ThreadKey::of(session) == segment.key
                            && (!session.pending_approvals.is_empty()
                                || session.turns.last().is_some_and(|turn| turn.status.is_active())));
                    if busy {
                        return None;
                    }
                }
                let session = sessions.iter().find(|session| ThreadKey::of(session) == key)?;
                Some(threads::AutoPlacementCandidate::for_settle(key, session, &store, policy, now))
            }).collect();
        let value = if candidates.is_empty() {
            list_value(now, &sessions, &store, &aliases)
        } else {
            match self.backend.edit_threads(|latest| {
                let applied = latest.apply_auto_placement(&candidates, false, false, now);
                (list_value(now, &sessions, latest, &aliases), !applied.is_empty())
            }) {
                Ok(value) => value,
                Err(_) => Err("threads file"),
            }
        };
        match value {
            Ok(value) => RpcResponse {
                id,
                body: Some(value),
                error: None,
            },
            Err(error) => fail(id, error),
        }
    }

    fn threads_mutate(&mut self, id: String, method: &str, body: serde_json::Value) -> RpcResponse {
        let mut mutation = match parse_mutation(method, &body) {
            Ok(mutation) => mutation,
            Err(error) => return fail(id, error),
        };
        let (sessions, aliases) = self.thread_sessions();
        if let Some(key) = aliases.get(&mutation.key) {
            mutation.key.clone_from(key);
        }
        if !known_thread(&sessions, &mutation.key) {
            return fail(id, "unknown thread");
        }
        if matches!(mutation.kind, MutationKind::Pin | MutationKind::Unpin) {
            if let Some(home) = self.backend.phone_home() {
                mutation.key = provider_switch::load(&home).resolve_anchor(&mutation.key);
            }
            let now = self.backend.now_ms();
            return match self.backend.edit_threads(|store| {
                (apply(store, mutation.key, now, mutation.kind), true)
            }) {
                Ok(undo) => json_ok(id, UndoBody { undo }),
                Err(_) => fail(id, "threads file"),
            };
        }
        match self.with_store(|store, now| {
            if let MutationKind::Snooze(until) = &mutation.kind {
                if *until <= now {
                    return Err("invalid request");
                }
            }
            let undo = apply(store, mutation.key.clone(), now, mutation.kind.clone());
            Ok((undo, true))
        }) {
            Ok(undo) => json_ok(id, UndoBody { undo }),
            Err(error) => fail(id, error),
        }
    }

    fn threads_undo(&mut self, id: String, body: serde_json::Value) -> RpcResponse {
        let incoming = match serde_json::from_value::<Undo>(body) {
            Ok(undo) => undo,
            Err(_) => return fail(id, "invalid request"),
        };
        match self.with_store(|store, _now| {
            let replaced = Undo {
                key: incoming.key.clone(),
                previous: store.threads.get(&incoming.key).cloned(),
            };
            store.restore(&incoming);
            Ok((replaced, true))
        }) {
            Ok(undo) => json_ok(id, UndoBody { undo }),
            Err(error) => fail(id, error),
        }
    }

    fn with_store<T>(
        &mut self,
        op: impl FnOnce(&mut MetaStore, u64) -> Result<(T, bool), &'static str>,
    ) -> Result<T, &'static str> {
        let now = self.backend.now_ms();
        let mut store = self.backend.load_threads().map_err(|_| "threads file")?;
        let before = store.clone();
        let (out, dirty) = op(&mut store, now)?;
        if dirty {
            self.backend.save_thread_edits(&before, &store).map_err(|_| "threads file")?;
        }
        Ok(out)
    }

    fn target_deleted(&self, req: &SendReq) -> bool {
        self.placement_is(req, |placement| matches!(placement, Placement::Deleted { .. }))
    }

    fn target_archived(&self, req: &SendReq) -> bool {
        self.placement_is(req, |placement| matches!(placement, Placement::Archived { .. }))
    }

    fn placement_is(&self, req: &SendReq, pred: impl Fn(Placement) -> bool) -> bool {
        let runtime = req.runtime.to_lowercase();
        let (sessions, aliases) = self.thread_sessions();
        let requested = ThreadKey(format!("{runtime}/{}", req.session_id));
        let key = aliases.get(&requested).unwrap_or(&requested);
        if !known_thread(&sessions, key) {
            return false;
        }
        let Ok(store) = self.backend.load_threads() else {
            return false;
        };
        store
            .threads
            .get(key)
            .is_some_and(|meta| pred(meta.placement))
    }
}

fn list_value(
    now: u64,
    sessions: &[Session],
    store: &MetaStore,
    aliases: &HashMap<ThreadKey, ThreadKey>,
) -> Result<serde_json::Value, &'static str> {
    let grouped = threads::sections(sessions, store, now);
    let native_ids: HashMap<_, _> = aliases.iter().filter_map(|(native, host)| {
        native.0.split_once('/').map(|(_, id)| (host, id))
    }).collect();
    let rows = |keys: &[ThreadKey]| -> Vec<Row> {
        keys.iter().filter_map(|key| {
            row_for(key, sessions, store, now, native_ids.get(key).copied())
        }).collect()
    };
    let body = ListBody {
        now,
        sections: SectionRows {
            pinned: rows(&grouped.pinned),
            working: rows(&grouped.working),
            active: rows(&grouped.active),
            snoozed: rows(&grouped.snoozed),
            settled: rows(&grouped.settled),
        },
    };
    serde_json::to_value(body).map_err(|_| "invalid request")
}

fn row_for(key: &ThreadKey, sessions: &[Session], store: &MetaStore, now: u64, native_id: Option<&str>) -> Option<Row> {
    let session = sessions.iter().find(|session| ThreadKey::of(session) == *key)?;
    let meta = store.threads.get(key);
    let (snoozed_until, settled_at) = match meta.map(|item| item.placement) {
        Some(Placement::Snoozed { until }) => (Some(until), None),
        Some(Placement::Settled { at }) => (None, Some(at)),
        _ => (None, None),
    };
    let title = meta
        .and_then(|item| item.title.clone())
        .or_else(|| session.title.clone())
        .unwrap_or_default();
    let auto_settle = match meta.map(|item| item.auto_settle) {
        Some(AutoSettle::Never) => "never",
        _ => "follow",
    };
    Some(Row {
        key: key.0.clone(),
        agent: agent_label(session),
        id: native_id.unwrap_or(&session.id.0).to_owned(),
        title,
        cwd: session.cwd.as_ref().map(|path| path.to_string_lossy().into_owned()),
        branch: session.git.as_ref().and_then(|git| git.branch.clone()),
        updated_at: session.updated_at,
        last_status: last_status(session).to_string(),
        pending_approvals: session.pending_approvals.len(),
        pin: threads::active_pin(Some(session), meta, now),
        snoozed_until,
        settled_at,
        auto_settle: auto_settle.to_string(),
    })
}

fn last_status(session: &Session) -> &'static str {
    match session.turns.last().map(|turn| &turn.status) {
        None => "none",
        Some(TurnStatus::Running) => "running",
        Some(TurnStatus::Completed) => "completed",
        Some(TurnStatus::Interrupted) => "interrupted",
        Some(TurnStatus::Failed(_)) => "failed",
        Some(TurnStatus::WaitingApproval) => "waitingApproval",
        Some(TurnStatus::Unknown) => "unknown",
    }
}

fn agent_label(session: &Session) -> String {
    let key = ThreadKey::of(session).0;
    let suffix = format!("/{}", session.id.0);
    key.strip_suffix(&suffix).unwrap_or("").to_string()
}

fn known_thread(sessions: &[Session], key: &ThreadKey) -> bool {
    sessions.iter().any(|session| ThreadKey::of(session) == *key)
}

#[derive(Clone)]
enum MutationKind {
    Pin,
    Unpin,
    Rename(String),
    Settle,
    Unsettle,
    Snooze(u64),
    Wake,
    Archive,
    Unarchive,
    Delete,
    Auto(AutoSettle),
}

struct ParsedMutation {
    key: ThreadKey,
    kind: MutationKind,
}

fn parse_mutation(method: &str, body: &serde_json::Value) -> Result<ParsedMutation, &'static str> {
    let key = match method {
        "threads.rename" => {
            let parsed: RenameBody =
                serde_json::from_value(body.clone()).map_err(|_| "invalid request")?;
            return Ok(ParsedMutation {
                key: ThreadKey(parsed.key),
                kind: MutationKind::Rename(parsed.title),
            });
        }
        "threads.snooze" => {
            let parsed: SnoozeBody =
                serde_json::from_value(body.clone()).map_err(|_| "invalid request")?;
            return Ok(ParsedMutation {
                key: ThreadKey(parsed.key),
                kind: MutationKind::Snooze(parsed.until),
            });
        }
        "threads.autoSettle" => {
            let parsed: ModeBody =
                serde_json::from_value(body.clone()).map_err(|_| "invalid request")?;
            let mode = match parsed.mode.as_str() {
                "follow" => AutoSettle::Follow,
                "never" => AutoSettle::Never,
                _ => return Err("invalid request"),
            };
            return Ok(ParsedMutation {
                key: ThreadKey(parsed.key),
                kind: MutationKind::Auto(mode),
            });
        }
        _ => key_only(body)?,
    };
    let kind = match method {
        "threads.pin" => MutationKind::Pin,
        "threads.unpin" => MutationKind::Unpin,
        "threads.settle" => MutationKind::Settle,
        "threads.unsettle" => MutationKind::Unsettle,
        "threads.wake" => MutationKind::Wake,
        "threads.archive" => MutationKind::Archive,
        "threads.unarchive" => MutationKind::Unarchive,
        "threads.delete" => MutationKind::Delete,
        _ => return Err("unknown method"),
    };
    Ok(ParsedMutation { key, kind })
}

fn key_only(body: &serde_json::Value) -> Result<ThreadKey, &'static str> {
    let parsed: KeyBody = serde_json::from_value(body.clone()).map_err(|_| "invalid request")?;
    Ok(ThreadKey(parsed.key))
}

fn apply(store: &mut MetaStore, key: ThreadKey, now: u64, kind: MutationKind) -> Undo {
    match kind {
        MutationKind::Pin => store.pin(key, now),
        MutationKind::Unpin => store.unpin(key, now),
        MutationKind::Rename(title) => store.set_title(key, &title, now),
        MutationKind::Settle => store.settle(key, now),
        MutationKind::Unsettle => store.unsettle(key, now),
        MutationKind::Snooze(until) => store.snooze(key, until, now),
        MutationKind::Wake => store.wake(key, now),
        MutationKind::Archive => store.archive(key, now),
        MutationKind::Unarchive => store.unarchive(key, now),
        MutationKind::Delete => store.delete(key, now),
        MutationKind::Auto(mode) => store.set_auto_settle(key, mode, now),
    }
}

#[derive(Deserialize)]
struct KeyBody {
    key: String,
}

#[derive(Deserialize)]
struct RenameBody {
    key: String,
    title: String,
}

#[derive(Deserialize)]
struct SnoozeBody {
    key: String,
    until: u64,
}

#[derive(Deserialize)]
struct ModeBody {
    key: String,
    mode: String,
}

#[derive(Serialize)]
struct UndoBody {
    undo: Undo,
}

#[derive(Serialize)]
struct ListBody {
    now: u64,
    sections: SectionRows,
}

#[derive(Serialize)]
struct SectionRows {
    pinned: Vec<Row>,
    working: Vec<Row>,
    active: Vec<Row>,
    snoozed: Vec<Row>,
    settled: Vec<Row>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    key: String,
    agent: String,
    id: String,
    title: String,
    cwd: Option<String>,
    branch: Option<String>,
    updated_at: Option<u64>,
    last_status: String,
    pending_approvals: usize,
    pin: Option<u32>,
    snoozed_until: Option<u64>,
    settled_at: Option<u64>,
    auto_settle: String,
}

#[derive(Serialize)]
struct Capabilities<'a> {
    methods: &'a [&'a str],
    steer: bool,
    archive: bool,
    search: bool,
    checkpoints: bool,
}

fn capabilities(id: String) -> RpcResponse {
    json_ok(
        id,
        Capabilities {
            methods: RPC_METHODS,
            steer: false,
            archive: true,
            search: true,
            checkpoints: false,
        },
    )
}

/// このアプリの更新を確認し、あれば入れ替えて再起動する。入れ替えは応答のあとも続く。
/// 確認は通信を待つので、RPC の worker ではなく接続ごとのスレッドから呼ぶ。
static UPDATE_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(crate) fn app_update(id: String) -> RpcResponse {
    use hisyocode_core::release_update;
    *UPDATE_ERROR.lock().unwrap() = None;
    if release_update::development() {
        return fail(id, release_update::UNSUPPORTED);
    }
    if !release_update::supported() {
        return fail(id, release_update::managed()
            .map_or_else(|| release_update::UNSUPPORTED.to_owned(), |name| format!("{name} で更新してください")));
    }
    let channel = release_update::load_prefs(&hisyocode_core::sys::home_dir()).channel;
    match release_update::check(channel) {
        Ok(Some(release)) => {
            let version = release.version().to_owned();
            std::thread::spawn(move || {
                if let Err(error) = release_update::install(&release, |_| {}) {
                    hisyocode_core::dlog::err("app.update", &error);
                    *UPDATE_ERROR.lock().unwrap() = Some(error);
                }
            });
            json_ok(id, serde_json::json!({ "version": version }))
        }
        Ok(None) => json_ok(id, serde_json::json!({ "version": null })),
        Err(error) => fail(id, error),
    }
}

pub(crate) fn json_ok(id: String, body: impl Serialize) -> RpcResponse {
    match serde_json::to_value(body) {
        Ok(body) => RpcResponse {
            id,
            body: Some(body),
            error: None,
        },
        Err(_) => fail(id, "invalid request"),
    }
}

/// Recv a sealed RpcRequest, dispatch through Loopback, send the RpcResponse.
/// Returns when the link closes or `stop` is set.
pub fn serve_relay<B: Backend>(
    mut link: RelayLink,
    backend: B,
    stop: &AtomicBool,
) -> Result<(), LinkError> {
    let mut loopback = Loopback::new(backend);
    while !stop.load(Ordering::SeqCst) {
        let bytes = match link.recv_wait(stop) {
            Ok(bytes) => bytes,
            Err(LinkError::Transport) => return Ok(()),
            Err(err) => return Err(err),
        };
        let response = match serde_json::from_slice::<RpcRequest>(&bytes) {
            Ok(request) => loopback.call(request),
            Err(_) => invalid_request(),
        };
        let encoded = match serde_json::to_vec(&response) {
            Ok(encoded) => encoded,
            Err(_) => return Err(LinkError::Transport),
        };
        link.send(&encoded)?;
    }
    Ok(())
}

pub(crate) fn invalid_request() -> RpcResponse {
    RpcResponse {
        id: String::new(),
        body: None,
        error: Some("invalid request".to_string()),
    }
}

fn answered(id: String, result: Result<String, String>) -> RpcResponse {
    match result {
        Ok(text) => RpcResponse {
            id,
            body: Some(serde_json::Value::String(text)),
            error: None,
        },
        Err(error) => fail(id, error),
    }
}

pub(crate) fn fail(id: String, error: impl Into<String>) -> RpcResponse {
    RpcResponse {
        id,
        body: None,
        error: Some(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, MemoryBackend};
    use hisyocode_core::session::{
        AgentKind, ApprovalKind, ApprovalRequest, GitContext, Session, SessionId, Turn, TurnStatus,
    };
    use hisyocode_core::threads::{Placement, ThreadKey};

    fn request(id: &str, method: &str, body: serde_json::Value) -> RpcRequest {
        RpcRequest {
            id: id.to_string(),
            method: method.to_string(),
            body,
        }
    }

    fn fresh() -> Loopback<MemoryBackend> {
        Loopback::new(MemoryBackend::new())
    }

    fn sessions_of(response: &RpcResponse) -> Vec<Session> {
        match &response.body {
            Some(body) => match serde_json::from_value(body.clone()) {
                Ok(sessions) => sessions,
                Err(_) => panic!("mismatch"),
            },
            None => panic!("mismatch"),
        }
    }

    #[test]
    fn sessions_list_echoes_id_and_returns_inserted_sessions() {
        let mut loopback = fresh();
        let empty = loopback.call(request("list-0", "sessions.list", serde_json::Value::Null));
        assert_eq!(empty.id, "list-0");
        assert_eq!(empty.error, None);
        assert!(sessions_of(&empty).is_empty());

        loopback
            .backend_mut()
            .insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
        loopback
            .backend_mut()
            .insert_session(fixture_session("s2", "Beta", AgentKind::Claude));
        let response = loopback.call(request("list-1", "sessions.list", serde_json::Value::Null));
        assert_eq!(response.id, "list-1");
        assert_eq!(response.error, None);
        let listed = sessions_of(&response);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, SessionId("s1".to_string()));
        assert_eq!(listed[0].title.as_deref(), Some("Alpha"));
        assert_eq!(listed[0].agent, AgentKind::Codex);
        assert_eq!(listed[1].id, SessionId("s2".to_string()));
        assert_eq!(listed[1].title.as_deref(), Some("Beta"));
        assert_eq!(listed[1].agent, AgentKind::Claude);
    }

    #[test]
    fn send_records_request_and_returns_backend_result() {
        let req = SendReq {
            runtime: "codex".to_string(),
            session_id: "s1".to_string(),
            cwd: "/work".to_string(),
            text: "hello".to_string(),
            mode: "queue".to_string(),
            client_id: "c1".to_string(),
        };
        let mut loopback = fresh();
        loopback
            .backend_mut()
            .set_send_result(Ok("from-memory".to_string()));
        let response = loopback.call(request(
            "req-1",
            "send",
            serde_json::to_value(&req).expect("send json"),
        ));
        assert_eq!(response.id, "req-1");
        assert_eq!(response.error, None);
        assert_eq!(
            response.body,
            Some(serde_json::Value::String("from-memory".to_string()))
        );
        let recorded = loopback.backend().recorded_sends();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].runtime, req.runtime);
        assert_eq!(recorded[0].session_id, req.session_id);
        assert_eq!(recorded[0].cwd, req.cwd);
        assert_eq!(recorded[0].text, req.text);
        assert_eq!(recorded[0].mode, req.mode);
        assert_eq!(recorded[0].client_id, req.client_id);

        loopback
            .backend_mut()
            .set_send_result(Err("backend-down".to_string()));
        let failed = loopback.call(request(
            "req-2",
            "send",
            serde_json::to_value(&req).expect("send json"),
        ));
        assert_eq!(failed.id, "req-2");
        assert_eq!(failed.body, None);
        assert_eq!(failed.error.as_deref(), Some("backend-down"));
        assert_eq!(loopback.backend().recorded_sends().len(), 2);
    }

    #[test]
    fn send_empty_text_is_forwarded() {
        let mut loopback = fresh();
        let response = loopback.call(request(
            "req-empty",
            "send",
            serde_json::json!({
                "runtime": "codex",
                "sessionId": "s1",
                "cwd": "/work",
                "text": "",
                "mode": "queue"
            }),
        ));
        assert_eq!(response.id, "req-empty");
        assert_eq!(response.error, None);
        assert_eq!(
            response.body,
            Some(serde_json::Value::String("queued".to_string()))
        );
        let recorded = loopback.backend().recorded_sends();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].text, "");
    }

    #[test]
    fn send_invalid_body_records_nothing() {
        let mut loopback = fresh();
        let response = loopback.call(request(
            "req-bad",
            "send",
            serde_json::json!({"sessionId": "s1", "text": "hello"}),
        ));
        assert_eq!(response.id, "req-bad");
        assert_eq!(response.body, None);
        assert_eq!(response.error.as_deref(), Some("invalid send"));
        assert!(loopback.backend().recorded_sends().is_empty());
    }

    #[test]
    fn decide_records_request_and_returns_backend_result() {
        let req = DecideReq {
            runtime: "claude".to_string(),
            session_id: "s1".to_string(),
            cwd: "/work".to_string(),
            action: "allow".to_string(),
            call_id: "call-9".to_string(),
        };
        let mut loopback = fresh();
        loopback
            .backend_mut()
            .set_decide_result(Ok("from-decide".to_string()));
        let response = loopback.call(request(
            "decide-1",
            "permit.decide",
            serde_json::to_value(&req).expect("decide json"),
        ));
        assert_eq!(response.id, "decide-1");
        assert_eq!(response.error, None);
        assert_eq!(
            response.body,
            Some(serde_json::Value::String("from-decide".to_string()))
        );
        let recorded = loopback.backend().recorded_decides();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].runtime, req.runtime);
        assert_eq!(recorded[0].session_id, req.session_id);
        assert_eq!(recorded[0].cwd, req.cwd);
        assert_eq!(recorded[0].action, req.action);
        assert_eq!(recorded[0].call_id, req.call_id);
    }

    #[test]
    fn decide_invalid_body_records_nothing() {
        let mut loopback = fresh();
        let response = loopback.call(request("decide-bad", "permit.decide", serde_json::json!(1)));
        assert_eq!(response.id, "decide-bad");
        assert_eq!(response.body, None);
        assert_eq!(response.error.as_deref(), Some("invalid decide"));
        assert!(loopback.backend().recorded_decides().is_empty());
        assert!(loopback.backend().recorded_sends().is_empty());
    }

    #[test]
    fn unknown_method_errors_and_echoes_id() {
        let mut loopback = fresh();
        let response = loopback.call(request("req-x", "nope", serde_json::Value::Null));
        assert_eq!(response.id, "req-x");
        assert_eq!(response.body, None);
        assert_eq!(response.error.as_deref(), Some("unknown method"));
        assert!(loopback.backend().recorded_sends().is_empty());
        assert!(loopback.backend().recorded_decides().is_empty());
    }

    fn listed(loopback: &mut Loopback<MemoryBackend>) -> serde_json::Value {
        let response = loopback.call(request("list", "threads.list", serde_json::json!({})));
        assert_eq!(response.error, None);
        match response.body {
            Some(body) => body,
            None => panic!("mismatch"),
        }
    }

    fn keys_of(body: &serde_json::Value, section: &str) -> Vec<String> {
        let rows = match body["sections"][section].as_array() {
            Some(rows) => rows,
            None => panic!("mismatch"),
        };
        rows.iter()
            .map(|row| match row["key"].as_str() {
                Some(key) => key.to_string(),
                None => panic!("mismatch"),
            })
            .collect()
    }

    fn row<'a>(body: &'a serde_json::Value, section: &str, key: &str) -> &'a serde_json::Value {
        let rows = match body["sections"][section].as_array() {
            Some(rows) => rows,
            None => panic!("mismatch"),
        };
        match rows.iter().find(|row| row["key"] == key) {
            Some(row) => row,
            None => panic!("mismatch"),
        }
    }

    fn running(id: &str, title: &str, agent: AgentKind) -> Session {
        let mut session = fixture_session(id, title, agent);
        session.turns.push(Turn {
            index: 0,
            status: TurnStatus::Running,
            started_at: None,
            completed_at: None,
            items: Vec::new(),
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        session
    }

    fn mutate(
        loopback: &mut Loopback<MemoryBackend>,
        method: &str,
        body: serde_json::Value,
    ) -> RpcResponse {
        loopback.call(request("m", method, body))
    }

    fn assert_undo_restores(
        loopback: &mut Loopback<MemoryBackend>,
        method: &str,
        body: serde_json::Value,
    ) {
        let before = listed(loopback);
        let response = mutate(loopback, method, body);
        assert_eq!(response.error, None);
        let undo = match &response.body {
            Some(body) => body["undo"].clone(),
            None => panic!("mismatch"),
        };
        assert_ne!(listed(loopback), before);
        let restored = loopback.call(request("u", "threads.undo", undo));
        assert_eq!(restored.error, None);
        assert_eq!(listed(loopback), before);
    }

    #[test]
    fn capabilities_lists_every_method() {
        let mut loopback = fresh();
        let response = loopback.call(request("cap", "server.capabilities", serde_json::json!({})));
        assert_eq!(response.id, "cap");
        assert_eq!(response.error, None);
        let body = match &response.body {
            Some(body) => body,
            None => panic!("mismatch"),
        };
        let methods: Vec<&str> = match body["methods"].as_array() {
            Some(methods) => methods
                .iter()
                .map(|method| match method.as_str() {
                    Some(method) => method,
                    None => panic!("mismatch"),
                })
                .collect(),
            None => panic!("mismatch"),
        };
        assert_eq!(
            methods,
            vec![
                "sessions.list",
                "send",
                "permit.decide",
                "server.capabilities",
                "threads.list",
                "threads.pin",
                "threads.unpin",
                "threads.rename",
                "threads.settle",
                "threads.unsettle",
                "threads.snooze",
                "threads.wake",
                "threads.archive",
                "threads.unarchive",
                "threads.delete",
                "threads.autoSettle",
                "threads.undo",
                "agent.providers",
                "agent.models",
                "agent.locations",
                "agent.start",
                "agent.startRemoteChild",
                "agent.resumeThread",
                "agent.delegate",
                "agent.resume",
                "agent.send",
                "agent.sendPrompt",
                "agent.setPermissionMode",
                "agent.answerInput",
                "agent.setGoal",
                "agent.pauseGoal",
                "agent.resumeGoal",
                "agent.clearGoal",
                "agent.compact",
                "agent.compactAfterCacheExpiry",
                "agent.revert",
                "agent.setName",
                "agent.clear",
                "agent.approve",
                "agent.stop",
                "agent.interrupt",
                "agent.list",
                "agent.pinThread",
                "agent.setThreadRead",
                "agent.usage",
                "agent.eventsBatch",
                "agent.firstReply",
                "agent.sessionHooks",
                "agent.sessionMcp",
                "agent.sessionPrompts",
                "agent.agyWorker",
                "agent.projectPorts",
                "agent.folders",
                "agent.projectFiles",
                "agent.projectFile",
                "threads.events",
                "threads.handoff",
                "search",
                "queue.list",
                "queue.enqueue",
                "queue.edit",
                "queue.remove",
                "queue.moveUp",
                "queue.moveDown",
                "queue.sendNow",
                "queue.hold",
                "queue.resume",
                "queue.holdAll",
                "pending.list",
                "pending.enqueue",
                "pending.flush",
                "workspace.worktree",
                "workspace.scratch",
                "workspace.remove",
                "app.version",
                "app.update",
                DESKTOP_SHUTDOWN_WHEN_IDLE,
                SUPERVISOR_CALL,
            ]
        );
        assert_eq!(body["steer"], false);
        assert_eq!(body["archive"], true);
        assert_eq!(body["search"], true);
        assert_eq!(body["checkpoints"], false);
        for method in methods {
            let response = loopback.call(request("probe", method, serde_json::json!({})));
            assert_ne!(response.error.as_deref(), Some("unknown method"));
        }
    }

    #[test]
    fn threads_list_keeps_parent_pinned_while_child_awaits_approval() {
        for status_only in [true, false] {
            let mut loopback = fresh();
            let mut parent = fixture_session("parent", "Parent", AgentKind::Codex);
            parent.updated_at = Some(1);
            let mut child = running("child", "Child", AgentKind::Codex);
            child.parent = Some(parent.id.clone());
            child.turns[0].status = if status_only { TurnStatus::WaitingApproval } else { TurnStatus::Completed };
            if !status_only {
                child.pending_approvals.push(ApprovalRequest {
                    kind: ApprovalKind::Command, detail: String::new(), requested_at: None, call_id: String::new(),
                });
            }
            loopback.backend_mut().insert_session(parent);
            loopback.backend_mut().insert_session(child);
            assert_eq!(mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/parent"})).error, None);
            loopback.backend_mut().set_now(7 * 86_400_000 + 1);

            assert_eq!(keys_of(&listed(&mut loopback), "pinned"), ["codex/parent"]);
            let meta = &loopback.backend().threads().threads[&ThreadKey("codex/parent".into())];
            assert_eq!(meta.placement, Placement::Active);
            assert_eq!(meta.pin, Some(0));
        }
    }

    #[test]
    fn threads_list_auto_settle_respects_host_setting_for_a_pinned_thread() {
        use hisyocode_core::extra::{self, Features};

        let home = tempfile::tempdir().unwrap();
        let mut loopback = fresh();
        loopback.backend_mut().phone_home = Some(home.path().to_owned());
        let mut session = fixture_session("old", "Old", AgentKind::Codex);
        session.updated_at = Some(1);
        loopback.backend_mut().insert_session(session);
        loopback.backend_mut().set_now(7 * 86_400_000 + 1);
        assert_eq!(mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/old"})).error, None);

        extra::save_in(home.path(), Features { auto_settle: false, ..Features::default() }).unwrap();
        assert_eq!(keys_of(&listed(&mut loopback), "pinned"), ["codex/old"]);
        extra::save_in(home.path(), Features { auto_settle: true, ..Features::default() }).unwrap();
        assert_eq!(keys_of(&listed(&mut loopback), "settled"), ["codex/old"]);
    }

    #[test]
    fn threads_list_auto_settle_keeps_switched_anchor_pinned_until_idle() {
        use hisyocode_core::provider_switch::{ProviderSwitchStore, SwitchChain, SwitchSegment};

        for status in [TurnStatus::Running, TurnStatus::WaitingApproval, TurnStatus::Completed] {
            let home = tempfile::tempdir().unwrap();
            let mut loopback = fresh();
            loopback.backend_mut().phone_home = Some(home.path().to_owned());
            let mut anchor = fixture_session("old", "Old", AgentKind::Codex);
            anchor.updated_at = Some(1);
            let mut switched = running("switched", "Switched", AgentKind::Claude);
            let busy = status != TurnStatus::Completed;
            switched.turns[0].status = status;
            let key = ThreadKey::of(&anchor);
            let mut switches = ProviderSwitchStore::default();
            switches.chains.insert(key.clone(), SwitchChain {
                anchor: key.clone(),
                pending: None,
                segments: [
                    (key.clone(), "codex"),
                    (ThreadKey::of(&switched), "claude"),
                ].into_iter().map(|(key, provider)| SwitchSegment {
                    key, provider: provider.into(), model: None, started_at: None,
                }).collect(),
            });
            provider_switch::save(home.path(), &switches).unwrap();
            loopback.backend_mut().insert_session(anchor);
            loopback.backend_mut().insert_session(switched);
            loopback.backend_mut().set_now(7 * 86_400_000 + 1);
            assert_eq!(mutate(&mut loopback, "threads.pin", serde_json::json!({"key": key})).error, None);

            let section = if busy { "pinned" } else { "settled" };
            assert_eq!(keys_of(&listed(&mut loopback), section), [key.0]);
        }
    }

    #[test]
    fn threads_list_hides_a_snoozed_pin_until_it_wakes() {
        let session = fixture_session("snoozed", "Snoozed", AgentKind::Codex);
        let key = ThreadKey::of(&session);
        let mut store = MetaStore::default();
        store.pin(key.clone(), 1);
        store.snooze(key, 10, 2);
        assert!(list_value(3, std::slice::from_ref(&session), &store, &HashMap::new()).unwrap()["sections"]["snoozed"][0]["pin"].is_null());
        assert_eq!(list_value(10, &[session], &store, &HashMap::new()).unwrap()["sections"]["pinned"][0]["pin"], 0);
    }

    #[test]
    fn threads_list_sections_for_a_mixed_fixture() {
        let mut loopback = fresh();
        loopback.backend_mut().set_now(10);
        let mut pinned = fixture_session("pin", "Pinned title", AgentKind::Codex);
        pinned.cwd = Some(std::path::PathBuf::from("repo"));
        pinned.git = Some(GitContext {
            branch: Some("main".to_string()),
            worktree: None,
        });
        pinned.updated_at = Some(4);
        loopback.backend_mut().insert_session(pinned);
        loopback
            .backend_mut()
            .insert_session(fixture_session("exp", "Expired snooze", AgentKind::Claude));
        loopback
            .backend_mut()
            .insert_session(fixture_session("live", "Live snooze", AgentKind::Cursor));
        let mut settled = fixture_session("done", "Settled title", AgentKind::Grok);
        settled.pending_approvals.push(ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: String::new(),
            requested_at: None,
            call_id: String::new(),
        });
        loopback.backend_mut().insert_session(settled);
        loopback
            .backend_mut()
            .insert_session(running("hide", "archived-secret-title", AgentKind::Devin));
        loopback
            .backend_mut()
            .insert_session(running("run", "Working title", AgentKind::OpenCode));

        assert_eq!(
            mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/pin"})).error,
            None
        );
        assert_eq!(
            mutate(
                &mut loopback,
                "threads.snooze",
                serde_json::json!({"key": "claude/exp", "until": 50})
            )
            .error,
            None
        );
        assert_eq!(
            mutate(
                &mut loopback,
                "threads.snooze",
                serde_json::json!({"key": "cursor/live", "until": 500})
            )
            .error,
            None
        );
        loopback.backend_mut().set_now(50);
        assert_eq!(
            mutate(&mut loopback, "threads.settle", serde_json::json!({"key": "grok/done"})).error,
            None
        );
        assert_eq!(
            mutate(
                &mut loopback,
                "threads.archive",
                serde_json::json!({"key": "devin/hide"})
            )
            .error,
            None
        );

        let body = listed(&mut loopback);
        assert_eq!(body["now"], 50);
        assert_eq!(keys_of(&body, "pinned"), vec!["codex/pin".to_string()]);
        assert_eq!(keys_of(&body, "working"), vec!["opencode/run".to_string()]);
        assert_eq!(keys_of(&body, "active"), vec!["claude/exp".to_string()]);
        assert_eq!(keys_of(&body, "snoozed"), vec!["cursor/live".to_string()]);
        assert_eq!(keys_of(&body, "settled"), vec!["grok/done".to_string()]);

        let pin = row(&body, "pinned", "codex/pin");
        assert_eq!(pin["agent"], "codex");
        assert_eq!(pin["id"], "pin");
        assert_eq!(pin["title"], "Pinned title");
        assert_eq!(pin["cwd"], "repo");
        assert_eq!(pin["branch"], "main");
        assert_eq!(pin["updatedAt"], 4);
        assert_eq!(pin["lastStatus"], "none");
        assert_eq!(pin["pendingApprovals"], 0);
        assert_eq!(pin["pin"], 0);
        assert_eq!(pin["snoozedUntil"], serde_json::Value::Null);
        assert_eq!(pin["settledAt"], serde_json::Value::Null);
        assert_eq!(pin["autoSettle"], "follow");

        let expired = row(&body, "active", "claude/exp");
        assert_eq!(expired["snoozedUntil"], 50);
        assert_eq!(expired["lastStatus"], "none");
        assert_eq!(expired["updatedAt"], serde_json::Value::Null);

        assert_eq!(row(&body, "snoozed", "cursor/live")["snoozedUntil"], 500);
        let settled_row = row(&body, "settled", "grok/done");
        assert_eq!(settled_row["settledAt"], 50);
        assert_eq!(settled_row["pendingApprovals"], 1);
        assert_eq!(settled_row["pin"], serde_json::Value::Null);
        assert_eq!(row(&body, "working", "opencode/run")["lastStatus"], "running");
        assert!(!body.to_string().contains("archived-secret-title"));
    }

    #[test]
    fn each_mutation_undo_restores_the_previous_list() {
        let mut loopback = fresh();
        loopback.backend_mut().set_now(100);
        loopback
            .backend_mut()
            .insert_session(fixture_session("s", "Original", AgentKind::Codex));
        let key = serde_json::json!({"key": "codex/s"});

        assert_undo_restores(&mut loopback, "threads.pin", key.clone());
        assert_eq!(mutate(&mut loopback, "threads.pin", key.clone()).error, None);
        assert_undo_restores(&mut loopback, "threads.unpin", key.clone());
        assert_eq!(mutate(&mut loopback, "threads.unpin", key.clone()).error, None);

        assert_undo_restores(
            &mut loopback,
            "threads.rename",
            serde_json::json!({"key": "codex/s", "title": "Override"}),
        );
        assert_undo_restores(&mut loopback, "threads.settle", key.clone());
        assert_eq!(mutate(&mut loopback, "threads.settle", key.clone()).error, None);
        assert_undo_restores(&mut loopback, "threads.unsettle", key.clone());
        assert_eq!(mutate(&mut loopback, "threads.unsettle", key.clone()).error, None);

        assert_undo_restores(
            &mut loopback,
            "threads.snooze",
            serde_json::json!({"key": "codex/s", "until": 500}),
        );
        assert_eq!(
            mutate(
                &mut loopback,
                "threads.snooze",
                serde_json::json!({"key": "codex/s", "until": 500})
            )
            .error,
            None
        );
        assert_undo_restores(&mut loopback, "threads.wake", key.clone());
        assert_eq!(mutate(&mut loopback, "threads.wake", key.clone()).error, None);

        assert_undo_restores(&mut loopback, "threads.archive", key.clone());
        assert_eq!(mutate(&mut loopback, "threads.archive", key.clone()).error, None);
        assert_undo_restores(&mut loopback, "threads.unarchive", key.clone());
        assert_eq!(mutate(&mut loopback, "threads.unarchive", key.clone()).error, None);

        assert_undo_restores(
            &mut loopback,
            "threads.autoSettle",
            serde_json::json!({"key": "codex/s", "mode": "never"}),
        );
        assert_eq!(
            mutate(
                &mut loopback,
                "threads.autoSettle",
                serde_json::json!({"key": "codex/s", "mode": "never"})
            )
            .error,
            None
        );
        assert_undo_restores(
            &mut loopback,
            "threads.autoSettle",
            serde_json::json!({"key": "codex/s", "mode": "follow"}),
        );
        assert_undo_restores(&mut loopback, "threads.delete", key.clone());
    }

    #[test]
    fn unknown_thread_and_past_snooze_and_save_failure() {
        let mut loopback = fresh();
        loopback.backend_mut().set_now(100);
        loopback
            .backend_mut()
            .insert_session(fixture_session("s", "Original", AgentKind::Codex));
        loopback
            .backend_mut()
            .insert_session(fixture_session("other", "beta-only-title", AgentKind::Claude));

        let unknown = mutate(
            &mut loopback,
            "threads.pin",
            serde_json::json!({"key": "codex/missing", "title": "beta-only-title"}),
        );
        assert_eq!(unknown.error.as_deref(), Some("unknown thread"));
        assert_eq!(unknown.body, None);
        assert!(!unknown.error.unwrap_or_default().contains("beta-only-title"));
        assert!(loopback.backend().threads().threads.is_empty());

        let past = mutate(
            &mut loopback,
            "threads.snooze",
            serde_json::json!({"key": "codex/s", "until": 100}),
        );
        assert_eq!(past.error.as_deref(), Some("invalid request"));
        assert_eq!(past.body, None);
        let earlier = mutate(
            &mut loopback,
            "threads.snooze",
            serde_json::json!({"key": "codex/s", "until": 99}),
        );
        assert_eq!(earlier.error.as_deref(), Some("invalid request"));
        assert!(loopback.backend().threads().threads.is_empty());

        let bad = mutate(
            &mut loopback,
            "threads.pin",
            serde_json::json!({"title": "beta-only-title"}),
        );
        assert_eq!(bad.error.as_deref(), Some("invalid request"));
        assert_eq!(bad.body, None);
        let bad_text = serde_json::to_string(&bad).unwrap_or_default();
        assert!(!bad_text.contains("beta-only-title"));

        let bad_mode = mutate(
            &mut loopback,
            "threads.autoSettle",
            serde_json::json!({"key": "codex/s", "mode": "sometimes"}),
        );
        assert_eq!(bad_mode.error.as_deref(), Some("invalid request"));

        assert_eq!(
            mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/s"})).error,
            None
        );
        let stored = loopback.backend().threads().clone();
        loopback.backend_mut().fail_thread_save(true);
        let failed = mutate(
            &mut loopback,
            "threads.rename",
            serde_json::json!({"key": "codex/s", "title": "beta-only-title"}),
        );
        assert_eq!(failed.id, "m");
        assert_eq!(failed.body, None);
        assert_eq!(failed.error.as_deref(), Some("threads file"));
        assert!(!failed.error.unwrap_or_default().contains("beta-only-title"));
        assert_eq!(loopback.backend().threads(), &stored);

        loopback.backend_mut().fail_thread_save(false);
        let body = listed(&mut loopback);
        assert_eq!(keys_of(&body, "pinned"), vec!["codex/s".to_string()]);
        assert_eq!(row(&body, "pinned", "codex/s")["title"], "Original");
    }

    #[test]
    fn list_settles_an_idle_eight_day_thread_and_keeps_six_days() {
        const DAY: u64 = 86_400_000;
        let now = 8 * DAY;
        let mut loopback = fresh();
        loopback.backend_mut().set_now(now);
        let mut old = fixture_session("old", "Old title", AgentKind::Codex);
        old.updated_at = Some(0);
        let mut young = fixture_session("young", "Young title", AgentKind::Claude);
        young.updated_at = Some(now - 6 * DAY);
        loopback.backend_mut().insert_session(old);
        loopback.backend_mut().insert_session(young);

        let body = listed(&mut loopback);
        assert_eq!(body["now"], now);
        assert_eq!(keys_of(&body, "settled"), vec!["codex/old".to_string()]);
        assert_eq!(keys_of(&body, "active"), vec!["claude/young".to_string()]);
        assert!(keys_of(&body, "pinned").is_empty());
        assert!(keys_of(&body, "working").is_empty());
        assert!(keys_of(&body, "snoozed").is_empty());
        assert_eq!(row(&body, "settled", "codex/old")["settledAt"], now);
        assert_eq!(row(&body, "active", "claude/young")["settledAt"], serde_json::Value::Null);

        let store = loopback.backend().threads().clone();
        assert_eq!(
            store.threads[&ThreadKey("codex/old".to_string())].placement,
            Placement::Settled { at: now }
        );
        assert!(store.threads.get(&ThreadKey("claude/young".to_string())).is_none());

        let again = listed(&mut loopback);
        assert_eq!(again, body);
        assert_eq!(loopback.backend().threads(), &store);
    }

    #[test]
    fn send_to_archived_thread_is_rejected() {
        let mut loopback = fresh();
        loopback.backend_mut().set_now(1);
        loopback
            .backend_mut()
            .insert_session(fixture_session("a", "Alpha", AgentKind::Codex));
        loopback
            .backend_mut()
            .insert_session(fixture_session("b", "Beta", AgentKind::Claude));
        assert_eq!(
            mutate(&mut loopback, "threads.archive", serde_json::json!({"key": "codex/a"})).error,
            None
        );

        let rejected = loopback.call(request(
            "send-a",
            "send",
            serde_json::json!({
                "runtime": "Codex",
                "sessionId": "a",
                "cwd": "/work",
                "text": "do-not-leak-send",
                "mode": "queue"
            }),
        ));
        assert_eq!(rejected.id, "send-a");
        assert_eq!(rejected.body, None);
        assert_eq!(rejected.error.as_deref(), Some("archived"));
        let rejected_error = rejected.error.as_deref().unwrap_or("");
        assert!(!rejected_error.contains("do-not-leak-send"));
        assert!(!rejected_error.contains("Beta"));
        assert!(loopback.backend().recorded_sends().is_empty());

        let accepted = loopback.call(request(
            "send-b",
            "send",
            serde_json::json!({
                "runtime": "claude",
                "sessionId": "b",
                "cwd": "/work",
                "text": "hello",
                "mode": "queue"
            }),
        ));
        assert_eq!(accepted.error, None);
        assert_eq!(
            accepted.body,
            Some(serde_json::Value::String("queued".to_string()))
        );
        let recorded = loopback.backend().recorded_sends();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].session_id, "b");
        assert_eq!(recorded[0].text, "hello");

        let again = loopback.call(request(
            "send-a2",
            "send",
            serde_json::json!({
                "runtime": "codex",
                "sessionId": "a",
                "cwd": "/work",
                "text": "again",
                "mode": "queue"
            }),
        ));
        assert_eq!(again.error.as_deref(), Some("archived"));
        assert_eq!(loopback.backend().recorded_sends().len(), 1);
    }

    #[test]
    fn send_to_deleted_thread_is_rejected() {
        let mut loopback = fresh();
        loopback.backend_mut().set_now(1);
        loopback
            .backend_mut()
            .insert_session(fixture_session("a", "Alpha", AgentKind::Codex));
        assert_eq!(
            mutate(&mut loopback, "threads.delete", serde_json::json!({"key": "codex/a"})).error,
            None
        );
        let rejected = loopback.call(request(
            "send-del",
            "send",
            serde_json::json!({
                "runtime": "codex",
                "sessionId": "a",
                "cwd": "/work",
                "text": "do-not-send",
                "mode": "queue"
            }),
        ));
        assert_eq!(rejected.error.as_deref(), Some("deleted"));
        assert!(loopback.backend().recorded_sends().is_empty());
        let listed = loopback.call(request("list", "threads.list", serde_json::json!({})));
        assert!(!listed.body.as_ref().map(ToString::to_string).unwrap_or_default().contains("Alpha"));
    }
}
