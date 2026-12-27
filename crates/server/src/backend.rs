use hisyocode_core::permit::DecideReq;
use hisyocode_core::send::SendReq;
use hisyocode_core::session::Session;
use hisyocode_core::threads::MetaStore;

/// Sessions, send, and permit. The transport calls this and does not reimplement them.
pub trait Backend: Send {
    fn sessions(&self) -> Vec<Session>;
    fn send(&mut self, req: SendReq) -> Result<String, String>;
    fn decide(&mut self, req: DecideReq) -> Result<String, String>;

    /// Empty store. Callers that do not override this do not persist threads.
    fn load_threads(&self) -> Result<MetaStore, &'static str> {
        Ok(MetaStore::default())
    }

    fn save_threads(&mut self, _store: &MetaStore) -> Result<(), &'static str> {
        Ok(())
    }

    fn save_thread_edits(&mut self, _before: &MetaStore, after: &MetaStore) -> Result<(), &'static str> {
        self.save_threads(after)
    }

    fn edit_threads<T>(&mut self, edit: impl FnOnce(&mut MetaStore) -> (T, bool)) -> Result<T, &'static str> {
        let mut store = self.load_threads()?;
        let (result, changed) = edit(&mut store);
        if changed {
            self.save_threads(&store)?;
        }
        Ok(result)
    }

    fn update_thread_pin(&mut self, key: hisyocode_core::threads::ThreadKey, change: hisyocode_core::threads::ThreadPin) -> Result<(), &'static str> {
        let mut store = self.load_threads()?;
        store.change_pin(key, change, self.now_ms());
        self.save_threads(&store)
    }

    fn now_ms(&self) -> u64 {
        0
    }

    /// 所有しているプロバイダプロセス。未配線のバックエンドは `None`。
    fn supervisor(&self) -> Option<&hisyocode_core::agent::Supervisor> {
        None
    }

    fn guest_session(&self, key: &hisyocode_core::threads::ThreadKey) -> Option<Session> {
        self.sessions().into_iter().find(|session| &hisyocode_core::threads::ThreadKey::of(session) == key)
    }

    fn phone_home(&self) -> Option<std::path::PathBuf> { None }

    fn phone_sessions(&self) -> Vec<Session> { self.sessions() }

    fn phone_sidebar(&self) -> Option<crate::phone::phone_sidebar::PhoneSidebar> { None }

    fn mcp_remotes(&self) -> Option<crate::mcp::RemoteCall> { None }

    fn load_queue(&self) -> Result<hisyocode_core::queue::QueueStore, &'static str> {
        Ok(hisyocode_core::queue::QueueStore::default())
    }

    fn update_queue<T>(
        &mut self,
        apply: impl FnOnce(&mut hisyocode_core::queue::QueueStore) -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        apply(&mut self.load_queue().map_err(|_| "queue file")?)
    }

    fn events_since(
        &self,
        _thread_id: &str,
        _seq: u64,
    ) -> Result<hisyocode_core::agent::EventWindow, &'static str> {
        Ok(hisyocode_core::agent::EventWindow {
            events: Vec::new(),
            truncated: false,
        })
    }

    fn load_pending(&self) -> Result<hisyocode_core::queue::pending::PendingQueue, &'static str> {
        Ok(hisyocode_core::queue::pending::PendingQueue {
            version: 1,
            items: Vec::new(),
        })
    }

    fn save_pending(
        &mut self,
        _queue: &hisyocode_core::queue::pending::PendingQueue,
    ) -> Result<(), &'static str> {
        Ok(())
    }
}

/// Production backend. Delegates observational APIs to `hisyocode_core` and owns a `Supervisor`.
pub struct CoreBackend {
    supervisor: std::sync::Arc<hisyocode_core::agent::Supervisor>,
    mcp_remotes: Option<crate::mcp::RemoteCall>,
    phone_sidebar: Option<crate::phone::phone_sidebar::PhoneSidebar>,
}

impl Default for CoreBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for CoreBackend {
    fn clone(&self) -> Self {
        Self {
            supervisor: std::sync::Arc::clone(&self.supervisor),
            mcp_remotes: self.mcp_remotes.clone(),
            phone_sidebar: self.phone_sidebar.clone(),
        }
    }
}

