use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use super::rpc::{EventCursor, Snapshot, SubscriptionRecord, SubscriptionWindow, SupervisorCall};
use super::{AgentError, Backend, Capabilities, ProviderId, SubscriptionId};
use crate::watch::OwnedChanges;

const EVENT_INTERVAL: Duration = Duration::from_millis(100);
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(1);
const CATALOG_INTERVAL: Duration = Duration::from_secs(30);

type Transport =
    dyn Fn(SupervisorCall, Duration) -> Result<serde_json::Value, AgentError> + Send + Sync;
type Callback = dyn Fn(&Notice) + Send + Sync;

pub(super) enum Notice {
    Event(SubscriptionRecord),
    Gap(super::SubscriptionGap),
    History(OwnedChanges),
}

#[derive(Default)]
pub(super) struct State {
    pub snapshot: Snapshot,
    pub capabilities: HashMap<ProviderId, Capabilities>,
    pub closed: bool,
    revision: u64,
    next_sub: u64,
    subscribers: Vec<(SubscriptionId, Arc<Callback>)>,
}

pub(super) struct Resident {
    transport: Box<Transport>,
    state: Mutex<State>,
    refresh_revision: AtomicU64,
    cursor: Mutex<Option<EventCursor>>,
}

impl Resident {
    pub fn new(
        transport: impl Fn(SupervisorCall, Duration) -> Result<serde_json::Value, AgentError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            transport: Box::new(transport),
            // A live thread can be ready for input long before the first availability probe returns.
            state: Mutex::new(State {
                capabilities: crate::agent::builtin_adapters().into_iter()
                    .map(|adapter| (adapter.id(), adapter.capabilities())).collect(),
                ..State::default()
            }),
            refresh_revision: AtomicU64::new(0),
            cursor: Mutex::default(),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn subscribe(&self, callback: Arc<Callback>) -> SubscriptionId {
        let mut state = self.state();
        state.next_sub += 1;
        let id = SubscriptionId(state.next_sub);
        if !state.closed {
            state.subscribers.push((id, callback));
        }
        id
    }

    pub fn unsubscribe(&self, id: SubscriptionId) {
        self.state().subscribers.retain(|(sub, _)| *sub != id);
    }

    pub fn shutdown(&self) {
        let mut state = self.state();
        state.closed = true;
        state.subscribers.clear();
    }

    pub fn call<T: DeserializeOwned>(&self, call: SupervisorCall) -> Result<T, AgentError> {
        if self.state().closed {
            return Err(AgentError::SupervisorUnavailable {
                message: "接続を終了しました".into(),
            });
        }
        let mutation = call.is_mutation();
        if mutation && !matches!(&call, SupervisorCall::SetMcpEndpoint { .. }) {
            // Establish the live-event baseline before the first operation can emit events.
            let mut cursor = self
                .cursor
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if cursor.is_none() {
                let baseline: SubscriptionWindow = self
                    .request(SupervisorCall::Events { after: None })
                    .map_err(|error| AgentError::SupervisorUnavailable {
                        message: error.to_string(),
                    })?;
                *cursor = Some(baseline.cursor);
            }
        }
        let result = self.request(call);
        if mutation {
            self.refresh(false);
        }
        result
    }

    fn request<T: DeserializeOwned>(&self, call: SupervisorCall) -> Result<T, AgentError> {
        let mutation = call.is_mutation();
        let timeout = call.timeout();
        let value = (self.transport)(call, timeout).map_err(|error| match error {
            AgentError::SupervisorOutcomeUnknown { message } if !mutation => {
                AgentError::SupervisorUnavailable { message }
            }
            error => error,
        })?;
        serde_json::from_value(value).map_err(|error| {
            let message = error.to_string();
            if mutation {
                AgentError::SupervisorOutcomeUnknown { message }
            } else {
                AgentError::SupervisorUnavailable { message }
            }
        })?
    }

    fn refresh(&self, probe_providers: bool) -> bool {
        if self.state().closed {
            return false;
        }
        let revision = self.refresh_revision.fetch_add(1, Ordering::Relaxed) + 1;
        let mut snapshot: Snapshot =
            match self.request(SupervisorCall::Snapshot { probe_providers }) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    crate::dlog::err("supervisor.snapshot", &error.to_string());
                    return false;
                }
            };
        let mut state = self.state();
        if state.closed {
            return false;
        }
        // Provider probes can spawn external commands. Keep their result even if
        // a concurrent operation has already refreshed the execution state.
        if probe_providers {
            state.capabilities = snapshot.providers.iter().map(|info| (info.id.clone(), info.capabilities)).collect();
            state.snapshot.providers = std::mem::take(&mut snapshot.providers);
        }
        if revision <= state.revision {
            return true;
        }
        snapshot.providers = std::mem::take(&mut state.snapshot.providers);
        let before = &state.snapshot;
        let old = before
            .threads
            .iter()
            .map(|entry| (entry.info.thread_id.as_str(), entry))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut ids = BTreeSet::new();
        let new = snapshot
            .threads
            .iter()
            .map(|entry| {
                let id = entry.info.thread_id.as_str();
                if old.get(id).is_none_or(|previous| {
                    previous.info.status != entry.info.status
                        || previous.generation != entry.generation
                        || previous.pending_requests != entry.pending_requests
                }) {
                    ids.insert(id.to_owned());
                }
                id
            })
            .collect::<BTreeSet<_>>();
        ids.extend(
            old.keys()
                .filter(|id| !new.contains(*id))
                .map(|id| (*id).to_owned()),
        );
        state.snapshot = snapshot;
        state.revision = revision;
        drop(state);
        if !ids.is_empty() {
            self.notify(Notice::History(OwnedChanges { ids, full: false }));
        }
        true
    }

    fn poll_events(&self) -> Option<SubscriptionWindow> {
        let cursor = self
            .cursor
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let after = cursor.clone();
        // Only initialization is shared with operations. Continued polling never
        // holds the cursor lock while waiting on the socket.
        let initial_cursor = if after.is_none() {
            Some(cursor)
        } else {
            drop(cursor);
            None
        };
        let window: SubscriptionWindow = match self.request(SupervisorCall::Events { after }) {
            Ok(window) => window,
            Err(error) => {
                crate::dlog::err("supervisor.events", &error.to_string());
                return None;
            }
        };
        if let Some(mut cursor) = initial_cursor {
            *cursor = Some(window.cursor.clone());
        } else {
            *self
                .cursor
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(window.cursor.clone());
        }
        Some(window)
    }

    fn publish_events(&self, window: SubscriptionWindow) {
        let gap = if window.restarted {
            Some(super::SubscriptionGap::Restarted)
        } else if window.truncated {
            Some(super::SubscriptionGap::Truncated)
        } else {
            None
        };
        if let Some(gap) = gap {
            self.notify(Notice::Gap(gap));
            self.notify(Notice::History(OwnedChanges {
                full: true,
                ..Default::default()
            }));
        }
        for record in window.events {
            self.notify(Notice::Event(record));
        }
    }

    fn notify(&self, notice: Notice) {
        let subscribers = self.state().subscribers.clone();
        for (_, callback) in subscribers {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(&notice))).is_err()
            {
                crate::dlog::err("supervisor.events", "subscriber panicked");
            }
        }
    }
}

