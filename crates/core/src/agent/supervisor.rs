//! ライブセッションの所有者。
//!
//! `inner` はセッション表、再生リング、購読者の読み書きのあいだだけ持つ。
//! アダプタのメソッドと購読者の呼び出しは、そのロックを外してから行う。
//! ポンプは購読者一覧をロックの中で複製し、外してから呼ぶ。
//! 購読者は `shutdown` と `forget` を呼んではいけない。どちらもポンプの終了を待つ。

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::location::{self, HostOs, Location};
use super::proc::{ChildProc, ProcLine};
use super::{
    Adapter, AgentError, AgentEvent, ApprovalDecision, Availability, Capabilities, Live, ProviderId,
    RateLimitSnapshot, RateWindow, SessionStatus, SlashCommand,
    StartParams, ThreadEvent, ThreadId, UsageState, EVENT_RING,
};
use crate::account_transfer::{self, Conversation};
use crate::agent_projects::{self, Delivered, Member, memory};
use crate::event_replay::{self, ThreadMeta};
use crate::events::{self, Retention};
use crate::provider_login::{self, ProviderLogin};
use crate::session::{PermissionMode, Session, Timestamp};
use crate::threads::ThreadKey;
use crate::work_split::UuidString;
use serde::{Deserialize, Serialize};

pub mod rpc;
mod resident;