impl CoreBackend {
    /// 既存のアプリ所有 `Supervisor` を使う。イベント永続化は所有側に任せる。
    pub fn with_supervisor(supervisor: hisyocode_core::agent::Supervisor) -> Self {
        Self { supervisor: std::sync::Arc::new(supervisor), mcp_remotes: None, phone_sidebar: None }
    }

    pub fn with_phone_sidebar(mut self, sidebar: crate::phone::phone_sidebar::PhoneSidebar) -> Self {
        self.phone_sidebar = Some(sidebar);
        self
    }

    pub fn with_mcp_remotes(mut self, remotes: crate::mcp::RemoteCall) -> Self {
        self.mcp_remotes = Some(remotes);
        self
    }

    pub fn new() -> Self {
        use hisyocode_core::agent::{AgyAdapter, ClaudeAdapter, CodexAdapter, DeepSeekAdapter, GrokAdapter, OpenCodeAdapter, SakanaAdapter, Supervisor};
        use std::sync::Arc;
        let mut adapters: Vec<Arc<dyn hisyocode_core::agent::Adapter>> = vec![
            Arc::new(CodexAdapter::new()),
            Arc::new(ClaudeAdapter::new()),
            Arc::new(OpenCodeAdapter::new()),
            Arc::new(AgyAdapter::new()),
            Arc::new(GrokAdapter::new()),
            Arc::new(DeepSeekAdapter::new()),
            Arc::new(SakanaAdapter),
            Arc::new(hisyocode_core::agent::acp::AcpAdapter::cursor()),
            Arc::new(hisyocode_core::agent::acp::AcpAdapter::devin()),
        ];
        adapters.extend(hisyocode_core::agent::acp::AcpAdapter::registered(&hisyocode_core::sys::home_dir()));
        let supervisor = Arc::new(Supervisor::new(adapters));
        hisyocode_core::event_replay::persist_supervised(hisyocode_core::sys::home_dir(), &supervisor);
        Self { supervisor, mcp_remotes: None, phone_sidebar: None }
    }
}

#[cfg(test)]
mod core_backend_tests {
    use super::*;
    use hisyocode_core::agent::{FakeAdapter, FakeScript, ProviderId, StartParams, location::Location};
    use hisyocode_core::session::PermissionMode;
    use std::sync::Arc;

    #[test]
    fn guest_thread_composes_internal_switch_anchor_once() {
        use hisyocode_core::{
            agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, ThreadId},
            event_replay::{self, ThreadMeta},
            remote::guest_links::{self, Lifetime},
            providers::provider_switch::{self, ProviderSwitchStore, SwitchChain, SwitchSegment},
            threads::ThreadKey,
        };
        let _isolated = super::tests::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let anchor_id = "h-guest-switch-anchor";
        let anchor = ThreadKey(format!("codex/{anchor_id}"));
        let next = ThreadKey("claude/h-guest-switch-next".into());
        for (provider, id, native_id, message) in [
            ("codex", anchor_id, "native-guest-anchor", "Original message"),
            ("claude", "h-guest-switch-next", "native-guest-next", "Continued message"),
        ] {
            event_replay::save_meta(&home, &ThreadMeta {
                side_session: false, account_profile: None, thread_id: id.into(), agent: provider.into(),
                cwd: None, location: None, title: None, native_session_id: Some(native_id.into()),
                model: None, parent: None,
            }).unwrap();
            for (seq, event) in [
                AgentEvent::Started { native_session_id: native_id.into(), model: "m".into() },
                AgentEvent::TurnStarted { turn_id: "t".into() },
                AgentEvent::Item {
                    turn_id: "t".into(), item_id: "u".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: message.into(), exit_code: None, outcome: None,
                },
            ].into_iter().enumerate() {
                event_replay::append(&home, &ThreadEvent {
                    thread_id: ThreadId(id.into()), seq: seq as u64 + 1, at_ms: 100, event,
                }).unwrap();
            }
        }
        assert_eq!(event_replay::replay(&home, anchor_id).unwrap().id.0, "native-guest-anchor");
        let mut switches = ProviderSwitchStore::default();
        let segments = [(anchor.clone(), "codex"), (next, "claude")].into_iter()
            .map(|(key, provider)| SwitchSegment {
                key, provider: provider.into(), model: None, started_at: None,
            }).collect();
        switches.chains.insert(anchor.clone(), SwitchChain { anchor: anchor.clone(), pending: None, segments });
        provider_switch::save(&home, &switches).unwrap();
        let (link, _) = guest_links::issue(&home, &anchor.0, None, Lifetime::Hour, false, 100).unwrap();
        let backend = CoreBackend::with_supervisor(hisyocode_core::agent::Supervisor::new(vec![]));

