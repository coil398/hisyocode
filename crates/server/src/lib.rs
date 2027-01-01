#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;
pub mod phone;
pub mod rpc;
pub mod backend;
pub mod e2e;
pub mod http;
mod automation_http;
pub mod launch;
pub mod mcp;
pub mod link;
pub mod link_identity;
pub mod pairing;
pub mod port_tunnel;
pub mod terminal_tunnel;
pub mod ws;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::link::{LinkError, RelayLink};
use hisyocode_core::agent::{SessionStatus, Supervisor};
use hisyocode_core::permit::DecideReq;
use hisyocode_core::providers::provider_switch;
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
    "lsp.definition",
    "lsp.references",
    "lsp.hover",
    "lsp.symbols",
    "lsp.status",
    "lsp.control",
    "lsp.install",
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
    panel_readers: rpc::agent_rpc::PanelReaders,
    lsp_pool: std::sync::Arc<std::sync::OnceLock<hisyocode_core::lsp::LspPool>>,
}

impl<B> Loopback<B> {
    pub fn new(backend: B) -> Self {
        Self::with_lsp_pool(backend, std::sync::Arc::new(std::sync::OnceLock::new()))
    }

    pub(crate) fn with_lsp_pool(
        backend: B,
        lsp_pool: std::sync::Arc<std::sync::OnceLock<hisyocode_core::lsp::LspPool>>,
    ) -> Self {
        Self {
            backend,
            panel_readers: rpc::agent_rpc::PanelReaders::default(),
            lsp_pool,
        }
    }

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
                crate::rpc::agent_rpc::dispatch(self.backend.supervisor(), id, &method, body)
            }
            "agent.sessionHooks" | "agent.sessionMcp" | "agent.sessionPrompts" | "agent.agyWorker" | "agent.projectPorts" => {
                self.panel_readers.dispatch(self.backend.supervisor(), id, &method, body)
            }
            "search" => {
                let sessions = self.backend.sessions();
                let store = self.backend.load_threads().ok();
                crate::rpc::search_rpc::dispatch(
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
                crate::rpc::queue_rpc::dispatch(&mut self.backend, &sessions, id, &method, body)
            }
            "threads.events" => crate::rpc::events_rpc::dispatch(&self.backend, id, body),
            "threads.handoff" => crate::rpc::handoff_rpc::dispatch(&self.backend, id, body),
            "workspace.worktree" | "workspace.scratch" | "workspace.remove" => {
                crate::rpc::workspace_rpc::dispatch(&self.backend, id, &method, body)
            }
            "lsp.definition"
            | "lsp.references"
            | "lsp.hover"
            | "lsp.symbols"
            | "lsp.status"
            | "lsp.control"
            | "lsp.install" => {
                let home = self
                    .backend
                    .phone_home()
                    .unwrap_or_else(hisyocode_core::sys::home_dir);
                crate::rpc::lsp_rpc::dispatch_with_roots(
                    &self.lsp_pool,
                    &home,
                    self.backend.supervisor(),
                    || crate::rpc::lsp_rpc::collect_session_roots(&self.backend.sessions()),
                    id,
                    &method,
                    body,
                )
            }
            "pending.list" => crate::rpc::pending_rpc::list(&self.backend, id, body),
            "pending.enqueue" => crate::rpc::pending_rpc::enqueue(&mut self.backend, id, body),
            "pending.flush" => crate::rpc::pending_rpc::flush(&mut self.backend, id, body),
            "app.version" => json_ok(id, serde_json::json!({
                "version": hisyocode_core::version(),
                "updatable": hisyocode_core::update::release_update::supported() && !hisyocode_core::update::release_update::development(),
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
            return crate::rpc::agent_rpc::dispatch(None, id, "agent.list", serde_json::Value::Null);
        };
        let mut listed = supervisor.list();
        if let Some(home) = self.backend.phone_home() {
            if let Ok(store) = self.backend.load_threads() {
                let reads = hisyocode_core::ui_prefs::ThreadReads::load(&home);
                let switches = hisyocode_core::providers::provider_switch::load(&home);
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
        let switches = hisyocode_core::providers::provider_switch::load(&home);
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
                hisyocode_core::settings::settings_layers::resolve_in(home, None).auto_settle.value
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
    use hisyocode_core::update::release_update;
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
mod tests;