use resident::Resident;
use rpc::SupervisorCall;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriptionId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionGap {
    Truncated,
    Restarted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventWindow {
    pub events: Vec<ThreadEvent>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadInfo {
    pub thread_id: ThreadId,
    #[serde(default)]
    pub parent: Option<ThreadId>,
    #[serde(default)]
    pub delegated: bool,
    pub provider: ProviderId,
    #[serde(default)]
    pub account_profile: Option<String>,
    pub native_session_id: Option<String>,
    pub status: SessionStatus,
    pub pending_approvals_count: usize,
    pub started_at_ms: Timestamp,
    pub location: Location,
    #[serde(default)]
    pub supports_images: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_commands: Option<Vec<SlashCommand>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar: Option<crate::threads::ThreadSidebarState>,
}

/// `Supervisor` に登録したプロバイダの案内。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    pub id: ProviderId,
    pub capabilities: Capabilities,
    pub availability: Availability,
}

/// A provider account's limit observation at a specific location.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocatedLimit {
    pub location: Location,
    pub provider: ProviderId,
    #[serde(default)]
    pub account: Option<String>,
    pub state: UsageState,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum LimitEvent {
    TurnCompleted { location: Location, provider: ProviderId, account: Option<String> },
    Observed(LocatedLimit),
}

pub struct LimitEvents {
    receiver: Receiver<LimitEvent>,
    subscription: SubscriptionId,
    supervisor: WeakSupervisor,
}

impl std::ops::Deref for LimitEvents {
    type Target = Receiver<LimitEvent>;

    fn deref(&self) -> &Self::Target {
        &self.receiver
    }
}

impl Drop for LimitEvents {
    fn drop(&mut self) {
        if let Some(supervisor) = self.supervisor.upgrade() {
            supervisor.unsubscribe(self.subscription);
        }
    }
}

#[derive(Clone)]
struct Registered {
    id: ProviderId,
    caps: Capabilities,
    adapter: Arc<dyn Adapter>,
}

enum LaunchId {
    New,
    Reserved(ThreadId),
    Restored(ThreadId, u64),
}

struct SessionRec {
    thread_id: ThreadId,
    generation: u64,
    mcp_caller: String,
    provider: ProviderId,
    parent: Option<ThreadId>,
    delegated: bool,
    live: Arc<dyn Live>,
    params: StartParams,
    native_session_id: Option<String>,
    status: SessionStatus,
    pending: BTreeMap<String, super::ApprovalRequest>,
    prompt_title: Option<String>,
    local_title: Option<String>,
    available_commands: Option<Vec<SlashCommand>>,
    started_at_ms: Timestamp,
    resumed_after: Option<u64>,
    location: Location,
    seq: u64,
    cleared_after: u64,
    ring: std::collections::VecDeque<ThreadEvent>,
    pump: Option<JoinHandle<()>>,
}

impl SessionRec {
    fn info(&self) -> ThreadInfo {
        ThreadInfo {
            account_profile: self.params.account_profile.clone(),
            thread_id: self.thread_id.clone(),
            parent: self.parent.clone(),
            delegated: self.delegated,
            provider: self.provider.clone(),
            native_session_id: self.native_session_id.clone(),
            status: self.status,
            pending_approvals_count: self.pending.len(),
            started_at_ms: self.started_at_ms,
            location: self.location.clone(),
            supports_images: self.live.supports_images(),
            prompt_title: self.prompt_title.clone(),
            available_commands: self.available_commands.clone(),
            sidebar: None,
        }
    }

    fn process(&self) -> Option<crate::resources::AgentProcess> {
        if self.status.is_exited() {
            return None;
        }
        let (pid, guest_pid) = self.live.process_ids()?;
        Some(crate::resources::AgentProcess {
            pid,
            guest_pid,
            provider: self.provider.clone(),
            thread: self.thread_id.clone(),
            title: self.prompt_title.clone(),
            native_session_id: self.native_session_id.clone(),
            location: self.location.clone(),
        })
    }

    fn pending_requests(&self) -> Vec<super::ApprovalRequest> {
        if self.status.is_exited() {
            return Vec::new();
        }
        self.pending.values().cloned().collect()
    }

    fn latest_limit(&self) -> Option<UsageState> {
        self.ring.iter().rev().find_map(|event| match &event.event {
            AgentEvent::RateLimits { snapshot } => Some(UsageState::Known {
                snapshot: snapshot.clone(),
                at_ms: event.at_ms,
            }),
            _ => None,
        })
    }

    fn limit_event(&self, event: &ThreadEvent) -> Option<LimitEvent> {
        match &event.event {
            AgentEvent::RateLimits { snapshot } => Some(LimitEvent::Observed(LocatedLimit {
                location: self.location.clone(),
                provider: self.provider.clone(),
                account: self.params.account_profile.clone(),
                state: UsageState::Known { snapshot: snapshot.clone(), at_ms: event.at_ms },
            })),
            AgentEvent::TurnCompleted { .. } => Some(LimitEvent::TurnCompleted {
                location: self.location.clone(),
                provider: self.provider.clone(),
                account: self.params.account_profile.clone(),
            }),
            _ => None,
        }
    }
}

struct Inner {
    closed: bool,
    starting: usize,
    created_at_ms: Timestamp,
    history_home: Option<std::path::PathBuf>,
    next_thread: u64,
    next_generation: u64,
    next_sub: u64,
    sessions: Vec<SessionRec>,
    subscribers: Vec<(SubscriptionId, EventSubscriber)>,
    usage: Vec<(ProviderId, Option<String>, UsageState)>,
    event_journal: Option<rpc::EventJournal>,
}

type EventSubscriber = Arc<dyn Fn(&ThreadEvent) + Send + Sync>;

struct Starting<'a>(&'a Supervisor);

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.0.lock().starting -= 1;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueuedTurnAction {
    Wait,
    SendWhileBusy,
    Interrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueuedTurnOutcome {
    Idle,
    Inactive,
    Deferred,
    SendWhileBusy,
    Steered,
    Interrupted,
}

pub struct Supervisor {
    backend: Arc<Backend>,
    owner: bool,
}

enum Backend {
    Local(Local),
    Resident(Resident),
}

struct Local {
    registered: Vec<Registered>,
    inner: Arc<Mutex<Inner>>,
}

pub(crate) struct WeakSupervisor(Weak<Backend>);

impl WeakSupervisor {
    pub(crate) fn upgrade(&self) -> Option<Supervisor> {
        Some(Supervisor { backend: self.0.upgrade()?, owner: false })
    }
}

macro_rules! resident_call {
    ($self:ident, $call:expr) => {
        if let Backend::Resident(resident) = $self.backend.as_ref() {
            return resident.call($call);
        }
    };
    ($self:ident, $call:expr, string) => {
        if let Backend::Resident(resident) = $self.backend.as_ref() {
            return resident.call($call).map_err(|error| error.to_string());
        }
    };
}

impl Supervisor {
    pub fn new(adapters: Vec<Arc<dyn Adapter>>) -> Self {
        let registered: Vec<Registered> = adapters
            .into_iter()
            .map(|adapter| {
                let id = adapter.id();
                let caps = adapter.capabilities();
                Registered { id, caps, adapter }
            })
            .collect();
        let usage = registered
            .iter()
            .map(|reg| (reg.id.clone(), None, UsageState::Unknown))
            .collect();
        Self {
            backend: Arc::new(Backend::Local(Local {
                registered,
                inner: Arc::new(Mutex::new(Inner {
                    closed: false,
                    starting: 0,
                    created_at_ms: now_ms(),
                    history_home: None,
                    next_thread: 0,
                    next_generation: 1,
                    next_sub: 0,
                    sessions: Vec::new(),
                    subscribers: Vec::new(),
                    usage,
                    event_journal: None,
                })),
            })),
            owner: true,
        }
    }

    /// 破棄してもエージェントを停止しないハンドルを返す。
    pub fn handle(&self) -> Supervisor {
        Supervisor { backend: self.backend.clone(), owner: false }
    }

    pub(crate) fn downgrade(&self) -> WeakSupervisor {
        WeakSupervisor(Arc::downgrade(&self.backend))
    }

    /// The transport executes one authenticated desktop RPC with the supplied timeout.
    /// It reports a failure after dispatch as SupervisorOutcomeUnknown.
    pub fn resident(
        transport: impl Fn(SupervisorCall, Duration) -> Result<serde_json::Value, AgentError> + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let resident = Resident::new(transport);
        let backend = Arc::new(Backend::Resident(resident));
        resident::start(Arc::downgrade(&backend))?;
        Ok(Self { backend, owner: true })
    }

    pub(crate) fn is_resident(&self) -> bool {
        matches!(self.backend.as_ref(), Backend::Resident(_))
    }

    fn local(&self) -> &Local {
        match self.backend.as_ref() {
            Backend::Local(local) => local,
            Backend::Resident(_) => unreachable!("execution owner only"),
        }
    }

    // This query must use the execution owner's current start time.
    pub(crate) fn created_at_ms(&self) -> Result<Timestamp, AgentError> {
        resident_call!(self, SupervisorCall::CreatedAtMs);
        Ok(self.lock().created_at_ms)
    }

    pub fn start(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::Start { provider: provider.clone(), params });
        self.start_on(provider, params, HostOs::current())
    }

    /// Assign a thread ID before the provider is ready to start.
    pub fn reserve_thread_id(&self) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ReserveThreadId);
        Ok(next_thread_id(&mut self.lock()))
    }

    pub fn start_reserved(
        &self, provider: &ProviderId, params: StartParams, thread: ThreadId,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::StartReserved { provider: provider.clone(), params, thread });
        self.start_inner(provider, params, HostOs::current(), LaunchId::Reserved(thread), None, None, false)
    }

    pub fn resume_saved(
        &self,
        base: &std::path::Path,
        thread: ThreadId,
        session: &crate::session::Session,
        permission: PermissionMode,
        options: &super::TurnOptions,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ResumeSaved { base: base.into(), thread, session: resume_session(session), permission, options: options.clone() });
        self.resume_saved_thread(base, thread, session, permission, options, None)
    }

    pub fn resume_saved_child(
        &self,
        base: &std::path::Path,
        session: &crate::session::Session,
        parent: ThreadId,
        permission: PermissionMode,
        options: &super::TurnOptions,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ResumeSavedChild { base: base.into(), session: resume_session(session), parent, permission, options: options.clone() });
        let thread = ThreadId(session.id.0.clone());
        self.resume_saved_thread(base, thread, session, permission, options, Some(parent))
    }

    fn resume_saved_thread(
        &self,
        base: &std::path::Path,
        thread: ThreadId,
        session: &crate::session::Session,
        permission: PermissionMode,
        options: &super::TurnOptions,
        parent: Option<ThreadId>,
    ) -> Result<ThreadId, AgentError> {
        let (params, seq) = crate::event_replay::owned_start_params(
            base, &thread, session, permission, options, true,
        ).map_err(|message| AgentError::Io { message })?;
        let provider = ProviderId(session.agent.runtime_name().into());
        self.start_inner(&provider, params, HostOs::current(), LaunchId::Restored(thread, seq), parent, None, false)
    }

    pub fn resume_owned(
        &self,
        provider: &ProviderId,
        mut params: StartParams,
        thread: ThreadId,
        seq: u64,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ResumeOwned { provider: provider.clone(), params, thread, seq });
        params.initial_prompt = None;
        self.start_inner(provider, params, HostOs::current(), LaunchId::Restored(thread, seq), None, None, false)
    }

    pub fn resume_delegated(
        &self, thread: &ThreadId, options: &super::TurnOptions,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ResumeDelegated { thread: thread.clone(), options: options.clone() });
        let (provider, mut params, seq) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread).filter(|session| session.delegated)
                .ok_or_else(|| AgentError::NotFound { what: thread.0.clone() })?;
            let native = session.native_session_id.clone()
                .ok_or_else(|| AgentError::Rejected { message: "会話 ID がありません".into() })?;
            let mut params = session.params.clone();
            params.resume_native_id = Some(native);
            (session.provider.clone(), params, session.seq)
        };
        params.model = options.model.clone().or(params.model);
        params.effort = options.effort.clone().or(params.effort);
        params.service_tier = options.service_tier.or(params.service_tier);
        params.permission_mode = options.permission_mode.clone().unwrap_or(params.permission_mode);
        self.resume_owned(&provider, params, thread.clone(), seq).map(drop)
    }

    pub fn reconnect_owned_if_needed(
        &self, base: &Path, thread: ThreadId, session: &Session, permission: PermissionMode,
        options: &super::TurnOptions,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ReconnectOwnedIfNeeded { base: base.into(), thread, session: resume_session(session), permission, options: options.clone() });
        let previous = {
            let guard = self.lock();
            let record = find(&guard.sessions, &thread);
            if record.is_some_and(|record| !record.status.is_exited()) {
                return Ok(thread);
            }
            record.map(|record| record.params.additional_folders.clone())
        };
        let provider = ProviderId(session.agent.runtime_name().into());
        let (mut params, seq) = event_replay::owned_start_params(base, &thread, session, permission, options, true).map_err(|message| AgentError::Io { message })?;
        if let Some(folders) = previous {
            params.additional_folders = folders;
        }
        self.resume_owned(&provider, params, thread, seq)
    }

    pub fn restart_session(
        &self, base: &Path, thread: ThreadId, session: &Session, permission: PermissionMode,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::RestartSession { base: base.into(), thread, session: resume_session(session), permission });
        if self.start_meta(&thread).is_some() {
            return self.clear(&thread);
        }
        if event_replay::thread_id_for(base, &thread.0).is_none() {
            return Err(AgentError::Rejected { message: "このスレッドはアプリから操作できません".into() });
        }
        let provider = ProviderId(session.agent.runtime_name().into());
        let (params, seq, previous) = event_replay::owned_restart_params(base, &thread, session, permission).map_err(|message| AgentError::Io { message })?;
        self.restart_owned(&provider, params, thread, seq, previous.as_deref())
            .map(drop)
    }

    pub fn import_terminal_history(
        &self, base: &Path, item: &crate::terminal_history::TerminalConversation,
    ) -> Result<String, String> {
        resident_call!(self, SupervisorCall::ImportTerminalHistory { base: base.into(), item: item.clone() }, string);
        crate::terminal_history::import_conversation(base, item)
    }

    /// A restart opens a fresh provider conversation after stopping the previous one.
    pub fn restart_owned(
        &self, provider: &ProviderId, params: StartParams, thread: ThreadId, seq: u64, previous: Option<&str>,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::RestartOwned { provider: provider.clone(), params, thread, seq, previous: previous.map(str::to_owned) });
        let _previous = previous.map(|id| super::session_lease::SessionLease::acquire(
            &provider.0, &params.location, id, true,
        )).transpose()?;
        self.resume_owned(provider, params, thread, seq)
    }

    /// `host` はテストが Unix と Windows の両方を渡す。本番の `start` は `HostOs::current`。
    fn start_on(&self, provider: &ProviderId, params: StartParams, host: HostOs) -> Result<ThreadId, AgentError> {
        self.start_inner(provider, params, host, LaunchId::New, None, None, false)
    }

    pub(super) fn start_delegated_reserved(
        &self, provider: &ProviderId, params: StartParams, parent: ThreadId, thread: ThreadId,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::StartDelegated { provider: provider.clone(), params, parent, thread });
        self.start_inner(provider, params, HostOs::current(), LaunchId::Reserved(thread), Some(parent), None, false)
    }

    #[cfg(test)]
    pub(super) fn start_delegated(
        &self, provider: &ProviderId, params: StartParams, parent: ThreadId,
    ) -> Result<ThreadId, AgentError> {
        self.start_inner(provider, params, HostOs::current(), LaunchId::New, Some(parent), None, false)
    }

    /// The parent lives on another PC, so there is no local parent thread ID.
    pub fn start_remote_child(
        &self, provider: &ProviderId, params: StartParams,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::StartRemoteChild { provider: provider.clone(), params });
        self.start_inner(provider, params, HostOs::current(), LaunchId::New, None, None, true)
    }

    pub fn fork_owned(
        &self,
        base: &Path,
        provider: &ProviderId,
        params: StartParams,
        parent: ThreadId,
        title: String,
        native_history: Option<&Session>,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ForkOwned { base: base.into(), provider: provider.clone(), params, parent, title, native_history: native_history.cloned() });
        let history = event_replay::fork_history(base, &parent, native_history)
            .map_err(|message| AgentError::Io { message })?;
        self.start_inner(provider, params, HostOs::current(), LaunchId::New, Some(parent), Some((title, history)), false)
    }

    pub fn set_mcp_endpoint(&self, endpoint: Option<crate::mcp_selection::Endpoint>) -> Result<(), AgentError> {
        crate::mcp_selection::set_hisyocode_endpoint(endpoint.clone());
        resident_call!(self, SupervisorCall::SetMcpEndpoint { endpoint });
        Ok(())
    }

    pub fn persist_failed_fresh_switch_anchor(
        &self, base: &Path, meta: &ThreadMeta, error: String,
    ) -> Result<(), String> {
        resident_call!(self, SupervisorCall::PersistFailedFreshSwitchAnchor { base: base.into(), meta: meta.clone(), error }, string);
        let log = events::log_path(base, &meta.thread_id)?;
        if log.try_exists().map_err(|error| error.to_string())? {
            return Ok(());
        }
        event_replay::save_meta(base, meta)?;
        events::append(base, &ThreadEvent {
            thread_id: ThreadId(meta.thread_id.clone()),
            seq: 1,
            at_ms: now_ms(),
            event: AgentEvent::Error { message: error, fatal: true },
        }).map_err(str::to_owned)
    }

    pub fn prune_events(&self, base: &Path, now: Timestamp, retention: Retention) -> Result<u32, String> {
        resident_call!(self, SupervisorCall::PruneEvents { base: base.into(), now, retention }, string);
        events::prune(base, now, retention).map_err(str::to_owned)
    }

    fn check_permission_provider(provider: &ProviderId, mode: &PermissionMode) -> Result<(), AgentError> {
        if *mode == PermissionMode::AutoReview && provider.as_str() != "codex" {
            return Err(AgentError::Rejected { message: "Auto Review は Codex 専用です".into() });
        }
        Ok(())
    }

    fn start_inner(
        &self,
        provider: &ProviderId,
        mut params: StartParams,
        host: HostOs,
        mut launch_id: LaunchId,
        mut parent: Option<ThreadId>,
        fork: Option<(String, Vec<ThreadEvent>)>,
        remote_child: bool,
    ) -> Result<ThreadId, AgentError> {
        Self::check_permission_provider(provider, &params.permission_mode)?;
        let reg = self.local().registered.iter().find(|reg| &reg.id == provider).ok_or_else(|| {
            AgentError::NotFound { what: provider.0.clone() }.for_launch(provider, &params)
        })?;
        if params.resume_native_id.is_some() && !reg.caps.resume {
            return Err(AgentError::Unsupported {
                op: "resume".to_string(),
            });
        }
        if params.fork_from_native_id.is_some() && !reg.caps.fork {
            return Err(AgentError::Unsupported {
                op: "fork".to_string(),
            });
        }
        let _starting = {
            let mut guard = self.lock();
            if guard.closed {
                return Err(AgentError::Rejected {
                    message: "shutdown".to_string(),
                });
            }
            guard.starting += 1;
            Starting(self)
        };
        location::validate_location(&params.location, host).map_err(|err| AgentError::Rejected {
            message: err.to_string(),
        }.for_launch(provider, &params))?;
        let home = self.lock().history_home.clone();
        let mut delegated = remote_child || (parent.is_some() && fork.is_none());
        if let LaunchId::Restored(thread, seq) = &mut launch_id {
            if let Some(home) = &home {
                if crate::events::log_path(home, &thread.0)
                    .is_ok_and(|path| path.with_extension("delegated").is_file())
                {
                    delegated = true;
                    if let Some(saved_parent) = crate::event_replay::load_meta(home, &thread.0)
                        .and_then(|meta| meta.parent)
                    {
                        parent = Some(ThreadId(saved_parent));
                    }
                }
            }
            // Keep the exited session available while the adapter starts.
            let pump = {
                let mut guard = self.lock();
                if let Some(retired) = guard.sessions.iter_mut().find(|session| &session.thread_id == thread) {
                    if !retired.status.is_exited() {
                        return Err(AgentError::Rejected { message: "すでに起動しています".into() });
                    }
                    *seq = (*seq).max(retired.seq);
                    parent = retired.parent.clone().or(parent);
                    delegated |= retired.delegated;
                    retired.pump.take()
                } else {
                    None
                }
            };
            if let Some(pump) = pump {
                let _ = pump.join();
            }
        }
        let prompt_title = fork.as_ref().map(|(title, _)| title.clone())
            .or_else(|| params.initial_prompt.as_deref().and_then(crate::titles::from_prompt));
        let restored = matches!(launch_id, LaunchId::Restored(..));
        let fresh = params.resume_native_id.is_none() && params.fork_from_native_id.is_none();
        if let Some(project) = &mut params.project {
            project.instructions = None;
            project.coordinator &= fresh && !delegated && parent.is_none() && !restored;
        }
        let project = home.as_deref().filter(|_| !params.side_session).and_then(|home| {
            let (mut member, inherited) = project_result("agent_projects.start", start_member(
                self, home, provider, &launch_id, parent.as_ref(), &params, fork.is_some(),
            ))?;
            let delivered = prepare_project(
                home, &mut params, &member, reg.adapter.native_instructions(), fresh,
            );
            let delivery_changed = fresh && delivered != member.delivered;
            if fresh {
                member.delivered = delivered;
            }
            Some((member, delivery_changed, inherited))
        });
        let launch = crate::transfer::WorktreeLaunch::begin(&params);
        let location = params.location.clone();
        let stored = params.clone();
        let (tx, rx) = mpsc::channel();
        let mcp_caller = uuid::Uuid::new_v4().simple().to_string();
        let started = crate::mcp_selection::with_mcp_caller(&mcp_caller, || match &fork {
            Some((title, _)) if provider.0 == "claude" && stored.fork_from_native_id.is_some() => {
                super::claude::start_claude(params, tx, Some(title), None)
            }
            _ => reg.adapter.start(params, tx),
        });
        let live: Arc<dyn Live> = Arc::from(started.map_err(|error| error.for_launch(&reg.id, &stored))?);
        let native_session_id = stored.resume_native_id.clone();
        let (id, retired) = {
            let mut guard = self.lock();
            let (id, seq, resumed_after) = match launch_id {
                LaunchId::New => (next_thread_id(&mut guard), 0, None),
                LaunchId::Reserved(id) => (id, 0, None),
                LaunchId::Restored(id, seq) => (id, seq, Some(seq)),
            };
            let rejection = if guard.closed {
                Some("shutdown")
            } else if find(&guard.sessions, &id)
                .is_some_and(|session| resumed_after.is_none() || !session.status.is_exited())
            {
                Some("すでに起動しています")
            } else {
                None
            };
            if let Some(message) = rejection {
                drop(guard);
                let _ = live.stop();
                return Err(AgentError::Rejected {
                    message: message.into(),
                });
            }
            let retired = guard.sessions.iter().position(|session| session.thread_id == id)
                .map(|index| guard.sessions.remove(index));
            let generation = guard.next_generation;
            guard.next_generation += 1;
            guard.sessions.push(SessionRec {
                thread_id: id.clone(),
                generation,
                mcp_caller,
                provider: provider.clone(),
                parent,
                delegated,
                live,
                params: stored,
                native_session_id,
                status: SessionStatus::Idle,
                pending: BTreeMap::new(),
                prompt_title,
                local_title: None,
                available_commands: None,
                started_at_ms: now_ms(),
                resumed_after,
                location,
                seq,
                cleared_after: 0,
                ring: std::collections::VecDeque::new(),
                pump: None,
            });
            (id, retired)
        };
        drop(retired);
        launch.commit();
        if let Some((home, (member, delivery_changed, inherited))) = home.as_deref().zip(project) {
            let key = ThreadKey::for_runtime(provider.as_str(), &id.0);
            if (!restored || inherited) && member != Member::default() {
                let coordinator = member.project.clone().filter(|_| member.coordinator);
                let saved = agent_projects::update_member(home, &key, |saved| *saved = member);
                if project_result("agent_projects.start", saved).is_some() {
                    if let Some(project) = coordinator {
                        project_result("agent_projects.coordinator", agent_projects::tasks::set_coordinator(home, &project, key));
                    }
                }
            } else if restored && delivery_changed {
                save_delivery(home, &key, member.delivered);
            }
        }
        if let Some(home) = home.filter(|_| delegated) {
            let saved = crate::events::log_path(&home, &id.0).and_then(|path| {
                let dir = path.parent().ok_or("event directory missing")?;
                crate::events::ensure_dir(dir)?;
                crate::events::save_atomic(dir, &path.with_extension("delegated"), b"")
            });
            if let Err(error) = saved {
                crate::dlog::err("events.delegated", &format!("thread={} {error}", id.0));
            }
        }
        let replayed = fork.is_some();
        if let Some((title, history)) = fork {
            for record in history {
                // The inherited Started records delimit processes during replay. The
                // provider's new Started record follows the snapshot.
                if crate::usage_history::inherited_by_fork(&record.event) {
                    deliver_at(&self.local().inner, &id, provider, record.event, record.at_ms);
                }
            }
            deliver(&self.local().inner, &id, provider, AgentEvent::Title { title });
        }
        if replayed {
            let mut guard = self.lock();
            if let Some(session) = guard.sessions.iter_mut().find(|session| session.thread_id == id) {
                session.status = SessionStatus::Idle;
                session.pending.clear();
            }
        }
        // Publish the adapter's queued start events before callers can send the first turn.
        for event in rx.try_iter().take(EVENT_RING) {
            let exited = matches!(event, AgentEvent::Exited { .. });
            deliver(&self.local().inner, &id, provider, event);
            if exited {
                return Ok(id);
            }
        }
        let mut guard = self.lock();
        if let Some(session) = guard.sessions.iter_mut().find(|session| session.thread_id == id) {
            let inner = Arc::clone(&self.local().inner);
            let pump_id = id.clone();
            let provider = provider.clone();
            session.pump = Some(std::thread::spawn(move || pump(inner, pump_id, provider, rx)));
        }
        Ok(id)
    }

    pub fn send(&self, thread_id: &ThreadId, text: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Send { thread: thread_id.clone(), text: text.into() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        let delivery = self.project_delivery(thread_id, &provider, text);
        live.send(delivery.as_ref().and_then(|delivery| delivery.prompt.as_deref()).unwrap_or(text))?;
        if let Some(delivery) = delivery {
            delivery.commit();
        }
        self.record_prompt_title(thread_id, text);
        Ok(())
    }

    pub fn send_prompt(
        &self,
        thread_id: &ThreadId,
        parts: &[crate::agent::prompt::PromptPart],
    ) -> Result<(), AgentError> {
        self.send_prompt_with_options(thread_id, parts, &super::TurnOptions::default())
    }

    pub fn send_prompt_with_options(
        &self,
        thread_id: &ThreadId,
        parts: &[super::PromptPart],
        options: &super::TurnOptions,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SendPrompt { thread: thread_id.clone(), parts: parts.to_vec(), options: options.clone() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if let Some(mode) = &options.permission_mode {
            Self::check_permission_provider(&provider, mode)?;
        }
        let delivery = parts.iter().enumerate().find_map(|(index, part)| match part {
            super::PromptPart::Text(text) => Some((index, text)),
            _ => None,
        }).and_then(|(index, text)| self.project_delivery(thread_id, &provider, text).map(|delivery| (index, delivery)));
        if let Some((index, Some(prompt))) = delivery.as_ref().map(|(index, delivery)| (*index, delivery.prompt.as_ref())) {
            let mut wrapped = parts.to_vec();
            wrapped[index] = super::PromptPart::Text(prompt.clone());
            live.send_prompt_with_options(&wrapped, options)?;
        } else {
            live.send_prompt_with_options(parts, options)?;
        }
        if let Some((_, delivery)) = delivery {
            delivery.commit();
        }
        if let Some(text) = parts.iter().find_map(|part| match part {
            super::prompt::PromptPart::Text(text) if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        }) {
            self.record_prompt_title(thread_id, text);
        }
        if !live.publishes_prompt_attachments() {
            for part in parts {
                if let super::PromptPart::LocalImage { path } = part {
                    deliver(&self.local().inner, thread_id, &provider, AgentEvent::Attachment { path: path.clone() });
                }
            }
        }
        Ok(())
    }

    fn project_delivery(&self, thread: &ThreadId, provider: &ProviderId, text: &str) -> Option<ProjectDelivery> {
        if text.starts_with('/') {
            return None;
        }
        let home = {
            let guard = self.lock();
            if find(&guard.sessions, thread)?.params.side_session {
                return None;
            }
            guard.history_home.clone()?
        };
        let key = ThreadKey::for_runtime(provider.as_str(), &thread.0);
        let member = project_result("agent_projects.send", agent_projects::members(&home))?.remove(&key)?;
        let project = match member.project {
            Some(id) => project_result("agent_projects.send", agent_projects::load(&home, &id))?,
            None => None,
        };
        let (body, delivered) = match project {
            Some(project) => {
                let memory = project_result("agent_projects.memory", memory::load(&home, &project.id))?;
                let delivered = Delivered { memory: memory.revision, ..Delivered::from(&project) };
                let body = match member.delivered {
                    Some(previous) if previous == delivered => return None,
                    Some(previous) if previous.project == delivered.project && previous.revision == delivered.revision => {
                        memory::updates(&memory, previous.memory, &key)
                    }
                    _ => Some(format!(
                        "プロジェクトの指示が変わりました。以下が最新です。\n\n{}",
                        agent_projects::instructions_for(&project, &memory, member.coordinator),
                    )),
                };
                (body, Some(delivered))
            }
            None if member.delivered.is_none() => return None,
            None => (Some("このプロジェクトから外れました。以前のプロジェクトの指示には従わなくてかまいません。".into()), None),
        };
        let prompt = body.map(|body| agent_projects::wrap_prompt(&body, text));
        Some(ProjectDelivery { home, key, prompt, delivered })
    }

    pub fn send_prompt_resuming_delegated(
        &self,
        thread: &ThreadId,
        parts: &[super::PromptPart],
        options: &super::TurnOptions,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SendPromptResumingDelegated { thread: thread.clone(), parts: parts.to_vec(), options: options.clone() });
        match self.send_prompt_with_options(thread, parts, options) {
            Err(AgentError::NotRunning) => {}
            result => return result,
        }
        if !find(&self.lock().sessions, thread).is_some_and(|session| session.delegated) {
            return Err(AgentError::NotRunning);
        }

        // The adapter can stop accepting prompts before the pump applies Exited.
        let (send, receive) = mpsc::channel();
        let watched = thread.clone();
        let subscription = self.subscribe(Arc::new(move |event| {
            if event.thread_id == watched && matches!(event.event, AgentEvent::Exited { .. }) {
                let _ = send.send(());
            }
        }));
        let exited = self.status(thread).is_some_and(SessionStatus::is_exited)
            || receive.recv_timeout(Duration::from_secs(5)).is_ok();
        self.unsubscribe(subscription);
        if !exited {
            return Err(AgentError::NotRunning);
        }
        self.resume_delegated(thread, options)?;
        self.send_prompt_with_options(thread, parts, options)
    }

    fn record_prompt_title(&self, thread_id: &ThreadId, text: &str) {
        let Some(title) = crate::titles::from_prompt(text) else { return };
        let mut guard = self.lock();
        if let Some(session) = guard.sessions.iter_mut().find(|session| {
            &session.thread_id == thread_id
                && session.prompt_title.is_none()
                && session.params.resume_native_id.is_none()
                && session.params.fork_from_native_id.is_none()
        }) {
            session.prompt_title = Some(title);
        }
    }

    pub fn retry_approval_review(
        &self, thread_id: &ThreadId, review: &crate::session::ApprovalReview,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::RetryApprovalReview { thread: thread_id.clone(), review: review.clone() });
        self.running(thread_id)?.retry_approval_review(review)
    }

    pub fn set_goal(&self, thread_id: &ThreadId, objective: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SetGoal { thread: thread_id.clone(), objective: objective.into() });
        self.running(thread_id)?.set_goal(objective)
    }

    pub fn pause_goal(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::PauseGoal { thread: thread_id.clone() });
        self.running(thread_id)?.pause_goal()
    }

    pub fn resume_goal(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ResumeGoal { thread: thread_id.clone() });
        self.running(thread_id)?.resume_goal()
    }

    pub fn clear_goal(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ClearGoal { thread: thread_id.clone() });
        self.running(thread_id)?.clear_goal()
    }

    pub fn mcp_status(&self, thread: &ThreadId) -> Result<Vec<super::McpServerStatus>, AgentError> {
        resident_call!(self, SupervisorCall::McpStatus { thread: thread.clone() });
        self.running(thread)?.mcp_status()
    }

    pub fn reconnect_mcp(&self, thread: &ThreadId, name: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ReconnectMcp { thread: thread.clone(), name: name.into() });
        self.running(thread)?.reconnect_mcp(name)
    }

    pub fn authenticate_mcp(&self, thread: &ThreadId, name: &str) -> Result<Option<String>, AgentError> {
        resident_call!(self, SupervisorCall::AuthenticateMcp { thread: thread.clone(), name: name.into() });
        self.running(thread)?.authenticate_mcp(name)
    }

    pub fn compact(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Compact { thread: thread_id.clone() });
        self.running(thread_id)?.compact()
    }

    pub fn compact_automatically(
        &self, thread_id: &ThreadId, used_percent: f64, threshold_percent: u8,
    ) -> Result<bool, AgentError> {
        resident_call!(self, SupervisorCall::CompactAutomatically { thread: thread_id.clone(), used_percent, threshold_percent });
        let (provider, live) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            if session.status != SessionStatus::Idle {
                return Ok(false);
            }
            (session.provider.clone(), Arc::clone(&session.live))
        };
        live.compact()?;
        deliver(&self.local().inner, thread_id, &provider, AgentEvent::AutoCompactionStarted {
            used_percent, threshold_percent,
        });
        Ok(true)
    }

    /// Returns the event cursor when compaction started. Start errors appear in the transcript.
    pub fn compact_after_cache_expiry(
        &self, thread_id: &ThreadId, idle_cutoff_ms: u64,
    ) -> Result<Option<u64>, AgentError> {
        resident_call!(self, SupervisorCall::CompactAfterCacheExpiry { thread: thread_id.clone(), idle_cutoff_ms });
        let (live, provider, seq) = {
            let mut guard = self.lock();
            let session = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            // The UI can still be showing the old turn when the queue releases the next prompt.
            if session.status != SessionStatus::Idle || session.ring.iter().rev()
                .take_while(|event| event.at_ms >= idle_cutoff_ms)
                .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. }))
            {
                return Ok(None);
            }
            session.status = SessionStatus::Running;
            (Arc::clone(&session.live), session.provider.clone(), session.seq)
        };
        deliver(&self.local().inner, thread_id, &provider, AgentEvent::CacheCompactionStarted);
        if let Err(error) = live.compact() {
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::Error {
                message: format!("圧縮できませんでした（{error}）"),
                fatal: false,
            });
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::Status {
                status: super::RunStatus::Idle,
            });
            return Ok(None);
        }
        Ok(Some(seq))
    }

    pub fn revert(&self, thread_id: &ThreadId, before_turn_id: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Revert { thread: thread_id.clone(), before_turn_id: before_turn_id.into() });
        let (provider, mut params, native_id, title, old_live, mcp_caller, home) = {
            let guard = self.lock();
            if guard.closed {
                return Err(AgentError::NotRunning);
            }
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            if !matches!(session.status, SessionStatus::Idle | SessionStatus::Exited { .. }) {
                return Err(AgentError::Rejected { message: "応答が終わってから巻き戻してください".into() });
            }
            (session.provider.clone(), session.params.clone(), session.native_session_id.clone(),
                session.prompt_title.clone(), Arc::clone(&session.live), session.mcp_caller.clone(), guard.history_home.clone())
        };
        let started = std::time::Instant::now();
        if provider.0 == "claude" {
            let native_id = native_id.ok_or_else(|| AgentError::Rejected { message: "会話 ID がありません".into() })?;
            let (tx, rx) = mpsc::channel();
            let title = title.or_else(|| crate::event_replay::replay(&crate::sys::home_dir(), &thread_id.0).ok()?.title);
            params.project = None;
            let project = home.as_deref().and_then(|home| {
                prepare_replacement_project(home, &mut params, &provider, thread_id, true)
            });
            let (live, fresh) = crate::mcp_selection::with_mcp_caller(&mcp_caller, ||
                super::claude::rewind_claude(params, &native_id, title.as_deref().unwrap_or("無題"), tx)
            )?;
            let native_session_id = live.native_session_id();
            old_live.stop()?;
            let old_pump = self.lock().sessions.iter_mut()
                .find(|session| &session.thread_id == thread_id).and_then(|session| session.pump.take());
            if let Some(pump) = old_pump {
                let _ = pump.join();
            }
            {
                let mut guard = self.lock();
                if guard.closed {
                    drop(guard);
                    let _ = live.stop();
                    return Err(AgentError::NotRunning);
                }
                let session = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id)
                    .ok_or_else(|| AgentError::NotFound { what: thread_id.0.clone() })?;
                session.live = Arc::from(live);
                session.available_commands = None;
                session.status = SessionStatus::Idle;
                session.pending.clear();
            }
            if let Some((home, key, delivered)) = project.filter(|_| fresh) {
                save_delivery(home, &key, delivered);
            }
            if let Some(title) = title {
                deliver(&self.local().inner, thread_id, &provider, AgentEvent::Title { title });
            }
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::TurnReverted {
                before_turn_id: before_turn_id.into(), native_session_id,
            });
            let mut guard = self.lock();
            if let Some(session) = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
                let inner = Arc::clone(&self.local().inner);
                let id = thread_id.clone();
                let provider = provider.clone();
                session.pump = Some(std::thread::spawn(move || pump(inner, id, provider, rx)));
            }
        } else {
            old_live.revert(before_turn_id)?;
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::TurnReverted {
                before_turn_id: before_turn_id.into(), native_session_id: None,
            });
        }
        crate::dlog::kv("agent.revert", &[
            ("thread", &thread_id.0), ("provider", &provider.0),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        Ok(())
    }

    pub fn set_name(&self, thread_id: &ThreadId, name: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SetName { thread: thread_id.clone(), name: name.into() });
        if name.trim().is_empty() {
            return Err(AgentError::Rejected { message: "タイトルを入力してください".into() });
        }
        let (provider, live) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            let live = (!session.status.is_exited()).then(|| Arc::clone(&session.live));
            (session.provider.clone(), live)
        };
        let local = match live.map(|live| live.set_name(name)) {
            Some(Ok(())) => None,
            None | Some(Err(AgentError::Unsupported { .. } | AgentError::NotRunning)) => Some(name.to_owned()),
            Some(Err(error)) => return Err(error),
        };
        if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
            session.local_title = local;
        }
        // Publish through the history subscriber so both replay and remote clients see the title.
        deliver(&self.local().inner, thread_id, &provider, AgentEvent::Title { title: name.to_owned() });
        Ok(())
    }

    pub fn set_permission_mode(&self, thread_id: &ThreadId, mode: &PermissionMode) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SetPermissionMode { thread: thread_id.clone(), mode: mode.clone() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        Self::check_permission_provider(&provider, mode)?;
        live.set_permission_mode(mode)?;
        if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
            session.params.permission_mode = mode.clone();
        }
        Ok(())
    }

    /// Stop the idle process, then copy the conversation. The CLI has finished writing its record
    /// once it exits, so a slow history save does not hold up the switch: the next start joins it.
    pub fn switch_account(
        &self, base: &Path, thread_id: &ThreadId, conversation: Conversation<'_>,
        current: Option<&str>, profile: Option<String>,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SwitchAccount { base: base.into(), thread: thread_id.clone(), provider: conversation.provider.into(), location: conversation.location.clone(), cwd: conversation.cwd.into(), native_id: conversation.native_id.into(), current: current.map(str::to_owned), profile });
        let live = {
            let guard = self.lock();
            find(&guard.sessions, thread_id).map(|session| Arc::clone(&session.live))
        };
        if let Some(live) = live {
            let stop = crate::dlog::slow("account.switch.stop");
            live.stop()?;
            drop(stop);
            let pump = self.lock().sessions.iter_mut()
                .find(|session| &session.thread_id == thread_id).and_then(|session| session.pump.take());
            if let Some(pump) = pump {
                let _drain = crate::dlog::slow("account.switch.drain");
                let deadline = Instant::now() + Duration::from_secs(1);
                while !pump.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if pump.is_finished() {
                    let _ = pump.join();
                } else if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
                    session.pump = Some(pump);
                }
            }
        }
        account_transfer::copy_conversation(
            &crate::sys::home_dir(), &conversation, current, profile.as_deref(),
        ).map_err(|message| AgentError::Io { message })?;
        let mut meta = event_replay::load_meta(base, &thread_id.0)
            .ok_or_else(|| AgentError::Io { message: "会話の履歴を読めません".into() })?;
        let previous = std::mem::replace(&mut meta.account_profile, profile.clone());
        let remember = |profile: &Option<String>| {
            if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
                session.params.account_profile.clone_from(profile);
            }
        };
        // Events still being saved copy the account from the session, so change it before the record.
        remember(&profile);
        event_replay::save_meta(base, &meta).map_err(|message| {
            remember(&previous);
            AgentError::Io { message }
        })?;
        Ok(())
    }

    /// Read the current caller binding and permission together from the execution owner.
    pub fn thread_for_mcp_caller(&self, key: &str) -> Result<Option<(ThreadId, PermissionMode)>, AgentError> {
        resident_call!(self, SupervisorCall::ThreadForMcpCaller { key: key.into() });
        Ok(self.lock().sessions.iter().find(|session| session.mcp_caller == key)
            .map(|session| (session.thread_id.clone(), session.params.permission_mode.clone())))
    }

    pub fn mcp_caller(&self, thread: &ThreadId) -> Option<String> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread).map(|entry| entry.mcp_caller.clone());
        }
        self.lock().sessions.iter().find(|session| &session.thread_id == thread)
            .map(|session| session.mcp_caller.clone())
    }

    pub fn start_meta(&self, thread_id: &ThreadId) -> Option<(ProviderId, StartParams, Option<String>)> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map(rpc::DisplayThread::start_meta);
        }
        let guard = self.lock();
        guard.sessions.iter().find(|session| &session.thread_id == thread_id).map(|session| {
            (
                session.provider.clone(),
                session.params.clone(),
                session.native_session_id.clone(),
            )
        })
    }

    pub fn answer_input(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        answers: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::AnswerInput { thread: thread_id.clone(), approval_id: approval_id.into(), answers: answers.clone() });
        self.running(thread_id)?.answer_input(approval_id, answers)
    }

    /// 同じスレッドで新しいプロバイダセッションを始める。ログファイルは消さない。
    pub fn clear(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Clear { thread: thread_id.clone() });
        let (provider, mut params, previous, old_live, mcp_caller, home) = {
            let guard = self.lock();
            if guard.closed {
                return Err(AgentError::Rejected {
                    message: "shutdown".to_string(),
                });
            }
            let session = guard
                .sessions
                .iter()
                .find(|session| &session.thread_id == thread_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: thread_id.0.clone(),
                })?;
            let provider = session.provider.clone();
            let mut params = session.params.clone();
            params.project = None;
            params.initial_prompt = None;
            params.resume_native_id = None;
            params.fork_from_native_id = None;
            let old_live = Arc::clone(&session.live);
            (provider, params, session.native_session_id.clone(), old_live, session.mcp_caller.clone(), guard.history_home.clone())
        };
        old_live.stop()?;
        let old_pump = self.lock().sessions.iter_mut()
            .find(|session| &session.thread_id == thread_id).and_then(|session| session.pump.take());
        if let Some(handle) = old_pump {
            let _ = handle.join();
        }
        let _previous = previous.as_deref().map(|id| super::session_lease::SessionLease::acquire(
            &provider.0, &params.location, id, true,
        )).transpose()?;
        let reg = self.local()
            .registered
            .iter()
            .find(|reg| reg.id == provider)
            .ok_or_else(|| AgentError::NotFound {
                what: provider.0.clone(),
            })?;
        let project = home.as_deref().and_then(|home| {
            prepare_replacement_project(home, &mut params, &provider, thread_id, reg.adapter.native_instructions())
        });
        let (tx, rx) = mpsc::channel();
        let location = params.location.clone();
        let stored = params.clone();
        let started = crate::mcp_selection::with_mcp_caller(&mcp_caller, || reg.adapter.start(params, tx));
        let live: Arc<dyn Live> = Arc::from(started.map_err(|error| error.for_launch(&reg.id, &stored))?);
        {
            let mut guard = self.lock();
            if guard.closed {
                drop(guard);
                let _ = live.stop();
                return Err(AgentError::Rejected {
                    message: "shutdown".to_string(),
                });
            }
            let Some(session) = guard
                .sessions
                .iter_mut()
                .find(|session| &session.thread_id == thread_id)
            else {
                drop(guard);
                let _ = live.stop();
                return Err(AgentError::NotFound {
                    what: thread_id.0.clone(),
                });
            };
            session.live = live;
            session.available_commands = None;
            session.params = stored;
            session.native_session_id = None;
            session.status = SessionStatus::Idle;
            session.pending.clear();
            session.started_at_ms = now_ms();
            session.location = location;
            session.cleared_after = session.seq;
            session.ring.clear();
        }
        if let Some((home, key, delivered)) = project {
            save_delivery(home, &key, delivered);
        }
        let mut guard = self.lock();
        if let Some(session) = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
            let inner = Arc::clone(&self.local().inner);
            let pump_id = thread_id.clone();
            session.pump = Some(std::thread::spawn(move || pump(inner, pump_id, provider, rx)));
        }
        Ok(())
    }

    /// Decide how a queued prompt may advance using the current execution state.
    pub fn act_on_queued_turn(
        &self, thread: &ThreadId, action: QueuedTurnAction, parts: &[super::PromptPart],
    ) -> Result<QueuedTurnOutcome, AgentError> {
        resident_call!(self, SupervisorCall::ActOnQueuedTurn { thread: thread.clone(), action, parts: parts.to_vec() });
        use QueuedTurnOutcome as Outcome;

        let is_busy = |status| matches!(status, SessionStatus::Running | SessionStatus::WaitingApproval);
        let caps = {
            let guard = self.lock();
            let Some(session) = find(&guard.sessions, thread).filter(|session| !session.status.is_exited()) else {
                return Ok(Outcome::Inactive);
            };
            if !is_busy(session.status) {
                return Ok(Outcome::Idle);
            }
            self.caps(&session.provider)?
        };
        let result = match action {
            QueuedTurnAction::Wait => return Ok(Outcome::Deferred),
            QueuedTurnAction::SendWhileBusy if caps.steer => {
                self.steer_prompt(thread, parts).map(|()| Outcome::Steered)
            }
            QueuedTurnAction::SendWhileBusy if caps.mid_turn_prompt => return Ok(Outcome::SendWhileBusy),
            QueuedTurnAction::SendWhileBusy => return Ok(Outcome::Deferred),
            QueuedTurnAction::Interrupt => self.interrupt(thread).map(|()| Outcome::Interrupted),
        };
        match result {
            Err(AgentError::NotRunning) => match self.status(thread) {
                Some(SessionStatus::Idle) => Ok(Outcome::Idle),
                Some(SessionStatus::Exited { .. }) | None => Ok(Outcome::Inactive),
                _ => result,
            },
            result => result,
        }
    }

    pub fn steer(&self, thread_id: &ThreadId, text: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Steer { thread: thread_id.clone(), text: text.into() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if !self.caps(&provider)?.steer {
            return Err(AgentError::Unsupported {
                op: "steer".to_string(),
            });
        }
        live.steer(text)
    }

    pub fn steer_prompt(&self, thread_id: &ThreadId, parts: &[super::PromptPart]) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SteerPrompt { thread: thread_id.clone(), parts: parts.to_vec() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if !self.caps(&provider)?.steer {
            return Err(AgentError::Unsupported { op: "steer".into() });
        }
        live.steer_prompt(parts)?;
        for part in parts {
            if let super::PromptPart::LocalImage { path } = part {
                deliver(&self.local().inner, thread_id, &provider, AgentEvent::Attachment { path: path.clone() });
            }
        }
        Ok(())
    }

    pub fn interrupt(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Interrupt { thread: thread_id.clone() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if !self.caps(&provider)?.interrupt {
            return Err(AgentError::Unsupported {
                op: "interrupt".to_string(),
            });
        }
        live.interrupt_thread(thread_id)
    }

    pub fn approve(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Approve { thread: thread_id.clone(), approval_id: approval_id.into(), decision });
        let (provider, live) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            if session.status.is_exited() {
                return Err(AgentError::NotRunning);
            }
            if !session.pending.contains_key(approval_id) {
                return Err(AgentError::NotFound {
                    what: approval_id.to_string(),
                });
            }
            (session.provider.clone(), Arc::clone(&session.live))
        };
        if !self.caps(&provider)?.approvals {
            return Err(AgentError::Unsupported {
                op: "approve".to_string(),
            });
        }
        live.respond(approval_id, decision)
    }

    pub fn stop(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Stop { thread: thread_id.clone() });
        let live = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            Arc::clone(&session.live)
        };
        live.stop()
    }

    /// 待機のまま `idle_ms` 以上動きのないスレッドのプロセスを止め、止めたスレッドを返す。
    /// `keep` のスレッド、承認待ちのあるスレッド、動いている子を持つスレッドは止めない。
    pub fn hibernate_idle(&self, now_ms: Timestamp, idle_ms: u64, keep: &[ThreadId]) -> Result<Vec<ThreadId>, AgentError> {
        resident_call!(self, SupervisorCall::HibernateIdle { now_ms, idle_ms, keep: keep.to_vec() });
        let targets: Vec<(ThreadId, Arc<dyn Live>)> = {
            let guard = self.lock();
            guard.sessions.iter()
                .filter(|session| {
                    let last = session.ring.back().map_or(0, |event| event.at_ms).max(session.started_at_ms);
                    session.status == SessionStatus::Idle
                        && session.pending.is_empty()
                        && session.parent.is_none()
                        && now_ms.saturating_sub(last) >= idle_ms
                        && !keep.contains(&session.thread_id)
                        && !guard.sessions.iter().any(|child| {
                            child.parent.as_ref() == Some(&session.thread_id) && !child.status.is_exited()
                        })
                })
                .map(|session| (session.thread_id.clone(), Arc::clone(&session.live)))
                .collect()
        };
        Ok(targets.into_iter()
            .filter(|(_, live)| live.stop().is_ok())
            .map(|(thread, _)| thread)
            .collect())
    }

    pub fn forget(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Forget { thread: thread_id.clone() });
        let (live, handle) = {
            let mut guard = self.lock();
            let idx = guard
                .sessions
                .iter()
                .position(|session| &session.thread_id == thread_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: thread_id.0.clone(),
                })?;
            let session = guard.sessions.remove(idx);
            (session.live, session.pump)
        };
        let _ = live.stop();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        Ok(())
    }

    pub fn providers(&self) -> Vec<ProviderInfo> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.providers.clone();
        }
        self.local().registered
            .iter()
            .map(|reg| ProviderInfo {
                id: reg.id.clone(),
                capabilities: reg.caps,
                availability: reg.adapter.probe(),
            })
            .collect()
    }

    pub fn agent_processes(&self) -> Vec<crate::resources::AgentProcess> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.agent_processes.clone();
        }
        self.lock().sessions.iter().filter_map(SessionRec::process).collect()
    }

    pub fn list_current(&self) -> Result<Vec<ThreadInfo>, AgentError> {
        resident_call!(self, SupervisorCall::List);
        Ok(self.list())
    }

    pub fn list(&self) -> Vec<ThreadInfo> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.threads.iter().map(|entry| entry.info.clone()).collect();
        }
        self.lock().sessions.iter().map(SessionRec::info).collect()
    }

    fn snapshot(&self, probe_providers: bool) -> rpc::Snapshot {
        let providers = if probe_providers { self.providers() } else { Vec::new() };
        let limit_probe_providers = self.limit_probe_providers();
        let guard = self.lock();
        rpc::Snapshot {
            threads: guard.sessions.iter().map(|session| rpc::DisplayThread {
                info: session.info(),
                params: session.params.clone(),
                generation: session.generation,
                mcp_caller: session.mcp_caller.clone(),
                pending_requests: session.pending_requests(),
                latest_limit: session.latest_limit(),
            }).collect(),
            providers,
            usage: guard.usage.clone(),
            agent_processes: guard.sessions.iter().filter_map(SessionRec::process).collect(),
            limit_probe_providers,
        }
    }

    /// Keep the event tail from the start of a desktop server generation.
    pub fn enable_subscription_journal(&self) {
        if let Backend::Local(_) = self.backend.as_ref() {
            self.lock().event_journal.get_or_insert_with(rpc::EventJournal::new);
        }
    }

    fn subscription_events(&self, after: Option<rpc::EventCursor>) -> rpc::SubscriptionWindow {
        self.lock().event_journal.get_or_insert_with(rpc::EventJournal::new).window(after)
    }

    pub fn has_active_work(&self) -> bool {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.call(SupervisorCall::HasActiveWork).unwrap_or(true);
        }
        let guard = self.lock();
        guard.starting != 0 || guard.sessions.iter().any(|session| {
            !session.status.is_exited() && (session.status != SessionStatus::Idle
                || !session.pending.is_empty() || session.live.has_active_work())
        })
    }

    pub fn pending_ids(&self, thread_id: &ThreadId) -> Result<Option<BTreeSet<String>>, AgentError> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return Ok(resident.state().snapshot.thread(thread_id).filter(|entry| !entry.info.status.is_exited()).map(|entry| entry.pending_requests.iter().map(|request| request.id.clone()).collect()));
        }
        self.pending_ids_current(thread_id)
    }

    pub fn pending_ids_current(&self, thread: &ThreadId) -> Result<Option<BTreeSet<String>>, AgentError> {
        self.history_state(thread).map(|state| state.map(|(pending, _)| pending))
    }

    pub fn status_current(&self, thread: &ThreadId) -> Result<Option<SessionStatus>, AgentError> {
        resident_call!(self, SupervisorCall::Status { thread: thread.clone() });
        Ok(self.status(thread))
    }

    pub fn start_meta_current(&self, thread: &ThreadId) -> Result<Option<(ProviderId, StartParams, Option<String>)>, AgentError> {
        resident_call!(self, SupervisorCall::StartMeta { thread: thread.clone() });
        Ok(self.start_meta(thread))
    }

    pub(crate) fn history_state(&self, thread_id: &ThreadId) -> Result<Option<(BTreeSet<String>, Option<u64>)>, AgentError> {
        resident_call!(self, SupervisorCall::HistoryState { thread: thread_id.clone() });
        let guard = self.lock();
        Ok(find(&guard.sessions, thread_id).filter(|session| !session.status.is_exited())
            .map(|session| (session.pending.keys().cloned().collect(), session.resumed_after)))
    }

    pub fn pending_requests(&self, thread_id: &ThreadId) -> Vec<super::ApprovalRequest> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map_or_else(Vec::new, |entry| entry.pending_requests.clone());
        }
        let guard = self.lock();
        find(&guard.sessions, thread_id).map_or_else(Vec::new, SessionRec::pending_requests)
    }

    pub fn status(&self, thread_id: &ThreadId) -> Option<SessionStatus> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map(|entry| entry.info.status);
        }
        find(&self.lock().sessions, thread_id).map(|session| session.status)
    }

    // Execution cursors are queried from the owner, even when a display snapshot is available.
    pub fn last_event_seq(&self, thread_id: &ThreadId) -> Result<Option<u64>, AgentError> {
        resident_call!(self, SupervisorCall::LastEventSeq { thread: thread_id.clone() });
        Ok(find(&self.lock().sessions, thread_id).map(|session| session.seq))
    }

    pub fn session_generation_current(&self, thread: &ThreadId) -> Result<Option<u64>, AgentError> {
        resident_call!(self, SupervisorCall::SessionGeneration { thread: thread.clone() });
        Ok(self.session_generation(thread))
    }

    pub fn session_generation(&self, thread_id: &ThreadId) -> Option<u64> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map(|entry| entry.generation);
        }
        find(&self.lock().sessions, thread_id).map(|session| session.generation)
    }

    pub(crate) fn subscribe_to_history(&self, base: std::path::PathBuf) {
        self.lock().history_home = Some(base.clone());
        let inner = Arc::downgrade(&self.local().inner);
        self.subscribe(Arc::new(move |event| {
            let id = &event.thread_id;
            let (hint, hide_empty, launch_permission) = inner.upgrade().and_then(|inner| {
                let guard = lock_of(&inner);
                let session = find(&guard.sessions, id)?;
                let hide_empty = session.params.resume_native_id.is_none()
                    && session.params.fork_from_native_id.is_none()
                    && session.resumed_after.is_none();
                let launch_permission = match (session.provider.as_str(), &session.params.permission_mode) {
                    ("claude", mode @ PermissionMode::Auto) | ("codex", mode @ PermissionMode::AutoReview) => {
                        Some((session.provider.clone(), mode.clone()))
                    }
                    ("codex", PermissionMode::FullAccess) if hide_empty => {
                        Some((session.provider.clone(), PermissionMode::FullAccess))
                    }
                    _ => None,
                };
                Some((crate::event_replay::MetaHint {
                    side_session: session.params.side_session,
                    account_profile: session.params.account_profile.clone(),
                    agent: session.provider.0.clone(),
                    cwd: Some(session.params.cwd.to_string_lossy().into_owned()),
                    model: session.params.model.clone(),
                    native_session_id: session.native_session_id.clone(),
                    location: Some(session.params.location.clone()),
                    parent: session.parent.as_ref().map(|parent| parent.0.clone()),
                    title: session.prompt_title.clone(),
                }, hide_empty, launch_permission))
            }).map(|(hint, hide_empty, mode)| (Some(hint), hide_empty, mode)).unwrap_or((None, false, None));
            if let Some((provider, mode)) = launch_permission.filter(|_| matches!(event.event, AgentEvent::Started { .. })) {
                if let Err(error) = crate::threads::remember_launch_permission(&base, id, provider.as_str(), mode, event.at_ms) {
                    crate::dlog::err("thread.permission", &format!("thread={} {error}", id.0));
                }
            }
            if let Err(error) = crate::event_replay::persist(&base, event, hint.as_ref()) {
                crate::dlog::err("events.persist", &format!("thread={} {error}", id.0));
            }
            if hide_empty && matches!(event.event, AgentEvent::Exited { .. }) {
                crate::event_replay::hide_if_no_prompt(&base, &id.0);
            }
        }));
    }

    pub fn events_since(&self, thread_id: &ThreadId, seq: u64) -> Result<EventWindow, AgentError> {
        resident_call!(self, SupervisorCall::EventsSince { thread: thread_id.clone(), seq });
        self.event_window(thread_id, seq, false)
    }

    /// A display replay needs the current window when its cursor belongs to a replaced history.
    pub fn events_for_replay(&self, thread_id: &ThreadId, seq: u64) -> Result<EventWindow, AgentError> {
        resident_call!(self, SupervisorCall::EventsForReplay { thread: thread_id.clone(), seq });
        self.event_window(thread_id, seq, true)
    }

    fn event_window(
        &self, thread_id: &ThreadId, seq: u64, reset_stale_cursor: bool,
    ) -> Result<EventWindow, AgentError> {
        let guard = self.lock();
        let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
            what: thread_id.0.clone(),
        })?;
        let reset = reset_stale_cursor && (seq > session.seq || (seq != 0 && seq <= session.cleared_after));
        let start = if reset {
            session.cleared_after
        } else {
            seq.max(session.cleared_after)
        };
        let oldest = session.ring.front().map(|event| event.seq);
        let truncated = reset || oldest.is_some_and(|seq| seq > start.saturating_add(1));
        let skip = oldest.map_or(0, |first| {
            start.saturating_add(1).saturating_sub(first).min(session.ring.len() as u64) as usize
        });
        let events = session.ring.range(skip..).cloned().collect();
        Ok(EventWindow { events, truncated })
    }

    pub fn subscribe(&self, callback: Arc<dyn Fn(&ThreadEvent) + Send + Sync>) -> SubscriptionId {
        self.subscribe_with_gap(callback, Arc::new(|_| {}))
    }

    pub fn subscribe_with_gap(
        &self, callback: EventSubscriber, on_gap: Arc<dyn Fn(SubscriptionGap) + Send + Sync>,
    ) -> SubscriptionId {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.subscribe(Arc::new(move |notice| match notice {
                resident::Notice::Event(record) => callback(&record.event),
                resident::Notice::Gap(gap) => on_gap(*gap),
                resident::Notice::History(_) => {}
            }));
        }
        let mut guard = self.lock();
        guard.next_sub = guard.next_sub.wrapping_add(1);
        let id = SubscriptionId(guard.next_sub);
        guard.subscribers.push((id, callback));
        id
    }

    pub fn subscribe_history_changes(
        &self, callback: impl Fn(crate::watch::OwnedChanges) + Send + Sync + 'static,
    ) -> Option<SubscriptionId> {
        let Backend::Resident(resident) = self.backend.as_ref() else { return None };
        Some(resident.subscribe(Arc::new(move |notice| {
            if let resident::Notice::History(changes) = notice {
                callback(changes.clone());
            }
        })))
    }

    pub fn unsubscribe(&self, id: SubscriptionId) {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.unsubscribe(id);
        }
        self.lock().subscribers.retain(|(existing, _)| *existing != id);
    }

    pub fn latest_thread_limit(&self, id: &ThreadId) -> Option<UsageState> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(id).and_then(|entry| entry.latest_limit.clone());
        }
        let guard = self.lock();
        find(&guard.sessions, id).and_then(SessionRec::latest_limit)
    }

    pub fn usage(&self) -> Vec<(ProviderId, Option<String>, UsageState)> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.usage.clone();
        }
        self.lock().usage.clone()
    }

    /// Session-only limits arrive via RateLimits events.
    pub fn limit_events(&self) -> LimitEvents {
        let (tx, rx) = mpsc::channel();
        if let Backend::Resident(resident) = self.backend.as_ref() {
            let subscription = resident.subscribe(Arc::new(move |notice| {
                if let resident::Notice::Event(record) = notice {
                    if let Some(limit) = &record.limit {
                        let _ = tx.send(limit.clone());
                    }
                }
            }));
            return LimitEvents { receiver: rx, subscription, supervisor: self.downgrade() };
        }
        let events = Arc::downgrade(&self.local().inner);
        let subscription = self.subscribe(Arc::new(move |event| {
            if !matches!(event.event, AgentEvent::TurnCompleted { .. } | AgentEvent::RateLimits { .. }) {
                return;
            }
            let Some(inner) = events.upgrade() else { return };
            let update = find(&lock_of(&inner).sessions, &event.thread_id)
                .and_then(|session| session.limit_event(event));
            if let Some(update) = update {
                let _ = tx.send(update);
            }
        }));
        LimitEvents { receiver: rx, subscription, supervisor: self.downgrade() }
    }

    pub fn limit_probe_providers(&self) -> Vec<ProviderId> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.limit_probe_providers.clone();
        }
        self.local().registered.iter().filter(|reg| {
            matches!(
                provider_login::from_name(reg.id.as_str()),
                Some(ProviderLogin::Claude | ProviderLogin::Codex | ProviderLogin::Agy | ProviderLogin::OpenCode | ProviderLogin::Cursor | ProviderLogin::Grok)
            )
        }).map(|reg| reg.id.clone()).collect()
    }

    pub(crate) fn is_closed(&self) -> bool {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().closed;
        }
        self.lock().closed
    }

    pub fn shutdown(&self) {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.shutdown();
        }
        let (lives, handles) = {
            let mut guard = self.lock();
            guard.closed = true;
            let lives: Vec<_> = guard
                .sessions
                .iter()
                .map(|session| Arc::clone(&session.live))
                .collect();
            let handles: Vec<_> = guard.sessions.iter_mut().filter_map(|session| session.pump.take()).collect();
            (lives, handles)
        };
        for live in &lives {
            let _ = live.stop();
        }
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn running(&self, thread_id: &ThreadId) -> Result<Arc<dyn Live>, AgentError> {
        Ok(self.running_with_provider(thread_id)?.1)
    }

    fn running_with_provider(
        &self,
        thread_id: &ThreadId,
    ) -> Result<(ProviderId, Arc<dyn Live>), AgentError> {
        let guard = self.lock();
        let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
            what: thread_id.0.clone(),
        })?;
        if session.status.is_exited() {
            return Err(AgentError::NotRunning);
        }
        Ok((session.provider.clone(), Arc::clone(&session.live)))
    }

    pub fn provider_capabilities(&self, provider: &ProviderId) -> Option<Capabilities> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.providers.iter().find(|info| &info.id == provider).map(|info| info.capabilities);
        }
        self.caps(provider).ok()
    }

    pub fn thread_capabilities(&self, thread_id: &ThreadId) -> Option<Capabilities> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return { let state = resident.state(); let entry = state.snapshot.thread(thread_id)?; state.snapshot.providers.iter().find(|info| info.id == entry.info.provider).map(|info| info.capabilities) };
        }
        let guard = self.lock();
        let session = find(&guard.sessions, thread_id)?;
        self.provider_capabilities(&session.provider)
    }

    fn caps(&self, provider: &ProviderId) -> Result<Capabilities, AgentError> {
        self.local().registered
            .iter()
            .find(|reg| &reg.id == provider)
            .map(|reg| reg.caps)
            .ok_or_else(|| AgentError::NotFound {
                what: provider.0.clone(),
            })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.local().inner.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if self.owner {
            self.shutdown();
        }
    }
}

