//! 所有しているプロバイダプロセスの起動・送信・承認・停止・resume・利用上限。
//!
//! メソッド形は server の `agent.*` RPC に合わせる。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{SharedString, div, px};
use hisyocode_core::agent::location::{list_location_choices, HostOs, Location};
use hisyocode_core::agent::{parse_slash, PromptPart, SlashOp,
    Adapter, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
    EventWindow, FakeAdapter, FakeScript, ProviderId, ProviderInfo,
    McpServerStatus, SessionStatus, StartParams, Supervisor, ThreadEvent, ThreadId, ThreadInfo, TurnOutcome, UsageState,
};
use hisyocode_core::session::{PermissionMode, SessionId};
use hisyocode_core::session::ContextWindow;

pub(super) const CACHE_COMPACTION_HISTORY_CHANGED: &str = "履歴が更新されたため圧縮の完了を確認できませんでした";

pub(crate) enum ResumeAttempt<T = ThreadId> {
    Connected(T),
    WslTimeout { distro: String, error: String },
}

impl ResumeAttempt {
    pub(crate) fn from_result(
        result: Result<ThreadId, hisyocode_core::agent::AgentError>, location: Option<&Location>,
    ) -> Result<Self, String> {
        match (result, location) {
            (Ok(id), _) => Ok(Self::Connected(id)),
            (Err(error), Some(Location::Wsl { distro })) if error.is_wsl_launch_timeout() => {
                Ok(Self::WslTimeout { distro: distro.clone(), error: error.to_string() })
            }
            (Err(error), _) => Err(error.to_string()),
        }
    }
}

impl<T> ResumeAttempt<T> {
    pub(crate) fn connected(self) -> Result<T, String> {
        match self {
            Self::Connected(thread) => Ok(thread),
            Self::WslTimeout { error, .. } => Err(error),
        }
    }
}

pub(super) struct CacheCompactionProgress {
    pub(super) cursor: u64,
    turn: Option<String>,
    error_reported: bool,
}

impl CacheCompactionProgress {
    pub(super) fn new(cursor: u64) -> Self {
        Self { cursor, turn: None, error_reported: false }
    }

    pub(super) fn observe(&mut self, event: ThreadEvent) -> Option<Result<&'static str, String>> {
        if event.seq <= self.cursor {
            return None;
        }
        self.cursor = event.seq;
        match event.event {
            AgentEvent::TurnStarted { turn_id } if self.turn.is_none() => {
                self.turn = Some(turn_id);
                None
            }
            AgentEvent::TurnCompleted { turn_id, outcome } if self.turn.as_ref() == Some(&turn_id) => {
                Some(match outcome {
                    TurnOutcome::Completed => Ok("completed"),
                    TurnOutcome::Failed { message } => {
                        // The transcript already shows the provider's failure.
                        hisyocode_core::dlog::err("agent.cache_compact", &format!("thread={} {message}", event.thread_id.0));
                        Ok("failed")
                    }
                    TurnOutcome::Interrupted => Err("圧縮が中断されました".into()),
                })
            }
            AgentEvent::Error { .. } => {
                self.error_reported = true;
                None
            }
            AgentEvent::Exited { .. } if self.error_reported => Some(Ok("exited")),
            AgentEvent::Exited { .. } => Some(Err("プロバイダーが終了しました".into())),
            _ => None,
        }
    }
}

fn wait_for_cache_compaction(supervisor: &Supervisor, thread: &ThreadId, cursor: u64) -> Result<&'static str, String> {
    const THREAD_ENDED: &str = "スレッドが終了しました";
    let generation = supervisor.session_generation_current(thread).map_err(|error| error.to_string())?;
    if generation.is_none() {
        return Err(THREAD_ENDED.into());
    }
    let (tx, rx) = mpsc::channel();
    let observed = thread.clone();
    let gap_tx = tx.clone();
    let subscription = supervisor.subscribe_with_gap(Arc::new(move |event| {
        if event.thread_id == observed && event.seq > cursor && matches!(event.event,
            AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. }
            | AgentEvent::Error { .. } | AgentEvent::Exited { .. })
        {
            let _ = tx.send(Ok(event.clone()));
        }
    }), Arc::new(move |gap| { let _ = gap_tx.send(Err(gap)); }));
    let result = (|| {
        let mut progress = CacheCompactionProgress::new(cursor);
        // Subscribe first to cover events arriving while the initial window is read.
        let window = supervisor.events_for_replay(thread, cursor);
        if supervisor.session_generation_current(thread).map_err(|error| error.to_string())? != generation {
            return Err(THREAD_ENDED.into());
        }
        let window = window.map_err(|err| err.to_string())?;
        if window.truncated {
            return Err(CACHE_COMPACTION_HISTORY_CHANGED.into());
        }
        if let Some(result) = window.events.into_iter()
            .find_map(|event| progress.observe(event))
        {
            return result;
        }
        #[cfg(test)]
        tests::cache_compaction_wait_ready();
        loop {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(event)) => {
                    if supervisor.session_generation_current(thread).map_err(|error| error.to_string())? != generation {
                        return Err(THREAD_ENDED.into());
                    }
                    if let Some(result) = progress.observe(event) {
                        return result;
                    }
                }
                Ok(Err(hisyocode_core::agent::SubscriptionGap::Restarted)) => return Err(THREAD_ENDED.into()),
                Ok(Err(hisyocode_core::agent::SubscriptionGap::Truncated)) => return Err(CACHE_COMPACTION_HISTORY_CHANGED.into()),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if supervisor.session_generation_current(thread).map_err(|error| error.to_string())? != generation {
                        return Err(THREAD_ENDED.into());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("圧縮の結果を受け取れません".into());
                }
            }
        }
    })();
    supervisor.unsubscribe(subscription);
    result
}

struct CompactionBaseline {
    home: PathBuf,
    repos: Vec<PathBuf>,
    location: Location,
    turn: Result<u32, String>,
}

fn log_cache_compaction(thread: &ThreadId, started: Instant, result: &Result<&'static str, String>) {
    hisyocode_core::dlog::kv("agent.cache_compact.done", &[
        ("thread", &thread.0),
        ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ("result", result.as_deref().unwrap_or("failed")),
    ]);
    if let Err(error) = result {
        hisyocode_core::dlog::err("agent.cache_compact", &format!("thread={} {error}", thread.0));
    }
}