        let view = crate::phone::guest_web::thread(&backend, &link).unwrap().unwrap();
        assert_eq!(view["turns"], serde_json::json!([
            [{ "role": "user", "text": "Original message" }],
            [{ "role": "user", "text": "Continued message" }],
        ]));
    }

    #[test]
    fn core_backend_with_supervisor_lists_given_threads() {
        let supervisor = hisyocode_core::agent::Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("native")))]);
        let id = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None, permission_mode: PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None,
            location: Location::Native,
        }).unwrap();
        let backend = CoreBackend::with_supervisor(supervisor.handle());
        assert!(backend.supervisor().unwrap().list().iter().any(|thread| thread.thread_id == id));
    }
}

impl Backend for CoreBackend {
    fn guest_session(&self, key: &hisyocode_core::threads::ThreadKey) -> Option<Session> {
        use hisyocode_core::{event_replay, scan, session, threads::ThreadKey};
        let home = hisyocode_core::sys::home_dir();
        let (_, id) = key.0.split_once('/')?;
        if let Some(thread_id) = event_replay::thread_id_for(&home, id) {
            if let Ok(mut history) = event_replay::replay_with_supervisor(&home, &thread_id, Some(&self.supervisor)) {
                if ThreadKey::of(&history) == *key || ThreadKey::with_id(&history, &thread_id) == *key {
                    history.id.0 = id.to_owned();
                    return Some(history);
                }
            }
        }
        scan::detail(id).map(|agent| session::from_agent(&agent))
            .filter(|history| ThreadKey::of(history) == *key)
    }

    fn phone_home(&self) -> Option<std::path::PathBuf> { Some(hisyocode_core::sys::home_dir()) }

    fn phone_sidebar(&self) -> Option<crate::phone::phone_sidebar::PhoneSidebar> {
        self.phone_sidebar.clone()
    }

    fn phone_sessions(&self) -> Vec<Session> {
        use hisyocode_core::{event_replay, session::titles};
        let home = hisyocode_core::sys::home_dir();
        let mut sessions = Vec::new();
        let mut parents = std::collections::HashMap::new();
        for id in event_replay::list_thread_ids(&home) {
            let Ok(mut session) = event_replay::replay_with_supervisor(&home, &id, Some(&self.supervisor)) else {
                continue;
            };
            if session.id.0 != id {
                parents.insert(hisyocode_core::threads::ThreadKey::of(&session), id.clone());
            }
            session.id.0 = id;
            if session.title.is_none() {
                session.title = titles::suggest(&session);
            }
            sessions.push(session);
        }
        for session in &mut sessions {
            if let Some(parent) = &session.parent {
                let parent_key = hisyocode_core::threads::ThreadKey::of(session);
                if let Some((provider, _)) = parent_key.0.split_once('/') {
                    if let Some(id) = parents.get(&hisyocode_core::threads::ThreadKey(format!("{provider}/{}", parent.0))) {
                        session.parent = Some(hisyocode_core::session::SessionId(id.clone()));
                    }
                }
            }
        }
        sessions
    }

    fn mcp_remotes(&self) -> Option<crate::mcp::RemoteCall> { self.mcp_remotes.clone() }

    fn sessions(&self) -> Vec<Session> {
        let scanned = hisyocode_core::scan::collect()
            .iter()
            .map(hisyocode_core::session::from_agent)
            .collect();
        let owned = hisyocode_core::event_replay::list_supervised_sessions(
            &hisyocode_core::sys::home_dir(), Some(&self.supervisor),
        );
        hisyocode_core::event_replay::merge_sessions(scanned, owned)
    }

    fn send(&mut self, req: SendReq) -> Result<String, String> {
        hisyocode_core::send::send(req)
    }

    fn decide(&mut self, req: DecideReq) -> Result<String, String> {
        hisyocode_core::permit::decide(req)
    }