pub(super) fn start(backend: Weak<Backend>) -> std::io::Result<()> {
    let (reload_catalog, catalog_reloads) = mpsc::channel();
    let catalog = backend.clone();
    // Probes start external commands. Events and execution state must not wait for them.
    std::thread::Builder::new()
        .name("supervisor-catalog".into())
        .spawn(move || loop {
            let loaded = {
                let Some(backend) = catalog.upgrade() else {
                    break;
                };
                let Backend::Resident(resident) = backend.as_ref() else {
                    unreachable!()
                };
                resident.refresh(true)
            };
            let wait = if loaded { CATALOG_INTERVAL } else { SNAPSHOT_INTERVAL };
            if catalog_reloads.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Disconnected) {
                break;
            }
        })?;
    std::thread::Builder::new()
        .name("supervisor-resident".into())
        .spawn(move || {
            let mut last_snapshot = None::<Instant>;
            loop {
                {
                    let Some(backend) = backend.upgrade() else {
                        break;
                    };
                    let Backend::Resident(resident) = backend.as_ref() else {
                        unreachable!()
                    };
                    if resident.state().closed {
                        break;
                    }
                    let window = resident.poll_events();
                    let state_changed = window.as_ref().is_some_and(|window| {
                        use crate::agent::AgentEvent;
                        if window.restarted {
                            let _ = reload_catalog.send(());
                        }
                        window.restarted || window.truncated || window.events.iter().any(|record| {
                            matches!(&record.event.event,
                                AgentEvent::Started { .. } | AgentEvent::Status { .. } |
                                AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. } |
                                AgentEvent::Approval { .. } | AgentEvent::ApprovalResolved { .. } |
                                AgentEvent::Exited { .. })
                        })
                    });
                    if state_changed || last_snapshot.is_none_or(|last| last.elapsed() >= SNAPSHOT_INTERVAL) {
                        resident.refresh(false);
                        last_snapshot = Some(Instant::now());
                    }
                    if let Some(window) = window {
                        resident.publish_events(window);
                    }
                }
                std::thread::sleep(EVENT_INTERVAL);
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::Supervisor;
    use super::*;
    use crate::agent::fake::{FakeAdapter, FakeScript};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Condvar;

    #[test]
    fn a_slow_provider_probe_does_not_hold_back_events_or_state() {
        let mut script = FakeScript::new("native");
        script.provider_id = Some("codex".into());
        script.capabilities.steer = false;
        let local = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let provider = ProviderId("codex".into());
        let id = local.start(&provider, crate::agent::StartParams {
            project: None, cwd: ".".into(), location: crate::agent::location::Location::Native,
            additional_folders: vec![], model: None, initial_prompt: None, resume_native_id: None,
            fork_from_native_id: None, permission_mode: crate::session::PermissionMode::Supervised,
            side_session: false, effort: None, account_profile: None, service_tier: None,
        }).unwrap();
        let probe = Arc::new((Mutex::new(false), Condvar::new()));
        let (started, probe_started) = mpsc::channel();
        let (events, snapshots) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let until = |label: &str, ready: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                assert!(Instant::now() < deadline, "{label}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let resident = Supervisor::resident({
            let (probe, events, snapshots) = (Arc::clone(&probe), Arc::clone(&events), Arc::clone(&snapshots));
            let failed = std::sync::atomic::AtomicBool::new(false);
            move |call, timeout| {
                match &call {
                    SupervisorCall::Snapshot { probe_providers: true } => {
                        let _ = started.send(timeout);
                        let released = probe.0.lock().unwrap();
                        drop(probe.1.wait_while(released, |released| !*released).unwrap());
                        if !failed.swap(true, Ordering::Relaxed) {
                            return Err(AgentError::SupervisorOutcomeUnknown { message: "timed out".into() });
                        }
                    }
                    SupervisorCall::Snapshot { probe_providers: false } => { snapshots.fetch_add(1, Ordering::Relaxed); }
                    SupervisorCall::Events { .. } => { events.fetch_add(1, Ordering::Relaxed); }
                    _ => {}
                }
                Ok(call.apply(&local).unwrap())
            }
        }).unwrap();

        let timeout = probe_started.recv_timeout(Duration::from_secs(10)).unwrap();
        let (events_before, snapshots_before) = (events.load(Ordering::Relaxed), snapshots.load(Ordering::Relaxed));
        until("events stopped during the provider probe", &|| events.load(Ordering::Relaxed) >= events_before + 3);
        until("state stopped during the provider probe", &|| snapshots.load(Ordering::Relaxed) >= snapshots_before + 2);
        assert!(resident.providers().is_empty());
        let before = resident.thread_capabilities(&id);
        let by_provider = resident.provider_capabilities(&provider);

        *probe.0.lock().unwrap() = true;
        probe.1.notify_all();
        until("the probe was not retried after a failure", &|| !resident.providers().is_empty());
        assert!(before.unwrap().steer);
        assert_eq!(by_provider, before);
        assert!(!resident.thread_capabilities(&id).unwrap().steer, "the server's capabilities take precedence");
        assert!(timeout > SupervisorCall::Snapshot { probe_providers: false }.timeout());
    }
}