fn resume_session(session: &Session) -> Session {
    Session { turns: Vec::new(), ..session.clone() }
}

fn find<'a>(sessions: &'a [SessionRec], thread_id: &ThreadId) -> Option<&'a SessionRec> {
    sessions.iter().find(|session| &session.thread_id == thread_id)
}

pub fn probe_limit_at(location: &Location, provider: &ProviderId, account: Option<&str>) -> Result<Option<UsageState>, &'static str> {
    let started = Instant::now();
    let Some(kind @ (ProviderLogin::Claude | ProviderLogin::Codex | ProviderLogin::Agy | ProviderLogin::OpenCode | ProviderLogin::Cursor | ProviderLogin::Grok)) =
        provider_login::from_name(provider.as_str())
    else {
        return Ok(None);
    };
    let command = provider_login::login_cmd(kind);
    let program = match location {
        Location::Native => Ok([command.program.as_str(), command.official_name]
            .into_iter()
            .find(|program| crate::sys::has_bin(program))
            .map(str::to_owned)),
        Location::Wsl { distro } => location::program_in_distro(distro, command.official_name),
    };
    let result = match program {
        Ok(Some(program)) => {
            let snapshot = match kind {
                ProviderLogin::Claude => super::claude::probe_rate_limits(location, account),
                ProviderLogin::Codex => super::codex::probe_rate_limits(location, account),
                ProviderLogin::Agy => probe_agy_limits(location, program).map(Some),
                ProviderLogin::OpenCode => super::limit_probe::opencode_go(location),
                ProviderLogin::Cursor => super::limit_probe::cursor(location),
                ProviderLogin::Grok => super::grok::probe_rate_limits(location),
                _ => Ok(None),
            };
            match snapshot {
                Ok(Some(snapshot)) if !snapshot.windows.is_empty() => {
                    Ok(Some(UsageState::Known { snapshot, at_ms: now_ms() }))
                }
                Err(super::limit_probe::NOT_SIGNED_IN) => Ok(None),
                Ok(_) => Err("rate_output_missing"),
                Err(reason) => Err(reason),
            }
        }
        Ok(None) => Ok(None),
        Err(_) => Err("install_probe_failed"),
    };
    let outcome = match result {
        Ok(Some(_)) => "known",
        Ok(None) => "not_installed",
        Err(reason) => reason,
    };
    let place = match location {
        Location::Native => "native",
        Location::Wsl { distro } => distro,
    };
    crate::dlog::kv("agent.usage.probe", &[
        ("location", place),
        ("provider", provider.as_str()),
        ("account", if account.is_some() { "profile" } else { "default" }),
        ("result", outcome),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    result
}

fn probe_agy_limits(location: &Location, program: String) -> Result<RateLimitSnapshot, &'static str> {
    let spec = location::CommandSpec {
        program,
        args: vec!["-p".into(), "/usage".into()],
        cwd: matches!(location, Location::Wsl { .. }).then(|| "/".into()),
        env: Vec::new(),
    };
    #[cfg(windows)]
    let spec = if *location == Location::Native {
        let (path, mut prefix) = provider_login::native_cli(&spec.program).ok_or("rate_launch_failed")?;
        prefix.extend(spec.args);
        location::CommandSpec { program: path.to_string_lossy().into_owned(), args: prefix, ..spec }
    } else {
        spec
    };
    let launch = location::build_launch(location, &spec, HostOs::current())
        .map_err(|_| "rate_launch_failed")?;
    let proc = ChildProc::spawn(&launch).map_err(|_| "rate_launch_failed")?;
    let lines = proc.take_lines().ok_or("rate_output_missing")?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut windows = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("rate_probe_timeout");
        }
        match lines.recv_timeout(remaining) {
            Ok(ProcLine::Line(line)) => windows.extend(parse_agy_limit(&line)),
            Ok(ProcLine::Oversize { .. }) => {}
            Ok(ProcLine::Closed { code: Some(0) }) if !windows.is_empty() => {
                return Ok(RateLimitSnapshot { windows, plan: None });
            }
            Ok(ProcLine::Closed { code: Some(0) }) => return Err("rate_output_missing"),
            Ok(ProcLine::Closed { .. }) => return Err("rate_exit_failed"),
            Err(mpsc::RecvTimeoutError::Timeout) => return Err("rate_probe_timeout"),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("rate_output_missing"),
        }
    }
}