    fn load_threads(&self) -> Result<MetaStore, &'static str> {
        MetaStore::load(&hisyocode_core::sys::home_dir())
    }

    fn save_threads(&mut self, store: &MetaStore) -> Result<(), &'static str> {
        store.save(&hisyocode_core::sys::home_dir())
    }

    fn save_thread_edits(&mut self, before: &MetaStore, after: &MetaStore) -> Result<(), &'static str> {
        let mut edits: Vec<_> = after.threads.iter().filter_map(|(key, next)| {
            let previous = before.threads.get(key);
            (previous != Some(next)).then(|| (
                hisyocode_core::threads::Undo { key: key.clone(), previous: previous.cloned() },
                Some(next.clone()),
            ))
        }).collect();
        edits.extend(before.threads.iter().filter(|(key, _)| !after.threads.contains_key(key)).map(|(key, previous)| (
            hisyocode_core::threads::Undo { key: key.clone(), previous: Some(previous.clone()) },
            None,
        )));
        let home = hisyocode_core::sys::home_dir();
        MetaStore::save_edits(&home, &edits, false)?;
        hisyocode_core::storage::archive_images::start(&home);
        Ok(())
    }

    fn edit_threads<T>(&mut self, edit: impl FnOnce(&mut MetaStore) -> (T, bool)) -> Result<T, &'static str> {
        let home = hisyocode_core::sys::home_dir();
        let result = MetaStore::edit_saved(&home, edit)?;
        hisyocode_core::storage::archive_images::start(&home);
        Ok(result)
    }

    fn update_thread_pin(&mut self, key: hisyocode_core::threads::ThreadKey, change: hisyocode_core::threads::ThreadPin) -> Result<(), &'static str> {
        MetaStore::update_pin(&hisyocode_core::sys::home_dir(), key, change, self.now_ms())
    }

    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    fn supervisor(&self) -> Option<&hisyocode_core::agent::Supervisor> {
        Some(self.supervisor.as_ref())
    }

    fn load_queue(&self) -> Result<hisyocode_core::queue::QueueStore, &'static str> {
        hisyocode_core::queue::QueueStore::load(&hisyocode_core::sys::home_dir())
    }

    fn update_queue<T>(
        &mut self,
        apply: impl FnOnce(&mut hisyocode_core::queue::QueueStore) -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        hisyocode_core::queue::QueueStore::update(&hisyocode_core::sys::home_dir(), apply)
            .map(|(_, result)| result)
    }

    fn events_since(
        &self,
        thread_id: &str,
        seq: u64,
    ) -> Result<hisyocode_core::agent::EventWindow, &'static str> {
        hisyocode_core::events::since(&hisyocode_core::sys::home_dir(), thread_id, seq)
    }

    fn load_pending(&self) -> Result<hisyocode_core::queue::pending::PendingQueue, &'static str> {
        hisyocode_core::queue::pending::PendingQueue::load(&hisyocode_core::sys::home_dir())
    }

    fn save_pending(
        &mut self,
        queue: &hisyocode_core::queue::pending::PendingQueue,
    ) -> Result<(), &'static str> {
        queue.save(&hisyocode_core::sys::home_dir())
    }
}

/// In-memory stand-in. Records each `SendReq` and `DecideReq` and returns the configured result.
pub struct MemoryBackend {
    #[cfg(test)]
    pub(crate) phone_home: Option<std::path::PathBuf>,
    #[cfg(test)]
    pub(crate) phone_sidebar: Option<crate::phone::phone_sidebar::PhoneSidebar>,
    #[cfg(test)]
    pub(crate) thread_load_fails: bool,
    sessions: Vec<Session>,
    sends: Vec<SendReq>,
    decides: Vec<DecideReq>,
    send_result: Result<String, String>,
    decide_result: Result<String, String>,
    threads: MetaStore,
    now: u64,
    thread_save_fails: bool,
    supervisor: Option<hisyocode_core::agent::Supervisor>,
    queue: hisyocode_core::queue::QueueStore,
    queue_save_fails: bool,
    events: Vec<hisyocode_core::agent::ThreadEvent>,
    pending: hisyocode_core::queue::pending::PendingQueue,
}

impl Default for MemoryBackend {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            phone_home: None,
            #[cfg(test)]
            phone_sidebar: None,
            #[cfg(test)]
            thread_load_fails: false,
            sessions: Vec::new(),
            sends: Vec::new(),
            decides: Vec::new(),
            send_result: Ok("queued".to_string()),
            decide_result: Ok("ok".to_string()),
            threads: MetaStore::default(),
            now: 0,
            thread_save_fails: false,
            supervisor: None,
            queue: hisyocode_core::queue::QueueStore::default(),
            queue_save_fails: false,
            events: Vec::new(),
            pending: hisyocode_core::queue::pending::PendingQueue {
                version: 1,
                items: Vec::new(),
            },
        }
    }
}

