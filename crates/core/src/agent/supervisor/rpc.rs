use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{LimitEvent, ProviderInfo, QueuedTurnAction, Supervisor, ThreadInfo};
use crate::providers::account_transfer::Conversation;
use crate::agent::location::Location;
use crate::agent::{
    AgentError, ApprovalDecision, ApprovalRequest, EVENT_RING, PromptPart, ProviderId, StartParams,
    ThreadEvent, ThreadId, TurnOptions, UsageState,
};
use crate::event_replay::ThreadMeta;
use crate::events::Retention;
use crate::mcp_selection::Endpoint;
use crate::desktop::resources::AgentProcess;
use crate::session::{ApprovalReview, PermissionMode, Session, Timestamp};
use crate::terminal_history::TerminalConversation;
use crate::project::work_split::UuidString;

pub const METHOD: &str = "supervisor.call";

/// Operations on the local execution owner, over the authenticated desktop link.
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum SupervisorCall {
    Start {
        provider: ProviderId,
        params: StartParams,
    },
    ReserveThreadId,
    StartReserved {
        provider: ProviderId,
        params: StartParams,
        thread: ThreadId,
    },
    ResumeSaved {
        base: PathBuf,
        thread: ThreadId,
        session: Session,
        permission: PermissionMode,
        options: TurnOptions,
    },
    ResumeSavedChild {
        base: PathBuf,
        session: Session,
        parent: ThreadId,
        permission: PermissionMode,
        options: TurnOptions,
    },
    ResumeOwned {
        provider: ProviderId,
        params: StartParams,
        thread: ThreadId,
        seq: u64,
    },
    ResumeDelegated {
        thread: ThreadId,
        options: TurnOptions,
    },
    ReconnectOwnedIfNeeded {
        base: PathBuf,
        thread: ThreadId,
        session: Session,
        permission: PermissionMode,
        options: TurnOptions,
    },
    RestartSession {
        base: PathBuf,
        thread: ThreadId,
        session: Session,
        permission: PermissionMode,
    },
    ImportTerminalHistory {
        base: PathBuf,
        item: TerminalConversation,
    },
    RestartOwned {
        provider: ProviderId,
        params: StartParams,
        thread: ThreadId,
        seq: u64,
        previous: Option<String>,
    },
    StartDelegated {
        thread: ThreadId,
        provider: ProviderId,
        params: StartParams,
        parent: ThreadId,
    },
    StartRemoteChild {
        provider: ProviderId,
        params: StartParams,
    },
    ForkOwned {
        base: PathBuf,
        provider: ProviderId,
        params: StartParams,
        parent: ThreadId,
        title: String,
        native_history: Option<Session>,
    },
    SetMcpEndpoint {
        endpoint: Option<Endpoint>,
    },
    PersistFailedFreshSwitchAnchor {
        base: PathBuf,
        meta: ThreadMeta,
        error: String,
    },
    PruneEvents {
        base: PathBuf,
        now: Timestamp,
        retention: Retention,
    },
    Send {
        thread: ThreadId,
        text: String,
    },
    SendPrompt {
        thread: ThreadId,
        parts: Vec<PromptPart>,
        options: TurnOptions,
    },
    SendPromptResumingDelegated {
        thread: ThreadId,
        parts: Vec<PromptPart>,
        options: TurnOptions,
    },
    RetryApprovalReview {
        thread: ThreadId,
        review: ApprovalReview,
    },
    SetGoal {
        thread: ThreadId,
        objective: String,
    },
    PauseGoal {
        thread: ThreadId,
    },
    ResumeGoal {
        thread: ThreadId,
    },
    ClearGoal {
        thread: ThreadId,
    },
    McpStatus {
        thread: ThreadId,
    },
    ReconnectMcp {
        thread: ThreadId,
        name: String,
    },
    AuthenticateMcp {
        thread: ThreadId,
        name: String,
    },
    Compact {
        thread: ThreadId,
    },
    CompactAutomatically {
        thread: ThreadId,
        used_percent: f64,
        threshold_percent: u8,
    },
    CompactAfterCacheExpiry {
        thread: ThreadId,
        idle_cutoff_ms: u64,
    },
    Revert {
        thread: ThreadId,
        before_turn_id: String,
    },
    SetName {
        thread: ThreadId,
        name: String,
    },
    SetPermissionMode {
        thread: ThreadId,
        mode: PermissionMode,
    },
    SwitchAccount {
        base: PathBuf,
        thread: ThreadId,
        provider: String,
        location: Location,
        cwd: PathBuf,
        native_id: String,
        current: Option<String>,
        profile: Option<String>,
        /// The caller sends the returned prompts again. An app from before this field does not.
        #[serde(default)]
        resend: bool,
    },
    ThreadForMcpCaller {
        key: String,
    },
    AnswerInput {
        thread: ThreadId,
        approval_id: String,
        answers: BTreeMap<String, Vec<String>>,
    },
    Clear {
        thread: ThreadId,
    },
    ActOnQueuedTurn {
        thread: ThreadId,
        action: QueuedTurnAction,
        parts: Vec<PromptPart>,
    },
    Steer {
        thread: ThreadId,
        text: String,
    },
    SteerPrompt {
        thread: ThreadId,
        parts: Vec<PromptPart>,
    },
    Interrupt {
        thread: ThreadId,
    },
    Approve {
        thread: ThreadId,
        approval_id: String,
        decision: ApprovalDecision,
    },
    Stop {
        thread: ThreadId,
    },
    HibernateIdle {
        now_ms: Timestamp,
        idle_ms: u64,
        keep: Vec<ThreadId>,
    },
    Forget {
        thread: ThreadId,
    },
    HasActiveWork,
    List,
    Status {
        thread: ThreadId,
    },
    SessionGeneration {
        thread: ThreadId,
    },
    StartMeta {
        thread: ThreadId,
    },
    HistoryState {
        thread: ThreadId,
    },
    LastEventSeq {
        thread: ThreadId,
    },
    CreatedAtMs,
    EventsSince {
        thread: ThreadId,
        seq: u64,
    },
    EventsForReplay {
        thread: ThreadId,
        seq: u64,
    },
    Snapshot {
        probe_providers: bool,
    },
    Events {
        after: Option<EventCursor>,
    },
}