fn parse_agy_limit(line: &str) -> Option<RateWindow> {
    let mut columns = line.split('\t').map(str::trim);
    let group = match columns.next()? {
        "" => return None,
        "Gemini Models" => "Gemini",
        "Claude and GPT models" => "Claude・GPT",
        group => group,
    };
    let (period, window_minutes) = match columns.next()? {
        "" => return None,
        "Weekly Limit Remaining" => ("週間", Some(10_080)),
        "Five Hour Limit Remaining" => ("5時間", Some(300)),
        period => (period, None),
    };
    let remaining: f32 = columns.next()?.strip_suffix('%')?.parse().ok()?;
    let reset = columns.next()?;
    if columns.next().is_some() || !(0. ..=100.).contains(&remaining) {
        return None;
    }
    let resets_at_ms = if reset.starts_with("1970-01-01T") {
        None
    } else {
        Some(crate::scan::datetime_ms(reset)?)
    };
    Some(RateWindow {
        label: format!("{group} {period}"),
        used_percent: 100. - remaining,
        window_minutes,
        resets_at_ms,
    })
}

fn next_thread_id(inner: &mut Inner) -> ThreadId {
    inner.next_thread = inner.next_thread.wrapping_add(1);
    ThreadId(format!("h-{:08x}{:08x}", now_ms() as u32, inner.next_thread as u32))
}

pub(super) fn now_ms() -> Timestamp {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn pump(inner: Arc<Mutex<Inner>>, thread_id: ThreadId, provider: ProviderId, rx: Receiver<AgentEvent>) {
    loop {
        match rx.recv() {
            Ok(event) => {
                let exited = matches!(event, AgentEvent::Exited { .. });
                deliver(&inner, &thread_id, &provider, event);
                if exited {
                    break;
                }
            }
            Err(_) => {
                let exited = lock_of(&inner)
                    .sessions
                    .iter()
                    .find(|session| &session.thread_id == &thread_id)
                    .map(|session| session.status.is_exited())
                    .unwrap_or(true);
                if !exited {
                    deliver(
                        &inner,
                        &thread_id,
                        &provider,
                        AgentEvent::Exited { code: None },
                    );
                }
                break;
            }
        }
    }
}

fn deliver(inner: &Mutex<Inner>, thread_id: &ThreadId, provider: &ProviderId, event: AgentEvent) {
    deliver_at(inner, thread_id, provider, event, now_ms());
}

fn deliver_at(inner: &Mutex<Inner>, thread_id: &ThreadId, provider: &ProviderId, event: AgentEvent, at_ms: Timestamp) {
    let Some((stamped, subscribers, journal_seq)) = accept(inner, thread_id, provider, event, at_ms) else {
        return;
    };
    for callback in subscribers {
        let _ = panic::catch_unwind(AssertUnwindSafe(|| callback(&stamped)));
    }
    if let Some(seq) = journal_seq {
        if let Some(journal) = &mut lock_of(inner).event_journal {
            journal.publish(seq);
        }
    }
}

fn start_member(
    supervisor: &Supervisor,
    home: &std::path::Path,
    provider: &ProviderId,
    launch: &LaunchId,
    parent: Option<&ThreadId>,
    params: &StartParams,
    fork: bool,
) -> Result<(Member, bool), String> {
    if let LaunchId::Restored(thread, _) = launch {
        let key = ThreadKey::for_runtime(provider.as_str(), &thread.0);
        let mut members = agent_projects::members(home)?;
        if let Some(member) = members.remove(&key) {
            return Ok((member, false));
        }
        let inherited = params.resume_native_id.as_deref().and_then(|native| {
            members.remove(&ThreadKey::for_runtime(provider.as_str(), native))
        });
        return Ok((inherited.unwrap_or_default(), true));
    }
    if !fork {
        if let Some(project) = &params.project {
            return Ok((Member {
                project: Some(UuidString::try_from(project.id.clone()).map_err(|error| error.to_string())?),
                delivered: None,
                coordinator: project.coordinator,
            }, false));
        }
    }
    let Some(key) = parent.and_then(|parent| {
        if fork {
            return Some(ThreadKey::for_runtime(provider.as_str(), &parent.0));
        }
        let guard = supervisor.lock();
        let session = find(&guard.sessions, parent)?;
        Some(ThreadKey::for_runtime(session.provider.as_str(), &parent.0))
    }) else {
        return Ok((Member::default(), false));
    };
    let mut member = agent_projects::members(home)?.remove(&key).unwrap_or_default();
    if !fork || member.coordinator {
        member.delivered = None;
    }
    member.coordinator = false;
    Ok((member, false))
}

fn prepare_project(
    home: &std::path::Path,
    params: &mut StartParams,
    member: &Member,
    native: bool,
    fresh: bool,
) -> Option<Delivered> {
    params.project = member.project.as_ref().map(|id| super::ProjectLaunch {
        id: id.to_string(),
        coordinator: member.coordinator,
        instructions: None,
    });
    let project = project_result("agent_projects.load", agent_projects::load(home, member.project.as_ref()?))??;
    let initial_prompt = if !native && fresh {
        Some(params.initial_prompt.as_mut().filter(|prompt| !prompt.starts_with('/'))?)
    } else {
        None
    };
    let memory = project_result("agent_projects.memory", memory::load(home, &project.id))?;
    let instructions = agent_projects::instructions_for(&project, &memory, member.coordinator);
    if native {
        params.project = Some(super::ProjectLaunch {
            id: project.id.to_string(),
            coordinator: member.coordinator,
            instructions: Some(instructions),
        });
    } else if let Some(prompt) = initial_prompt {
        *prompt = agent_projects::wrap_prompt(&instructions, prompt);
    }
    fresh.then_some(Delivered { memory: memory.revision, ..Delivered::from(&project) })
}

fn prepare_replacement_project<'a>(
    home: &'a std::path::Path,
    params: &mut StartParams,
    provider: &ProviderId,
    thread: &ThreadId,
    native: bool,
) -> Option<(&'a std::path::Path, ThreadKey, Option<Delivered>)> {
    if params.side_session {
        return None;
    }
    let key = ThreadKey::for_runtime(provider.as_str(), &thread.0);
    let member = project_result("agent_projects.restart", agent_projects::members(home))?.remove(&key)?;
    let delivered = prepare_project(home, params, &member, native, true);
    (delivered != member.delivered).then_some((home, key, delivered))
}