pub trait AgentClient: Send + Sync {
    fn supervisor_handle(&self) -> Option<Supervisor> { None }
    fn stop_desktop_background(&self) -> Result<(), String> { Ok(()) }
    fn providers(&self) -> Result<Vec<ProviderInfo>, String>;
    fn provider_snapshot(&self) -> Option<Vec<ProviderInfo>> { None }
    fn locations(&self) -> Result<Vec<Location>, String>;
    fn start(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, String>;
    fn delegate(&self, req: hisyocode_core::agent::delegate::DelegateRequest) -> Result<hisyocode_core::agent::delegate::Delegated, String>;
    fn send(&self, thread_id: &ThreadId, text: &str) -> Result<(), String>;
    fn send_prompt(&self, thread_id: &ThreadId, parts: &[PromptPart]) -> Result<(), String> {
        self.send_prompt_with_options(thread_id, parts, &hisyocode_core::agent::TurnOptions::default())
    }
    fn send_prompt_with_options(
        &self, thread_id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String>;
    fn retry_approval_review(
        &self, thread: &ThreadId, review: &hisyocode_core::session::ApprovalReview,
    ) -> Result<(), String> {
        self.supervisor_handle().ok_or("この PC の Codex スレッドを選んでください")?
            .retry_approval_review(thread, review).map_err(|error| error.to_string())
    }

    fn set_goal(&self, thread_id: &ThreadId, objective: &str) -> Result<(), String>;
    fn pause_goal(&self, thread_id: &ThreadId) -> Result<(), String>;
    fn resume_goal(&self, thread_id: &ThreadId) -> Result<(), String>;
    fn clear_goal(&self, thread_id: &ThreadId) -> Result<(), String>;
    fn set_permission_mode(&self, thread_id: &ThreadId, mode: &PermissionMode) -> Result<(), String>;
    fn mcp_status(&self, _thread: &ThreadId) -> Result<Vec<McpServerStatus>, String> {
        Err(hisyocode_core::agent::AgentError::Unsupported { op: "mcp status".into() }.to_string())
    }
    fn reconnect_mcp(&self, _thread: &ThreadId, _name: &str) -> Result<(), String> {
        Err(hisyocode_core::agent::AgentError::Unsupported { op: "mcp reconnect".into() }.to_string())
    }
    fn authenticate_mcp(&self, _thread: &ThreadId, _name: &str) -> Result<Option<String>, String> {
        Err(hisyocode_core::agent::AgentError::Unsupported { op: "mcp authenticate".into() }.to_string())
    }
    fn compact(&self, thread_id: &ThreadId) -> Result<(), String>;
    fn compact_after_cache_expiry(&self, thread_id: &ThreadId, idle_cutoff_ms: u64) -> Result<Option<u64>, String>;
    fn wait_for_cache_compaction(&self, thread: &ThreadId, cursor: u64) -> Result<&'static str, String>;
    fn revert(&self, thread_id: &ThreadId, before_turn_id: &str) -> Result<(), String>;
    fn set_name(&self, thread_id: &ThreadId, name: &str) -> Result<(), String>;
    fn clear(&self, thread_id: &ThreadId) -> Result<(), String>;
    fn answer_input(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Result<(), String>;
    fn approve(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String>;
    fn stop(&self, thread_id: &ThreadId) -> Result<(), String>;
    fn interrupt(&self, thread_id: &ThreadId) -> Result<(), String>;
    fn list(&self) -> Result<Vec<ThreadInfo>, String>;
    fn usage(&self) -> Result<Vec<(ProviderId, Option<String>, UsageState)>, String>;
    fn events_since(&self, thread_id: &ThreadId, since: u64) -> Result<EventWindow, String>;
}

/// この PC のスレッドを操作する `Supervisor` ハンドル。
pub struct LocalAgent {
    supervisor: Option<Supervisor>,
    background: Option<Arc<Mutex<crate::remote::DesktopBackground>>>,
}

impl LocalAgent {
    pub fn new(adapters: Vec<Arc<dyn Adapter>>) -> Self {
        Self {
            supervisor: Some(Supervisor::new(adapters)),
            background: None,
        }
    }

    pub fn desktop() -> Self {
        Self::desktop_at(hisyocode_core::sys::home_dir())
    }

    pub(crate) fn desktop_at(home: PathBuf) -> Self {
        let background = Arc::new(Mutex::new(crate::remote::DesktopBackground::default()));
        let transport = background.clone();
        let supervisor = Supervisor::resident(move |call, timeout| {
            crate::remote::DesktopBackground::call(&transport, &home, call, timeout)
        }).map_err(|error| hisyocode_core::dlog::err("desktop_background.transport", &error.to_string())).ok();
        Self { supervisor, background: Some(background) }
    }

    fn connected(&self) -> Result<&Supervisor, String> {
        self.supervisor.as_ref().ok_or_else(|| "エージェントに接続していません".into())
    }

    pub fn fake(script: FakeScript) -> Self {
        Self::new(vec![Arc::new(FakeAdapter::new(script))])
    }
}

impl AgentClient for LocalAgent {
    fn supervisor_handle(&self) -> Option<Supervisor> { self.supervisor.as_ref().map(Supervisor::handle) }
    fn stop_desktop_background(&self) -> Result<(), String> {
        let Some(background) = &self.background else { return Ok(()) };
        if let Some(supervisor) = &self.supervisor {
            supervisor.shutdown();
        }
        background.lock().unwrap_or_else(|error| error.into_inner())
            .stop(&hisyocode_core::sys::home_dir())
    }

    fn provider_snapshot(&self) -> Option<Vec<ProviderInfo>> {
        self.background.as_ref()?;
        self.supervisor.as_ref().map(Supervisor::providers)
    }

    fn providers(&self) -> Result<Vec<ProviderInfo>, String> {
        Ok(self.supervisor.as_ref().map_or_else(Vec::new, Supervisor::providers))
    }

    fn locations(&self) -> Result<Vec<Location>, String> {
        Ok(list_location_choices(HostOs::current()))
    }

    fn start(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, String> {
        self.connected()?.start(provider, params).map_err(|err| err.to_string())
    }

    fn delegate(&self, req: hisyocode_core::agent::delegate::DelegateRequest) -> Result<hisyocode_core::agent::delegate::Delegated, String> {
        hisyocode_core::agent::delegate::delegate(self.connected()?, req)
    }

    fn send(&self, thread_id: &ThreadId, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Err("空".into());
        }
        self.connected()?.send(thread_id, text).map_err(|err| err.to_string())
    }

    fn send_prompt_with_options(
        &self, thread_id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        if parts.is_empty() {
            return Err("空".into());
        }
        self.connected()?
            .send_prompt_with_options(thread_id, parts, options)
            .map_err(|err| err.to_string())
    }

    fn set_goal(&self, thread_id: &ThreadId, objective: &str) -> Result<(), String> {
        self.connected()?
            .set_goal(thread_id, objective)
            .map_err(|err| err.to_string())
    }

    fn pause_goal(&self, thread_id: &ThreadId) -> Result<(), String> {
        self.connected()?.pause_goal(thread_id).map_err(|err| err.to_string())
    }

    fn resume_goal(&self, thread_id: &ThreadId) -> Result<(), String> {
        self.connected()?.resume_goal(thread_id).map_err(|err| err.to_string())
    }

    fn clear_goal(&self, thread_id: &ThreadId) -> Result<(), String> {
        self.connected()?.clear_goal(thread_id).map_err(|err| err.to_string())
    }

    fn set_permission_mode(&self, thread_id: &ThreadId, mode: &PermissionMode) -> Result<(), String> {
        self.connected()?.set_permission_mode(thread_id, mode).map_err(|err| err.to_string())
    }

    fn mcp_status(&self, thread: &ThreadId) -> Result<Vec<McpServerStatus>, String> {
        self.connected()?.mcp_status(thread).map_err(|err| err.to_string())
    }

    fn reconnect_mcp(&self, thread: &ThreadId, name: &str) -> Result<(), String> {
        self.connected()?.reconnect_mcp(thread, name).map_err(|err| err.to_string())
    }

    fn authenticate_mcp(&self, thread: &ThreadId, name: &str) -> Result<Option<String>, String> {
        self.connected()?.authenticate_mcp(thread, name).map_err(|err| err.to_string())
    }

    fn compact(&self, thread_id: &ThreadId) -> Result<(), String> {
        self.connected()?.compact(thread_id).map_err(|err| err.to_string())
    }

    fn compact_after_cache_expiry(&self, thread_id: &ThreadId, idle_cutoff_ms: u64) -> Result<Option<u64>, String> {
        self.connected()?.compact_after_cache_expiry(thread_id, idle_cutoff_ms).map_err(|err| err.to_string())
    }

    fn wait_for_cache_compaction(&self, thread: &ThreadId, cursor: u64) -> Result<&'static str, String> {
        wait_for_cache_compaction(self.connected()?, thread, cursor)
    }

    fn revert(&self, thread_id: &ThreadId, before_turn_id: &str) -> Result<(), String> {
        self.connected()?
            .revert(thread_id, before_turn_id)
            .map_err(|err| err.to_string())
    }

    fn set_name(&self, thread_id: &ThreadId, name: &str) -> Result<(), String> {
        self.connected()?
            .set_name(thread_id, name)
            .map_err(|err| err.to_string())
    }

    fn clear(&self, thread_id: &ThreadId) -> Result<(), String> {
        self.connected()?.clear(thread_id).map_err(|err| err.to_string())
    }

    fn answer_input(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Result<(), String> {
        self.connected()?
            .answer_input(thread_id, approval_id, answers)
            .map_err(|err| err.to_string())
    }

    fn approve(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        self.connected()?
            .approve(thread_id, approval_id, decision)
            .map_err(|err| err.to_string())
    }

    fn stop(&self, thread_id: &ThreadId) -> Result<(), String> {
        self.connected()?.stop(thread_id).map_err(|err| err.to_string())
    }

    fn interrupt(&self, thread_id: &ThreadId) -> Result<(), String> {
        self.connected()?
            .interrupt(thread_id)
            .map_err(|err| err.to_string())
    }

    fn list(&self) -> Result<Vec<ThreadInfo>, String> {
        Ok(self.supervisor.as_ref().map_or_else(Vec::new, Supervisor::list))
    }

    fn usage(&self) -> Result<Vec<(ProviderId, Option<String>, UsageState)>, String> {
        Ok(self.supervisor.as_ref().map_or_else(Vec::new, Supervisor::usage))
    }

    fn events_since(&self, thread_id: &ThreadId, since: u64) -> Result<EventWindow, String> {
        self.connected()?
            .events_since(thread_id, since)
            .map_err(|err| err.to_string())
    }
}

/// 利用上限の表示。イベントが来るまでは空。
pub fn usage_label(state: &UsageState) -> String {
    match state {
        UsageState::Unknown => String::new(),
        UsageState::Known { snapshot, .. } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let mut parts = Vec::new();
            if let Some(plan) = snapshot.plan.as_deref().and_then(hisyocode_core::usage::plan_label) {
                parts.push(plan.to_string());
            }
            parts.extend(snapshot.windows.iter().map(|window| hisyocode_core::usage::window_summary(window, now)));
            parts.join(" ")
        }
    }
}

pub fn usage_line(provider: &ProviderId, account: Option<&str>, state: &UsageState) -> String {
    let provider = provider_label(provider.as_str());
    let usage = usage_label(state);
    match account {
        Some(account) => format!("{provider} · {account} {usage}"),
        None => format!("{provider} {usage}"),
    }
    .trim_end()
    .to_owned()
}

pub fn context_window_max(context: Option<&ContextWindow>, model: Option<&str>) -> Option<u64> {
    context.and_then(|context| context.max)
        .or_else(|| model.and_then(hisyocode_core::usage::context_window_max))
}

pub(crate) fn provider_label(id: &str) -> &str {
    hisyocode_core::settings_catalog::provider_label(id)
}

pub fn location_label(location: &Location) -> String {
    match location {
        Location::Native => "この PC".to_string(),
        Location::Wsl { distro } => format!("WSL2 {distro}"),
    }
}

pub(crate) struct LivePoll {
    client: Arc<dyn AgentClient>,
    threads: Vec<ThreadInfo>,
    revision: u64,
}

pub(crate) struct LiveSnapshot {
    providers: Option<Vec<ProviderInfo>>,
    threads: Result<Vec<ThreadInfo>, String>,
    usage: Result<Vec<(ProviderId, Option<String>, UsageState)>, String>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    revision: u64,
}

impl LivePoll {
    pub fn fetch(self) -> LiveSnapshot {
        let threads = self.client.list();
        let usage = self.client.usage();
        let mut pending = Vec::new();
        let supervisor = self.client.supervisor_handle();
        for thread in threads.as_ref().unwrap_or(&self.threads) {
            if thread.pending_approvals_count == 0 {
                continue;
            }
            let requests = if let Some(supervisor) = &supervisor {
                supervisor.pending_requests(&thread.thread_id)
            } else {
                self.client.events_since(&thread.thread_id, 0)
                    .map(|window| pending_approvals(&window.events)).unwrap_or_default()
            };
            pending.extend(requests.into_iter().map(|request| (thread.thread_id.clone(), request)));
        }
        LiveSnapshot { providers: self.client.provider_snapshot(), threads, usage, pending, revision: self.revision }
    }
}

pub struct LivePanel {
    client: Arc<dyn AgentClient>,
    pub providers: Vec<ProviderInfo>,
    pub locations: Vec<Location>,
    pub selected_provider: usize,
    pub selected_location: usize,
    pub cwd: String,
    pub model: String,
    pub permission: PermissionMode,
    pub resume_native_id: String,
    pub draft: String,
    pub selected_thread: Option<usize>,
    pub threads: Vec<ThreadInfo>,
    pub usage: Vec<(ProviderId, Option<String>, UsageState)>,
    pub pending: Vec<(ThreadId, ApprovalRequest)>,
    exit_plans: Arc<Mutex<ExitPlanEvents>>,
    exit_plan_subscription: Option<hisyocode_core::agent::SubscriptionId>,
    pub last_error: Option<String>,
    notify_enabled: bool,
    refresh_revision: u64,
    last_status: BTreeMap<String, SessionStatus>,
    last_approval: BTreeMap<String, ()>,
    pub notices: Vec<(hisyocode_core::desktop::notify::Kind, String)>,
}

#[derive(Default)]
struct ExitPlanEvents {
    pending: HashMap<ThreadId, BTreeMap<String, ApprovalRequest>>,
    resolved_exit_plans: Vec<ThreadId>,
}

impl ExitPlanEvents {
    fn observe(&mut self, id: &ThreadId, event: &AgentEvent) {
        if matches!(event, AgentEvent::Approval { request } if hisyocode_core::session::plan_doc::is_exit_plan(request)) {
            let open = self.pending.entry(id.clone()).or_default();
            update_pending_approvals(open, event);
        } else if let Some(open) = self.pending.get_mut(id) {
            if update_pending_approvals(open, event) {
                self.resolved_exit_plans.push(id.clone());
            }
            if open.is_empty() {
                self.pending.remove(id);
            }
        }
    }
}

impl Drop for LivePanel {
    fn drop(&mut self) {
        if let Some(subscription) = self.exit_plan_subscription {
            if let Some(supervisor) = self.client.supervisor_handle() {
                supervisor.unsubscribe(subscription);
            }
        }
    }
}

impl LivePanel {
    pub fn new(client: Box<dyn AgentClient>) -> Self {
        let mut panel = Self::without_refresh(client);
        panel.reload_catalog();
        panel.refresh();
        panel
    }

    pub(crate) fn without_refresh(client: Box<dyn AgentClient>) -> Self {
        let exit_plans = Arc::new(Mutex::new(ExitPlanEvents::default()));
        let exit_plan_subscription = client.supervisor_handle().map(|supervisor| {
            let exit_plans = Arc::clone(&exit_plans);
            let gap_plans = Arc::clone(&exit_plans);
            supervisor.subscribe_with_gap(Arc::new(move |event| {
                match &event.event {
                    AgentEvent::Approval { .. } | AgentEvent::ApprovalResolved { .. }
                    | AgentEvent::Started { .. } | AgentEvent::TurnCompleted { .. }
                    | AgentEvent::Exited { .. } => {
                        exit_plans.lock().unwrap().observe(&event.thread_id, &event.event);
                    }
                    _ => {}
                }
            }), Arc::new(move |gap| {
                let mut plans = gap_plans.lock().unwrap();
                plans.pending.clear();
                if gap == hisyocode_core::agent::SubscriptionGap::Restarted {
                    plans.resolved_exit_plans.clear();
                }
            }))
        });
        Self {
            providers: Vec::new(),
            locations: Vec::new(),
            selected_provider: 0,
            selected_location: 0,
            cwd: String::new(),
            model: String::new(),
            permission: PermissionMode::Supervised,
            resume_native_id: String::new(),
            draft: String::new(),
            selected_thread: None,
            threads: Vec::new(),
            usage: Vec::new(),
            pending: Vec::new(),
            exit_plans,
            exit_plan_subscription,
            last_error: None,
            notify_enabled: false,
            refresh_revision: 0,
            last_status: BTreeMap::new(),
            last_approval: BTreeMap::new(),
            notices: Vec::new(),
            client: client.into(),
        }
    }

    pub(crate) fn record_resolved_exit_plans(&mut self, threads: Vec<ThreadId>) {
        self.exit_plans.lock().unwrap().resolved_exit_plans.extend(threads);
    }

    pub(crate) fn take_resolved_exit_plans(&mut self) -> Vec<ThreadId> {
        std::mem::take(&mut self.exit_plans.lock().unwrap().resolved_exit_plans)
    }

    pub fn empty() -> Self {
        let mut panel = Self::without_refresh(Box::new(LocalAgent { supervisor: None, background: None }));
        panel.locations.push(Location::Native);
        panel
    }

    pub fn supervisor_handle(&self) -> Option<Supervisor> {
        self.client.supervisor_handle()
    }

    pub(crate) fn stop_desktop_background(&self) -> Result<(), String> {
        self.client.stop_desktop_background()
    }

    pub fn desktop() -> Self {
        crate::usage_pricing::start_refresh();
        let mut panel = Self::without_refresh(Box::new(LocalAgent::desktop()));
        panel.locations.push(Location::Native);
        panel
    }

    pub fn fake(script: FakeScript) -> Self {
        Self::new(Box::new(LocalAgent::fake(script)))
    }

    pub fn enable_notify(&mut self, enabled: bool) {
        self.notify_enabled = enabled;
    }

    pub fn selected_provider_id(&self) -> Option<ProviderId> {
        self.providers.get(self.selected_provider).map(|row| row.id.clone())
    }

    pub fn selected_location(&self) -> Location {
        self.locations
            .get(self.selected_location)
            .cloned()
            .unwrap_or(Location::Native)
    }

    pub fn selected_thread(&self) -> Option<&ThreadInfo> {
        self.threads.get(self.selected_thread?)
    }

    pub fn select_thread(&mut self, index: usize) {
        if index < self.threads.len() {
            self.selected_thread = Some(index);
        }
    }

    pub fn select_provider(&mut self, index: usize) {
        if index < self.providers.len() {
            self.selected_provider = index;
        }
    }

    pub fn start(&mut self) -> Result<ThreadId, String> {
        let id = self.launch(None)?;
        self.refresh();
        Ok(id)
    }

    pub fn delegate(&self, req: hisyocode_core::agent::delegate::DelegateRequest) -> Result<hisyocode_core::agent::delegate::Delegated, String> {
        self.client.delegate(req)
    }

    pub fn events_since(&self, thread_id: &ThreadId, since: u64) -> Result<EventWindow, String> {
        self.client.events_since(thread_id, since)
    }

    pub fn resume(&mut self) -> Result<ThreadId, String> {
        if self.resume_native_id.is_empty() {
            let err = "再開 ID を入力してください".to_string();
            self.last_error = Some(err.clone());
            return Err(err);
        }
        let id = self.launch(Some(self.resume_native_id.clone()))?;
        self.refresh();
        Ok(id)
    }

    pub(crate) fn resume_session_with_options(
        &mut self, home: &std::path::Path, session: &hisyocode_core::session::Session,
        options: &hisyocode_core::agent::TurnOptions,
        permission: PermissionMode,
    ) -> Result<ThreadId, String> {
        let id = ThreadId(session.id.0.clone());
        if self.client.supervisor_handle().and_then(|supervisor| supervisor.status(&id))
            .is_some_and(|status| !status.is_exited())
        {
            return self.fail("すでに起動しています");
        }
        let id = Self::resume_session_in(self.client.as_ref(), home, session, options, permission)?;
        self.refresh();
        Ok(id)
    }

    pub(crate) fn resume_session_in(
        client: &dyn AgentClient, home: &std::path::Path, session: &hisyocode_core::session::Session,
        options: &hisyocode_core::agent::TurnOptions, permission: PermissionMode,
    ) -> Result<ThreadId, String> {
        Self::try_resume_session(client, home, session, options, permission)?.connected()
    }

    pub(crate) fn try_resume_session(
        client: &dyn AgentClient, home: &std::path::Path, session: &hisyocode_core::session::Session,
        options: &hisyocode_core::agent::TurnOptions, permission: PermissionMode,
    ) -> Result<ResumeAttempt, String> {
        let id = ThreadId(session.id.0.clone());
        let supervisor = client.supervisor_handle().ok_or("スレッドを再開できません")?;
        ResumeAttempt::from_result(supervisor.resume_saved(home, id, session, permission, options), session.location.as_ref())
    }

    pub(crate) fn restart_session(
        &mut self,
        home: &std::path::Path,
        session: &hisyocode_core::session::Session,
        permission: PermissionMode,
    ) -> Result<(), String> {
        let id = self.find_thread(&session.id.0).unwrap_or_else(|| ThreadId(session.id.0.clone()));
        Self::restart_session_in(self.client.as_ref(), home, session, permission, id)?;
        self.refresh();
        Ok(())
    }

    pub(crate) fn restart_session_in(
        client: &dyn AgentClient,
        home: &std::path::Path,
        session: &hisyocode_core::session::Session,
        permission: PermissionMode,
        id: ThreadId,
    ) -> Result<(), String> {
        let supervisor = client.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
        supervisor.restart_session(home, id, session, permission).map_err(|error| error.to_string())
    }

    pub fn send(&mut self) -> Result<(), String> {
        let text = self.draft.clone();
        self.send_parts(&text, &[])
    }

    pub fn send_parts(&mut self, text: &str, images: &[PathBuf]) -> Result<(), String> {
        self.send_parts_with_options(text, images, &hisyocode_core::agent::TurnOptions::default())
    }

    pub(crate) fn send_parts_with_options(
        &mut self, text: &str, images: &[PathBuf], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        let Some(thread) = self.selected_thread() else {
            return self.fail("未選択");
        };
        let thread_id = thread.thread_id.clone();
        let result = Self::send_input_with_options(self.client.as_ref(), &thread_id, text, images, options);
        match result {
            Ok(()) => {
                self.last_error = None;
                self.draft.clear();
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub(crate) fn send_input_with_options(
        client: &dyn AgentClient,
        thread_id: &ThreadId,
        text: &str,
        images: &[PathBuf],
        options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        if let Some(op) = parse_slash(text) {
            if !images.is_empty() {
                return Err("スラッシュ操作に画像は付けられません".into());
            }
            match op {
                SlashOp::Compact => client.compact(thread_id),
                SlashOp::Goal { objective } => client.set_goal(thread_id, &objective),
                SlashOp::Clear => client.clear(thread_id),
                SlashOp::GoalPause if Self::supports_goal_pause(client, thread_id)? => client.pause_goal(thread_id),
                SlashOp::GoalResume if Self::supports_goal_pause(client, thread_id)? => client.resume_goal(thread_id),
                SlashOp::GoalClear if Self::supports_goal_pause(client, thread_id)? => client.clear_goal(thread_id),
                SlashOp::GoalPause => client.set_goal(thread_id, "pause"),
                SlashOp::GoalResume => client.set_goal(thread_id, "resume"),
                SlashOp::GoalClear => client.set_goal(thread_id, "clear"),
            }
        } else {
            client.send_prompt_with_options(thread_id, &Self::prompt_parts(text, images), options)
        }
    }

    fn supports_goal_pause(client: &dyn AgentClient, thread_id: &ThreadId) -> Result<bool, String> {
        Ok(Self::thread_capabilities(client, thread_id)?.is_some_and(|caps| caps.goal_pause))
    }

    /// 作業中に届いた文をプロバイダーが預かり、順番に答えるか。steer は圧縮のターンに届かないことがある。
    fn holds_prompts_while_busy(client: &dyn AgentClient, thread_id: &ThreadId) -> Result<bool, String> {
        Ok(Self::thread_capabilities(client, thread_id)?.is_some_and(|caps| caps.mid_turn_prompt && !caps.steer))
    }

    fn thread_capabilities(
        client: &dyn AgentClient, thread_id: &ThreadId,
    ) -> Result<Option<hisyocode_core::agent::Capabilities>, String> {
        if let Some(supervisor) = client.supervisor_handle() {
            return Ok(supervisor.thread_capabilities(thread_id));
        }
        let Some(thread) = client.list()?.into_iter().find(|thread| &thread.thread_id == thread_id) else {
            return Ok(None);
        };
        Ok(client.providers()?.into_iter().find(|provider| provider.id == thread.provider)
            .map(|provider| provider.capabilities))
    }

    pub(crate) fn send_existing_input(
        client: &dyn AgentClient,
        thread_id: &ThreadId,
        text: &str,
        images: &[PathBuf],
        options: &hisyocode_core::agent::TurnOptions,
        idle_cutoff_ms: Option<u64>,
        checkpoint: Option<(&Path, &crate::root::project_terminal::CheckpointFolders)>,
    ) -> Result<Option<String>, String> {
        let compact_error = if let Some(cutoff) = idle_cutoff_ms {
            let started = Instant::now();
            // 圧縮中の文を順番に預かるプロバイダーには、圧縮の終わりを待たずに渡す。
            let holds_prompts = Self::holds_prompts_while_busy(client, thread_id).unwrap_or_else(|error| {
                hisyocode_core::dlog::err("agent.cache_compact", &format!("thread={} {error}", thread_id.0));
                false
            });
            let baseline = checkpoint.filter(|_| holds_prompts && parse_slash(text).is_none())
                .and_then(|(home, folders)| Self::baseline_after_compaction(client, home, thread_id, folders));
            let result = match client.compact_after_cache_expiry(thread_id, cutoff) {
                Ok(Some(cursor)) if holds_prompts => {
                    Self::watch_cache_compaction(client, thread_id, cursor, started, baseline);
                    return Self::send_input_with_options(client, thread_id, text, images, options).map(|()| None);
                }
                Ok(Some(cursor)) => client.wait_for_cache_compaction(thread_id, cursor),
                Ok(None) => Ok("skipped or rejected"),
                Err(error) => Err(error),
            };
            log_cache_compaction(thread_id, started, &result);
            result.err().map(|error| format!("圧縮できませんでした（{error}）"))
        } else {
            None
        };
        if let Some((home, folders)) = checkpoint.filter(|_| parse_slash(text).is_none()) {
            Self::save_next_turn_baseline(client, home, thread_id, folders);
        }
        match Self::send_input_with_options(client, thread_id, text, images, options) {
            Ok(()) => Ok(compact_error),
            Err(error) => Err(match compact_error {
                Some(compact) => format!("{compact}\n{error}"),
                None => error,
            }),
        }
    }

    /// 圧縮のターンの次に始まるターンの、ファイルの記録先。圧縮を始める前に決める。
    fn baseline_after_compaction(
        client: &dyn AgentClient, home: &Path, thread: &ThreadId,
        folders: &crate::root::project_terminal::CheckpointFolders,
    ) -> Option<CompactionBaseline> {
        let (_, params, _) = client.supervisor_handle()?.start_meta_current(thread).ok()??;
        Some(CompactionBaseline {
            home: home.to_owned(),
            repos: folders.load(&params.cwd, &params.location),
            location: params.location,
            turn: hisyocode_core::event_replay::next_turn_number(home, &thread.0),
        })
    }

    /// 文は先に渡してあるので、圧縮の終わりは裏で待ち、その時点のファイルを記録する。
    fn watch_cache_compaction(
        client: &dyn AgentClient, thread: &ThreadId, cursor: u64, started: Instant, baseline: Option<CompactionBaseline>,
    ) {
        let Some(supervisor) = client.supervisor_handle() else { return };
        let thread = thread.clone();
        std::thread::spawn(move || {
            let result = wait_for_cache_compaction(&supervisor, &thread, cursor);
            log_cache_compaction(&thread, started, &result);
            let Some(baseline) = baseline else { return };
            if supervisor.status_current(&thread).is_ok_and(|status| status.is_some_and(|status| !status.is_exited())) {
                hisyocode_core::git::checkpoint::save_for_turn_repos_background_in(
                    &baseline.home, &baseline.repos, &baseline.location, &SessionId(thread.0), || baseline.turn,
                );
            }
        });
    }

    fn save_next_turn_baseline(
        client: &dyn AgentClient, home: &Path, thread: &ThreadId,
        folders: &crate::root::project_terminal::CheckpointFolders,
    ) {
        let Some(supervisor) = client.supervisor_handle() else { return };
        if !supervisor.status_current(thread).is_ok_and(|status| status == Some(SessionStatus::Idle)) {
            return;
        }
        let Ok(Some((_, params, _))) = supervisor.start_meta_current(thread) else { return };
        let repos = folders.load(&params.cwd, &params.location);
        hisyocode_core::git::checkpoint::save_for_turn_repos_background_in(
            home, &repos, &params.location, &SessionId(thread.0.clone()), || {
                hisyocode_core::event_replay::next_turn_number(home, &thread.0)
                    .map(|turn| turn.saturating_sub(1))
            },
        );
    }

    pub(crate) fn prompt_parts(text: &str, images: &[PathBuf]) -> Vec<PromptPart> {
        let mut parts = Vec::new();
        if !text.trim().is_empty() {
            parts.push(PromptPart::Text(text.to_string()));
        }
        for path in images {
            parts.push(PromptPart::LocalImage { path: path.clone() });
        }
        parts
    }

    pub fn set_thread_name(&mut self, thread_id: &ThreadId, name: &str) -> Result<(), String> {
        match self.client.set_name(thread_id, name) {
            Ok(()) => {
                self.last_error = None;
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub fn send_to(&mut self, thread_id: &ThreadId, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return self.fail("空");
        }
        match self.client.send(thread_id, text) {
            Ok(()) => {
                self.last_error = None;
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub fn find_thread(&self, session_id: &str) -> Option<ThreadId> {
        self.thread_info(session_id).map(|thread| thread.thread_id.clone())
    }

    pub(crate) fn session_location(&self, session: &hisyocode_core::session::Session) -> Location {
        self.thread_info(&session.id.0).map(|thread| thread.location.clone()).unwrap_or_else(|| {
            session.location.clone().unwrap_or_default()
        })
    }

    pub(crate) fn thread_info(&self, session_id: &str) -> Option<&ThreadInfo> {
        self.threads.iter().rev().find(|thread| {
            thread.thread_id.0 == session_id
                || thread.native_session_id.as_deref() == Some(session_id)
        })
    }

    pub fn clear(&mut self) -> Result<(), String> {
        let Some(thread) = self.selected_thread() else {
            return self.fail("未選択");
        };
        let thread_id = thread.thread_id.clone();
        match self.client.clear(&thread_id) {
            Ok(()) => {
                self.last_error = None;
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub fn answer_input(
        &mut self,
        thread_id: &ThreadId,
        approval_id: &str,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Result<(), String> {
        match self.client.answer_input(thread_id, approval_id, answers) {
            Ok(()) => {
                self.last_error = None;
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub fn approve(&mut self, thread_id: &ThreadId, approval_id: &str, decision: ApprovalDecision) -> Result<(), String> {
        match self.client.approve(thread_id, approval_id, decision) {
            Ok(()) => {
                self.last_error = None;
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub fn stop(&mut self) -> Result<(), String> {
        let Some(thread) = self.selected_thread() else {
            return self.fail("未選択");
        };
        let thread_id = thread.thread_id.clone();
        match self.client.stop(&thread_id) {
            Ok(()) => {
                self.selected_thread = None;
                self.last_error = None;
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub fn interrupt(&mut self) -> Result<(), String> {
        let Some(thread) = self.selected_thread() else {
            return self.fail("未選択");
        };
        let thread_id = thread.thread_id.clone();
        match self.client.interrupt(&thread_id) {
            Ok(()) => {
                self.last_error = None;
                self.refresh();
                Ok(())
            }
            Err(err) => self.fail(&err),
        }
    }

    pub(super) fn set_remote_client(&mut self, client: Arc<dyn AgentClient>) {
        self.client = client;
    }

    pub(crate) fn client(&self) -> Arc<dyn AgentClient> {
        self.client.clone()
    }

    pub(super) fn update_thread_account(&mut self, id: &ThreadId, account: Option<String>) {
        if let Some(thread) = self.threads.iter_mut().find(|thread| &thread.thread_id == id) {
            thread.account_profile = account;
            self.refresh_revision += 1;
        }
    }

    pub(crate) fn begin_poll(&self) -> LivePoll {
        LivePoll { client: self.client.clone(), threads: self.threads.clone(), revision: self.refresh_revision }
    }

    pub fn refresh(&mut self) {
        self.finish_poll(self.begin_poll().fetch());
    }

    pub(crate) fn finish_poll(&mut self, snapshot: LiveSnapshot) -> bool {
        if snapshot.revision != self.refresh_revision {
            return false;
        }
        self.refresh_revision += 1;
        let selected = self.selected_thread().map(|thread| thread.thread_id.clone());
        match snapshot.threads {
            Ok(threads) => self.threads = threads,
            Err(err) => self.last_error = Some(err),
        }
        match snapshot.usage {
            Ok(usage) => self.usage = usage,
            Err(err) => self.last_error = Some(err),
        }
        if let Some(providers) = snapshot.providers {
            self.providers = providers;
            if self.selected_provider >= self.providers.len() {
                self.selected_provider = 0;
            }
        }
        self.pending = snapshot.pending;
        self.selected_thread = selected.and_then(|id| {
            self.threads.iter().position(|thread| thread.thread_id == id)
        });
        self.emit_notices("");
        true
    }

    pub(crate) fn emit_notices(&mut self, prefix: &str) {
        use hisyocode_core::desktop::notify::Kind;
        let primed = !self.last_status.is_empty() || !self.last_approval.is_empty();
        let mut current_status = BTreeMap::new();
        for thread in &self.threads {
            let previous = self.last_status.get(&thread.thread_id.0).cloned();
            current_status.insert(thread.thread_id.0.clone(), thread.status.clone());
            if !self.notify_enabled || !primed {
                continue;
            }
            if previous.as_ref() == Some(&thread.status) {
                continue;
            }
            let kind = match &thread.status {
                SessionStatus::WaitingApproval => Some(if self.pending.iter().any(|(id, request)| {
                    id == &thread.thread_id && matches!(&request.kind, ApprovalKind::UserInput { .. })
                }) { Kind::Question } else { Kind::Approval }),
                SessionStatus::Exited { code: Some(code) } if *code != 0 => Some(Kind::Failed),
                SessionStatus::Exited { .. } => Some(Kind::Completed),
                _ => None,
            };
            if let Some(kind) = kind {
                let body = format!("{prefix}{} · {}", thread.thread_id.0, self.thread_status(thread).text());
                self.notices.push((kind, body));
            }
        }
        let mut current_approval = BTreeMap::new();
        for (thread, request) in &self.pending {
            current_approval.insert(request.id.clone(), ());
            if self.notify_enabled
                && primed
                && !self.last_approval.contains_key(&request.id)
            {
                let status = self.threads.iter().find(|info| info.thread_id == *thread)
                    .map(|info| self.thread_status(info)).unwrap_or_else(|| self.pending_status(thread).unwrap());
                let body = format!("{prefix}{} · {}", status.text(), approval_line(request));
                let kind = if matches!(&request.kind, ApprovalKind::UserInput { .. }) { Kind::Question } else { Kind::Approval };
                self.notices.push((kind, body));
            }
        }
        self.last_status = current_status;
        self.last_approval = current_approval;
    }

    pub(crate) fn element(&self) -> impl IntoElement {
        let theme = crate::theme::Theme::current();
        let known_usage: Vec<String> = self
            .usage
            .iter()
            .filter(|(_, _, state)| !matches!(state, UsageState::Unknown))
            .map(|(provider, account, state)| usage_line(provider, account.as_deref(), state))
            .collect();
        if self.threads.is_empty() && known_usage.is_empty() && self.last_error.is_none() {
            return div().id("live-idle").into_any();
        }
        div()
            .id("live-panel")
            .flex()
            .flex_col()
            .py(crate::theme::SP_2)
            .gap_2()
            .when(!self.threads.is_empty(), |el| {
                el.child(SharedString::from(format!(
                    "起動中のセッション  場所 {}",
                    location_label(&self.selected_location())
                )))
            })
            .when(!known_usage.is_empty(), |el| {
                el.child(
                    div()
                        .id("usage-limits")
                        .flex()
                        .flex_col()
                        .w_full()
                        .min_w(px(0.))
                        .gap_1()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(gpui::rgb(theme.fg[1]))
                        .child(SharedString::from("利用上限"))
                        .children(known_usage.into_iter().map(|line| {
                            div().w_full().min_w(px(0.)).child(SharedString::from(line))
                        })),
                )
            })
            .children(
                {
                    let mut rows: Vec<_> = self.threads.iter().map(|thread| (self.thread_status(thread), thread)).collect();
                    rows.sort_by_key(|(status, _)| status.priority());
                    rows.into_iter().map(|(status, thread)| {
                        div().flex().items_center().gap_2()
                            .child(crate::session_list::join_meta([provider_label(&thread.provider.0), &location_label(&thread.location)]))
                            .child(crate::session_list::status_badge(status, theme))
                    })
                },
            )
            .when_some(self.last_error.as_ref(), |parent, error| {
                parent.child(SharedString::from(error.clone()))
            })
            .into_any()
    }

    fn launch(&mut self, resume_native_id: Option<String>) -> Result<ThreadId, String> {
        let Some(provider) = self.selected_provider_id() else {
            return self.fail("未選択");
        };
        if self.cwd.is_empty() {
            return self.fail("フォルダ未選択");
        }
        let account_profile = if resume_native_id.is_none() && provider.as_str() == "claude" && self.supervisor_handle().is_some() {
            hisyocode_core::providers::account_profiles::last_claude(&hisyocode_core::sys::home_dir(), &self.selected_location())
        } else {
            resume_native_id.as_deref().filter(|_| hisyocode_core::providers::account_profiles::supported(provider.as_str()) && self.supervisor_handle().is_some())
                .and_then(|native| {
                    let home = hisyocode_core::sys::home_dir();
                    let thread = hisyocode_core::event_replay::thread_id_for(&home, native)?;
                    hisyocode_core::event_replay::load_meta(&home, &thread)?.account_profile
                })
        };
        let params = StartParams {
            project: None,
            side_session: false,
            account_profile,
            cwd: PathBuf::from(&self.cwd),
            additional_folders: Vec::new(),
            model: if self.model.trim().is_empty() {
                None
            } else {
                Some(self.model.trim().to_string())
            },
            permission_mode: self.permission.clone(),
            initial_prompt: None,
            resume_native_id,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: self.selected_location(),
        };
        match self.client.start(&provider, params) {
            Ok(id) => {
                self.last_error = None;
                Ok(id)
            }
            Err(err) => self.fail(&err),
        }
    }

    fn reload_catalog(&mut self) {
        match self.client.providers() {
            Ok(providers) => self.providers = providers,
            Err(err) => self.last_error = Some(err),
        }
        match self.client.locations() {
            Ok(locations) => self.locations = locations,
            Err(err) => self.last_error = Some(err),
        }
        if self.selected_provider >= self.providers.len() {
            self.selected_provider = 0;
        }
        if self.selected_location >= self.locations.len() {
            self.selected_location = 0;
        }
    }

    fn pending_status(&self, thread: &ThreadId) -> Option<crate::session_list::RowStatus> {
        let (approvals, questions) = self.pending.iter().filter(|(id, _)| id == thread)
            .fold((0, 0), |(approvals, questions), (_, request)| match request.kind {
                ApprovalKind::UserInput { .. } => (approvals, questions + 1),
                _ => (approvals + 1, questions),
            });
        crate::session_list::RowStatus::pending(approvals, questions)
    }

    pub(crate) fn thread_status(&self, thread: &ThreadInfo) -> crate::session_list::RowStatus {
        let pending = (!thread.status.is_exited() && thread.pending_approvals_count > 0)
            .then(|| self.pending_status(&thread.thread_id)).flatten();
        Self::thread_status_with_pending(thread, pending)
    }

    pub(crate) fn thread_status_with_pending(thread: &ThreadInfo, pending: Option<crate::session_list::RowStatus>) -> crate::session_list::RowStatus {
        use crate::session_list::{AttentionReason, RowStatus};
        let pending = pending.filter(|_| !thread.status.is_exited() && thread.pending_approvals_count > 0);
        pending.unwrap_or(match thread.status {
            SessionStatus::Idle => RowStatus::Completed,
            SessionStatus::WaitingApproval if thread.pending_approvals_count > 0 =>
                RowStatus::Attention(AttentionReason::Pending {
                    approvals: thread.pending_approvals_count, questions: 0,
                }),
            SessionStatus::Running | SessionStatus::WaitingApproval => RowStatus::Running,
            SessionStatus::Exited { code: Some(code) } if code != 0 => RowStatus::Attention(AttentionReason::Failure),
            SessionStatus::Exited { .. } => RowStatus::Completed,
        })
    }

    fn fail<T>(&mut self, error: &str) -> Result<T, String> {
        self.last_error = Some(error.to_string());
        Err(error.to_string())
    }
}

pub(crate) fn pending_approvals(events: &[hisyocode_core::agent::ThreadEvent]) -> Vec<ApprovalRequest> {
    let mut open = BTreeMap::new();
    for item in events {
        update_pending_approvals(&mut open, &item.event);
    }
    open.into_values().collect()
}

pub(crate) fn update_pending_approvals(
    open: &mut BTreeMap<String, ApprovalRequest>,
    event: &AgentEvent,
) -> bool {
    match event {
        AgentEvent::Approval { request } => {
            open.insert(request.id.clone(), request.clone());
        }
        AgentEvent::ApprovalResolved { approval_id, decision } => {
            let request = open.remove(approval_id);
            return matches!(decision, Some(ApprovalDecision::Accept | ApprovalDecision::AcceptForSession))
                && request.as_ref().is_some_and(hisyocode_core::session::plan_doc::is_exit_plan);
        }
        AgentEvent::Started { .. } | AgentEvent::TurnCompleted { .. } | AgentEvent::Exited { .. } => open.clear(),
        _ => {}
    }
    false
}

fn approval_line(request: &ApprovalRequest) -> String {
    let body = match &request.kind {
        ApprovalKind::Command { command, .. } => format!("コマンド {command}"),
        ApprovalKind::FileChange { summary, .. } => format!("ファイル {summary}"),
        ApprovalKind::Permissions { summary } => format!("権限 {summary}"),
        ApprovalKind::UserInput { prompt, .. } => format!("入力 {prompt}"),
        ApprovalKind::Other { summary } => summary.clone(),
    };
    format!("{body}  今回だけ許可 / このセッションで許可 / 拒否")
}

impl Render for LivePanel {
    fn render(&mut self, _window: &mut gpui::Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        self.element()
    }
}

#[cfg(test)]
pub(crate) mod tests;
