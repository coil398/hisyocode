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

    fn now_ms(&self) -> u64 {
        0
    }

    /// 所有しているプロバイダプロセス。未配線のバックエンドは `None`。
    fn supervisor(&self) -> Option<&hisyocode_core::agent::Supervisor> {
        None
    }

    fn phone_home(&self) -> Option<std::path::PathBuf> { None }

    fn phone_sessions(&self) -> Vec<Session> { self.sessions() }

    fn phone_sidebar(&self) -> Option<crate::phone_sidebar::PhoneSidebar> { None }

    fn mcp_remotes(&self) -> Option<crate::mcp::RemoteCall> { None }

    fn load_queue(&self) -> Result<hisyocode_core::queue::QueueStore, &'static str> {
        Ok(hisyocode_core::queue::QueueStore::default())
    }

    fn save_queue(&mut self, _store: &hisyocode_core::queue::QueueStore) -> Result<(), &'static str> {
        Ok(())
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

    fn load_pending(&self) -> Result<hisyocode_core::pending::PendingQueue, &'static str> {
        Ok(hisyocode_core::pending::PendingQueue {
            version: 1,
            items: Vec::new(),
        })
    }

    fn save_pending(
        &mut self,
        _queue: &hisyocode_core::pending::PendingQueue,
    ) -> Result<(), &'static str> {
        Ok(())
    }
}

/// Production backend. Delegates observational APIs to `hisyocode_core` and owns a `Supervisor`.
pub struct CoreBackend {
    supervisor: std::sync::Arc<hisyocode_core::agent::Supervisor>,
    mcp_remotes: Option<crate::mcp::RemoteCall>,
    phone_sidebar: Option<crate::phone_sidebar::PhoneSidebar>,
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

    pub fn with_phone_sidebar(mut self, sidebar: crate::phone_sidebar::PhoneSidebar) -> Self {
        self.phone_sidebar = Some(sidebar);
        self
    }

    pub fn with_mcp_remotes(mut self, remotes: crate::mcp::RemoteCall) -> Self {
        self.mcp_remotes = Some(remotes);
        self
    }

    pub fn new() -> Self {
        use hisyocode_core::agent::{AgyAdapter, ClaudeAdapter, CodexAdapter, GrokAdapter, OpenCodeAdapter, Supervisor};
        use std::sync::Arc;
        let mut adapters: Vec<Arc<dyn hisyocode_core::agent::Adapter>> = vec![
            Arc::new(CodexAdapter::new()),
            Arc::new(ClaudeAdapter::new()),
            Arc::new(OpenCodeAdapter::new()),
            Arc::new(AgyAdapter::new()),
            Arc::new(GrokAdapter::new()),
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
    fn core_backend_with_supervisor_lists_given_threads() {
        let supervisor = hisyocode_core::agent::Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("native")))]);
        let id = supervisor.start(&ProviderId("fake".into()), StartParams {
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
    fn phone_home(&self) -> Option<std::path::PathBuf> { Some(hisyocode_core::sys::home_dir()) }

    fn phone_sidebar(&self) -> Option<crate::phone_sidebar::PhoneSidebar> {
        self.phone_sidebar.clone()
    }

    fn phone_sessions(&self) -> Vec<Session> {
        use hisyocode_core::{event_replay, titles};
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

    fn save_queue(&mut self, store: &hisyocode_core::queue::QueueStore) -> Result<(), &'static str> {
        store.save(&hisyocode_core::sys::home_dir())
    }

    fn events_since(
        &self,
        thread_id: &str,
        seq: u64,
    ) -> Result<hisyocode_core::agent::EventWindow, &'static str> {
        hisyocode_core::events::since(&hisyocode_core::sys::home_dir(), thread_id, seq)
    }

    fn load_pending(&self) -> Result<hisyocode_core::pending::PendingQueue, &'static str> {
        hisyocode_core::pending::PendingQueue::load(&hisyocode_core::sys::home_dir())
    }

    fn save_pending(
        &mut self,
        queue: &hisyocode_core::pending::PendingQueue,
    ) -> Result<(), &'static str> {
        queue.save(&hisyocode_core::sys::home_dir())
    }
}

/// In-memory stand-in. Records each `SendReq` and `DecideReq` and returns the configured result.
pub struct MemoryBackend {
    #[cfg(test)]
    pub(crate) phone_home: Option<std::path::PathBuf>,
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
    pending: hisyocode_core::pending::PendingQueue,
}

impl Default for MemoryBackend {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            phone_home: None,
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
            pending: hisyocode_core::pending::PendingQueue {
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

    fn save_queue(&mut self, store: &hisyocode_core::queue::QueueStore) -> Result<(), &'static str> {
        if self.queue_save_fails {
            return Err("queue file");
        }
        self.queue = store.clone();
        Ok(())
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

    fn load_pending(&self) -> Result<hisyocode_core::pending::PendingQueue, &'static str> {
        Ok(self.pending.clone())
    }

    fn save_pending(
        &mut self,
        queue: &hisyocode_core::pending::PendingQueue,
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
        let id = pending[0].id.clone();
        match hisyocode_core::send::cancel(&id) {
            Ok(_) => {}
            Err(_) => panic!("mismatch"),
        }
        assert!(hisyocode_core::send::list().is_empty());

        let empty = backend.send(SendReq {
            runtime: "codex".to_string(),
            session_id: "sess-1".to_string(),
            cwd: "/work/demo".to_string(),
            text: String::new(),
            mode: "queue".to_string(),
            client_id: String::new(),
        });
        assert_eq!(empty, Err("空".to_string()));
        assert!(hisyocode_core::send::list().is_empty());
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