impl SupervisorCall {
    pub fn timeout(&self) -> Duration {
        use SupervisorCall::*;
        Duration::from_secs(match self {
            StartDelegated { .. } => 240,
            // A probe starts every provider's CLI once.
            Snapshot { probe_providers: true } => 60,
            // Allow the Claude (10s) and Codex (15s) status requests to finish.
            McpStatus { .. } => 20,
            Start { .. }
            | StartReserved { .. }
            | StartRemoteChild { .. }
            | ResumeSaved { .. }
            | ResumeSavedChild { .. }
            | ResumeOwned { .. }
            | ResumeDelegated { .. }
            | ReconnectOwnedIfNeeded { .. }
            | RestartSession { .. }
            | RestartOwned { .. }
            | ForkOwned { .. }
            | SwitchAccount { .. }
            | Send { .. }
            | SendPrompt { .. }
            | SendPromptResumingDelegated { .. }
            | Steer { .. }
            | SteerPrompt { .. }
            | ActOnQueuedTurn { .. }
            | Clear { .. } => 120, // A WSL launch can wait for two stalled wsl.exe connections.
            _ => 5,
        })
    }

    pub fn is_mutation(&self) -> bool {
        !matches!(
            self,
            Self::Snapshot { .. }
                | Self::Events { .. }
                | Self::HasActiveWork
                | Self::List
                | Self::Status { .. }
                | Self::SessionGeneration { .. }
                | Self::StartMeta { .. }
                | Self::HistoryState { .. }
                | Self::LastEventSeq { .. }
                | Self::CreatedAtMs
                | Self::EventsSince { .. }
                | Self::EventsForReplay { .. }
                | Self::ThreadForMcpCaller { .. }
                | Self::McpStatus { .. }
        )
    }