struct ProjectDelivery {
    home: std::path::PathBuf,
    key: ThreadKey,
    prompt: Option<String>,
    delivered: Option<Delivered>,
}

impl ProjectDelivery {
    fn commit(self) {
        save_delivery(&self.home, &self.key, self.delivered);
    }
}

fn save_delivery(home: &std::path::Path, key: &ThreadKey, delivered: Option<Delivered>) {
    project_result("agent_projects.delivered", agent_projects::update_member(home, key, |member| {
        member.delivered = delivered;
    }));
}

fn project_result<T>(operation: &str, result: Result<T, String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            crate::dlog::err(operation, &error);
            None
        }
    }
}

fn accept(
    inner: &Mutex<Inner>,
    thread_id: &ThreadId,
    provider: &ProviderId,
    mut event: AgentEvent,
    at_ms: Timestamp,
) -> Option<(ThreadEvent, Vec<EventSubscriber>, Option<u64>)> {
    if let AgentEvent::Item { kind: super::ItemKind::UserMessage, text, .. } = &mut event {
        let user_text = agent_projects::strip_prompt(text);
        if user_text.len() != text.len() {
            *text = user_text.to_owned();
        }
    }
    let mut guard = lock_of(inner);
    let rate = match &event {
        AgentEvent::RateLimits { snapshot } => Some(snapshot.clone()),
        _ => None,
    };
    let capture = guard.event_journal.is_some();
    let (stamped, account, limit) = {
        let session = guard
            .sessions
            .iter_mut()
            .find(|session| &session.thread_id == thread_id)?;
        if let AgentEvent::Title { title } = &event {
            if session.local_title.as_ref().is_some_and(|local| local != title) {
                return None;
            }
        }
        session.seq += 1;
        let stamped = ThreadEvent {
            thread_id: thread_id.clone(),
            seq: session.seq,
            at_ms,
            event: event.clone(),
        };
        apply(session, &event);
        if session.ring.len() >= EVENT_RING {
            session.ring.pop_front();
        }
        session.ring.push_back(stamped.clone());
        let account = rate.as_ref().and_then(|_| session.params.account_profile.clone());
        let limit = if capture { session.limit_event(&stamped) } else { None };
        (stamped, account, limit)
    };
    let journal_seq = guard.event_journal.as_mut().map(|journal| journal.push(&stamped, limit));
    if let Some(snapshot) = rate {
        let state = UsageState::Known { snapshot, at_ms };
        match guard.usage.iter_mut().find(|(id, profile, _)| id == provider && *profile == account) {
            Some((_, _, current)) => {
                if !matches!(current, UsageState::Known { at_ms: previous, .. } if *previous > at_ms) {
                    *current = state;
                }
            }
            None => guard.usage.push((provider.clone(), account, state)),
        }
    }
    let subscribers = guard
        .subscribers
        .iter()
        .map(|(_, callback)| Arc::clone(callback))
        .collect();
    Some((stamped, subscribers, journal_seq))
}

fn apply(session: &mut SessionRec, event: &AgentEvent) {
    match event {
        AgentEvent::AvailableCommands { commands } => {
            session.available_commands = Some(commands.clone());
        }
        AgentEvent::Started {
            native_session_id, ..
        } => {
            session.native_session_id = Some(native_session_id.clone());
            session.available_commands = None;
            session.pending.clear();
        }
        AgentEvent::Title { title } if !title.trim().is_empty() => {
            session.prompt_title = Some(title.clone());
        }
        AgentEvent::TurnReverted { native_session_id: Some(id), .. } => {
            session.native_session_id = Some(id.clone());
        }
        AgentEvent::Status { status } if !session.status.is_exited() => {
            session.status = SessionStatus::from_run(*status);
        }
        AgentEvent::TurnStarted { .. } | AgentEvent::CacheCompactionStarted if !session.status.is_exited() => {
            session.status = SessionStatus::Running;
        }
        AgentEvent::Approval { request } => {
            session.pending.insert(request.id.clone(), request.clone());
        }
        AgentEvent::ApprovalResolved { approval_id, .. } => {
            session.pending.remove(approval_id);
        }
        AgentEvent::TurnCompleted { .. } => {
            session.pending.clear();
            if !session.status.is_exited() {
                session.status = SessionStatus::Idle;
            }
        }
        AgentEvent::Exited { code } => {
            session.status = SessionStatus::Exited { code: *code };
            session.pending.clear();
        }
        _ => {}
    }
}

