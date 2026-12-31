//! ライブセッションの所有者。
//!
//! `inner` はセッション表、再生リング、購読者の読み書きのあいだだけ持つ。
//! アダプタのメソッドと購読者の呼び出しは、そのロックを外してから行う。
//! ポンプは購読者一覧をロックの中で複製し、外してから呼ぶ。
//! 購読者は `shutdown` と `forget` を呼んではいけない。どちらもポンプの終了を待つ。

use crate::sys::now_ms;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::location::{self, HostOs, Location};
use super::proc::{ChildProc, ProcLine};
use super::{
    Adapter, AgentError, AgentEvent, ApprovalDecision, Availability, Capabilities, Live, ProviderId,
    RateLimitSnapshot, RateWindow, SentPrompt, SessionStatus, SlashCommand,
    StartParams, ThreadEvent, ThreadId, UsageState, EVENT_RING,
};
use crate::providers::account_transfer::{self, Conversation};
use crate::agent_projects::{self, Delivered, Member, memory};
use crate::event_replay::{self, ThreadMeta};
use crate::events::{self, Retention};
use crate::providers::provider_login::{self, ProviderLogin};
use crate::session::{PermissionMode, Session, Timestamp};
use crate::threads::ThreadKey;
use crate::project::work_split::UuidString;
use serde::{Deserialize, Serialize};

pub mod rpc;
mod resident;

use resident::Resident;
use rpc::SupervisorCall;

mod control;
mod limits;
mod pump;
mod query;
mod start;

use control::{ProjectDelivery, project_result, save_delivery};
#[cfg(test)]
use limits::parse_agy_limit;
pub use limits::probe_limit_at;
use pump::{deliver, deliver_at, pump, sending_key, take_sending_images};
use start::prepare_replacement_project;
#[cfg(test)]
use start::prepare_project;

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
    /// The last turn this process finished. `None` until it finishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<super::TurnOutcome>,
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
    last_outcome: Option<super::TurnOutcome>,
    pending: BTreeMap<String, super::ApprovalRequest>,
    /// Text and images of prompts being sent, until the images are in the log.
    sending_images: Vec<(String, Vec<PathBuf>)>,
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
    writer_lease: Weak<super::session_lease::ThreadWriterLease>,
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
            last_outcome: self.last_outcome.clone(),
        }
    }

    fn process(&self) -> Option<crate::desktop::resources::AgentProcess> {
        if self.status.is_exited() {
            return None;
        }
        let (pid, guest_pid) = self.live.process_ids()?;
        Some(crate::desktop::resources::AgentProcess {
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
use resident_call;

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

}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if self.owner {
            self.shutdown();
        }
    }
}

fn find<'a>(sessions: &'a [SessionRec], thread_id: &ThreadId) -> Option<&'a SessionRec> {
    sessions.iter().find(|session| &session.thread_id == thread_id)
}

impl ProjectDelivery {
    fn commit(self) {
        save_delivery(&self.home, &self.key, self.delivered);
    }
}

fn lock_of(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(test)]
mod tests;