    /// The encoded result preserves provider errors separately from transport failures.
    pub fn apply(self, supervisor: &Supervisor) -> serde_json::Result<Value> {
        match self {
            Self::Start { provider, params } => reply(supervisor.start(&provider, params)),
            Self::ReserveThreadId => reply(supervisor.reserve_thread_id()),
            Self::StartReserved {
                provider,
                params,
                thread,
            } => reply(supervisor.start_reserved(&provider, params, thread)),
            Self::ResumeSaved {
                base,
                thread,
                session,
                permission,
                options,
            } => reply(supervisor.resume_saved(&base, thread, &session, permission, &options)),
            Self::ResumeSavedChild {
                base,
                session,
                parent,
                permission,
                options,
            } => {
                reply(supervisor.resume_saved_child(&base, &session, parent, permission, &options))
            }
            Self::ResumeOwned {
                provider,
                params,
                thread,
                seq,
            } => reply(supervisor.resume_owned(&provider, params, thread, seq)),
            Self::ResumeDelegated { thread, options } => {
                reply(supervisor.resume_delegated(&thread, &options))
            }
            Self::ReconnectOwnedIfNeeded {
                base,
                thread,
                session,
                permission,
                options,
            } => reply(
                supervisor.reconnect_owned_if_needed(&base, thread, &session, permission, &options),
            ),
            Self::RestartSession {
                base,
                thread,
                session,
                permission,
            } => reply(supervisor.restart_session(&base, thread, &session, permission)),
            Self::ImportTerminalHistory { base, item } => reply(
                supervisor
                    .import_terminal_history(&base, &item)
                    .map_err(|message| AgentError::Io { message }),
            ),
            Self::RestartOwned {
                provider,
                params,
                thread,
                seq,
                previous,
            } => {
                reply(supervisor.restart_owned(&provider, params, thread, seq, previous.as_deref()))
            }
            Self::StartDelegated {
                thread,
                provider,
                params,
                parent,
            } => reply(supervisor.start_delegated_reserved(&provider, params, parent, thread)),
            Self::StartRemoteChild { provider, params } => {
                reply(supervisor.start_remote_child(&provider, params))
            }
            Self::ForkOwned {
                base,
                provider,
                params,
                parent,
                title,
                native_history,
            } => reply(supervisor.fork_owned(
                &base,
                &provider,
                params,
                parent,
                title,
                native_history.as_ref(),
            )),
            Self::SetMcpEndpoint { endpoint } => reply(supervisor.set_mcp_endpoint(endpoint)),
            Self::PersistFailedFreshSwitchAnchor { base, meta, error } => reply(
                supervisor
                    .persist_failed_fresh_switch_anchor(&base, &meta, error)
                    .map_err(|message| AgentError::Io { message }),
            ),
            Self::PruneEvents {
                base,
                now,
                retention,
            } => reply(
                supervisor
                    .prune_events(&base, now, retention)
                    .map_err(|message| AgentError::Io { message }),
            ),
            Self::Send { thread, text } => reply(supervisor.send(&thread, &text)),
            Self::SendPrompt {
                thread,
                parts,
                options,
            } => reply(supervisor.send_prompt_with_options(&thread, &parts, &options)),
            Self::SendPromptResumingDelegated {
                thread,
                parts,
                options,
            } => reply(supervisor.send_prompt_resuming_delegated(&thread, &parts, &options)),
            Self::RetryApprovalReview { thread, review } => {
                reply(supervisor.retry_approval_review(&thread, &review))
            }
            Self::SetGoal { thread, objective } => reply(supervisor.set_goal(&thread, &objective)),
            Self::PauseGoal { thread } => reply(supervisor.pause_goal(&thread)),
            Self::ResumeGoal { thread } => reply(supervisor.resume_goal(&thread)),
            Self::ClearGoal { thread } => reply(supervisor.clear_goal(&thread)),
            Self::McpStatus { thread } => reply(supervisor.mcp_status(&thread)),
            Self::ReconnectMcp { thread, name } => reply(supervisor.reconnect_mcp(&thread, &name)),
            Self::AuthenticateMcp { thread, name } => {
                reply(supervisor.authenticate_mcp(&thread, &name))
            }
            Self::Compact { thread } => reply(supervisor.compact(&thread)),
            Self::CompactAutomatically {
                thread,
                used_percent,
                threshold_percent,
            } => reply(supervisor.compact_automatically(&thread, used_percent, threshold_percent)),
            Self::CompactAfterCacheExpiry {
                thread,
                idle_cutoff_ms,
            } => reply(supervisor.compact_after_cache_expiry(&thread, idle_cutoff_ms)),
            Self::Revert {
                thread,
                before_turn_id,
            } => reply(supervisor.revert(&thread, &before_turn_id)),
            Self::SetName { thread, name } => reply(supervisor.set_name(&thread, &name)),
            Self::SetPermissionMode { thread, mode } => {
                reply(supervisor.set_permission_mode(&thread, &mode))
            }
            Self::SwitchAccount {
                base,
                thread,
                provider,
                location,
                cwd,
                native_id,
                current,
                profile,
                resend,
            } => reply(supervisor.switch_account(
                &base,
                &thread,
                Conversation {
                    provider: &provider,
                    location: &location,
                    cwd: &cwd,
                    native_id: &native_id,
                },
                current.as_deref(),
                profile,
                resend,
            )),
            Self::ThreadForMcpCaller { key } => reply(supervisor.thread_for_mcp_caller(&key)),
            Self::AnswerInput {
                thread,
                approval_id,
                answers,
            } => reply(supervisor.answer_input(&thread, &approval_id, &answers)),
            Self::Clear { thread } => reply(supervisor.clear(&thread)),
            Self::ActOnQueuedTurn {
                thread,
                action,
                parts,
            } => reply(supervisor.act_on_queued_turn(&thread, action, &parts)),
            Self::Steer { thread, text } => reply(supervisor.steer(&thread, &text)),
            Self::SteerPrompt { thread, parts } => reply(supervisor.steer_prompt(&thread, &parts)),
            Self::Interrupt { thread } => reply(supervisor.interrupt(&thread)),
            Self::Approve {
                thread,
                approval_id,
                decision,
            } => reply(supervisor.approve(&thread, &approval_id, decision)),
            Self::Stop { thread } => reply(supervisor.stop(&thread)),
            Self::HibernateIdle {
                now_ms,
                idle_ms,
                keep,
            } => reply(supervisor.hibernate_idle(now_ms, idle_ms, &keep)),
            Self::Forget { thread } => reply(supervisor.forget(&thread)),
            Self::SessionGeneration { thread } => {
                reply(supervisor.session_generation_current(&thread))
            }
            Self::Status { thread } => reply(supervisor.status_current(&thread)),
            Self::StartMeta { thread } => reply(supervisor.start_meta_current(&thread)),
            Self::List => reply(supervisor.list_current()),
            Self::HasActiveWork => reply(Ok(supervisor.has_active_work())),
            Self::HistoryState { thread } => reply(supervisor.history_state(&thread)),
            Self::LastEventSeq { thread } => reply(supervisor.last_event_seq(&thread)),
            Self::CreatedAtMs => reply(supervisor.created_at_ms()),
            Self::EventsSince { thread, seq } => reply(supervisor.events_since(&thread, seq)),
            Self::EventsForReplay { thread, seq } => {
                reply(supervisor.events_for_replay(&thread, seq))
            }
            Self::Snapshot { probe_providers } => reply(Ok(supervisor.snapshot(probe_providers))),
            Self::Events { after } => reply(Ok(supervisor.subscription_events(after))),
        }
    }
}