impl MemoryBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_supervisor(supervisor: hisyocode_core::agent::Supervisor) -> Self {
        let mut backend = Self::default();
        backend.supervisor = Some(supervisor);
        backend
    }

    pub fn insert_session(&mut self, session: Session) {
        self.sessions.push(session);
    }

    pub fn set_send_result(&mut self, result: Result<String, String>) {
        self.send_result = result;
    }

    pub fn set_decide_result(&mut self, result: Result<String, String>) {
        self.decide_result = result;
    }

    pub fn recorded_sends(&self) -> &[SendReq] {
        &self.sends
    }

    pub fn recorded_decides(&self) -> &[DecideReq] {
        &self.decides
    }

    pub fn set_now(&mut self, now: u64) {
        self.now = now;
    }

    pub fn fail_thread_save(&mut self, fail: bool) {
        self.thread_save_fails = fail;
    }

    pub fn threads(&self) -> &MetaStore {
        &self.threads
    }

    pub fn push_event(&mut self, event: hisyocode_core::agent::ThreadEvent) {
        self.events.push(event);
    }
}

impl Backend for MemoryBackend {
    #[cfg(test)]
    fn phone_home(&self) -> Option<std::path::PathBuf> { self.phone_home.clone() }

    #[cfg(test)]
    fn phone_sidebar(&self) -> Option<crate::phone::phone_sidebar::PhoneSidebar> { self.phone_sidebar.clone() }

    fn sessions(&self) -> Vec<Session> {
        self.sessions.clone()
    }

    fn send(&mut self, req: SendReq) -> Result<String, String> {
        let result = self.send_result.clone();
        self.sends.push(req);
        result
    }

    fn decide(&mut self, req: DecideReq) -> Result<String, String> {
        let result = self.decide_result.clone();
        self.decides.push(req);
        result
    }

    fn load_threads(&self) -> Result<MetaStore, &'static str> {
        #[cfg(test)]
        if self.thread_load_fails {
            return Err("threads file");
        }
        Ok(self.threads.clone())
    }

    fn save_threads(&mut self, store: &MetaStore) -> Result<(), &'static str> {
        if self.thread_save_fails {
            return Err("threads file");
        }
        self.threads = store.clone();
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        self.now
    }

    fn supervisor(&self) -> Option<&hisyocode_core::agent::Supervisor> {
        self.supervisor.as_ref()
    }

    fn load_queue(&self) -> Result<hisyocode_core::queue::QueueStore, &'static str> {
        Ok(self.queue.clone())
    }

    fn update_queue<T>(
        &mut self,
        apply: impl FnOnce(&mut hisyocode_core::queue::QueueStore) -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        let mut queue = self.queue.clone();
        let result = apply(&mut queue)?;
        if self.queue_save_fails {
            return Err("queue file");
        }
        self.queue = queue;
        Ok(result)
    }

    fn events_since(
        &self,
        thread_id: &str,
        seq: u64,
    ) -> Result<hisyocode_core::agent::EventWindow, &'static str> {
        let records = self
            .events
            .iter()
            .filter(|event| event.thread_id.0 == thread_id)
            .cloned()
            .collect();
        Ok(hisyocode_core::events::window(records, seq))
    }

    fn load_pending(&self) -> Result<hisyocode_core::queue::pending::PendingQueue, &'static str> {
        Ok(self.pending.clone())
    }

    fn save_pending(
        &mut self,
        queue: &hisyocode_core::queue::pending::PendingQueue,
    ) -> Result<(), &'static str> {
        self.pending = queue.clone();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn fixture_session(
    id: &str,
    title: &str,
    agent: hisyocode_core::session::AgentKind,
) -> Session {
    use hisyocode_core::session::{ModelSelection, SessionId, TokenUsage};

    Session {
        id: SessionId(id.to_string()),
        agent,
        title: Some(title.to_string()),
        title_from_provider: false,
        cwd: None,
        location: None,
        git: None,
        parent: None,
        model: ModelSelection {
            model: None,
            effort: None,
            service_tier: None,
            provider: None,
        },
        turns: Vec::new(),
        pending_approvals: Vec::new(),
        usage: TokenUsage {
            input: 0,
            cached_input: 0,
            cache_write: 0,
            output: 0,
            reasoning: 0,
        },
        context: None,
        goal: None,
        context_updated_at: None,
        compacting_since: None,
        started_at: None,
        updated_at: None,
    }
}