fn lock_of(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::fake::{FakeAdapter, FakeOp, FakeRule, FakeScript};
    use crate::agent::{
        AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, Availability, Capabilities,
        DeltaStream, ItemKind, ItemPhase, Live, RateLimitSnapshot, RateWindow, RunStatus,
        TurnOutcome, EVENT_RING,
    };
    use crate::agent::location::{HostOs, Location};
    use crate::session::PermissionMode;
    use std::path::PathBuf;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    fn provider() -> ProviderId {
        ProviderId("fake".to_string())
    }

    fn params() -> StartParams {
        StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: PathBuf::from("."),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: Location::Native,
        }
    }

    fn approval(id: &str) -> ApprovalRequest {
        ApprovalRequest {
            id: id.to_string(),
            turn_id: "t1".to_string(),
            item_id: Some("i1".to_string()),
            kind: ApprovalKind::Command {
                command: "ls".to_string(),
                cwd: ".".to_string(),
            },
            detail: None, reason: None, diff: None,
        }
    }

    fn tap(sup: &Supervisor) -> Receiver<ThreadEvent> {
        let (tx, rx) = mpsc::channel();
        sup.subscribe(Arc::new(move |event| {
            let _ = tx.send(event.clone());
        }));
        rx
    }

    fn wait_until(rx: &Receiver<ThreadEvent>, mut pred: impl FnMut(&ThreadEvent) -> bool) -> Vec<ThreadEvent> {
        let deadline = Instant::now() + WAIT;
        let mut out = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                panic!("timed out after {} events", out.len());
            }
            match rx.recv_timeout(left) {
                Ok(event) => {
                    let done = pred(&event);
                    out.push(event);
                    if done {
                        return out;
                    }
                }
                Err(RecvTimeoutError::Timeout) => panic!("timed out after {} events", out.len()),
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("subscriber disconnected after {} events", out.len())
                }
            }
        }
    }

    fn boot(script: FakeScript) -> (Arc<FakeAdapter>, Supervisor) {
        let fake = Arc::new(FakeAdapter::new(script));
        let sup = Supervisor::new(vec![fake.clone()]);
        (fake, sup)
    }

    #[test]
    fn prepare_project_delivers_memory_instructions_when_resuming() {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home.path(), "課題".into(), String::new(), "指示".into(), vec![]).unwrap();
        let note = memory::save(home.path(), &project.id, None, "再開時の記憶".into(), "本文".into(), None).unwrap();
        let mut params = params();

        assert_eq!(prepare_project(home.path(), &mut params, &Member { project: Some(project.id), ..Member::default() }, true, false), None);
        let instructions = params.project.unwrap().instructions.unwrap();
        assert!(instructions.contains("# 記憶\n"));
        assert!(instructions.contains(&format!("- 再開時の記憶 (id: {note})")));
    }

    #[test]
    fn coordinator_role_is_delivered_only_to_coordinators() {
        use crate::agent_projects::tasks;
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
        let note = memory::save(home, &project.id, None, "決めたこと".into(), "本文".into(), None).unwrap();
        let (fake, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.to_owned());
        let launch = |coordinator| StartParams {
            project: Some(super::super::ProjectLaunch {
                id: project.id.to_string(),
                coordinator,
                instructions: None,
            }),
            initial_prompt: Some("依頼".into()),
            ..params()
        };
        let key = |thread: &ThreadId| ThreadKey::for_runtime(provider().as_str(), thread.as_str());
        let coordinator = sup.start(&provider(), launch(true)).unwrap();
        let calls = fake.calls();
        let Some(FakeOp::StartPrompt(text)) = calls.last() else { panic!("missing start prompt") };
        let note_at = text.find(&format!("- 決めたこと (id: {note})")).unwrap();
        assert!(note_at < text.find("# 調整役\n").unwrap());
        assert!(!text.contains("利用者が画面で始めるまで"));
        assert!(agent_projects::members(home).unwrap()[&key(&coordinator)].coordinator);
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&coordinator)));

        let ordinary = sup.start(&provider(), launch(false)).unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::StartPrompt(text)) if text.contains("# 記憶") && !text.contains("# 調整役")));
        assert!(!agent_projects::members(home).unwrap()[&key(&ordinary)].coordinator);

        agent_projects::update(home, &project.id, |project| {
            project.instructions = "新しい指示".into();
            project.confirm_tasks = true;
        }).unwrap();
        sup.send(&coordinator, "更新後の依頼").unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("新しい指示") && text.contains("# 調整役") && text.contains("利用者が画面で始めるまで")));
        sup.send(&ordinary, "更新後の依頼").unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("新しい指示") && !text.contains("# 調整役")));

        sup.clear(&coordinator).unwrap();
        sup.send(&coordinator, "クリア後の依頼").unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("# 調整役")));

        let branch = sup.fork_owned(home, &provider(), StartParams {
            initial_prompt: None,
            fork_from_native_id: Some("native-project".into()),
            ..launch(true)
        }, coordinator.clone(), "分岐".into(), None).unwrap();
        let child = sup.start_delegated(&provider(), launch(true), coordinator.clone()).unwrap();
        for thread in [branch, child] {
            let members = agent_projects::members(home).unwrap();
            assert!(!members[&key(&thread)].coordinator);
            assert_eq!(members[&key(&thread)].project.as_ref(), Some(&project.id));
            sup.send(&thread, "分岐・子の依頼").unwrap();
            assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if !text.contains("# 調整役")));
        }
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&coordinator)));

        let replacement = sup.start(&provider(), launch(true)).unwrap();
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&replacement)));
        assert!(sup.start(&provider(), StartParams {
            permission_mode: PermissionMode::AutoReview, ..launch(true)
        }).is_err());
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&replacement)));
    }

    #[test]
    fn replacing_the_coordinator_delivers_both_roles_with_the_next_prompt() {
        use crate::agent_projects::tasks;
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
        let (fake, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.to_owned());
        let start = |coordinator| sup.start(&provider(), StartParams {
            project: Some(super::super::ProjectLaunch { id: project.id.to_string(), coordinator, instructions: None }),
            initial_prompt: Some("依頼".into()),
            ..params()
        }).unwrap();
        let previous = start(true);
        let next = start(false);
        let bystander = start(false);
        let key = |thread: &ThreadId| ThreadKey::for_runtime(provider().as_str(), thread.as_str());

        tasks::set_coordinator(home, &project.id, key(&next)).unwrap();

        let members = agent_projects::members(home).unwrap();
        assert_eq!([&previous, &next, &bystander].map(|thread| members[&key(thread)].coordinator), [false, true, false]);
        assert!(members.values().all(|member| member.project.as_ref() == Some(&project.id)));
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key(&next)));
        let send = |thread| {
            sup.send(thread, "次の依頼").unwrap();
            let Some(FakeOp::Send(text)) = fake.calls().pop() else { panic!("missing send") };
            text
        };
        let text = send(&next);
        assert!(text.contains("以下が最新です") && text.contains("# 調整役"));
        assert_eq!(send(&next), "次の依頼");
        let text = send(&previous);
        assert!(text.contains("以下が最新です") && !text.contains("# 調整役"));
        assert_eq!(send(&bystander), "次の依頼");
    }

    #[test]
    fn a_native_coordinator_keeps_its_role_after_the_first_resume() {
        use crate::agent_projects::tasks;
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
        let native = ThreadKey::for_runtime(provider().as_str(), "native-project");
        agent_projects::set_project(home, &native, Some(project.id.clone())).unwrap();
        tasks::set_coordinator(home, &project.id, native).unwrap();
        let (_, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.to_owned());

        sup.resume_owned(&provider(), StartParams {
            resume_native_id: Some("native-project".into()), ..params()
        }, ThreadId("h-resumed".into()), 0).unwrap();

        let resumed = ThreadKey::for_runtime(provider().as_str(), "h-resumed");
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(resumed.clone()));
        assert!(agent_projects::members(home).unwrap()[&resumed].coordinator);
    }

    struct NativeInstructionsAdapter(FakeAdapter);

    impl Adapter for NativeInstructionsAdapter {
        fn id(&self) -> ProviderId { self.0.id() }
        fn capabilities(&self) -> Capabilities { self.0.capabilities() }
        fn probe(&self) -> Availability { self.0.probe() }
        fn native_instructions(&self) -> bool { true }
        fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            if params.initial_prompt.as_deref() == Some("開始エラー") {
                return Err(AgentError::Rejected { message: "開始エラー".into() });
            }
            self.0.start(params, events)
        }
    }

    #[test]
    fn coordinator_role_is_passed_to_native_start_clear_and_resume() {
        use crate::agent_projects::tasks;
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "課題".into(), "".into(), "指示".into(), vec![]).unwrap();
        let boot = || {
            let sup = Supervisor::new(vec![Arc::new(NativeInstructionsAdapter(FakeAdapter::new(FakeScript::new("native-project"))))]);
            sup.subscribe_to_history(home.to_owned());
            sup
        };
        let launch = |coordinator| StartParams {
            project: Some(super::super::ProjectLaunch {
                id: project.id.to_string(),
                coordinator,
                instructions: None,
            }),
            ..params()
        };
        let check = |sup: &Supervisor, thread: &ThreadId, coordinator| {
            let (_, params, _) = sup.start_meta(thread).unwrap();
            let text = params.project.unwrap().instructions.unwrap();
            assert!(text.contains("# 記憶"));
            assert_eq!(text.contains("# 調整役"), coordinator);
        };
        let sup = boot();
        let coordinator = sup.start(&provider(), launch(true)).unwrap();
        let ordinary = sup.start(&provider(), launch(false)).unwrap();
        assert!(sup.start(&provider(), StartParams {
            initial_prompt: Some("開始エラー".into()), ..launch(true)
        }).is_err());
        let key = ThreadKey::for_runtime(provider().as_str(), coordinator.as_str());
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key.clone()));
        check(&sup, &coordinator, true);
        check(&sup, &ordinary, false);
        sup.clear(&coordinator).unwrap();
        check(&sup, &coordinator, true);
        sup.shutdown();

        let sup = boot();
        for (thread, coordinator) in [(coordinator, true), (ordinary, false)] {
            sup.resume_owned(&provider(), StartParams {
                resume_native_id: Some("native-project".into()),
                ..params()
            }, thread.clone(), 0).unwrap();
            check(&sup, &thread, coordinator);
        }
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key));
    }

    struct McpCallerAdapter {
        inner: FakeAdapter,
        tokens: Arc<Mutex<Vec<String>>>,
    }

    impl Adapter for McpCallerAdapter {
        fn id(&self) -> ProviderId { self.inner.id() }
        fn capabilities(&self) -> Capabilities { self.inner.capabilities() }
        fn probe(&self) -> Availability { self.inner.probe() }
        fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            self.tokens.lock().unwrap().push(
                crate::mcp_selection::agent_endpoint(&params).unwrap().token,
            );
            self.inner.start(params, events)
        }
    }

    #[test]
    fn clear_restarts_with_the_same_mcp_caller() {
        crate::mcp_selection::set_hisyocode_endpoint(Some(crate::mcp_selection::Endpoint {
            url: "http://127.0.0.1:17475/mcp".into(),
            supervised_token: "hym_fixture".into(),
            full_token: "hym_full_fixture".into(),
        }));
        let tokens = Arc::new(Mutex::new(Vec::new()));
        let adapter = Arc::new(McpCallerAdapter {
            inner: FakeAdapter::new(FakeScript::new("native-1")),
            tokens: Arc::clone(&tokens),
        });
        let sup = Supervisor::new(vec![adapter]);
        let id = sup.start(&provider(), params()).unwrap();
        let caller = sup.mcp_caller(&id).unwrap();

        sup.clear(&id).unwrap();

        assert_eq!(
            *tokens.lock().unwrap(),
            [format!("hym_fixture.{caller}"), format!("hym_fixture.{caller}")],
        );
        sup.shutdown();
        crate::mcp_selection::set_hisyocode_endpoint(None);
    }

    #[test]
    fn project_updates_are_delivered_once_and_user_history_keeps_the_original_text() {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home.path(), "課題".into(), "".into(), "最初の指示".into(), vec![]).unwrap();
        let (fake, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.path().to_owned());
        let rx = tap(&sup);
        let id = sup.start(&provider(), StartParams {
            project: Some(super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
            ..params()
        }).unwrap();
        let key = ThreadKey::for_runtime(provider().as_str(), &id.0);

        let send = |text: &str, expected: Option<&str>, multipart| {
            let parts = [super::super::PromptPart::Text(text.into())];
            if multipart {
                sup.send_prompt_with_options(&id, &parts, &super::super::TurnOptions::default()).unwrap();
            } else {
                sup.send(&id, text).unwrap();
            }
            let actual = match fake.calls().pop().unwrap() {
                FakeOp::Send(actual) => actual,
                FakeOp::SendPrompt(parts) => match &parts[0] {
                    super::super::PromptPart::Text(text) => text.clone(),
                    part => panic!("expected text, got {part:?}"),
                },
                op => panic!("expected a send, got {op:?}"),
            };
            if let Some(expected) = expected {
                assert!(actual.starts_with("<hisyocode_project>\n"));
                assert!(actual.contains(expected), "{actual}");
                assert_eq!(agent_projects::strip_prompt(&actual), text);
            } else {
                assert_eq!(actual, text);
            }
            let items = wait_until(&rx, |event| matches!(event.event, AgentEvent::Item { kind: super::super::ItemKind::UserMessage, .. }));
            assert!(matches!(&items.last().unwrap().event, AgentEvent::Item { text: saved, .. } if saved == text));
        };
        send("最初の依頼", Some("最初の指示"), false);
        send("次の依頼", None, true);
        agent_projects::update(home.path(), &project.id, |project| project.instructions = "更新した指示".into()).unwrap();
        send("/context", None, false);
        send("更新後の依頼", Some("更新した指示"), true);
        send("もう一度", None, false);
        let other = agent_projects::create(home.path(), "別の課題".into(), "".into(), "別の指示".into(), vec![]).unwrap();
        agent_projects::set_project(home.path(), &key, Some(other.id.clone())).unwrap();
        send("移動後の依頼", Some("別の指示"), false);
        agent_projects::set_project(home.path(), &key, None).unwrap();
        send("離れた後の依頼", Some("このプロジェクトから外れました"), false);
        send("最後の依頼", None, false);
        agent_projects::set_project(home.path(), &key, Some(other.id.clone())).unwrap();
        send("再参加後の依頼", Some("別の指示"), false);
        agent_projects::remove(home.path(), &other.id).unwrap();
        send("削除後の依頼", Some("このプロジェクトから外れました"), false);
        send("削除後の次の依頼", None, false);
        assert_eq!(sup.list()[0].prompt_title.as_deref(), Some("最初の依頼"));
        let events = crate::events::load(home.path(), &id.0).unwrap();
        assert!(events.iter().any(|event| matches!(&event.event,
            AgentEvent::Item { kind: super::super::ItemKind::UserMessage, text, .. } if text == "最初の依頼")));
        assert!(!events.iter().any(|event| matches!(&event.event,
            AgentEvent::Item { kind: super::super::ItemKind::UserMessage, text, .. } if text.contains("<hisyocode_project>"))));
    }

    #[test]
    fn project_memory_delivers_headings_at_start_and_only_new_peer_notes_on_send() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "課題".into(), String::new(), "共通の指示".into(), vec![]).unwrap();
        let initial = memory::save(home, &project.id, None, "既存の判断".into(), "目次に載せない本文".into(), None).unwrap();
        let (fake, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.to_owned());
        let launch = StartParams {
            project: Some(super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
            ..params()
        };
        let author = sup.start(&provider(), launch.clone()).unwrap();
        let reader = sup.start(&provider(), StartParams {
            initial_prompt: Some("開始".into()),
            ..launch
        }).unwrap();
        let key = |id: &ThreadId| ThreadKey::for_runtime(provider().as_str(), &id.0);
        let start = fake.calls().into_iter().find_map(|op| match op {
            FakeOp::StartPrompt(prompt) => Some(prompt),
            _ => None,
        }).unwrap();
        assert!(start.contains("# 記憶\n"));
        assert!(start.contains(&format!("- 既存の判断 (id: {initial})")));
        assert!(start.contains("hisyocode_project_memory_read"));
        assert!(!start.contains("目次に載せない本文"));
        memory::save(home, &project.id, None, "自分の判断".into(), String::new(), Some(key(&reader))).unwrap();
        sup.send(&reader, "自分だけの更新").unwrap();
        assert_eq!(fake.calls().last(), Some(&FakeOp::Send("自分だけの更新".into())));

        let peer = memory::save(home, &project.id, None, "他のスレッドの判断".into(), "更新に載せない本文".into(), Some(key(&author))).unwrap();
        sup.send(&reader, "/context").unwrap();
        assert_eq!(fake.calls().last(), Some(&FakeOp::Send("/context".into())));
        sup.send(&reader, "更新後").unwrap();
        assert_eq!(fake.calls().last(), Some(&FakeOp::Send(agent_projects::wrap_prompt(
            &format!("プロジェクトの指示は変わっていません。プロジェクトの記憶が増えました。\n\n# 記憶の更新\n- 他のスレッドの判断 (id: {peer})"), "更新後"
        ))));
        sup.send(&reader, "次の依頼").unwrap();
        assert_eq!(fake.calls().last(), Some(&FakeOp::Send("次の依頼".into())));

        memory::delete(home, &project.id, &peer).unwrap();
        sup.send(&reader, "削除後").unwrap();
        assert_eq!(fake.calls().last(), Some(&FakeOp::Send("削除後".into())));
    }

    #[test]
    fn project_membership_and_delivery_survive_restoration_and_reset_on_clear() {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home.path(), "課題".into(), "".into(), "元の指示".into(), vec![]).unwrap();
        let (first, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.path().to_owned());
        let id = sup.start(&provider(), StartParams {
            project: Some(super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
            initial_prompt: Some("起動時の依頼".into()),
            ..params()
        }).unwrap();
        assert!(first.calls().into_iter().any(|op| matches!(op, FakeOp::StartPrompt(text) if text.contains("元の指示"))));
        sup.shutdown();

        let (fake, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.path().to_owned());
        sup.resume_owned(&provider(), StartParams {
            resume_native_id: Some("native-project".into()), ..params()
        }, id.clone(), 0).unwrap();
        let key = ThreadKey::for_runtime(provider().as_str(), &id.0);
        assert_eq!(agent_projects::project_of(home.path(), &key).unwrap(), Some(project.id.clone()));
        sup.send(&id, "再開後の依頼").unwrap();
        assert_eq!(fake.calls().last(), Some(&FakeOp::Send("再開後の依頼".into())));

        agent_projects::update(home.path(), &project.id, |project| project.instructions = "現在の指示".into()).unwrap();
        sup.clear(&id).unwrap();
        sup.send(&id, "やり直した依頼").unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("現在の指示")));
        assert_eq!(agent_projects::project_of(home.path(), &key).unwrap(), Some(project.id.clone()));
    }

    #[test]
    fn project_membership_follows_a_native_conversation_to_its_owned_resume_key() {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home.path(), "Release".into(), String::new(), "Review".into(), vec![]).unwrap();
        let (fake, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.path().to_owned());
        let native = ThreadKey::for_runtime(provider().as_str(), "native-project");
        let id = ThreadId("h-imported-project".into());
        let owned = ThreadKey::for_runtime(provider().as_str(), &id.0);
        agent_projects::set_project(home.path(), &native, Some(project.id.clone())).unwrap();
        sup.resume_owned(&provider(), StartParams {
            resume_native_id: Some("native-project".into()), ..params()
        }, id.clone(), 0).unwrap();
        assert_eq!(agent_projects::project_of(home.path(), &owned).unwrap(), Some(project.id));
        sup.send(&id, "Continue").unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("# 指示\nReview")));
        sup.send(&id, "Again").unwrap();
        assert_eq!(fake.calls().last(), Some(&FakeOp::Send("Again".into())));
    }

    #[test]
    fn project_fork_inherits_the_parents_delivery_revision() {
        let home = tempfile::tempdir().unwrap();
        let (fake, sup) = boot(FakeScript::new("native-project"));
        sup.subscribe_to_history(home.path().to_owned());
        let project = agent_projects::create(home.path(), "課題".into(), "".into(), "以前の指示".into(), vec![]).unwrap();
        let parent = sup.start(&provider(), StartParams {
            project: Some(super::super::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
            initial_prompt: Some("起動時の依頼".into()),
            ..params()
        }).unwrap();
        let current = agent_projects::update(home.path(), &project.id, |project| project.instructions = "更新した指示".into()).unwrap();
        let fork = sup.fork_owned(home.path(), &provider(), StartParams {
            fork_from_native_id: Some("native-project".into()),
            ..params()
        }, parent, "分岐".into(), None).unwrap();

        let key = ThreadKey::for_runtime(provider().as_str(), &fork.0);
        let member = &agent_projects::members(home.path()).unwrap()[&key];
        assert_eq!(member.project.as_ref(), Some(&project.id));
        assert_eq!(member.delivered, Some(Delivered::from(&project)));
        sup.send(&fork, "分岐後の依頼").unwrap();
        assert!(matches!(fake.calls().last(), Some(FakeOp::Send(text)) if text.contains("更新した指示")));
        assert_eq!(agent_projects::members(home.path()).unwrap()[&key].delivered, Some(Delivered::from(&current)));
    }

    #[test]
    fn account_switch_stops_the_idle_process_and_keeps_the_new_account() {
        let home = tempfile::tempdir().unwrap();
        let (_, sup) = boot(FakeScript::new("native-account"));
        let id = sup.start(&provider(), params()).unwrap();
        let switch = || sup.switch_account(home.path(), &id, Conversation {
            provider: "fake", location: &Location::Native, cwd: Path::new("."), native_id: "native-account",
        }, Some("work"), Some("work".into()));
        assert_eq!(switch().unwrap_err().to_string(), "会話の履歴を読めません");
        assert!(sup.status(&id).unwrap().is_exited());
        assert!(sup.start_meta(&id).unwrap().1.account_profile.is_none());
        let meta = event_replay::live_meta(&sup, &sup.list()[0]).unwrap();
        event_replay::save_meta(home.path(), &meta).unwrap();
        switch().unwrap();
        assert_eq!(event_replay::load_meta(home.path(), &id.0).unwrap().account_profile.as_deref(), Some("work"));
        assert_eq!(sup.start_meta(&id).unwrap().1.account_profile.as_deref(), Some("work"));
        assert_eq!(sup.list()[0].account_profile.as_deref(), Some("work"));
        sup.shutdown();
    }

    #[test]
    fn a_slow_history_save_does_not_hold_up_an_account_switch() {
        let home = tempfile::tempdir().unwrap();
        let (_, sup) = boot(FakeScript::new("native-account"));
        let id = sup.start(&provider(), params()).unwrap();
        let meta = event_replay::live_meta(&sup, &sup.list()[0]).unwrap();
        event_replay::save_meta(home.path(), &meta).unwrap();
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        sup.subscribe(Arc::new(move |event| {
            if matches!(event.event, AgentEvent::Exited { .. }) { let _ = held.lock().unwrap().recv(); }
        }));
        let started = Instant::now();
        sup.switch_account(home.path(), &id, Conversation {
            provider: "fake", location: &Location::Native, cwd: Path::new("."), native_id: "native-account",
        }, Some("work"), Some("work".into())).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(event_replay::load_meta(home.path(), &id.0).unwrap().account_profile.as_deref(), Some("work"));
        // The next start still joins the save.
        assert!(find(&sup.lock().sessions, &id).unwrap().pump.is_some());
        release.send(()).unwrap();
        sup.shutdown();
    }

    #[test]
    fn failed_fresh_switch_anchor_keeps_meta_and_one_fatal_event() {
        let home = tempfile::tempdir().unwrap();
        let sup = Supervisor::new(vec![]);
        let meta = ThreadMeta {
            side_session: false,
            account_profile: Some("work".into()),
            thread_id: "h-failed".into(),
            agent: "claude".into(),
            cwd: Some("/work".into()),
            location: Some(Location::Native),
            title: Some("元の会話".into()),
            native_session_id: None,
            model: Some("model".into()),
            parent: None,
        };
        let before = now_ms();
        sup.persist_failed_fresh_switch_anchor(home.path(), &meta, "起動失敗".into()).unwrap();
        let mut later = meta.clone();
        later.title = Some("上書きしない".into());
        sup.persist_failed_fresh_switch_anchor(home.path(), &later, "別の失敗".into()).unwrap();

        assert_eq!(event_replay::load_meta(home.path(), &meta.thread_id), Some(meta.clone()));
        let records = events::load(home.path(), &meta.thread_id).unwrap();
        assert!(matches!(records.as_slice(), [ThreadEvent {
            thread_id, seq: 1, at_ms, event: AgentEvent::Error { message, fatal: true },
        }] if thread_id.0 == meta.thread_id && (before..=now_ms()).contains(at_ms) && message == "起動失敗"));
    }

    #[test]
    fn supervisor_payloads_round_trip_through_json() {
        fn round_trip<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(value: T) {
            let json = serde_json::to_vec(&value).unwrap();
            assert_eq!(serde_json::from_slice::<T>(&json).unwrap(), value);
        }

        round_trip(vec![super::super::PromptPart::Text("本文".into()),
            super::super::PromptPart::LocalImage { path: "画像.png".into() }]);
        round_trip(super::super::McpServerStatus {
            name: "example".into(),
            connection: Some(super::super::McpConnection::Failed),
            error: Some("接続失敗".into()),
            server: Some(crate::mcp_selection::Server {
                source: crate::mcp_selection::Source::Hisyocode, name: "example".into(),
            }),
        });
        round_trip(crate::resources::AgentProcess {
            pid: 10, provider: provider(), thread: ThreadId("h-process".into()),
            title: Some("会話".into()), native_session_id: Some("native".into()),
            location: Location::Wsl { distro: "Ubuntu".into() }, guest_pid: Some(20),
        });
        let endpoint = crate::mcp_selection::Endpoint {
            url: "http://127.0.0.1:1234/mcp".into(),
            supervised_token: "test-supervised".into(),
            full_token: "test-full".into(),
        };
        let json = serde_json::to_vec(&endpoint).unwrap();
        let back: crate::mcp_selection::Endpoint = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.url, endpoint.url);
        assert_eq!(back.supervised_token, endpoint.supervised_token);
        assert_eq!(back.full_token, endpoint.full_token);

        round_trip(StartParams { side_session: true, ..params() });
        let json = serde_json::to_value(params()).unwrap();
        assert!(json.get("side_session").is_none());
        assert!(!serde_json::from_value::<StartParams>(json).unwrap().side_session);
    }

    #[test]
    fn startup_exit_is_delivered_without_waiting_for_another_exit() {
        let mut script = FakeScript::new("early-exit");
        script.after_start.push(AgentEvent::Exited { code: Some(3) });
        let (_, sup) = boot(script);
        let id = sup.start(&provider(), params()).unwrap();
        assert!(matches!(sup.events_since(&id, 0).unwrap().events.last().unwrap().event,
            AgentEvent::Exited { code: Some(3) }));
        assert!(find(&sup.lock().sessions, &id).unwrap().pump.is_none());
        sup.shutdown();
    }

    #[test]
    fn exited_history_hides_only_threads_without_a_prompt() {
        use crate::event_replay;

        fn wait_hidden(home: &std::path::Path, id: &ThreadId) -> bool {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(session) = event_replay::replay(home, &id.0) {
                    if let Ok(store) = crate::threads::MetaStore::load(home) {
                        if crate::threads::is_deleted(store.threads.get(&crate::threads::ThreadKey::of(&session))) {
                            return true;
                        }
                    }
                }
                if Instant::now() >= deadline { return false; }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let home = tempfile::tempdir().unwrap();
        let mut empty_script = FakeScript::new("empty-exit-native");
        empty_script.after_start.push(AgentEvent::Exited { code: Some(1) });
        let (_, empty_sup) = boot(empty_script);
        event_replay::persist_supervised(home.path().to_path_buf(), &empty_sup);
        let empty_id = empty_sup.start(&provider(), params()).unwrap();
        assert!(wait_hidden(home.path(), &empty_id));
        empty_sup.shutdown();

        let mut resumed_script = FakeScript::new("resumed-empty-exit-native");
        resumed_script.after_start.push(AgentEvent::Exited { code: Some(1) });
        let (_, resumed_sup) = boot(resumed_script);
        event_replay::persist_supervised(home.path().to_path_buf(), &resumed_sup);
        let mut resumed_params = params();
        resumed_params.resume_native_id = Some("existing-native-session".into());
        let resumed_id = resumed_sup.start(&provider(), resumed_params).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !resumed_sup.status(&resumed_id).is_some_and(|status| status.is_exited()) {
            assert!(Instant::now() < deadline, "resumed thread did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        let resumed_session = event_replay::replay(home.path(), &resumed_id.0).unwrap();
        let store = crate::threads::MetaStore::load(home.path()).unwrap();
        assert!(!crate::threads::is_deleted(
            store.threads.get(&crate::threads::ThreadKey::of(&resumed_session))
        ));
        resumed_sup.shutdown();

        let mut sent_script = FakeScript::new("sent-exit-native");
        sent_script.rules.push(FakeRule {
            text: "hello".into(),
            events: vec![AgentEvent::Exited { code: Some(0) }],
        });
        let (_, sent_sup) = boot(sent_script);
        event_replay::persist_supervised(home.path().to_path_buf(), &sent_sup);
        let sent_id = sent_sup.start(&provider(), params()).unwrap();
        sent_sup.send(&sent_id, "hello").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let sent_session = loop {
            if let Ok(session) = event_replay::replay(home.path(), &sent_id.0) {
                if session.turns.iter().flat_map(|turn| &turn.items)
                    .any(|item| matches!(item, crate::session::TurnItem::UserMessage { .. })) {
                    break session;
                }
            }
            assert!(Instant::now() < deadline, "sent thread history was not persisted");
            std::thread::sleep(Duration::from_millis(10));
        };
        let store = crate::threads::MetaStore::load(home.path()).unwrap();
        assert!(!crate::threads::is_deleted(store.threads.get(&crate::threads::ThreadKey::of(&sent_session))));
        sent_sup.shutdown();
    }

    #[test]
    fn provider_switch_supervisor_records_only_the_user_title() {
        let (_, supervisor) = boot(FakeScript::new("native-switch-title"));
        let id = supervisor.start(&provider(), params()).unwrap();
        let prompt = crate::provider_switch::wrap_handoff_prompt(&"a".repeat(16 * 1024), "続けてください");
        let prompt = crate::plan_doc::wrap_planning_prompt(&prompt);
        supervisor.send(&id, &prompt).unwrap();
        let thread = supervisor.list().into_iter().find(|thread| thread.thread_id == id).unwrap();
        assert_eq!(thread.prompt_title.as_deref(), Some("続けてください"));
    }

    #[test]
    fn start_send_events_are_gap_free() {
        let mut script = FakeScript::new("native-1");
        script.rules.push(FakeRule {
            text: "hi".to_string(),
            events: vec![
                AgentEvent::TurnStarted {
                    turn_id: "t1".to_string(),
                },
                AgentEvent::Status {
                    status: RunStatus::Running,
                },
                AgentEvent::Item {
                    turn_id: "t1".to_string(),
                    item_id: "i1".to_string(),
                    phase: ItemPhase::Started,
                    kind: ItemKind::AgentMessage,
                    text: "hello".to_string(),
                    exit_code: None,
                    outcome: None,
                },
                AgentEvent::Delta {
                    turn_id: "t1".to_string(),
                    item_id: "i1".to_string(),
                    stream: DeltaStream::Message,
                    text: "hello".to_string(),
                },
                AgentEvent::TurnCompleted {
                    turn_id: "t1".to_string(),
                    outcome: TurnOutcome::Completed,
                },
            ],
        });
        let (_fake, sup) = boot(script);
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        assert_eq!(id.as_str().len(), 18);
        assert!(id.as_str().starts_with("h-"));
        assert!(id.as_str()[2..].chars().all(|ch| ch.is_ascii_hexdigit()));
        sup.send(&id, "hi").unwrap();
        let events = wait_until(&rx, |event| {
            matches!(
                event.event,
                AgentEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed,
                    ..
                }
            )
        });
        let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
        assert!(events.iter().all(|event| event.thread_id == id && event.at_ms > 0));
        assert!(matches!(
            &events[0].event,
            AgentEvent::Started {
                native_session_id,
                model,
            } if native_session_id == "native-1" && model == "fake-model"
        ));
        let info = sup.list();
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].native_session_id.as_deref(), Some("native-1"));
        assert_eq!(info[0].provider, provider());
        assert_eq!(info[0].status, SessionStatus::Idle);
        let window = sup.events_since(&id, 1).unwrap();
        assert!(!window.truncated);
        assert_eq!(window.events[0].seq, 2);
    }

    #[test]
    fn approval_flow_rejects_unknown_id_without_calling_adapter() {
        let mut script = FakeScript::new("native-a");
        script.rules.push(FakeRule {
            text: "run".to_string(),
            events: vec![
                AgentEvent::TurnStarted {
                    turn_id: "t1".to_string(),
                },
                AgentEvent::Approval {
                    request: approval("ap1"),
                },
                AgentEvent::ApprovalResolved {
                    approval_id: "ap1".to_string(),
                    decision: None,
                },
                AgentEvent::TurnCompleted {
                    turn_id: "t1".to_string(),
                    outcome: TurnOutcome::Completed,
                },
            ],
        });
        let (fake, sup) = boot(script);
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
        sup.send(&id, "run").unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
        assert_eq!(sup.list()[0].pending_approvals_count, 1);
        assert!(!sup
            .events_since(&id, 0)
            .unwrap()
            .events
            .iter()
            .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. })));
        let before = fake.calls();
        let err = sup
            .approve(&id, "nope", ApprovalDecision::Accept)
            .unwrap_err();
        assert_eq!(
            err,
            AgentError::NotFound {
                what: "nope".to_string()
            }
        );
        assert_eq!(fake.calls(), before);
        sup.approve(&id, "ap1", ApprovalDecision::Accept).unwrap();
        let _ = wait_until(&rx, |event| {
            matches!(event.event, AgentEvent::TurnCompleted { .. })
        });
        assert_eq!(sup.list()[0].pending_approvals_count, 0);
        assert!(fake.calls().iter().any(|op| matches!(
            op,
            FakeOp::Respond {
                approval_id,
                decision: ApprovalDecision::Accept,
            } if approval_id == "ap1"
        )));
    }

    #[test]
    fn decline_then_turn_completes() {
        let mut script = FakeScript::new("native-d");
        script.rules.push(FakeRule {
            text: "run".to_string(),
            events: vec![
                AgentEvent::Approval {
                    request: approval("ap1"),
                },
                AgentEvent::TurnCompleted {
                    turn_id: "t1".to_string(),
                    outcome: TurnOutcome::Completed,
                },
            ],
        });
        let (fake, sup) = boot(script);
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        sup.send(&id, "run").unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
        sup.approve(&id, "ap1", ApprovalDecision::Decline).unwrap();
        let done = wait_until(&rx, |event| matches!(event.event, AgentEvent::TurnCompleted { .. }));
        assert!(matches!(
            done.last().map(|event| &event.event),
            Some(AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            })
        ));
        assert!(fake.calls().iter().any(|op| matches!(
            op,
            FakeOp::Respond {
                decision: ApprovalDecision::Decline,
                ..
            }
        )));
    }

    #[test]
    fn interrupt_completes_with_interrupted() {
        let mut script = FakeScript::new("native-i");
        script.rules.push(FakeRule {
            text: "run".to_string(),
            events: vec![
                AgentEvent::TurnStarted {
                    turn_id: "t1".to_string(),
                },
                AgentEvent::Approval {
                    request: approval("ap1"),
                },
                AgentEvent::TurnCompleted {
                    turn_id: "t1".to_string(),
                    outcome: TurnOutcome::Completed,
                },
            ],
        });
        let (fake, sup) = boot(script);
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        sup.send(&id, "run").unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
        sup.interrupt(&id).unwrap();
        let done = wait_until(&rx, |event| matches!(event.event, AgentEvent::TurnCompleted { .. }));
        assert!(matches!(
            done.last().map(|event| &event.event),
            Some(AgentEvent::TurnCompleted {
                turn_id,
                outcome: TurnOutcome::Interrupted,
            }) if turn_id == "t1"
        ));
        assert_eq!(sup.list()[0].pending_approvals_count, 0);
        assert!(fake.calls().iter().any(|op| matches!(op, FakeOp::Interrupt)));
        assert!(!sup.events_since(&id, 0).unwrap().events.iter().any(|event| {
            matches!(
                event.event,
                AgentEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed,
                    ..
                }
            )
        }));
    }

    #[test]
    fn steer_unsupported_does_not_call_adapter() {
        let mut script = FakeScript::new("native-s");
        script.capabilities.steer = false;
        script.capabilities.interrupt = false;
        let (fake, sup) = boot(script);
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
        let before = fake.calls();
        let steer = sup.steer(&id, "later").unwrap_err();
        let interrupt = sup.interrupt(&id).unwrap_err();
        assert_eq!(
            steer,
            AgentError::Unsupported {
                op: "steer".to_string()
            }
        );
        assert_eq!(
            interrupt,
            AgentError::Unsupported {
                op: "interrupt".to_string()
            }
        );
        assert_eq!(fake.calls(), before);
    }

    #[test]
    fn resume_unsupported_does_not_start() {
        let mut script = FakeScript::new("native-r");
        script.capabilities.resume = false;
        let (fake, sup) = boot(script);
        let mut params = params();
        params.resume_native_id = Some("old".to_string());
        let err = sup.start(&provider(), params).unwrap_err();
        assert_eq!(
            err,
            AgentError::Unsupported {
                op: "resume".to_string()
            }
        );
        assert!(fake.calls().is_empty());
        assert!(sup.list().is_empty());
    }

    #[test]
    fn resume_owned_attaches_without_submitting_an_initial_prompt() {
        let (fake, sup) = boot(FakeScript::new("native-r"));
        let mut params = params();
        params.resume_native_id = Some("native-r".into());
        params.initial_prompt = Some("previous user message".into());
        let thread = ThreadId("h-restored".into());

        sup.resume_owned(&provider(), params, thread.clone(), 42).unwrap();

        assert_eq!(fake.calls(), [FakeOp::Start(Location::Native)]);
        assert_eq!(sup.status(&thread), Some(SessionStatus::Idle));
    }

    #[test]
    fn stop_is_idempotent_and_send_after_exit_is_not_running() {
        let (fake, sup) = boot(FakeScript::new("native-x"));
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
        sup.stop(&id).unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Exited { .. }));
        assert!(matches!(
            sup.list()[0].status,
            SessionStatus::Exited { code: Some(0) }
        ));
        let before = fake.calls();
        let err = sup.send(&id, "again").unwrap_err();
        assert_eq!(err, AgentError::NotRunning);
        assert_eq!(fake.calls(), before);
        sup.stop(&id).unwrap();
        let exited = sup
            .events_since(&id, 0)
            .unwrap()
            .events
            .iter()
            .filter(|event| matches!(event.event, AgentEvent::Exited { .. }))
            .count();
        assert_eq!(exited, 1);
        sup.forget(&id).unwrap();
        assert!(sup.list().is_empty());
        assert!(matches!(
            sup.events_since(&id, 0).unwrap_err(),
            AgentError::NotFound { .. }
        ));
    }

    #[test]
    fn hibernate_stops_only_threads_idle_long_enough() {
        let (_fake, sup) = boot(FakeScript::new("native-z"));
        let rx = tap(&sup);
        let idle = sup.start(&provider(), params()).unwrap();
        let kept = sup.start(&provider(), params()).unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
        let now = now_ms();
        assert!(sup.hibernate_idle(now, 60_000, &[]).unwrap().is_empty());
        let later = now + 61_000;
        assert_eq!(sup.hibernate_idle(later, 60_000, &[kept.clone()]).unwrap(), [idle.clone()]);
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::Exited { .. }));
        assert!(sup.status(&idle).unwrap().is_exited());
        assert!(!sup.status(&kept).unwrap().is_exited());
    }

    #[test]
    fn dropping_handle_does_not_stop_running_agent() {
        let (_fake, sup) = boot(FakeScript::new("native-h"));
        let id = sup.start(&provider(), params()).unwrap();
        drop(sup.handle());
        assert!(!sup.list().iter().find(|thread| thread.thread_id == id).unwrap().status.is_exited());
    }

    #[test]
    fn ring_reports_truncation_and_events_since_keeps_the_tail() {
        let mut script = FakeScript::new("native-ring");
        let warnings = (0..EVENT_RING + 1)
            .map(|index| AgentEvent::Warning {
                message: index.to_string(),
            })
            .collect();
        script.rules.push(FakeRule {
            text: "bulk".to_string(),
            events: warnings,
        });
        let (_fake, sup) = boot(script);
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        sup.send(&id, "bulk").unwrap();
        let _ = wait_until(&rx, |event| {
            matches!(&event.event, AgentEvent::Warning { message } if message == &EVENT_RING.to_string())
        });
        let from_zero = sup.events_since(&id, 0).unwrap();
        assert!(from_zero.truncated);
        assert_eq!(from_zero.events.len(), EVENT_RING);
        let oldest = from_zero.events[0].seq;
        assert!(oldest > 1);
        let caught_up = sup.events_since(&id, oldest - 1).unwrap();
        assert!(!caught_up.truncated);
        assert_eq!(caught_up.events.len(), EVENT_RING);
        let tail = sup.events_since(&id, oldest).unwrap();
        assert!(!tail.truncated);
        assert_eq!(tail.events.len(), EVENT_RING - 1);
        let gap = sup.events_since(&id, oldest - 2).unwrap();
        assert_eq!(gap, from_zero);
        let future = sup.events_for_replay(&id, from_zero.events.last().unwrap().seq + 1).unwrap();
        assert_eq!(future, from_zero);
        let future_stream = sup.events_since(&id, u64::MAX).unwrap();
        assert!(future_stream.events.is_empty());
        assert!(!future_stream.truncated);
        let seqs: Vec<u64> = from_zero.events.iter().map(|event| event.seq).collect();
        assert_eq!(
            seqs,
            (oldest..oldest + EVENT_RING as u64).collect::<Vec<_>>()
        );
    }

    #[test]
    fn usage_stays_unknown_until_the_provider_emits_rate_limits() {
        let mut script = FakeScript::new("native-u");
        script.after_start.push(AgentEvent::RateLimits {
            snapshot: RateLimitSnapshot {
                windows: vec![RateWindow {
                    label: "primary".to_string(),
                    used_percent: 40.0,
                    window_minutes: Some(60),
                    resets_at_ms: None,
                }],
                plan: Some("test".to_string()),
            },
        });
        let fake = Arc::new(FakeAdapter::new(script));
        let silent = Arc::new(Silent {
            id: "other".to_string(),
        });
        let sup = Supervisor::new(vec![fake, silent]);
        let before = sup.usage();
        assert_eq!(before.len(), 2);
        assert!(before.iter().all(|(_, _, state)| matches!(state, UsageState::Unknown)));
        let rx = tap(&sup);
        assert_eq!(sup.latest_thread_limit(&ThreadId("missing".into())), None);
        let id = sup.start(&provider(), params()).unwrap();
        let _ = wait_until(&rx, |event| matches!(event.event, AgentEvent::RateLimits { .. }));
        let after = sup.usage();
        assert!(matches!(after[0].2, UsageState::Known { at_ms, ref snapshot } if at_ms > 0
            && snapshot.plan.as_deref() == Some("test")
            && snapshot.windows[0].used_percent == 40.0));
        assert_eq!(sup.latest_thread_limit(&id).as_ref(), Some(&after[0].2));
        assert!(matches!(after[1].2, UsageState::Unknown));
        assert_eq!(after[1].0, ProviderId("other".to_string()));
    }

    #[test]
    fn claude_limit_events_keep_default_and_work_accounts_separate() {
        let mut script = FakeScript::new("claude-limits");
        script.provider_id = Some("claude".into());
        for (text, used_percent) in [("default", 20.), ("work", 71.)] {
            script.rules.push(FakeRule {
                text: text.into(),
                events: vec![
                    AgentEvent::RateLimits {
                        snapshot: RateLimitSnapshot {
                            plan: None,
                            windows: vec![RateWindow {
                                label: "5h".into(), used_percent,
                                window_minutes: Some(300), resets_at_ms: None,
                            }],
                        },
                    },
                    AgentEvent::TurnCompleted { turn_id: text.into(), outcome: TurnOutcome::Completed },
                ],
            });
        }
        let (_, sup) = boot(script);
        let feed = sup.limit_events();
        let claude = ProviderId("claude".into());
        let default = sup.start(&claude, params()).unwrap();
        let work = sup.start(&claude, StartParams { account_profile: Some("work".into()), ..params() }).unwrap();
        for (thread, text, account, expected) in [
            (&default, "default", None, 20.),
            (&work, "work", Some("work"), 71.),
        ] {
            sup.send(thread, text).unwrap();
            assert!(matches!(feed.recv_timeout(WAIT).unwrap(),
                LimitEvent::Observed(LocatedLimit { account: profile, state: UsageState::Known { snapshot, .. }, .. })
                    if profile.as_deref() == account && snapshot.windows[0].used_percent == expected
            ));
            assert!(matches!(feed.recv_timeout(WAIT).unwrap(),
                LimitEvent::TurnCompleted { account: profile, .. } if profile.as_deref() == account
            ));
        }
        let usage = sup.usage();
        for (thread, account, expected) in [(&default, None, 20.), (&work, Some("work"), 71.)] {
            let info = sup.list().into_iter().find(|info| &info.thread_id == thread).unwrap();
            assert_eq!(info.account_profile.as_deref(), account);
            let (_, _, state) = usage.iter().find(|(provider, profile, _)| {
                *provider == claude && profile.as_deref() == account
            }).unwrap();
            assert!(matches!(state, UsageState::Known { snapshot, .. } if snapshot.windows[0].used_percent == expected));
        }
    }

    #[test]
    fn limit_events_keep_the_completed_turn_and_session_observation_location() {
        let snapshot = RateLimitSnapshot {
            plan: None,
            windows: vec![RateWindow {
                label: "Weekly".into(),
                used_percent: 25.,
                window_minutes: Some(10_080),
                resets_at_ms: None,
            }],
        };
        let mut script = FakeScript::new("limits");
        script.after_start.push(AgentEvent::RateLimits { snapshot: snapshot.clone() });
        script.rules.push(FakeRule {
            text: "finish".into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "turn".into(),
                outcome: TurnOutcome::Completed,
            }],
        });
        let (_fake, sup) = boot(script);
        let rx = sup.limit_events();
        let id = sup.start(&provider(), params()).unwrap();
        assert!(matches!(
            rx.recv_timeout(WAIT).unwrap(),
            LimitEvent::Observed(LocatedLimit {
                location: Location::Native, provider: source, account: None,
                state: UsageState::Known { snapshot: observed, at_ms },
            }) if source == provider() && observed == snapshot && at_ms > 0
        ));
        sup.send(&id, "finish").unwrap();
        assert!(matches!(
            rx.recv_timeout(WAIT).unwrap(),
            LimitEvent::TurnCompleted { location: Location::Native, provider: source, account: None }
                if source == provider()
        ));
        let subscription = rx.subscription;
        drop(rx);
        assert!(!sup.lock().subscribers.iter().any(|(id, _)| *id == subscription));
    }

    #[test]
    fn agy_usage_tsv_has_used_percent_windows_and_optional_resets() {
        let output = concat!(
            "Gemini Models\tWeekly Limit Remaining\t89%\t2026-12-05T16:20:05Z\r\n",
            "Gemini Models\tFive Hour Limit Remaining\t88%\t2026-11-29T19:33:39+09:00\n",
            "Claude and GPT models\tWeekly Limit Remaining\t100%\t1970-01-01T00:00:00Z\n",
            "Claude and GPT models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z\n",
            "Gemini Models\tWeekly Limit Remaining\tNaN%\t2026-12-05T16:20:05Z\n",
            "Gemini Models\tWeekly Limit Remaining\t90%\tinvalid\n",
            "CLI diagnostic\n",
        );
        let windows: Vec<_> = output.lines().filter_map(parse_agy_limit).map(|window| {
            if window.label.starts_with("Claude・GPT") {
                assert_eq!(crate::usage_history::limit_display(&window, 1_795_948_419_000).reset, None);
            }
            (window.label, window.used_percent, window.window_minutes, window.resets_at_ms)
        }).collect();
        assert_eq!(windows, [
            ("Gemini 週間".into(), 11., Some(10080), Some(1_796_487_605_000)),
            ("Gemini 5時間".into(), 12., Some(300), Some(1_795_948_419_000)),
            ("Claude・GPT 週間".into(), 0., Some(10080), None),
            ("Claude・GPT 5時間".into(), 0., Some(300), None),
        ]);
    }

    #[test]
    fn subscriber_panic_is_isolated_and_unsubscribe_stops_delivery() {
        let mut script = FakeScript::new("native-p");
        script.rules.push(FakeRule {
            text: "go".to_string(),
            events: vec![AgentEvent::Warning {
                message: "next".to_string(),
            }],
        });
        let (_fake, sup) = boot(script);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        sup.subscribe(Arc::new(|_| panic!("subscriber failed")));
        let recorder = sup.subscribe(Arc::new(move |event| {
            seen_cb
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(event.seq);
        }));
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        let _ = wait_until(&rx, |event| event.seq == 1);
        assert_eq!(*seen.lock().unwrap(), vec![1]);
        sup.unsubscribe(recorder);
        sup.send(&id, "go").unwrap();
        let _ = wait_until(&rx, |event| {
            matches!(&event.event, AgentEvent::Warning { message } if message == "next")
        });
        assert_eq!(*seen.lock().unwrap(), vec![1]);
        assert!(sup.events_since(&id, 1).unwrap().events.iter().any(|event| {
            matches!(&event.event, AgentEvent::Warning { message } if message == "next")
        }));
    }

    struct Silent {
        id: String,
    }

    impl Adapter for Silent {
        fn id(&self) -> ProviderId {
            ProviderId(self.id.clone())
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::none()
        }
        fn probe(&self) -> Availability {
            Availability::Missing
        }
        fn start(
            &self,
            _params: StartParams,
            _events: mpsc::Sender<AgentEvent>,
        ) -> Result<Box<dyn Live>, AgentError> {
            Ok(Box::new(SilentLive))
        }
    }

    struct SilentLive;

    impl Live for SilentLive {
        fn native_session_id(&self) -> Option<String> {
            None
        }
        fn send(&self, _: &str) -> Result<(), AgentError> {
            Ok(())
        }
        fn steer(&self, _: &str) -> Result<(), AgentError> {
            Err(AgentError::Unsupported {
                op: "steer".to_string(),
            })
        }
        fn interrupt(&self) -> Result<(), AgentError> {
            Err(AgentError::Unsupported {
                op: "interrupt".to_string(),
            })
        }
        fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> {
            Err(AgentError::Unsupported {
                op: "approve".to_string(),
            })
        }
        fn stop(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    #[test]
    fn supervisor_persists_the_handoff_title_when_the_provider_cannot_rename() {
        let home = tempfile::tempdir().unwrap();
        let provider = ProviderId("claude".into());
        let sup = Supervisor::new(vec![Arc::new(Silent { id: provider.0.clone() })]);
        crate::event_replay::persist_supervised(home.path().to_path_buf(), &sup);
        let mut params = params();
        params.initial_prompt = Some("会話と作業の続きを引き継ぎます".into());
        let thread = sup.start(&provider, params).unwrap();
        assert!(matches!(SilentLive.set_name("元の会話"), Err(AgentError::Unsupported { .. })));
        sup.set_name(&thread, "元の会話").unwrap();
        deliver(&sup.local().inner, &thread, &provider, AgentEvent::Title { title: "移動先の最初の入力".into() });
        assert_eq!(sup.list()[0].prompt_title.as_deref(), Some("元の会話"));
        let meta = crate::event_replay::load_meta(home.path(), &thread.0).unwrap();
        assert_eq!(meta.title.as_deref(), Some("元の会話"));
        assert_eq!(crate::event_replay::replay(home.path(), &thread.0).unwrap().title.as_deref(), Some("元の会話"));
    }

    #[test]
    fn launch_errors_keep_raw_details_and_location() {
        let provider = ProviderId("codex".into());
        let mut params = params();
        params.cwd = "/tmp/hs-flow".into();
        let cases = [
            (Location::Native, "ディレクトリ名が無効です。(os error 267)", "フォルダが見つかりません: /tmp/hs-flow（この PC）"),
            (Location::Wsl { distro: "Ubuntu".into() }, "Wsl/Service/StartInstance/HCS_E_SERVICE_NOT_AVAILABLE", "WSL が起動していません（WSL2 Ubuntu）"),
            (Location::Wsl { distro: "Ubuntu".into() }, "bash: line 1: exec: codex: not found", "プロバイダーが入っていません: codex（WSL2 Ubuntu）"),
        ];
        for (location, raw, expected) in cases {
            params.location = location;
            let error = AgentError::Io { message: raw.into() }.for_launch(&provider, &params);
            assert_eq!(error.to_string(), format!("{expected}\n{raw}"));
        }
    }

    #[test]
    fn fork_snapshot_restores_history_title_native_id_and_location() {
        use crate::event_replay;
        let home = tempfile::tempdir().unwrap();
        let home = home.path().to_owned();
        let (fake, sup) = boot(FakeScript::new("fork-native"));
        let provider = fake.id();
        event_replay::persist_supervised(home.clone(), &sup);
        let source = ThreadId("h-source".into());
        let history: Vec<_> = [
            AgentEvent::Started { native_session_id: "source-native".into(), model: "source-model".into() },
            AgentEvent::Title { title: "出発点".into() },
            AgentEvent::TurnStarted { turn_id: "turn-1".into() },
            AgentEvent::Item {
                turn_id: "turn-1".into(), item_id: "answer".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "前の返事".into(), exit_code: None, outcome: None,
            },
            AgentEvent::Subagent {
                id: "source-child".into(), title: None, status: crate::subagents::Status::Running,
                summary: String::new(), started: true,
            },
            AgentEvent::AvailableCommands { commands: Vec::new() },
            AgentEvent::Usage { usage: crate::session::TokenUsage { input: 42, ..Default::default() } },
            AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Exited { code: Some(0) },
        ].into_iter().enumerate().map(|(index, event)| ThreadEvent {
            thread_id: source.clone(), seq: index as u64 + 1, at_ms: 100 + index as u64, event,
        }).collect();
        let params = StartParams { fork_from_native_id: Some("source-native".into()), ..params() };
        for event in &history {
            events::append(&home, event).unwrap();
        }
        let thread = sup.fork_owned(&home, &provider, params, source.clone(), "出発点（分岐）".into(), None).unwrap();
        let fork = sup.events_since(&thread, 0).unwrap().events;
        let inherited = crate::usage_history::inherited_prefix(&fork, &history);
        let (_, parent_usage) = crate::usage_history::from_events(&source.0, None, &history, 0);
        let (_, fork_usage) = crate::usage_history::from_events(&thread.0, None, &fork, inherited);
        assert_eq!(parent_usage.tokens().input, 42);
        assert_eq!(fork_usage.tokens().input, 0);
        let reopened = event_replay::replay(&home, &thread.0).unwrap();
        assert_eq!(reopened.id.0, "fork-native");
        assert_eq!(reopened.title.as_deref(), Some("出発点（分岐）"));
        assert_eq!(reopened.location, Some(Location::Native));
        assert_eq!(reopened.parent.unwrap().0, source.0);
        assert_eq!(reopened.turns.len(), 1);
        assert_eq!(reopened.turns[0].started_at, Some(102));
        assert!(matches!(&reopened.turns[0].items[..],
            [crate::session::TurnItem::AssistantMessage { text }] if text == "前の返事"));
        assert_eq!(sup.list()[0].status, SessionStatus::Idle);
        sup.revert(&thread, "turn-1").unwrap();
        assert!(event_replay::replay(&home, &thread.0).unwrap().turns.is_empty());
        sup.shutdown();
    }

    #[test]
    fn thread_info_distinguishes_delegated_children_from_forks_and_legacy_rows() {
        let home = tempfile::tempdir().unwrap();
        let (_, sup) = boot(FakeScript::new("native"));
        let parent = sup.start(&provider(), params()).unwrap();
        let child = sup.start_delegated(&provider(), params(), parent.clone()).unwrap();
        let fork = sup.fork_owned(home.path(), &provider(), params(), parent.clone(), "分岐".into(), None).unwrap();
        let threads = sup.list();
        let child_info = threads.iter().find(|info| info.thread_id == child).unwrap();
        assert!(child_info.delegated);
        assert_eq!(child_info.parent.as_ref(), Some(&parent));
        let fork_info = threads.iter().find(|info| info.thread_id == fork).unwrap();
        assert!(!fork_info.delegated);
        assert_eq!(fork_info.parent.as_ref(), Some(&parent));
        let mut response = serde_json::to_value(child_info).unwrap();
        assert_eq!(serde_json::from_value::<ThreadInfo>(response.clone()).unwrap(), *child_info);
        response.as_object_mut().unwrap().remove("parent");
        response.as_object_mut().unwrap().remove("delegated");
        let legacy: ThreadInfo = serde_json::from_value(response).unwrap();
        assert!(!legacy.delegated);
        assert_eq!(legacy.parent, None);
    }

    #[test]
    fn restored_threads_keep_delegation_across_supervisors() {
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("saved-native");
        script.provider_id = Some("codex".into());
        let fake = Arc::new(FakeAdapter::new(script));
        let provider = fake.id();
        let create_supervisor = || {
            let sup = Supervisor::new(vec![fake.clone()]);
            crate::event_replay::persist_supervised(home.path().to_owned(), &sup);
            sup
        };
        let original = create_supervisor();
        let parent = original.start(&provider, params()).unwrap();
        let mut start = params();
        start.initial_prompt = Some("follow up".into());
        let child = original.start_delegated(&provider, start.clone(), parent.clone()).unwrap();
        let fork = original.fork_owned(home.path(), &provider, start, parent.clone(), "分岐".into(), None).unwrap();
        original.shutdown();
        let fork_log = crate::events::log_path(home.path(), &fork.0).unwrap();
        assert!(!fork_log.with_extension("delegated").exists());

        for from_saved in [true, false] {
            let resumed = create_supervisor();
            assert!(resumed.list().is_empty());
            for (thread, delegated) in [(child.clone(), true), (fork.clone(), false)] {
                if from_saved {
                    let session = crate::event_replay::replay(home.path(), &thread.0).unwrap();
                    resumed.resume_saved(home.path(), thread.clone(), &session, PermissionMode::Supervised, &Default::default()).unwrap();
                } else {
                    let (params, seq) = crate::event_replay::owned_start_params(
                        home.path(), &thread, &crate::event_replay::replay(home.path(), &thread.0).unwrap(),
                        PermissionMode::Supervised, &Default::default(), true,
                    ).unwrap();
                    resumed.resume_owned(&provider, params, thread.clone(), seq).unwrap();
                }
                let info = resumed.list().into_iter().find(|info| info.thread_id == thread).unwrap();
                assert_eq!(info.delegated, delegated);
                if delegated {
                    assert_eq!(info.parent.as_ref(), Some(&parent));
                }
            }
        }
    }

    #[test]
    fn failed_delegated_restart_keeps_exited_thread_available_for_retry() {
        struct FailsOnce {
            fake: FakeAdapter,
            failed: std::sync::atomic::AtomicBool,
        }
        impl Adapter for FailsOnce {
            fn id(&self) -> ProviderId { self.fake.id() }
            fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
            fn probe(&self) -> Availability { self.fake.probe() }
            fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
                if params.resume_native_id.is_some()
                    && !self.failed.swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    return Err(AgentError::Io { message: "start failed".into() });
                }
                self.fake.start(params, events)
            }
        }

        let sup = Supervisor::new(vec![Arc::new(FailsOnce {
            fake: FakeAdapter::new(FakeScript::new("retry-native")),
            failed: false.into(),
        })]);
        let home = tempfile::tempdir().unwrap();
        crate::event_replay::persist_supervised(home.path().into(), &sup);
        let events = tap(&sup);
        let parent = sup.start(&provider(), params()).unwrap();
        let child = sup.start_delegated(&provider(), params(), parent.clone()).unwrap();
        sup.stop(&child).unwrap();
        wait_until(&events, |event| event.thread_id == child && matches!(event.event, AgentEvent::Exited { .. }));
        let marker = crate::events::log_path(home.path(), &child.0).unwrap().with_extension("delegated");
        std::fs::remove_file(&marker).unwrap();
        assert!(sup.resume_delegated(&child, &Default::default()).is_err());
        let exited = sup.list().into_iter().find(|info| info.thread_id == child).unwrap();
        assert!(exited.status.is_exited());
        assert!(exited.delegated);
        assert_eq!(exited.parent.as_ref(), Some(&parent));
        sup.resume_delegated(&child, &Default::default()).unwrap();
        assert!(marker.is_file());
        assert_eq!(sup.status(&child), Some(SessionStatus::Idle));
    }

    #[test]
    fn delegated_prompt_waits_for_exit_from_the_event_pump() {
        let (_, sup) = boot(FakeScript::new("delayed-exit-native"));
        let events = tap(&sup);
        let parent = sup.start(&provider(), params()).unwrap();
        let child = sup.start_delegated(&provider(), params(), parent).unwrap();
        wait_until(&events, |event| event.thread_id == child && matches!(event.event, AgentEvent::Started { .. }));

        let watched = child.clone();
        let (blocked, blocking) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let released = Mutex::new(released);
        let subscription = sup.subscribe(Arc::new(move |event| {
            if event.thread_id == watched && matches!(&event.event, AgentEvent::Item { text, .. } if text == "hold pump") {
                blocked.send(()).unwrap();
                released.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
        }));
        sup.send(&child, "hold pump").unwrap();
        blocking.recv_timeout(WAIT).unwrap();
        sup.stop(&child).unwrap();
        assert!(!sup.status(&child).unwrap().is_exited());

        let subscriber_count = sup.lock().subscribers.len();
        std::thread::scope(|scope| {
            let send = scope.spawn(|| sup.send_prompt_resuming_delegated(
                &child, &[super::super::PromptPart::Text("after stop".into())], &Default::default(),
            ));
            let deadline = Instant::now() + WAIT;
            while sup.lock().subscribers.len() == subscriber_count && !send.is_finished() && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let waited_for_exit = sup.lock().subscribers.len() > subscriber_count;
            release.send(()).unwrap();
            assert!(waited_for_exit);
            send.join().unwrap().unwrap();
        });
        sup.unsubscribe(subscription);
        wait_until(&events, |event| {
            event.thread_id == child && matches!(&event.event, AgentEvent::Item { text, .. } if text == "after stop")
        });
    }

    #[test]
    fn owned_history_uses_live_approval_ids_and_persists_start_location() {
        use crate::event_replay;
        use crate::agent::{ApprovalKind, ApprovalRequest};
        let home = std::env::temp_dir().join("owned-supervisor");
        let mut script = FakeScript::new("owned-native");
        script.after_start = vec![
            AgentEvent::TurnStarted { turn_id: "turn".into() },
            AgentEvent::Approval { request: ApprovalRequest {
                id: "approval".into(), turn_id: "turn".into(), item_id: None,
                kind: ApprovalKind::Other { summary: "確認".into() }, detail: None, reason: None, diff: None,
            }},
        ];
        let (_, sup) = boot(script);
        event_replay::persist_supervised(home.clone(), &sup);
        let rx = tap(&sup);
        let mut start = params();
        start.cwd = "/tmp/hs-flow".into();
        start.location = Location::Wsl { distro: "Ubuntu".into() };
        let thread = sup.start_on(&provider(), start.clone(), HostOs::Windows).unwrap();
        wait_until(&rx, |event| matches!(event.event, AgentEvent::Approval { .. }));
        let saved = event_replay::replay_with_supervisor(&home, &thread.0, Some(&sup)).unwrap();
        assert_eq!(saved.pending_approvals[0].call_id, "approval");
        assert_eq!(saved.location, Some(start.location));
        assert_eq!(saved.cwd, Some(start.cwd));
        let reopened = event_replay::replay(&home, &thread.0).unwrap();
        assert!(reopened.pending_approvals.is_empty());
        assert_eq!(reopened.turns.last().unwrap().status, crate::session::TurnStatus::Interrupted);
    }

    #[test]
    fn start_keeps_location_and_rejects_wsl_off_windows() {
        let (fake, sup) = boot(FakeScript::new("native-1"));
        let id = sup.start(&provider(), params()).unwrap();
        assert_eq!(sup.list()[0].thread_id, id);
        assert_eq!(sup.list()[0].location, Location::Native);
        assert!(fake.calls().iter().any(|op| matches!(op, FakeOp::Start(Location::Native))));
        sup.shutdown();

        let (fake, sup) = boot(FakeScript::new("native-2"));
        let mut unix = params();
        unix.location = Location::Wsl {
            distro: "Ubuntu".to_string(),
        };
        let err = sup.start_on(&provider(), unix, HostOs::Unix).unwrap_err();
        assert!(matches!(err, AgentError::Launch { .. }));
        assert!(fake.calls().is_empty());

        let (fake, sup) = boot(FakeScript::new("native-3"));
        let mut injected = params();
        injected.location = Location::Wsl {
            distro: "-d".to_string(),
        };
        let err = sup.start_on(&provider(), injected, HostOs::Windows).unwrap_err();
        assert!(matches!(err, AgentError::Rejected { .. }));
        assert!(fake.calls().is_empty());

        let (fake, sup) = boot(FakeScript::new("native-4"));
        let mut windows = params();
        windows.location = Location::Wsl {
            distro: "Ubuntu".to_string(),
        };
        let id = sup.start_on(&provider(), windows, HostOs::Windows).unwrap();
        assert_eq!(
            sup.list()[0].location,
            Location::Wsl {
                distro: "Ubuntu".to_string()
            }
        );
        assert_eq!(sup.list()[0].thread_id, id);
        assert!(fake.calls().iter().any(|op| matches!(
            op,
            FakeOp::Start(Location::Wsl { distro }) if distro == "Ubuntu"
        )));
        sup.shutdown();
    }

    #[test]
    fn reconnect_keeps_the_running_session_and_restart_clears_it() {
        let home = tempfile::tempdir().unwrap();
        let (fake, sup) = boot(FakeScript::new("native"));
        let id = sup.start(&provider(), params()).unwrap();
        let session = event_replay::session_from_events(&id.0, None, &[]);

        assert_eq!(sup.reconnect_owned_if_needed(
            home.path(), id.clone(), &session, PermissionMode::Supervised, &Default::default(),
        ).unwrap(), id);
        assert_eq!(fake.calls(), [FakeOp::Start(Location::Native)]);

        sup.restart_session(home.path(), id.clone(), &session, PermissionMode::Supervised).unwrap();
        assert_eq!(sup.list()[0].thread_id, id);
        assert_eq!(fake.calls(), [
            FakeOp::Start(Location::Native), FakeOp::Stop, FakeOp::Start(Location::Native),
        ]);
    }

    #[test]
    fn reconnect_and_restart_use_the_saved_thread_when_no_session_is_registered() {
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-cold".into());
        event_replay::save_meta(home.path(), &ThreadMeta {
            thread_id: id.0.clone(),
            agent: provider().0,
            cwd: Some(home.path().display().to_string()),
            location: Some(Location::Native),
            title: None,
            native_session_id: None,
            model: None,
            side_session: false,
            account_profile: None,
            parent: None,
        }).unwrap();
        events::append(home.path(), &ThreadEvent {
            thread_id: id.clone(), seq: 1, at_ms: 1,
            event: AgentEvent::Started { native_session_id: "saved".into(), model: "model".into() },
        }).unwrap();
        let session = event_replay::replay(home.path(), &id.0).unwrap();

        for resume in [false, true] {
            let (fake, sup) = boot(FakeScript::new("native"));
            if resume {
                assert_eq!(sup.reconnect_owned_if_needed(
                    home.path(), id.clone(), &session, PermissionMode::Supervised, &Default::default(),
                ).unwrap(), id);
            } else {
                sup.restart_session(home.path(), id.clone(), &session, PermissionMode::Supervised).unwrap();
            }
            assert_eq!(fake.calls(), [FakeOp::Start(Location::Native)]);
            let (_, launched, _) = sup.start_meta(&id).unwrap();
            assert_eq!(launched.cwd, home.path());
            assert_eq!(launched.resume_native_id.as_deref(), resume.then_some("saved"));
        }
    }

    #[test]
    fn queued_turn_only_interrupts_on_explicit_request() {
        for (steer, mid_turn_prompt, expected) in [
            (false, false, QueuedTurnOutcome::Deferred),
            (false, true, QueuedTurnOutcome::SendWhileBusy),
            (true, false, QueuedTurnOutcome::Steered),
        ] {
            let mut script = FakeScript::new("native");
            script.capabilities.steer = steer;
            script.capabilities.mid_turn_prompt = mid_turn_prompt;
            script.after_start.push(AgentEvent::Status { status: RunStatus::Running });
            let (fake, sup) = boot(script);
            let rx = tap(&sup);
            let id = sup.start(&provider(), params()).unwrap();
            wait_until(&rx, |event| matches!(event.event, AgentEvent::Status { status: RunStatus::Running }));
            let parts = [super::super::PromptPart::Text("queued".into())];

            assert_eq!(sup.act_on_queued_turn(&id, QueuedTurnAction::Wait, &parts).unwrap(), QueuedTurnOutcome::Deferred);
            assert_eq!(sup.act_on_queued_turn(&id, QueuedTurnAction::SendWhileBusy, &parts).unwrap(), expected);
            assert!(!fake.calls().contains(&FakeOp::Interrupt));
            assert_eq!(sup.act_on_queued_turn(&id, QueuedTurnAction::Interrupt, &parts).unwrap(), QueuedTurnOutcome::Interrupted);
            assert!(fake.calls().contains(&FakeOp::Interrupt));
        }
    }

    #[test]
    fn clear_restarts_same_thread_and_keeps_id() {
        let (fake, sup) = boot(FakeScript::new("native-1"));
        let rx = tap(&sup);
        let id = sup.start(&provider(), params()).unwrap();
        let before = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
        assert_eq!(sup.list().len(), 1);
        sup.clear(&id).unwrap();
        let after = wait_until(&rx, |event| matches!(event.event, AgentEvent::Started { .. }));
        let listed = sup.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].thread_id, id);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|op| matches!(op, FakeOp::Start(_)))
                .count(),
            2
        );
        assert!(fake.calls().iter().any(|op| matches!(op, FakeOp::Stop)));
        let window = sup.events_since(&id, 0).unwrap();
        assert!(!window.truncated);
        let cleared_after = find(&sup.lock().sessions, &id).unwrap().cleared_after;
        let replacement = sup.events_for_replay(&id, cleared_after).unwrap();
        assert!(replacement.truncated);
        assert_eq!(replacement.events, window.events);
        let restarted = after.last().unwrap().seq;
        assert_eq!(window.events.first().unwrap().seq, restarted);
        assert!(restarted > before.last().unwrap().seq);
        sup.shutdown();
    }
}