fn reply<T: Serialize>(result: Result<T, AgentError>) -> serde_json::Result<Value> {
    serde_json::to_value(result)
}

/// A display-only view of the execution owner.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub threads: Vec<DisplayThread>,
    pub providers: Vec<ProviderInfo>,
    pub usage: Vec<(ProviderId, Option<String>, UsageState)>,
    pub agent_processes: Vec<AgentProcess>,
    pub limit_probe_providers: Vec<ProviderId>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayThread {
    pub info: ThreadInfo,
    pub params: StartParams,
    pub generation: u64,
    pub mcp_caller: String,
    pub pending_requests: Vec<ApprovalRequest>,
    pub latest_limit: Option<UsageState>,
}

impl Snapshot {
    pub(super) fn thread(&self, id: &ThreadId) -> Option<&DisplayThread> {
        self.threads
            .iter()
            .find(|entry| &entry.info.thread_id == id)
    }
}

impl DisplayThread {
    pub(super) fn start_meta(&self) -> (ProviderId, StartParams, Option<String>) {
        (
            self.info.provider.clone(),
            self.params.clone(),
            self.info.native_session_id.clone(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCursor {
    pub generation: UuidString,
    pub seq: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SubscriptionRecord {
    pub event: ThreadEvent,
    pub limit: Option<LimitEvent>,
}

#[derive(Serialize, Deserialize)]
pub struct SubscriptionWindow {
    pub cursor: EventCursor,
    pub events: Vec<SubscriptionRecord>,
    /// A gap in the same execution owner's event journal.
    pub truncated: bool,
    pub restarted: bool,
}

pub(super) struct EventJournal {
    generation: UuidString,
    seq: u64,
    ring: VecDeque<JournalEntry>,
}

struct JournalEntry {
    record: SubscriptionRecord,
    published: bool,
}

impl EventJournal {
    pub(super) fn new() -> Self {
        Self {
            generation: UuidString::new_v4(),
            seq: 0,
            ring: VecDeque::new(),
        }
    }

    pub(super) fn push(&mut self, event: &ThreadEvent, limit: Option<LimitEvent>) -> u64 {
        self.seq += 1;
        if self.ring.len() >= EVENT_RING {
            self.ring.pop_front();
        }
        self.ring.push_back(JournalEntry {
            record: SubscriptionRecord {
                event: event.clone(),
                limit,
            },
            published: false,
        });
        self.seq
    }

    /// Publish after the existing subscribers, including the history writer, finish.
    pub(super) fn publish(&mut self, seq: u64) {
        let first = self.seq + 1 - self.ring.len() as u64;
        if let Some(entry) = seq
            .checked_sub(first)
            .and_then(|index| self.ring.get_mut(index as usize))
        {
            entry.published = true;
        }
    }

    pub(super) fn window(&self, after: Option<EventCursor>) -> SubscriptionWindow {
        // The first read establishes a position without replaying old approvals.
        let (after, restarted) = match after {
            Some(cursor) if cursor.generation == self.generation => (cursor.seq, false),
            Some(_) => (0, true),
            None => (self.seq, false),
        };
        let retained_after = self.seq - self.ring.len() as u64;
        let start = after.clamp(retained_after, self.seq);
        let skip = (start - retained_after) as usize;
        let events: Vec<_> = self
            .ring
            .range(skip..)
            .take(128)
            // TurnStarted already identifies a live input target in the supervisor.
            // Keep journal order, but let the UI steer while its history write is in flight.
            .take_while(|entry| {
                entry.published
                    || matches!(entry.record.event.event, crate::agent::AgentEvent::TurnStarted { .. })
            })
            .map(|entry| entry.record.clone())
            .collect();
        SubscriptionWindow {
            cursor: EventCursor {
                generation: self.generation.clone(),
                seq: start + events.len() as u64,
            },
            events,
            truncated: !restarted && after < retained_after,
            restarted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEvent;

    #[test]
    fn a_turn_start_can_be_seen_once_during_its_write_without_skipping_history() {
        let mut journal = EventJournal::new();
        let cursor = journal.window(None).cursor;
        let mut event = ThreadEvent {
            thread_id: ThreadId("h-0000000000000001".into()),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::TurnCompleted {
                turn_id: "first".into(),
                outcome: crate::agent::TurnOutcome::Completed,
            },
        };
        let finished = journal.push(&event, None);
        event.seq += 1;
        event.event = AgentEvent::TurnStarted { turn_id: "next".into() };
        let started = journal.push(&event, None);
        assert!(journal.window(Some(cursor.clone())).events.is_empty());
        journal.publish(finished);
        let window = journal.window(Some(cursor));
        assert_eq!(window.events.iter().map(|entry| entry.event.seq).collect::<Vec<_>>(), [1, 2]);
        journal.publish(started);
        assert!(journal.window(Some(window.cursor)).events.is_empty());
    }

    #[test]
    fn event_window_distinguishes_unpublished_records_retention_and_restart() {
        let mut journal = EventJournal::new();
        let start = journal.window(None).cursor;
        let mut event = ThreadEvent {
            thread_id: ThreadId("h-0000000000000001".into()),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::Exited { code: Some(0) },
        };
        let first = journal.push(&event, None);
        event.seq = 2;
        let second = journal.push(&event, None);
        journal.publish(second);
        assert!(journal.window(Some(start.clone())).events.is_empty());
        journal.publish(first);
        let window = journal.window(Some(start.clone()));
        assert_eq!(
            window
                .events
                .iter()
                .map(|entry| entry.event.seq)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(!window.truncated);
        assert!(journal.window(Some(window.cursor)).events.is_empty());

        for _ in 0..EVENT_RING {
            event.seq += 1;
            let seq = journal.push(&event, None);
            journal.publish(seq);
        }
        let window = journal.window(Some(start.clone()));
        assert!(window.truncated);
        assert!(!window.restarted);
        assert_eq!(window.events.first().unwrap().event.seq, 3);

        let window = EventJournal::new().window(Some(start));
        assert!(window.restarted);
        assert!(!window.truncated);
    }
}