#[cfg(test)]
pub(crate) use tests::IsolatedHome;

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn core_backend_lists_nothing_and_queues_send() {
        let _home = IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        if !home.starts_with(std::env::temp_dir()) || home.starts_with("/tmp/emptyhome") {
            panic!("mismatch");
        }
        let mut backend = CoreBackend::new();
        assert!(backend.sessions().is_empty());
        assert!(hisyocode_core::send::list().is_empty());

        let queued = backend.send(SendReq {
            runtime: "codex".to_string(),
            session_id: "sess-1".to_string(),
            cwd: "/work/demo".to_string(),
            text: "ping".to_string(),
            mode: "queue".to_string(),
            client_id: "c1".to_string(),
        });
        assert_eq!(queued, Ok("queued".to_string()));

        let pending = hisyocode_core::send::list();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].runtime, "codex");
        assert_eq!(pending[0].session_id, "sess-1");
        assert_eq!(pending[0].cwd, "/work/demo");
        assert_eq!(pending[0].text, "ping");

        let empty = backend.send(SendReq {
            runtime: "codex".to_string(),
            session_id: "sess-1".to_string(),
            cwd: "/work/demo".to_string(),
            text: String::new(),
            mode: "queue".to_string(),
            client_id: String::new(),
        });
        assert_eq!(empty, Err("空".to_string()));
        assert_eq!(hisyocode_core::send::list().len(), 1);
    }

    #[test]
    fn core_backend_round_trips_threads_under_temp_home() {
        let _home = IsolatedHome::new();
        let mut backend = CoreBackend::new();
        let loaded = match backend.load_threads() {
            Ok(store) => store,
            Err(_) => panic!("mismatch"),
        };
        assert!(loaded.threads.is_empty());
        let mut store = hisyocode_core::threads::MetaStore::default();
        store.threads.insert(
            hisyocode_core::threads::ThreadKey("codex/s".to_string()),
            hisyocode_core::threads::ThreadMeta {
                title: Some("kept".to_string()),
                ..hisyocode_core::threads::ThreadMeta::default()
            },
        );
        match backend.save_threads(&store) {
            Ok(()) => {}
            Err(_) => panic!("mismatch"),
        }
        let again = match backend.load_threads() {
            Ok(store) => store,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(again.threads.len(), 1);
        assert_eq!(
            again.threads[&hisyocode_core::threads::ThreadKey("codex/s".to_string())]
                .title
                .as_deref(),
            Some("kept")
        );
        assert!(backend.now_ms() > 0);
    }

    pub(crate) struct IsolatedHome {
        dir: PathBuf,
        prev_home: Option<OsString>,
        prev_profile: Option<OsString>,
        _lock: MutexGuard<'static, ()>,
    }

    impl IsolatedHome {
        pub(crate) fn new() -> Self {
            static LOCK: Mutex<()> = Mutex::new(());
            let lock = LOCK.lock().unwrap_or_else(|err| err.into_inner());
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let dir =
                std::env::temp_dir().join(format!("hisyocode-m44-{}-{nanos}", std::process::id()));
            if dir.starts_with("/tmp/emptyhome") || !dir.starts_with(std::env::temp_dir()) {
                panic!("mismatch");
            }
            std::fs::create_dir_all(&dir).unwrap_or_else(|_| panic!("mismatch"));
            let prev_home = std::env::var_os("HOME");
            let prev_profile = std::env::var_os("USERPROFILE");
            set_os_env("HOME", dir.as_os_str());
            set_os_env("USERPROFILE", dir.as_os_str());
            Self {
                dir,
                prev_home,
                prev_profile,
                _lock: lock,
            }
        }
    }

    impl Drop for IsolatedHome {
        fn drop(&mut self) {
            restore_os_env("HOME", &self.prev_home);
            restore_os_env("USERPROFILE", &self.prev_profile);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn set_os_env(key: &str, value: &OsStr) {
        // SAFETY: IsolatedHome holds the process-wide lock and restores the previous value in Drop.
        unsafe { std::env::set_var(key, value) }
    }

    fn restore_os_env(key: &str, prev: &Option<OsString>) {
        // SAFETY: same lock as set_os_env. remove_var only when the variable was unset.
        unsafe {
            match prev {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}
