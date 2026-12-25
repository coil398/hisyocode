use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hisyocode_core::agent::{
    location::Location, ApprovalKind, ProjectLaunch, SessionStatus, Supervisor, ThreadId, ThreadInfo,
};
use hisyocode_core::agent_projects::{self, tasks::{self, Task, TaskActivity, ThreadActivity}};
use hisyocode_core::work_split::UuidString;
use hisyocode_core::session::{PermissionMode, Session, SessionId, TurnItem, TurnStatus};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::tool_view;
use hisyocode_core::threads::{MetaStore, Placement, ThreadKey};
use hisyocode_core::provider_switch::{self, ProviderSwitchStore};
use hisyocode_core::ui_prefs::{self, ThreadReads};
use hisyocode_core::{
    account_profiles, checkpoint, mode_filter, project_files, project_git, project_meta,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_rpc::{deliver_prompt, AgentPromptBody, AgentPromptPart, AgentStartBody};
use crate::backend::Backend;
use crate::phone_auth::DeviceKind;
use crate::phone_push::{ActivityStates, Progress};
use crate::phone_sidebar::{Edit, PhoneSidebar, SidebarSnapshot};
use crate::{fail, json_ok, Loopback, RpcRequest, RpcResponse};

mod workspace;

pub(crate) fn run_slow(project: &ProjectDirectory, method: &str, body: Value) -> Result<Value, String> {
    workspace::run_slow(project, method, body)
}

pub(crate) const PHONE_WRITES: &[&str] = &[
    "phone.terminal",
    "phone.commit",
    "phone.start",
    "phone.projectTask",
    "phone.send",
    "phone.setPermission",
    "phone.approve",
    "phone.interrupt",
    "phone.rename",
    "phone.archive",
    "phone.read",
    "phone.pinThread",
    "phone.push",
    "phone.setNotification",
    "phone.liveActivity",
    "phone.webPush",
    "phone.queueRemove",
    "phone.queueNow",
    "phone.revoke",
    "phone.setSetting",
];

pub(crate) fn status(home: &Path) -> Value {
    json!({ "ok": true, "push": crate::phone_push::configured(home) })
}

#[derive(Default)]
pub(crate) struct Phone {
    pub(crate) images: crate::phone_images::PhoneImages,
    sessions: Vec<Session>,
    scanned: Option<Instant>,
    titles: GeneratedTitles,
    queue: VecDeque<Queued>,
    delivering: Vec<Delivering>,
    queue_load_failed: bool,
    recent_sends: VecDeque<(String, Value)>,
    notices: Option<HashMap<String, NoticeState>>,
    pub(crate) activities: ActivityStates,
    snapshots: HashMap<SessionId, TurnSnapshot>,
    web_started: std::collections::HashSet<String>,
    terminals: HashMap<String, workspace::PhoneTerminal>,
}

struct TurnSnapshot {
    repo: PathBuf,
    index: u32,
    baseline: hisyocode_core::session::CheckpointRef,
}

struct NoticeState {
    stamp: Option<String>,
    unread: bool,
}

/// Reading the conversation must keep working while an agent is slow to accept a prompt.
const DELIVERY_GRACE: Duration = Duration::from_millis(300);
const DELIVERY_LOST: &str = "届いたか確認できませんでした";

type Outcome = (Option<TurnSnapshot>, Result<(), String>);

enum Job {
    Done(Result<(), String>),
    Later(Box<dyn FnOnce() -> Outcome + Send>),
}

/// A prompt on its way to the agent. It returns to the queue if delivery fails.
struct Delivering {
    item: Queued,
    session: SessionId,
    result: mpsc::Receiver<Outcome>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Queued {
    id: String,
    key: String,
    thread_id: Option<String>,
    parts: Vec<AgentPromptPart>,
    options: hisyocode_core::agent::TurnOptions,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    key: String,
    thread_id: Option<String>,
}

#[derive(Deserialize)]
struct SettingsQuery {
    project: Option<String>,
}

#[derive(Deserialize)]
struct SettingsChange {
    id: String,
    value: Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    key: String,
    title: String,
    provider: String,
    cwd: Option<PathBuf>,
    location: Location,
    parent: Option<String>,
    status: &'static str,
    status_label: &'static str,
    unread: bool,
    pin: Option<u32>,
    approval_count: usize,
    notice: Option<String>,
    updated_at: Option<u64>,
    thread_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    id: String,
    name: String,
    cwd: Option<PathBuf>,
    location: Location,
    unread_count: usize,
    threads: Vec<Summary>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PhoneLimit {
    label: String,
    remaining_percent: f32,
    resets_at_ms: Option<u64>,
}

fn phone_limits(home: &Path, supervisor: Option<&Supervisor>, row: &Summary, live: Option<&ThreadInfo>, account: Option<&str>, now: u64) -> Vec<PhoneLimit> {
    use hisyocode_core::agent::UsageState;
    let mut cache = hisyocode_core::usage_history::LimitCache::load(home);
    if let Some(state) = live.and_then(|info| supervisor?.latest_thread_limit(&info.thread_id)) {
        cache.merge(None, &row.location, &row.provider, account, &state);
    }
    let windows = cache.local.into_iter().find_map(|limit| {
        if limit.provider.as_str() == row.provider && limit.account.as_deref() == account
            && match (&limit.location, &row.location) {
                (Location::Wsl { distro: left }, Location::Wsl { distro: right }) => left.eq_ignore_ascii_case(right),
                (left, right) => left == right,
            }
        {
            if let UsageState::Known { snapshot, .. } = limit.state {
                return Some(snapshot.windows);
            }
        }
        None
    }).unwrap_or_default();
    windows.into_iter().filter(|window| {
        window.used_percent.is_finite() && window.resets_at_ms.is_none_or(|reset| reset > now)
    }).map(|window| PhoneLimit {
        label: window.label,
        remaining_percent: 100.0 - window.used_percent.clamp(0.0, 100.0),
        resets_at_ms: window.resets_at_ms,
    }).collect()
}

fn progress(session: &Session, row: &Summary, live: Option<&ThreadInfo>) -> Progress {
    let turn = session.turns.last();
    let (files, commands) = turn.map_or((0, 0), tool_view::activity_counts);
    Progress {
        phase: row.status,
        started_at_ms: turn.and_then(|turn| turn.started_at)
            .or_else(|| live.map(|info| info.started_at_ms))
            .or(session.started_at),
        approval_count: row.approval_count,
        commands,
        files,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    thread: Summary,
    progress: Progress,
    #[serde(skip_serializing_if = "Option::is_none")]
    sleeping: Option<String>,
    limits: Vec<PhoneLimit>,
    observed: Option<(u64, u64)>,
    turns: Vec<PhoneTurn>,
    approvals: Vec<Approval>,
    total_turns: usize,
    queue: Vec<QueueRow>,
    supports_images: bool,
    can_steer: bool,
    can_send_now: bool,
    can_send_during_turn: bool,
    can_interrupt: bool,
    can_send: bool,
    prefer_steer: bool,
    model: Option<String>,
    effort: Option<String>,
    permission_mode: PermissionMode,
    permissions: Vec<PermissionMode>,
    permission_labels: BTreeMap<PermissionMode, &'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    archived: bool,
}

/// Items in one part of a turn.
const PART_ITEMS: usize = 100;
/// A phone on a mobile network must receive a page well within its 3.5-second socket limit.
const PAGE_BYTES: usize = 200_000;
/// Longer tool output keeps its beginning and end.
const OUTPUT_BYTES: usize = 8_000;

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn clip_output(text: String) -> String {
    if text.len() <= OUTPUT_BYTES {
        return text;
    }
    let half = OUTPUT_BYTES / 2;
    let head = text.char_indices().map(|(at, _)| at).take_while(|&at| at <= half).last().unwrap_or(0);
    let tail = text.char_indices().map(|(at, _)| at).find(|&at| at >= text.len() - half).unwrap_or(text.len());
    format!("{}\n…\n{}", &text[..head], &text[tail..])
}

/// The newest parts before the cursor that fit in one page, in display order.
fn page_turns(
    turns: &[hisyocode_core::session::Turn],
    before: Option<u64>,
    before_part: usize,
    web: bool,
    project: impl Fn(&hisyocode_core::session::Turn, usize) -> PhoneTurn,
) -> Vec<PhoneTurn> {
    let mut page: Vec<PhoneTurn> = Vec::new();
    let mut bytes = 0;
    let at_cursor = |row: &hisyocode_core::session::Turn| before_part > 0 && before == Some(u64::from(row.index));
    'turns: for row in turns.iter().rev()
        .filter(|row| before.is_none_or(|before| u64::from(row.index) < before) || at_cursor(row))
        .take(25)
    {
        let count = row.items.len().div_ceil(PART_ITEMS).max(1);
        let end = if at_cursor(row) { before_part.min(count) } else { count };
        for part in (0..end).rev() {
            let mut projected = project(row, part);
            let size = serde_json::to_vec(&projected).map_or(0, |json| json.len());
            if !page.is_empty() && bytes + size > PAGE_BYTES {
                break 'turns;
            }
            bytes += size;
            // The native apps read one entry per turn.
            match page.last_mut().filter(|last| !web && last.index == projected.index) {
                Some(last) => {
                    projected.items.append(&mut last.items);
                    projected.continues = last.continues;
                    *last = projected;
                }
                None => page.push(projected),
            }
        }
    }
    page.reverse();
    page
}

#[derive(Serialize)]
struct PhoneTurn {
    index: u32,
    // A long turn is sent in fixed parts so its boundaries stay put while it grows.
    #[serde(skip_serializing_if = "is_zero")]
    part: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    continues: bool,
    items: Vec<Item>,
    #[serde(rename = "startedAt", skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activity: Option<tool_view::Activity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    work_logs: BTreeMap<usize, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    work_log_times: BTreeMap<usize, WorkLogTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commands: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkLogTime {
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
}

#[derive(Serialize)]
struct Item {
    kind: &'static str,
    text: String,
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<tool_view::Activity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<PhoneImage>,
}

#[derive(Serialize)]
struct PhoneImage {
    id: String,
    label: String,
    name: String,
}

#[derive(Serialize)]
struct Approval {
    id: String,
    kind: String,
    detail: String,
    buttons: bool,
    questions: Vec<hisyocode_core::agent::InputQuestion>,
}

#[derive(Serialize)]
struct QueueRow {
    id: String,
    text: String,
    images: usize,
    error: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sending: bool,
}

#[derive(Serialize)]
struct DiffFile {
    path: String,
    untracked: bool,
    added: usize,
    removed: usize,
    patch: String,
}

#[derive(Serialize)]
struct TurnDiffFile {
    path: String,
    added: Option<usize>,
    removed: Option<usize>,
    patch: Option<String>,
}

pub(crate) struct ArchiveInspection {
    paths: std::collections::BTreeSet<PathBuf>,
    warnings: Vec<String>,
}

impl ArchiveInspection {
    pub(crate) fn inspect(mut self) -> Value {
        let _span = hisyocode_core::dlog::slow("phone.archiveStatus");
        if !self.paths.is_empty() {
            use hisyocode_core::checkpoint::ArchiveGitStatus;
            let warnings = ArchiveGitStatus::warnings(self.paths.iter().map(|path| ArchiveGitStatus::inspect(path)));
            if warnings.is_empty() {
                self.warnings.push("未コミットの変更と未プッシュのコミットはありません".into());
            } else {
                self.warnings.extend(warnings);
            }
        }
        json!({ "warnings": self.warnings })
    }
}

impl Phone {
    pub(crate) fn load(home: Option<&Path>) -> Self {
        let mut phone = Self::default();
        let Some(home) = home else { return phone };
        let path = home.join(".hisyocode/phone-queue.json");
        let result = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::from),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return phone,
            Err(error) => Err(error),
        };
        match result {
            Ok(queue) => phone.queue = queue,
            Err(error) => {
                hisyocode_core::dlog::err("phone.queue.load", &error.to_string());
                phone.queue_load_failed = true;
            }
        }
        phone
    }

    fn save_queue(&self, home: &Path) -> Result<(), String> {
        use hisyocode_core::events::{ensure_dir, save_atomic};
        let error = "キューを保存できません";
        if self.queue_load_failed {
            return Err(error.into());
        }
        let dir = home.join(".hisyocode");
        // If the app exits before these finish, the user decides whether to send them again.
        let saved: Vec<_> = self.delivering.iter()
            .map(|delivery| Queued { error: Some(DELIVERY_LOST.into()), ..delivery.item.clone() })
            .chain(self.queue.iter().cloned()).collect();
        let bytes = serde_json::to_vec(&saved).map_err(|_| error)?;
        ensure_dir(&dir)
            .and_then(|()| save_atomic(&dir, &dir.join("phone-queue.json"), &bytes))
            .map_err(|reason| {
                hisyocode_core::dlog::err("phone.queue.save", reason);
                error.into()
            })
    }

    fn snapshot_repos(&self) -> Vec<PathBuf> {
        self.snapshots.values().map(|snapshot| snapshot.repo.clone()).collect()
    }

    fn record_snapshot(&mut self, id: SessionId, snapshot: Option<TurnSnapshot>, sent: bool) {
        let recorded = |repo: &Path| self.snapshots.values().any(|snapshot| snapshot.repo == repo);
        if let Some(snapshot) = snapshot.filter(|snapshot| sent && !recorded(&snapshot.repo)) {
            self.snapshots.insert(id, snapshot);
        }
    }

    fn is_delivering(&self, key: &str, thread_id: Option<&ThreadId>) -> bool {
        self.delivering.iter().any(|delivery| matches_target(&delivery.item, key, thread_id))
    }

    /// Fast deliveries report their result here. Slow ones continue in the background, in order.
    fn dispatch(&mut self, home: &Path, session: SessionId, item: Queued, job: Job) -> Result<(), DeliveryError> {
        let failed = |item, message| Err(DeliveryError { item: Box::new(item), message });
        let job = match job {
            Job::Done(Ok(())) => return Ok(()),
            Job::Done(Err(message)) => return failed(item, message),
            Job::Later(job) => job,
        };
        let previous = self.delivering.iter_mut().rev()
            .find(|delivery| delivery.session == session).and_then(|delivery| delivery.thread.take());
        let (reply, result) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            if let Some(previous) = previous {
                let _ = previous.join();
            }
            let _span = hisyocode_core::dlog::slow("phone.deliver");
            let _ = reply.send(job());
        });
        match result.recv_timeout(DELIVERY_GRACE) {
            Ok((snapshot, result)) => {
                self.record_snapshot(session, snapshot, result.is_ok());
                result.or_else(|message| failed(item, message))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => failed(item, DELIVERY_LOST.into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.delivering.push(Delivering { item, session, result, thread: Some(thread) });
                // The prompt is already on its way, so a failed save must not report it as unsent.
                let _ = self.save_queue(home);
                Ok(())
            }
        }
    }

    fn collect_deliveries(&mut self, home: &Path) {
        let mut failed = Vec::new();
        let mut finished = false;
        let mut index = 0;
        while index < self.delivering.len() {
            let (snapshot, result) = match self.delivering[index].result.try_recv() {
                Ok(outcome) => outcome,
                Err(mpsc::TryRecvError::Disconnected) => (None, Err(DELIVERY_LOST.into())),
                Err(mpsc::TryRecvError::Empty) => {
                    index += 1;
                    continue;
                }
            };
            finished = true;
            let Delivering { mut item, session, .. } = self.delivering.remove(index);
            self.record_snapshot(session, snapshot, result.is_ok());
            if let Err(message) = result {
                hisyocode_core::dlog::err("phone.deliver", &message);
                item.error = Some(message);
                failed.push(item);
            }
        }
        if finished {
            for item in failed.into_iter().rev() {
                self.queue.push_front(item);
            }
            self.scanned = None;
            let _ = self.save_queue(home);
        }
    }

    fn finish_snapshots(&mut self) {
        self.snapshots.retain(|id, snapshot| {
            let Some(session) = self.sessions.iter().find(|session| session.id == *id) else {
                return true;
            };
            let Some(turn) = session
                .turns
                .iter()
                .find(|turn| turn.index == snapshot.index)
            else {
                return true;
            };
            if !matches!(
                turn.status,
                TurnStatus::Completed | TurnStatus::Interrupted | TurnStatus::Failed(_)
            ) {
                return true;
            }
            if let Some(started_at) = turn.started_at.filter(|_| {
                session
                    .turns
                    .last()
                    .is_some_and(|last| last.index == turn.index)
            }) {
                let overlapping = self
                    .sessions
                    .iter()
                    .filter(|other| &other.id != id)
                    .filter(|other| session_in_repo(other, &snapshot.repo))
                    .flat_map(|other| &other.turns)
                    .any(|other| {
                        other
                            .started_at
                            .is_some_and(|at| at <= turn.completed_at.unwrap_or(u64::MAX))
                            && other
                                .completed_at
                                .map_or_else(|| other.status.is_active(), |at| at >= started_at)
                    });
                if overlapping {
                    hisyocode_core::dlog::kv(
                        "phone.turnDiff.capture",
                        &[("thread", &id.0), ("result", "overlap")],
                    );
                    return false;
                }
                let started = Instant::now();
                let result = checkpoint::save_turn_end(
                    &snapshot.repo,
                    id,
                    turn.index,
                    started_at,
                    &snapshot.baseline,
                );
                log_snapshot(id, turn.index, "end", result.is_ok(), started);
            }
            false
        });
    }

    fn refresh(&mut self, backend: &impl Backend) {
        if self
            .scanned
            .is_none_or(|time| time.elapsed() >= Duration::from_millis(850))
        {
            self.sessions = if let Some(sidebar) = backend.phone_sidebar() {
                let Some(cache) = sidebar.snapshot() else { return };
                cache.sessions.as_ref().clone()
            } else {
                backend.phone_sessions()
            };
            self.finish_snapshots();
            if let Some(home) = backend.phone_home() {
                self.titles = GeneratedTitles::load(&home);
            }
            self.scanned = Some(Instant::now());
        }
    }

    pub(crate) fn call<B: Backend>(
        &mut self,
        loopback: &mut Loopback<B>,
        home: &Path,
        device: &str,
        request: RpcRequest,
    ) -> RpcResponse {
        self.call_for_device(loopback, home, device, request, DeviceKind::App)
    }

    pub(crate) fn is_slow(method: &str) -> bool {
        workspace::SLOW_METHODS.contains(&method)
    }

    pub(crate) fn prepare_archive<B: Backend>(
        &mut self,
        loopback: &mut Loopback<B>,
        home: &Path,
        body: Value,
        kind: DeviceKind,
    ) -> Result<ArchiveInspection, String> {
        let backend = &mut loopback.backend;
        let web = backend.phone_sidebar().filter(|_| kind == DeviceKind::Web);
        let sidebar = web.as_ref().and_then(|source| source.snapshot());
        if web.is_none() {
            self.refresh(backend);
        }
        let mut inspection = None;
        self.thread_call(backend, home, "phone.archiveStatus", body, sidebar.as_deref(),
            kind == DeviceKind::Web, web.is_some(), &mut inspection)?;
        inspection.ok_or_else(|| "会話の状態を確認できませんでした".into())
    }

    pub(crate) fn locate_workspace<B: Backend>(
        &mut self,
        loopback: &mut Loopback<B>,
        home: &Path,
        body: &Value,
        kind: DeviceKind,
    ) -> Result<ProjectDirectory, String> {
        let backend = &mut loopback.backend;
        let desktop = backend.phone_sidebar();
        let web = desktop.as_ref().filter(|_| kind == DeviceKind::Web);
        let sidebar = web.and_then(|sidebar| sidebar.snapshot());
        self.locate(backend, home, body, sidebar.as_deref())
    }

    pub(crate) fn call_for_device<B: Backend>(
        &mut self,
        loopback: &mut Loopback<B>,
        home: &Path,
        device: &str,
        request: RpcRequest,
        kind: DeviceKind,
    ) -> RpcResponse {
        let RpcRequest { id, method, body } = request;
        self.collect_deliveries(home);
        if method == "phone.archiveStatus" {
            return match self.prepare_archive(loopback, home, body, kind) {
                Ok(inspection) => json_ok(id, inspection.inspect()),
                Err(error) => fail(id, error),
            };
        }
        let backend = &mut loopback.backend;
        let desktop = backend.phone_sidebar();
        let web = desktop.as_ref().filter(|_| kind == DeviceKind::Web);
        let sidebar = web.and_then(|sidebar| sidebar.snapshot());
        let result = match method.as_str() {
            "phone.status" => Ok(status(home)),
            "phone.revoke" => crate::phone_auth::revoke(home, device).map(|()| ok()),
            "phone.push" => push(home, device, &body),
            "phone.notifications" => notification_status(home, device),
            "phone.setNotification" => set_notification(home, device, &body),
            "phone.liveActivity" if kind == DeviceKind::App => {
                self.refresh(backend);
                self.live_activity(backend, home, device, body)
            }
            "agent.providers" | "agent.models" => {
                return loopback.call(RpcRequest { id, method, body })
            }
            "phone.list" => {
                self.refresh(backend);
                backend.load_threads().map_err(str::to_owned).map(|meta| {
                    let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
                    let reads = ThreadReads::load(home);
                    json!(self.projects(&meta, &reads, &project_meta::load(home), &live, &provider_switch::load(home), backend.now_ms()))
                })
            }
            "phone.project" => {
                if sidebar.is_none() { self.refresh(backend); }
                project_board(home, &body, sidebar.as_deref(), &self.sessions, backend.supervisor())
            }
            "phone.projectTask" => project_task(home, body, backend.supervisor(), desktop.as_ref()),
            "phone.start" => self.start(backend, home, body, sidebar.as_deref(), kind == DeviceKind::Web),
            "phone.options" => phone_options(backend, home, &body),
            "phone.settings" | "phone.setSetting" => {
                if sidebar.is_none() { self.refresh(backend); }
                self.settings(home, sidebar.as_deref(), &method, body)
            }
            method if workspace::METHODS.contains(&method) => {
                self.workspace(backend, home, method, body, sidebar.as_deref())
            }
            "phone.queueRemove" | "phone.queueNow" => self.edit_queue(backend, home, &method, &body),
            "phone.detail" | "phone.diff" | "phone.read" | "phone.send" | "phone.approve"
            | "phone.interrupt" | "phone.rename" | "phone.archive" | "phone.turnDiff" | "phone.setPermission" | "phone.pinThread" => {
                if method == "phone.approve" {
                    self.scanned = None;
                }
                if web.is_none() {
                    self.refresh(backend);
                }
                self.thread_call(backend, home, &method, body, sidebar.as_deref(), kind == DeviceKind::Web, web.is_some(), &mut None)
            }
            _ => Err("unknown method".into()),
        };
        match result {
            Ok(value) => json_ok(id, value),
            Err(error) => fail(id, error),
        }
    }

    fn settings(&self, home: &Path, sidebar: Option<&SidebarSnapshot>, method: &str, body: Value) -> Result<Value, String> {
        use hisyocode_core::{model_catalog, settings_catalog};
        let _timer = hisyocode_core::dlog::slow("phone.settings");
        let query: SettingsQuery = decode(body.clone())?;
        let change: Option<SettingsChange> = (method == "phone.setSetting")
            .then(|| decode(body)).transpose()?;
        let meta = project_meta::load(home);
        let mut projects = BTreeMap::new();
        let sessions = sidebar.map_or(self.sessions.as_slice(), |snapshot| snapshot.sessions.as_slice());
        let known = sidebar.into_iter().flat_map(|snapshot| &snapshot.projects)
            .map(|project| (project.cwd.as_path(), project.location.clone()))
            .chain(sessions.iter().filter_map(|session| {
                Some((session.cwd.as_deref()?, session.location.clone().unwrap_or_default()))
            }))
            .chain(meta.projects.iter().map(|project| (Path::new(&project.path), Location::Native)));
        for (cwd, location) in known {
            let Ok(directory) = ProjectDirectory::new(cwd, location) else { continue };
            let Ok(path) = project_files::filesystem_root(&directory) else { continue };
            if !path.is_dir() { continue; }
            let key = cwd.file_name().unwrap_or(cwd.as_os_str()).to_string_lossy().into_owned();
            projects.entry(directory.key()).or_insert((path, key));
        }
        let selected = query.project.as_deref();
        let project = selected.and_then(|id| projects.get(id));
        if selected.is_some() && project.is_none() && change.is_some() {
            return Err("フォルダが見つかりません".into());
        }
        model_catalog::request_refresh(false);
        let models = model_catalog::snapshot(None).unwrap_or_default();
        let providers = settings_catalog::PROVIDERS.map(str::to_owned);
        let snapshot = settings_catalog::Snapshot {
            home,
            project: project.map(|(path, key)| settings_catalog::Project { path, key }),
            models: &models,
            providers: &providers,
        };
        let meta = if let Some(change) = change {
            let result = snapshot.set(&change.id, change.value);
            hisyocode_core::dlog::kv("phone.settings.write", &[("result", if result.is_ok() { "ok" } else { "error" })]);
            result?;
            project_meta::load(home)
        } else {
            meta
        };
        static HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        Ok(json!({
            "categories": snapshot.categories(),
            "project": selected.filter(|_| project.is_some()),
            "computerName": HOST.get_or_init(hisyocode_core::sys::host_name),
            "version": env!("CARGO_PKG_VERSION"),
            "projects": projects.into_iter().map(|(id, (path, key))| {
                let name = project_meta::label(project_meta::get(&meta, &path), &key);
                json!({ "id": id, "name": name, "path": path })
            }).collect::<Vec<_>>(),
        }))
    }

    fn sidebar_sessions<'a>(&'a self, switches: &'a ProviderSwitchStore) -> impl Iterator<Item = (&'a Session, ThreadKey)> {
        let keys: std::collections::BTreeSet<_> = self.sessions.iter().map(ThreadKey::of).collect();
        self.sessions.iter().filter_map(move |session| {
            let key = ThreadKey::of(session);
            let anchor = switches.resolve_anchor(&key);
            let shown = switches.active_segment(&anchor).filter(|segment| keys.contains(&segment.key))
                .map_or(&anchor, |segment| &segment.key);
            (&key == shown).then_some((session, anchor))
        })
    }

    fn projects(
        &self,
        meta: &MetaStore,
        reads: &ThreadReads,
        projects: &project_meta::Store,
        live: &[ThreadInfo],
        switches: &ProviderSwitchStore,
        now: u64,
    ) -> Vec<Project> {
        let mut groups = BTreeMap::new();
        for (session, key) in self.sidebar_sessions(switches) {
            if hidden(meta, &key) {
                continue;
            }
            let project_meta = session
                .cwd
                .as_deref()
                .and_then(|cwd| project_meta::get(projects, cwd));
            if project_meta.is_some_and(|project| project.archived) {
                continue;
            }
            let location = session.location.clone().unwrap_or_default();
            let project = session
                .cwd
                .as_ref()
                .and_then(|cwd| ProjectDirectory::new(cwd, location.clone()).ok());
            let id = project
                .as_ref()
                .map_or_else(|| "none".into(), ProjectDirectory::key);
            let group = groups.entry(id.clone()).or_insert_with(|| Project {
                id,
                name: session.cwd.as_ref().map_or_else(
                    || "その他".into(),
                    |cwd| {
                        let raw = cwd.to_string_lossy();
                        let name = raw
                            .rsplit(['/', '\\'])
                            .find(|name| !name.is_empty())
                            .unwrap_or(&raw);
                        project_meta::label(project_meta, name)
                    },
                ),
                cwd: session.cwd.clone(),
                location,
                unread_count: 0,
                threads: Vec::new(),
            });
            let row = summary(session, key, meta, reads, &self.titles, owned(session, live), now);
            group.unread_count += usize::from(row.unread);
            group.threads.push(row);
        }
        for meta in projects.projects.iter().filter(|project| !project.archived) {
            let Ok(directory) = ProjectDirectory::new(Path::new(&meta.path), Location::Native)
            else {
                continue;
            };
            let id = directory.key();
            groups.entry(id.clone()).or_insert_with(|| {
                let name = meta
                    .path
                    .rsplit(['/', '\\'])
                    .find(|part| !part.is_empty())
                    .unwrap_or(&meta.path);
                Project {
                    id,
                    name: project_meta::label(Some(meta), name),
                    cwd: Some(directory.cwd),
                    location: directory.location,
                    unread_count: 0,
                    threads: Vec::new(),
                }
            });
        }
        groups
            .into_values()
            .map(|mut project| {
                project
                    .threads
                    .sort_by(|a, b| (a.pin.is_none(), a.pin, std::cmp::Reverse(a.updated_at), &a.key)
                        .cmp(&(b.pin.is_none(), b.pin, std::cmp::Reverse(b.updated_at), &b.key)));
                project
            })
            .collect()
    }

    fn is_known_project(
        &self, home: &Path, sidebar: Option<&SidebarSnapshot>, cwd: &Path, location: &Location,
    ) -> bool {
        let projects = project_meta::load(home);
        sidebar.map_or_else(|| self.sessions.iter().any(|session| {
            session.cwd.as_deref() == Some(cwd)
                && session.location.clone().unwrap_or_default() == *location
        }) || (*location == Location::Native
            && project_meta::get(&projects, cwd).is_some()), |sidebar| {
            sidebar.projects.iter().any(|project| project.cwd == cwd && project.location == *location)
        })
    }

    fn start(
        &mut self, backend: &impl Backend, home: &Path, mut body: Value, sidebar: Option<&SidebarSnapshot>,
        web_device: bool,
    ) -> Result<Value, String> {
        let account_given = body.get("accountProfile").is_some();
        let parts: Vec<AgentPromptPart> = body
            .get("parts")
            .cloned()
            .map(decode)
            .transpose()?
            .unwrap_or_default();
        let remember = body.get("rememberAccount").and_then(Value::as_bool) == Some(true);
        let repository: Option<PathBuf> = decode(body.get("repository").cloned().unwrap_or(Value::Null))?;
        let project: Option<UuidString> = decode(body.get("project").cloned().unwrap_or(Value::Null))?;
        let mut project_folder = None;
        if let Some(id) = project {
            let project = agent_projects::load(home, &id)?.ok_or("プロジェクトが見つかりません")?;
            project_folder = project.local_folders().next().cloned();
            if let Some(folder) = &project_folder {
                body["cwd"] = json!(folder.path);
                body["location"] = json!(folder.location);
            }
            body["project"] = json!(ProjectLaunch {
                id: id.to_string(),
                instructions: None,
                coordinator: body.get("coordinator").and_then(Value::as_bool) == Some(true),
            });
        }
        let mut incoming: AgentStartBody = decode(body)?;
        let claude = incoming.provider == "claude";
        if claude {
            if !remember && incoming.account_profile.is_none() {
                incoming.account_profile = account_profiles::last_claude(home, &incoming.location);
            }
        } else if !account_given {
            incoming.account_profile = account_profiles::launch_choice(home, &incoming.provider, &incoming.location);
        }
        let supervisor = backend.supervisor().ok_or("起動できません")?;
        if sidebar.is_none() {
            self.refresh(backend);
        }
        let projects = project_meta::load(home);
        let known = project_folder.is_some() || self.is_known_project(home, sidebar, &incoming.cwd, &incoming.location);
        if !known || project_meta::get(&projects, &incoming.cwd).is_some_and(|meta| meta.archived) {
            return Err("フォルダが見つかりません".into());
        }
        if sidebar.is_some() && incoming.cwd.file_name().and_then(|name| name.to_str()).is_some_and(|key| {
            !hisyocode_core::project_providers::ProjectProviders::load(home).is_enabled(key, &incoming.provider)
        }) {
            return Err("このフォルダでは使えないプロバイダーです".into());
        }
        if let Some(repository) = repository.filter(|_| project_folder.is_none()) {
            let parent = ProjectDirectory::new(&incoming.cwd, incoming.location.clone())?;
            incoming.cwd = workspace::registered_repository(&parent, &repository)?.cwd;
        }
        if !mode_filter::allowed(mode_filter::declared_for(&incoming.provider).as_deref())
            .contains(&incoming.permission_mode)
        {
            return Err("このエージェントでは選べない許可方法です".into());
        }
        let caps = supervisor.provider_capabilities(&hisyocode_core::agent::ProviderId(
            incoming.provider.clone(),
        ));
        if parts
            .iter()
            .any(|part| matches!(part, AgentPromptPart::Image { .. }))
            && !caps.is_some_and(|caps| caps.images)
        {
            return Err("このエージェントに写真を送れません".into());
        }
        let launch_provider = incoming.provider.clone();
        let launch_location = incoming.location.clone();
        let launch_account = incoming.account_profile.clone();
        let response = crate::agent_rpc::dispatch(
            Some(supervisor),
            String::new(),
            "agent.start",
            json!({
                "provider": incoming.provider, "cwd": incoming.cwd, "location": incoming.location,
                "model": incoming.model, "effort": incoming.effort, "project": incoming.project,
                "initialPrompt": if parts.is_empty() { incoming.initial_prompt } else { None },
                "accountProfile": incoming.account_profile, "permissionMode": incoming.permission_mode,
            }),
        );
        self.scanned = None;
        let mut started = response
            .body
            .ok_or_else(|| response.error.unwrap_or_else(|| "起動できません".into()))?;
        if claude && remember {
            // The thread already exists; a preference error must not invite a duplicate launch.
            if let Err(error) = account_profiles::remember_claude(home, &incoming.location, incoming.account_profile.as_deref()) {
                hisyocode_core::dlog::err("phone.account.remember", &error);
            }
        }
        account_profiles::remember_launch(
            home, &launch_provider, &launch_location, launch_account.as_deref(),
        );
        if sidebar.is_some() {
            let id: String = decode(started["threadId"].clone())?;
            self.web_started.insert(id);
        }
        if !parts.is_empty() {
            let id: String = decode(started["threadId"].clone())?;
            let session_id = SessionId(id.clone());
            let snapshot = begin_snapshot(&self.snapshot_repos(), &incoming.cwd, &incoming.location, &session_id, 0);
            let result = deliver_prompt(
                supervisor,
                AgentPromptBody {
                    thread_id: id,
                    parts,
                    options: Default::default(),
                },
                false,
            );
            self.record_snapshot(session_id, snapshot, result.is_ok());
            if let Err(error) = result {
                started["sendError"] = json!(error);
            }
        }
        if web_device {
            let mode = incoming.permission_mode;
            let result = if let Some(desktop) = backend.phone_sidebar() {
                decode(started["threadId"].clone()).and_then(|id| {
                    desktop.edit(ThreadKey(id), Edit::LastPermission { provider: launch_provider, mode })
                })
            } else {
                remember_permission(home, &launch_provider, mode)
            };
            if let Err(error) = result {
                hisyocode_core::dlog::err("phone.start.remember_permission", &error);
            }
        }
        Ok(started)
    }

    fn thread_call(
        &mut self,
        backend: &mut impl Backend,
        home: &Path,
        method: &str,
        body: Value,
        sidebar: Option<&SidebarSnapshot>,
        web_device: bool,
        mirrored: bool,
        inspection: &mut Option<ArchiveInspection>,
    ) -> Result<Value, String> {
        let target: Target = decode(body.clone())?;
        let meta = backend.load_threads().map_err(str::to_owned)?;
        let switches = provider_switch::load(home);
        let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
        if let Some(sidebar) = sidebar.filter(|_| !self.web_started.is_empty()) {
            for session in sidebar.sessions.iter() {
                self.web_started.remove(&session.id.0);
            }
        }
        let row = sidebar.filter(|_| mirrored).and_then(|sidebar| sidebar.thread(&target.key, target.thread_id.as_deref()));
        let starting = target.thread_id.as_ref().filter(|id| self.web_started.contains(*id));
        let mut session = if mirrored {
            sidebar.and_then(|sidebar| {
                sidebar.sessions.iter().find(|session| {
                    row.map_or_else(|| starting == Some(&session.id.0), |row| row.key == ThreadKey::of(session))
                }).or_else(|| {
                    if row.is_none() && matches!(method, "phone.detail" | "phone.read" | "phone.send") {
                        sidebar.collapsed_session(&target.key, target.thread_id.as_deref())
                    } else {
                        None
                    }
                })
            }).cloned()
        } else {
            target.thread_id.is_none().then(|| switches.active_segment(&ThreadKey(target.key.clone())))
                .flatten().and_then(|segment| self.sessions.iter().find(|session| ThreadKey::of(session) == segment.key))
                .or_else(|| find(&self.sessions, &target, &live)).cloned()
        };
        let mut total_turns = None;
        if let Some(summary) = &session {
            if let Some(snapshot) = backend.phone_sidebar().and_then(|source| source.snapshot()) {
                if matches!(method, "phone.detail" | "phone.turnDiff") {
                    let before: Option<u64> = decode(body.get("before").cloned().unwrap_or(Value::Null))?;
                    // The cursor can point into a turn, which then belongs to the page itself.
                    let before = before.map(|before| before + u64::from(before_part(&body) > 0));
                    let cached = (method == "phone.detail").then(|| snapshot.history.as_ref()?.as_ref()(&summary.id.0, before)).flatten();
                    if let Some((mut detail, count)) = cached {
                        detail.id.0.clone_from(&summary.id.0);
                        total_turns = Some(count);
                        session = Some(detail);
                    } else if snapshot.history.is_some() || method == "phone.turnDiff" {
                        match hisyocode_core::event_replay::replay_with_supervisor(home, &summary.id.0, backend.supervisor()) {
                            Ok(mut detail) => {
                                detail.id.0.clone_from(&summary.id.0);
                                session = Some(detail);
                            }
                            Err(error) => hisyocode_core::dlog::err("phone.history.replay", &error),
                        }
                    }
                }
            }
        }
        if session.is_none() {
            if let Some(info) = target
                .thread_id
                .as_ref()
                .filter(|id| !mirrored || starting == Some(*id))
                .and_then(|id| live.iter().find(|row| row.thread_id.0 == *id))
            {
                session = hisyocode_core::event_replay::replay_with_supervisor(
                    home,
                    &info.thread_id.0,
                    backend.supervisor(),
                )
                .ok();
                if let Some(session) = session.as_mut() {
                    session.id.0.clone_from(&info.thread_id.0);
                } else if let Some((provider, params, native_session_id)) = backend
                    .supervisor()
                    .and_then(|supervisor| supervisor.start_meta(&info.thread_id))
                {
                    let meta = hisyocode_core::event_replay::ThreadMeta {
                        side_session: params.side_session,
                        account_profile: params.account_profile,
                        thread_id: info.thread_id.0.clone(),
                        agent: provider.0,
                        cwd: Some(params.cwd.display().to_string()),
                        location: Some(params.location),
                        title: info.prompt_title.clone(),
                        native_session_id,
                        model: params.model,
                        parent: None,
                    };
                    let mut row = hisyocode_core::event_replay::session_from_events(
                        &info.thread_id.0,
                        Some(&meta),
                        &[],
                    );
                    row.id.0.clone_from(&info.thread_id.0);
                    session = Some(row);
                }
            }
        }
        let session = session.ok_or("スレッドが見つかりません")?;
        let session_key = ThreadKey::of(&session);
        let key = switches.resolve_anchor(&session_key);
        if hidden(&meta, &key)
            && !(row.is_some() && !hisyocode_core::threads::is_deleted(meta.threads.get(&key))
                && matches!(method, "phone.detail" | "phone.read" | "phone.diff" | "phone.turnDiff"))
        {
            return Err("スレッドが見つかりません".into());
        }
        let live = owned(&session, &live);
        let thread_id = live.map(|row| row.thread_id.clone());
        match method {
            "phone.detail" => {
                let reads = ThreadReads::load(home);
                let archived = mirrored && hisyocode_core::threads::is_archived(meta.threads.get(&key));
                let before = body.get("before").and_then(Value::as_u64);
                let web = web_device || body.get("web").and_then(Value::as_bool) == Some(true);
                let image_context = hisyocode_core::conversation_image::ImageContext::from(&session);
                let mut turns = page_turns(&session.turns, before, before_part(&body), web, |row, part|
                    turn(row, part, session.compacting_since, web, &key.0, &image_context, &self.images));
                if web && before.is_none() && session.compacting_since.is_some() {
                    if let Some(turn) = turns.last_mut() {
                        turn.activity = Some(tool_view::compaction_activity());
                    }
                }
                let caps =
                    live.and_then(|row| backend.supervisor()?.provider_capabilities(&row.provider));
                let provider_id = provider(&session);
                let (permissions, permission_labels) = permission_options(&provider_id);
                let mut thread = summary(&session, key.clone(), &meta, &reads, &self.titles, live, backend.now_ms());
                if let Some(row) = row {
                    thread.title.clone_from(&row.title);
                }
                let account = match live {
                    Some(row) => row.account_profile.clone(),
                    None => hisyocode_core::event_replay::load_meta(home, &session.id.0)
                        .and_then(|meta| meta.account_profile),
                };
                let can_send_during_turn = caps.as_ref().is_some_and(|caps| caps.steer || caps.mid_turn_prompt)
                    && live.is_some_and(|row| row.status == SessionStatus::Running);
                let detail = Detail {
                    progress: progress(&session, &thread, live),
                    sleeping: session.turns.last().filter(|_| thread.status == "running")
                        .and_then(tool_view::sleeping_since)
                        .map(|since| tool_view::sleeping_text(since, backend.now_ms())),
                    limits: phone_limits(home, backend.supervisor(), &thread, live, account.as_deref(), backend.now_ms()),
                    thread,
                    observed: reads.0.get(&key).and_then(|read| read.observed),
                    turns,
                    approvals: approvals(&session, backend.supervisor(), live),
                    total_turns: total_turns.unwrap_or(session.turns.len()),
                    queue: self.delivering.iter().filter(|_| web)
                        .filter(|delivery| matches_target(&delivery.item, &session_key.0, thread_id.as_ref()))
                        .map(|delivery| QueueRow { sending: true, ..queue_row(&delivery.item) })
                        .chain(self.queue.iter()
                            .filter(|item| matches_target(item, &session_key.0, thread_id.as_ref()))
                            .map(queue_row))
                        .collect(),
                    supports_images: supports_images(backend, &session, live),
                    can_steer: caps.as_ref().is_some_and(|caps| caps.steer)
                        && live.is_some_and(|row| row.status == SessionStatus::Running),
                    can_send_now: can_send_during_turn,
                    can_send_during_turn,
                    can_interrupt: caps.as_ref().is_some_and(|caps| caps.interrupt)
                        && live.is_some_and(|row| busy(row.status)),
                    can_send: !archived && (live.is_some_and(|row| !row.status.is_exited())
                        || backend
                            .supervisor()
                            .and_then(|supervisor| {
                                supervisor.provider_capabilities(
                                    &hisyocode_core::agent::ProviderId(provider_id.clone()),
                                )
                            })
                            .is_some_and(|caps| caps.resume)
                        || matches!(
                            provider_id.as_str(),
                            "codex" | "claude" | "opencode" | "grok" | "cursor" | "devin" | "deepseek"
                        )),
                    prefer_steer: hisyocode_core::ui_prefs::load(home).prefer_steer,
                    model: session.model.model,
                    effort: session.model.effort.as_ref().map(|effort| match effort {
                        hisyocode_core::session::ReasoningEffort::Minimal => "minimal".into(),
                        hisyocode_core::session::ReasoningEffort::Low => "low".into(),
                        hisyocode_core::session::ReasoningEffort::Medium => "medium".into(),
                        hisyocode_core::session::ReasoningEffort::High => "high".into(),
                        hisyocode_core::session::ReasoningEffort::XHigh => "xhigh".into(),
                        hisyocode_core::session::ReasoningEffort::Other(value) => value.clone(),
                    }),
                    permission_mode: meta.threads.get(&key)
                        .and_then(|thread| thread.permission_mode.clone())
                        .unwrap_or(PermissionMode::Supervised),
                    permissions,
                    permission_labels,
                    archived,
                };
                Ok(json!(detail))
            }
            "phone.diff" => diff(&session, body.get("path").and_then(Value::as_str)),
            "phone.turnDiff" => turn_diff(&session, &body),
            "phone.archiveStatus" => {
                let status = row.map_or_else(|| current_status(&session, live), |row| row.status);
                let mut warnings = Vec::new();
                match status {
                    "running" => warnings.push("作業中".into()),
                    "waitingApproval" => warnings.push("確認を待っています".into()),
                    _ => {}
                }
                let base = home.join(".hisyocode");
                let start = thread_id.as_ref().and_then(|id| backend.supervisor()?.start_meta(id));
                let location = start.as_ref().map(|(_, params, _)| &params.location)
                    .or(session.location.as_ref()).cloned().unwrap_or_default();
                let paths: std::collections::BTreeSet<_> = session.cwd.iter().map(PathBuf::as_path)
                    .chain(session.git.iter().filter_map(|git| git.worktree.as_deref()))
                    .chain(start.iter().flat_map(|(_, params, _)| params.additional_folders.iter().map(Path::new)))
                    .filter_map(|path| hisyocode_core::worktrees::managed_worktree_root(&base, path, &location))
                    .collect();
                *inspection = Some(ArchiveInspection { paths, warnings });
                Ok(Value::Null)
            }
            "phone.rename" | "phone.archive" | "phone.setPermission" => {
                let edit = match method {
                    "phone.rename" => {
                        let title = body
                            .get("title")
                            .and_then(Value::as_str)
                            .ok_or("名前を入力してください")?
                            .trim();
                        if title.is_empty() {
                            return Err("名前を入力してください".into());
                        }
                        Edit::Rename(title.into())
                    }
                    "phone.setPermission" => {
                        let provider = provider(&session);
                        let (permissions, _) = permission_options(&provider);
                        let mode = decode(body["mode"].clone()).ok()
                            .filter(|mode| permissions.contains(mode))
                            .ok_or("この承認方法は選べません")?;
                        Edit::Permission { provider, mode }
                    }
                    _ => Edit::Archive,
                };
                let permission = match &edit {
                    Edit::Permission { mode, .. } => Some(mode.clone()),
                    _ => None,
                };
                if let Some(sidebar) = backend.phone_sidebar() {
                    sidebar.edit(key, edit)?;
                } else {
                    let mut updated = meta.clone();
                    let now = backend.now_ms();
                    let remembered = match edit {
                        Edit::Rename(title) => {
                            crate::apply(&mut updated, key, now, crate::MutationKind::Rename(title));
                            None
                        }
                        Edit::Archive => {
                            crate::apply(&mut updated, key, now, crate::MutationKind::Archive);
                            None
                        }
                        Edit::Permission { provider, mode } => {
                            let thread = updated.threads.entry(key).or_default();
                            thread.permission_mode = Some(mode.clone());
                            thread.changed_at = now;
                            Some((provider, mode))
                        }
                        Edit::LastPermission { .. } => unreachable!(),
                        Edit::McpArchive { .. } => unreachable!(),
                    };
                    backend.save_thread_edits(&meta, &updated).map_err(str::to_owned)?;
                    if let Some((provider, mode)) = remembered {
                        if let Err(error) = remember_permission(home, &provider, mode) {
                            hisyocode_core::dlog::err("phone.setPermission.remember_permission", &error);
                        }
                    }
                }
                if let (Some(mode), Some(row)) = (permission, live.filter(|row| !row.status.is_exited())) {
                    let supervisor = backend.supervisor().ok_or("承認方法を適用できませんでした")?;
                    let result = supervisor.set_permission_mode(&row.thread_id, &mode).map_err(|error| error.to_string());
                    hisyocode_core::dlog::ok_err("phone.setPermission.live", &result);
                    result?;
                }
                Ok(ok())
            }
            "phone.read" => {
                let observed = decode(body.get("observed").cloned().unwrap_or(Value::Null))?;
                let unread = decode(body.get("unread").cloned().unwrap_or(Value::Bool(false)))?;
                let result = ThreadReads::mark_from_remote(home, key, observed, unread);
                hisyocode_core::dlog::ok_err(method, &result);
                result?;
                Ok(ok())
            }
            "phone.pinThread" => {
                let pin = match decode(body.get("pin").cloned().unwrap_or(Value::Null))? {
                    hisyocode_core::threads::ThreadPin::Relative { target, after } => {
                        hisyocode_core::threads::ThreadPin::Relative { target: switches.resolve_anchor(&target), after }
                    }
                    pin => pin,
                };
                let result = backend.update_thread_pin(key, pin).map_err(str::to_owned);
                hisyocode_core::dlog::ok_err(method, &result);
                result?;
                Ok(ok())
            }
            "phone.send" => self.send(backend, home, &session, live, body),
            "phone.approve" => approve(backend, &session, live, &body),
            "phone.interrupt" => {
                let id = thread_id.ok_or("停止できません")?;
                backend
                    .supervisor()
                    .ok_or("停止できません")?
                    .interrupt(&id)
                    .map_err(|error| error.to_string())?;
                Ok(ok())
            }
            _ => unreachable!(),
        }
    }

    fn send(
        &mut self,
        backend: &mut impl Backend,
        home: &Path,
        session: &Session,
        live: Option<&ThreadInfo>,
        mut body: Value,
    ) -> Result<Value, String> {
        let send_id = body.get("sendId").and_then(Value::as_str).map(str::to_owned);
        if let Some(id) = &send_id {
            if let Some((_, reply)) = self.recent_sends.iter().find(|(recent, _)| recent == id) {
                return Ok(reply.clone());
            }
        }
        let force_interrupt = body.get("interrupt").and_then(Value::as_bool).unwrap_or(false);
        let now_requested = body.get("now").and_then(Value::as_bool).unwrap_or(false);
        let thread_id = live
            .filter(|row| !row.status.is_exited())
            .map(|row| row.thread_id.0.clone());
        body["threadId"] = json!(thread_id.as_deref().unwrap_or(""));
        let AgentPromptBody {
            parts, mut options, ..
        } = decode(body)?;
        options.permission_mode = None;
        if parts.is_empty()
            || parts.iter().all(
                |part| matches!(part, AgentPromptPart::Text { text } if text.trim().is_empty()),
            )
        {
            return Err("メッセージを入力してください".into());
        }
        if parts
            .iter()
            .any(|part| matches!(part, AgentPromptPart::Image { .. }))
            && !supports_images(backend, session, live)
        {
            return Err("このスレッドに写真を送れません".into());
        }
        let key = ThreadKey::of(session).0;
        let item = Queued {
            id: send_id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            key,
            thread_id,
            parts,
            options,
            error: None,
        };
        let running = current_status(session, live);
        // The turn may end while the request is on its way. Send the prompt as the next turn.
        let steer = match running {
            "running" => now_requested || force_interrupt,
            "waitingApproval" => force_interrupt,
            _ => false,
        };
        let waiting = matches!(running, "running" | "waitingApproval");
        let earlier = self
            .queue
            .iter()
            .any(|queued| matches_target(queued, &item.key, live.map(|row| &row.thread_id)))
            || self.is_delivering(&item.key, live.map(|row| &row.thread_id));
        let now = if steer { Some(prepare_send_now(backend, live, force_interrupt)?) } else { None };
        let reply = if matches!(now, Some(SendNow::Wait | SendNow::Interrupted)) || (!steer && (waiting || earlier)) {
            let id = item.id.clone();
            let pos = if steer { 0 } else { self.queue.len() };
            self.queue.insert(pos, item);
            if let Err(error) = self.save_queue(home) {
                self.queue.remove(pos);
                return Err(error);
            }
            json!({ "queued": true, "id": id })
        } else {
            let job = delivery(self.snapshot_repos(), backend, session, live, &item, now == Some(SendNow::Steer), steer);
            self.dispatch(home, session.id.clone(), item, job).map_err(|error| error.message)?;
            self.scanned = None;
            json!({ "queued": false })
        };
        if let Some(id) = send_id {
            if self.recent_sends.len() == 32 {
                self.recent_sends.pop_front();
            }
            self.recent_sends.push_back((id, reply.clone()));
        }
        Ok(reply)
    }

    fn edit_queue(
        &mut self,
        backend: &mut impl Backend,
        home: &Path,
        method: &str,
        body: &Value,
    ) -> Result<Value, String> {
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .ok_or("invalid request")?;
        let pos = self
            .queue
            .iter()
            .position(|item| item.id == id)
            .ok_or("キュー項目が見つかりません")?;
        if method == "phone.queueRemove" {
            let item = self.queue.remove(pos).expect("queue position");
            if let Err(error) = self.save_queue(home) {
                self.queue.insert(pos, item);
                return Err(error);
            }
            return Ok(ok());
        }
        self.refresh(backend);
        let item = &self.queue[pos];
        let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
        let target = Target {
            key: item.key.clone(),
            thread_id: item.thread_id.clone(),
        };
        let session = find(&self.sessions, &target, &live).ok_or("スレッドが見つかりません")?;
        let info = owned(session, &live);
        let meta = backend.load_threads().map_err(str::to_owned)?;
        let key = provider_switch::load(home).resolve_anchor(&ThreadKey::of(session));
        if hidden(&meta, &key) {
            return Err("スレッドが見つかりません".into());
        }
        let status = current_status(session, info);
        let force_interrupt = body.get("interrupt").and_then(Value::as_bool).unwrap_or(false);
        if status == "waitingApproval" && !force_interrupt {
            return Err("承認に答えるまで送信できません".into());
        }
        let now = if status == "running" || (status == "waitingApproval" && force_interrupt) { Some(prepare_send_now(backend, info, force_interrupt)?) } else { None };
        if matches!(now, Some(SendNow::Wait | SendNow::Interrupted)) {
            let mut item = self.queue.remove(pos).expect("queue position");
            let old_error = item.error.take();
            self.queue.push_front(item);
            if let Err(error) = self.save_queue(home) {
                let mut item = self.queue.pop_front().expect("moved queue item");
                item.error = old_error;
                self.queue.insert(pos, item);
                return Err(error);
            }
            return Ok(ok());
        }
        let item = self.queue.remove(pos).expect("queue position");
        let id = session.id.clone();
        let job = delivery(self.snapshot_repos(), backend, session, info, &item, now == Some(SendNow::Steer), status == "running");
        let result = self.dispatch(home, id, item, job);
        self.finish_delivery(home, pos, result)
    }

    fn finish_delivery(
        &mut self,
        home: &Path,
        pos: usize,
        result: Result<(), DeliveryError>,
    ) -> Result<Value, String> {
        match result {
            Ok(()) => {
                self.scanned = None;
                self.save_queue(home)?;
                Ok(ok())
            }
            Err(DeliveryError { mut item, message }) => {
                item.error = Some(message.clone());
                self.queue.insert(pos, *item);
                self.save_queue(home)?;
                Err(message)
            }
        }
    }

    fn live_activity(&self, backend: &impl Backend, home: &Path, device: &str, body: Value) -> Result<Value, String> {
        let token = push_token(&body)?;
        let target: Target = decode(body)?;
        if token.is_some() && !crate::phone_push::configured(home) {
            return Ok(json!({ "registered": false }));
        }
        let switches = provider_switch::load(home);
        if token.is_some() {
            let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
            let meta = backend.load_threads().map_err(str::to_owned)?;
            let key = ThreadKey(target.key.clone());
            let session = self.sidebar_sessions(&switches).find(|(_, candidate)| *candidate == key)
                .map(|(session, _)| session).ok_or("スレッドが見つかりません")?;
            if hidden(&meta, &key) || !matches!(current_status(session, owned(session, &live)), "running" | "waitingApproval") {
                return Ok(json!({ "registered": false }));
            }
        }
        let registered = token.is_some();
        crate::phone_auth::register_activity(home, device, target.key, token)?;
        Ok(json!({ "registered": registered }))
    }

    pub(crate) fn tick(&mut self, backend: &mut impl Backend) -> Vec<crate::phone_push::Notice> {
        let Some(home) = backend.phone_home() else {
            return Vec::new();
        };
        self.collect_deliveries(&home);
        self.activities.clear();
        let apns = crate::phone_push::configured(&home);
        let devices = crate::phone_auth::list(&home).unwrap_or_default();
        let activity_keys = devices.iter().filter(|_| apns)
            .flat_map(|device| device.live_activities.keys().map(String::as_str))
            .collect::<std::collections::HashSet<_>>();
        let push = devices.iter().any(|device| device.web_push.is_some() || (apns && device.push_token.is_some()));
        if !push {
            self.notices = None;
        }
        if !push && activity_keys.is_empty() && self.queue.is_empty() && self.delivering.is_empty() && self.snapshots.is_empty() {
            return Vec::new();
        }
        self.refresh(backend);
        if self.scanned.is_none() {
            return Vec::new();
        }
        let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
        let Ok(meta) = backend.load_threads() else {
            return Vec::new();
        };
        let switches = provider_switch::load(&home);
        let mut visited = std::collections::HashSet::new();
        let next = self.queue.iter().position(|item| {
            let target = Target {
                key: item.key.clone(),
                thread_id: item.thread_id.clone(),
            };
            let Some(session) = find(&self.sessions, &target, &live) else {
                return false;
            };
            let key = switches.resolve_anchor(&ThreadKey::of(session));
            visited.insert(key.clone())
                && item.error.is_none()
                && !self.is_delivering(&item.key, item.thread_id.clone().map(ThreadId).as_ref())
                && !hidden(&meta, &key)
                && !matches!(
                    current_status(session, owned(session, &live)),
                    "running" | "waitingApproval"
                )
        });
        if let Some(pos) = next {
            let item = self.queue.remove(pos).expect("queue position");
            let target = Target {
                key: item.key.clone(),
                thread_id: item.thread_id.clone(),
            };
            let session = find(&self.sessions, &target, &live).expect("queue target");
            let info = owned(session, &live);
            let id = session.id.clone();
            let job = delivery(self.snapshot_repos(), backend, session, info, &item, false, false);
            let result = self.dispatch(&home, id, item, job);
            if self.finish_delivery(&home, pos, result).is_err() {
                hisyocode_core::dlog::err("phone.queue", "delivery failed");
            }
        }
        let reads = ThreadReads::load(&home);
        let mut current = HashMap::new();
        let mut notices = Vec::new();
        let mut activities = ActivityStates::new();
        for (session, key) in self.sidebar_sessions(&switches) {
            if hidden(&meta, &key) {
                continue;
            }
            let info = owned(session, &live);
            let row = summary(session, key, &meta, &reads, &self.titles, info, backend.now_ms());
            if activity_keys.contains(row.key.as_str()) {
                activities.insert(row.key.clone(), progress(session, &row, info));
            }
            if !push { continue; }
            let state = NoticeState {
                stamp: row.notice,
                unread: row.unread,
            };
            if let Some(previous) = &self.notices {
                let prior = previous.get(&row.key);
                let recent = row.updated_at
                    .is_some_and(|at| backend.now_ms().saturating_sub(at) <= 10_000);
                let status = if state.stamp.is_some()
                    && state.stamp.as_ref() != prior.and_then(|prior| prior.stamp.as_ref())
                {
                    Some(row.status)
                } else if state.unread && prior.is_none_or(|prior| !prior.unread) {
                    Some("unread")
                } else {
                    None
                };
                if let Some(status) = status.filter(|_| prior.is_some() || recent) {
                    notices.push(crate::phone_push::Notice {
                        key: row.key.clone(),
                        thread_id: row.thread_id,
                        title: row.title,
                        status,
                    });
                }
            }
            current.insert(row.key, state);
        }
        self.notices = push.then_some(current);
        for key in activity_keys {
            activities.entry(key.to_owned()).or_insert_with(|| Progress { phase: "none", ..Progress::default() });
        }
        self.activities = activities;
        notices
    }
}

impl Drop for TurnSnapshot {
    fn drop(&mut self) {
        if checkpoint::delete(&self.repo, &self.baseline.git_ref).is_err() {
            hisyocode_core::dlog::err("phone.turnDiff", "could not remove temporary checkpoint");
        }
    }
}

fn log_snapshot(id: &SessionId, index: u32, phase: &str, success: bool, started: Instant) {
    hisyocode_core::dlog::kv(
        "phone.turnDiff.capture",
        &[
            ("thread", &id.0),
            ("turn", &index.to_string()),
            ("phase", phase),
            ("result", if success { "ok" } else { "git_failed" }),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ],
    );
}

fn resume_capabilities(
    backend: &impl Backend,
    session: &Session,
) -> Option<hisyocode_core::agent::Capabilities> {
    let caps = backend
        .supervisor()?
        .provider_capabilities(&hisyocode_core::agent::ProviderId(provider(session)))?;
    if !caps.resume {
        return None;
    }
    let home = backend.phone_home()?;
    hisyocode_core::event_replay::load_meta(&home, &session.id.0)?;
    hisyocode_core::event_replay::native_session_id(&home, &session.id.0)?;
    Some(caps)
}

fn supports_images(backend: &impl Backend, session: &Session, live: Option<&ThreadInfo>) -> bool {
    match live.filter(|row| !row.status.is_exited()) {
        Some(row) => row.supports_images,
        None => resume_capabilities(backend, session).is_some_and(|caps| caps.images),
    }
}

fn session_in_repo(session: &Session, repo: &Path) -> bool {
    let Some(cwd) = &session.cwd else { return false };
    ProjectDirectory::new(cwd, session.location.clone().unwrap_or_default())
        .and_then(|project| project_files::filesystem_root(&project))
        .is_ok_and(|root| root.starts_with(repo))
}

fn snapshot_repo(cwd: &Path, location: &Location) -> Option<PathBuf> {
    let project = ProjectDirectory::new(cwd, location.clone()).ok()?;
    let local = project_files::filesystem_root(&project).ok()?;
    checkpoint::git_context(&local)?.worktree
}

fn permission_options(provider: &str) -> (Vec<PermissionMode>, BTreeMap<PermissionMode, &'static str>) {
    let permissions = mode_filter::allowed(mode_filter::declared_for(provider).as_deref());
    let labels = permissions.iter().map(|mode| {
        (mode.clone(), hisyocode_core::settings_catalog::provider_permission_text(Some(provider), mode).0)
    }).collect();
    (permissions, labels)
}

fn remember_permission(home: &Path, provider: &str, mode: PermissionMode) -> Result<(), String> {
    let mut prefs = ui_prefs::load(home);
    if prefs.remember_permission(provider, mode) {
        ui_prefs::save(home, &prefs)?;
    }
    Ok(())
}

pub(crate) fn project_board(
    home: &Path, body: &Value, sidebar: Option<&SidebarSnapshot>, sessions: &[Session],
    supervisor: Option<&Supervisor>,
) -> Result<Value, String> {
    let _span = hisyocode_core::dlog::slow("phone.project");
    let id: UuidString = decode(body["id"].clone())?;
    let project = agent_projects::load(home, &id)?.ok_or("プロジェクトが見つかりません")?;
    let board = tasks::load(home, &id)?;
    let desktop = sidebar.and_then(|sidebar| sidebar.project_boards.get(&id));
    let sessions = sidebar.map_or(sessions, |sidebar| sidebar.sessions.as_slice());
    let live = std::cell::LazyCell::new(|| supervisor.map_or_else(Vec::new, Supervisor::list));
    let rows = tasks::board_rows(&board, |task| {
        desktop.and_then(|desktop| desktop.tasks.get(&task.id))
            .filter(|(thread, _)| thread == &task.thread)
            .map(|(_, activity)| activity.clone())
            .unwrap_or_else(|| project_task_activity(task, sessions, &live))
    });
    let coordinator = board.coordinator.as_ref().and_then(|saved| {
        desktop.and_then(|desktop| desktop.coordinator.as_ref())
            .filter(|(key, _)| key == saved)
            .map_or(Some(saved), |(_, displayed)| displayed.as_ref())
    });
    Ok(json!({
        "id": id, "name": project.name, "goal": project.goal, "coordinator": coordinator,
        "folder": project.local_folders().next().map(|folder| json!({ "cwd": folder.path, "location": folder.location })),
        "tasks": rows.into_iter().map(|row| {
            let task = row.task;
            let mut value = json!({
                "id": task.id, "title": task.title,
                "agent": hisyocode_core::settings_catalog::provider_label(task.launch.provider.as_str()),
                "status": row.status, "statusLabel": row.status.label(),
                "key": row.key, "updatedAt": row.updated_at,
            });
            if task.state == tasks::TaskState::Proposed {
                value["prompt"] = json!(task.prompt);
            }
            value
        }).collect::<Vec<_>>(),
        "deliveryError": board.delivery_error,
    }))
}

fn project_task_activity(task: &Task, sessions: &[Session], live: &[ThreadInfo]) -> TaskActivity {
    let Some(id) = &task.thread else { return TaskActivity::default() };
    let provider = task.launch.provider.as_str();
    let info = live.iter().find(|info| &info.thread_id == id && info.provider.as_str() == provider);
    let native = info.and_then(|info| info.native_session_id.as_deref());
    let runtime_key = ThreadKey::for_runtime(provider, id.as_str());
    let native_key = native.map(|native| ThreadKey::for_runtime(provider, native));
    let session = sessions.iter().find(|session| {
        let key = ThreadKey::of(session);
        key == runtime_key || native_key.as_ref() == Some(&key)
    });
    let status = match (session, info) {
        (Some(session), info) => current_status(session, info),
        (None, Some(info)) => match info.status {
            SessionStatus::WaitingApproval if info.pending_approvals_count > 0 => "waitingApproval",
            SessionStatus::Running | SessionStatus::WaitingApproval => "running",
            SessionStatus::Exited { code: Some(code) } if code != 0 => "failed",
            _ => "none",
        },
        _ => "none",
    };
    TaskActivity {
        key: session.map(ThreadKey::of).or(Some(runtime_key)),
        status: match status {
            "waitingApproval" | "failed" => Some(ThreadActivity::Attention),
            "running" => Some(ThreadActivity::Running),
            _ => None,
        },
        interrupted: session.is_some_and(|session| crate::last_status(session) == "interrupted"),
        starting: false,
        updated_at: session.and_then(|session| session.updated_at),
    }
}

pub(crate) fn project_task(
    home: &Path, body: Value, supervisor: Option<&Supervisor>, desktop: Option<&PhoneSidebar>,
) -> Result<Value, String> {
    #[derive(Deserialize)]
    struct Change {
        project: UuidString,
        #[serde(flatten)]
        action: Action,
    }

    #[derive(Deserialize)]
    #[serde(tag = "action", rename_all = "camelCase")]
    enum Action {
        Start { id: UuidString },
        Cancel { id: UuidString },
        Close { id: UuidString },
        Retry,
    }

    let _span = hisyocode_core::dlog::slow("phone.projectTask");
    let Change { project, action } = decode(body)?;
    match action {
        Action::Start { id } => tasks::start(
            supervisor.ok_or("起動できません")?, home, &project, tasks::StartTask::Proposed(id),
        ).map(drop).map_err(|error| error.to_string()),
        Action::Cancel { id } => tasks::cancel(home, &project, &id),
        Action::Close { id } => tasks::close(home, &project, &id).map(drop),
        Action::Retry => {
            agent_projects::load(home, &project)?.ok_or("プロジェクトが見つかりません")?;
            desktop.ok_or("報告の再送を開始できませんでした")?.wake_project_runner()
        }
    }?;
    Ok(ok())
}

fn phone_options(backend: &impl Backend, home: &Path, body: &Value) -> Result<Value, String> {
    let supervisor = backend.supervisor().ok_or("起動できません")?;
    let prefs = ui_prefs::load(home);
    let launch = body.get("cwd").and_then(Value::as_str).map(|cwd| {
        (
            Path::new(cwd).file_name().and_then(|name| name.to_str()),
            hisyocode_core::defaults::load(home),
            hisyocode_core::model_catalog::snapshot(None).unwrap_or_default(),
            hisyocode_core::project_providers::ProjectProviders::load(home),
            prefs.new_thread.as_ref(),
        )
    });
    let location: Location = decode(body.get("location").cloned().unwrap_or_else(|| json!(Location::Native)))?;
    let accounts = account_profiles::AccountHome::for_location(home, &location).ok();
    Ok(json!(supervisor
        .providers()
        .into_iter()
        .filter(|row| matches!(
            row.availability,
            hisyocode_core::agent::Availability::Ready { .. }
        ))
        .filter(|row| launch.as_ref().is_none_or(|(project, _, _, providers, _)| {
            project.is_none_or(|project| providers.is_enabled(project, &row.id.0))
        }))
        .map(|row| {
            let (permissions, permission_labels) = permission_options(&row.id.0);
            let mut option = json!({
                "id": row.id,
                "images": row.capabilities.images,
                "accounts": accounts.as_ref().and_then(|accounts| accounts.names(&row.id.0).ok()).unwrap_or_default(),
                "permissions": permissions,
                "permissionLabels": permission_labels,
            });
            if let Some(mode) = prefs.picked_permission(&row.id.0) {
                option["lastPermission"] = json!(mode);
            }
            if let Some((_, defaults, models, _, recent)) = &launch {
                option["defaults"] = json!(defaults.provider(&row.id.0, models));
                if let Some(choice) = recent.filter(|choice| {
                    choice.provider.as_ref().is_some_and(|provider| provider == &row.id)
                }) {
                    option["recent"] = json!({ "model": choice.model, "effort": choice.effort });
                }
                if row.id.as_str() == "claude" {
                    option["lastAccount"] = json!(account_profiles::last_claude(home, &location));
                } else {
                    option["defaults"]["account"] = json!(account_profiles::launch_choice(
                        home, &row.id.0, &Location::Native,
                    ));
                }
                option["defaultPermission"] = json!(defaults.permission_mode());
            }
            option
        })
        .collect::<Vec<_>>()))
}

// Auto-generated titles are optional metadata in threads.json.
#[derive(Default, Deserialize)]
struct GeneratedTitles {
    #[serde(default)]
    threads: BTreeMap<ThreadKey, TitleMetadata>,
}

#[derive(Deserialize)]
struct TitleMetadata {
    generated_title: Option<GeneratedTitle>,
}

#[derive(Deserialize)]
struct GeneratedTitle {
    title: Option<String>,
}

impl GeneratedTitles {
    fn load(home: &Path) -> Self {
        std::fs::read(hisyocode_core::threads::threads_path(home))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn get(&self, key: &ThreadKey) -> Option<&str> {
        self.threads
            .get(key)?
            .generated_title
            .as_ref()?
            .title
            .as_deref()
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|_| "invalid request".into())
}

fn ok() -> Value {
    json!({ "ok": true })
}

fn hidden(meta: &MetaStore, key: &ThreadKey) -> bool {
    meta.threads.get(key).is_some_and(|meta| {
        matches!(
            meta.placement,
            Placement::Archived { .. } | Placement::Deleted { .. }
        )
    })
}

fn owned<'a>(session: &Session, live: &'a [ThreadInfo]) -> Option<&'a ThreadInfo> {
    live.iter()
        .rev()
        .filter(|row| {
            row.thread_id.0 == session.id.0
                || (row.native_session_id.as_deref() == Some(session.id.0.as_str())
                    && row.provider.0 == provider(session))
        })
        .min_by_key(|row| row.status.is_exited())
}

fn find<'a>(sessions: &'a [Session], target: &Target, live: &[ThreadInfo]) -> Option<&'a Session> {
    if let Some(id) = &target.thread_id {
        if let Some(session) = sessions.iter().find(|session| {
            session.id.0 == *id || owned(session, live).is_some_and(|row| row.thread_id.0 == *id)
        }) {
            return Some(session);
        }
    }
    sessions
        .iter()
        .find(|session| ThreadKey::of(session).0 == target.key)
}

fn provider(session: &Session) -> String {
    let label = crate::agent_label(session);
    label
        .strip_prefix("other:")
        .map_or(label.clone(), str::to_owned)
}

fn busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

fn current_status(session: &Session, live: Option<&ThreadInfo>) -> &'static str {
    match live.map(|info| info.status) {
        Some(SessionStatus::WaitingApproval) => "waitingApproval",
        Some(SessionStatus::Running) => "running",
        Some(SessionStatus::Idle)
            if session
                .turns
                .last()
                .is_some_and(|turn| turn.status.is_active()) =>
        {
            "none"
        }
        Some(SessionStatus::Exited { code: Some(code) }) if code != 0 => "failed",
        _ if !session.pending_approvals.is_empty() => "waitingApproval",
        _ => crate::last_status(session),
    }
}

fn summary(
    session: &Session,
    key: ThreadKey,
    meta: &MetaStore,
    reads: &ThreadReads,
    titles: &GeneratedTitles,
    live: Option<&ThreadInfo>,
    now: u64,
) -> Summary {
    let status = current_status(session, live);
    let turn = session.turns.last();
    let notice = match status {
        "waitingApproval" => Some(format!(
            "approval:{}:{}",
            turn.map_or(0, |turn| turn.index),
            session
                .pending_approvals
                .iter()
                .map(|approval| approval.call_id.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )),
        "completed" | "failed" => Some(format!(
            "{status}:{}:{}",
            turn.map_or(0, |turn| turn.index),
            turn.and_then(|turn| turn.completed_at.or(turn.started_at))
                .or(session.updated_at)
                .unwrap_or_default()
        )),
        _ => None,
    };
    Summary {
        title: meta
            .threads
            .get(&key)
            .and_then(|meta| meta.title.clone())
            .or_else(|| titles.get(&key).map(str::to_owned))
            .or_else(|| session.title.clone())
            .or_else(|| live.and_then(|info| info.prompt_title.clone()))
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| "新しいスレッド".into()),
        unread: reads.0.get(&key).is_some_and(|read| read.unread()),
        pin: hisyocode_core::threads::active_pin(Some(session), meta.threads.get(&key), now),
        key: key.0,
        provider: provider(session),
        cwd: session.cwd.clone(),
        location: session.location.clone().unwrap_or_default(),
        parent: session.parent.as_ref().map(|parent| parent.0.clone()),
        status,
        status_label: hisyocode_core::session::thread_status_label(status),
        approval_count: live.map_or(session.pending_approvals.len(), |info| {
            info.pending_approvals_count
        }),
        notice,
        updated_at: session.updated_at,
        thread_id: live.map(|info| info.thread_id.0.clone()),
    }
}

fn before_part(body: &Value) -> usize {
    body.get("beforePart").and_then(Value::as_u64).map_or(0, |part| usize::try_from(part).unwrap_or(usize::MAX))
}

fn turn(
    turn: &hisyocode_core::session::Turn,
    part: usize,
    compacting_since: Option<hisyocode_core::session::Timestamp>,
    web: bool,
    thread: &str,
    context: &hisyocode_core::conversation_image::ImageContext,
    registry: &crate::phone_images::PhoneImages,
) -> PhoneTurn {
    let register = |image: hisyocode_core::conversation_image::ConversationImage| {
        let label = image.label.clone();
        let name = image.filename();
        PhoneImage { id: registry.register(thread, context, image), label, name }
    };
    let mut raw_indices = Vec::new();
    let mut items = Vec::new();
    let part_end = turn.items.len().min((part + 1) * PART_ITEMS);
    let continues = part_end < turn.items.len();
    for (index, item) in turn.items.iter().enumerate().take(part_end).skip(part * PART_ITEMS) {
        let mut images = Vec::new();
        let (kind, text, detail) = match item {
            TurnItem::UserMessage { text } => ("user", text.clone(), None),
            TurnItem::AssistantMessage { text } => {
                let text = if web {
                    hisyocode_core::markdown::replace_images(text, |image| {
                        let image = register(image);
                        let marker = format!("![](/phone/image/{})", image.id);
                        images.push(image);
                        marker
                    })
                } else {
                    text.clone()
                };
                ("assistant", text, None)
            }
            TurnItem::OutputPreviews { .. } => continue,
            TurnItem::OutputImages { images: output, tool } => {
                if !web { continue; }
                images = output.iter().cloned().map(&register).collect();
                (if *tool { "toolImages" } else { "images" }, String::new(), None)
            }
            TurnItem::Notice { text } if web && text == "送信前に圧縮" => {
                let label = if tool_view::compaction_running(compacting_since, turn, index) { "" } else { "圧縮しました" };
                ("notice", label.into(), None)
            }
            TurnItem::Notice { text } => ("notice", text.clone(), None),
            TurnItem::ApprovalReview(review) => (
                "notice",
                format!("{}\n{}", review.decision.label(), review.action_text()),
                review.reason.clone(),
            ),
            TurnItem::Error { message, .. } => ("error", message.clone(), None),
            TurnItem::Reasoning { text }
            | TurnItem::HookContext(hisyocode_core::session::HookContext {
                text, ..
            }) => ("work", text.clone(), None),
            TurnItem::Command {
                command, output, ..
            } => ("command", command.clone(), output.clone()),
            TurnItem::FileChange {
                path,
                additions,
                deletions,
            } => (
                "file",
                path.display().to_string(),
                additions
                    .zip(*deletions)
                    .map(|(added, removed)| format!("+{added} −{removed}")),
            ),
            TurnItem::Attachment { path } => (
                "attachment",
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                None,
            ),
            TurnItem::McpCall { server, tool } => {
                ("work", format!("{server} · {tool}"), None)
            }
            TurnItem::OtherTool { name } => ("work", name.clone(), None),
            TurnItem::Hook(hook) => ("work", hook.heading(), Some(hook.output.clone())),
            TurnItem::Subagent { child } => ("work", child.0.clone(), None),
            TurnItem::ProviderSubagent(report) => (
                "work",
                report.title.clone().unwrap_or_else(|| report.id.clone()),
                Some(report.summary.clone()),
            ),
            TurnItem::Plan { steps } => (
                "work",
                steps
                    .iter()
                    .map(|step| step.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None,
            ),
        };
        let tool = web.then(|| tool_view::tool_activity(turn, index)).flatten();
        let (text, arguments) = if tool.is_some() {
            (String::new(), tool_view::tool_arguments(turn, index))
        } else {
            (text, None)
        };
        raw_indices.push(index);
        let (detail, arguments) = (detail.map(clip_output), arguments.map(clip_output));
        items.push(Item { kind, text, detail, tool, arguments, images });
    }
    let mut work_logs = BTreeMap::new();
    let mut work_log_times = BTreeMap::new();
    if web {
        let boundaries = items.iter().enumerate().filter_map(|(index, item)| {
            matches!(item.kind, "user" | "assistant" | "notice" | "error" | "images").then_some(index)
        });
        let mut start = 0;
        for end in boundaries.chain(std::iter::once(items.len())) {
            let group = &items[start..end];
            let tools = group.iter().filter(|item| item.tool.is_some()).count();
            let thoughts = group.iter().filter(|item| item.kind == "work" && !item.text.trim().is_empty()).count();
            if tools > 0 || thoughts > 0 || group.iter().any(|item| !item.text.is_empty() || item.detail.is_some()) {
                work_logs.insert(start, tool_view::work_log_label(tools, thoughts));
                let work_indices = raw_indices[start..end].iter().copied()
                    .filter(|&raw| tool_view::is_work_item(&turn.items[raw]));
                if let (Some(work_start), Some(work_end)) = (work_indices.clone().next(), work_indices.last()) {
                    let (elapsed, started_at) = match tool_view::work_log_timing(turn, work_start..work_end + 1) {
                        tool_view::WorkLogTiming::None => (None, None),
                        tool_view::WorkLogTiming::Elapsed(text) => (Some(text), None),
                        tool_view::WorkLogTiming::RunningSince(at) => match tool_view::sleeping_since(turn) {
                            Some(since) => (Some(tool_view::elapsed_text(at, since)), None),
                            None => (None, Some(at)),
                        },
                    };
                    if elapsed.is_some() || started_at.is_some() {
                        work_log_times.insert(start, WorkLogTime { elapsed, started_at });
                    }
                }
            }
            start = end + 1;
        }
    }
    let active = web && !continues && turn.status.is_active();
    PhoneTurn {
        index: turn.index,
        part,
        continues,
        started_at: turn.started_at.filter(|_| web),
        activity: active.then(|| tool_view::turn_activity(turn)),
        elapsed: turn.started_at.zip(turn.completed_at).filter(|_| web)
            .map(|(start, end)| tool_view::elapsed_text(start, end)),
        work_logs,
        work_log_times,
        commands: active.then(|| tool_view::activity_counts(turn).1).filter(|&count| count > 0),
        items,
    }
}

fn approvals(
    session: &Session,
    supervisor: Option<&Supervisor>,
    live: Option<&ThreadInfo>,
) -> Vec<Approval> {
    if let (Some(supervisor), Some(info)) = (supervisor, live) {
        if !info.status.is_exited() {
            return supervisor
                .pending_requests(&info.thread_id)
                .into_iter()
                .map(|request| {
                    let (kind, fallback, questions) = match request.kind {
                        ApprovalKind::Command { command, cwd } => {
                            ("command", format!("{cwd}\n{command}"), Vec::new())
                        }
                        ApprovalKind::FileChange { summary, paths } => (
                            "files",
                            format!("{summary}\n{}", paths.join("\n")),
                            Vec::new(),
                        ),
                        ApprovalKind::Permissions { summary } | ApprovalKind::Other { summary } => {
                            ("permission", summary, Vec::new())
                        }
                        ApprovalKind::UserInput { prompt, questions } => {
                            ("input", prompt, questions)
                        }
                    };
                    let detail = request
                        .detail
                        .filter(|detail| !detail.is_empty() && !fallback.contains(detail))
                        .map_or(fallback.clone(), |detail| format!("{fallback}\n{detail}"));
                    Approval {
                        id: request.id,
                        kind: kind.into(),
                        detail,
                        buttons: kind != "input",
                        questions,
                    }
                })
                .collect();
        }
    }
    session
        .pending_approvals
        .iter()
        .map(|request| {
            let kind = match request.kind {
                hisyocode_core::session::ApprovalKind::Command => "command",
                hisyocode_core::session::ApprovalKind::FilePatch => "files",
                hisyocode_core::session::ApprovalKind::Permissions => "permission",
                hisyocode_core::session::ApprovalKind::UserInput => "input",
            };
            Approval {
                id: request.call_id.clone(),
                kind: kind.into(),
                detail: request.detail.clone(),
                buttons: kind != "input"
                    && !request.call_id.is_empty()
                    && matches!(provider(session).as_str(), "codex" | "claude" | "opencode"),
                questions: Vec::new(),
            }
        })
        .collect()
}

fn approve(
    backend: &mut impl Backend,
    session: &Session,
    live: Option<&ThreadInfo>,
    body: &Value,
) -> Result<Value, String> {
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .ok_or("invalid request")?;
    let supervisor = backend.supervisor();
    let request = approvals(session, supervisor, live)
        .into_iter()
        .find(|request| request.id == id)
        .ok_or("承認が見つかりません")?;
    if let (Some(info), Some(supervisor)) = (live.filter(|row| !row.status.is_exited()), supervisor)
    {
        if request.kind == "input" {
            let answers = decode(body.get("answers").cloned().ok_or("回答を入力してください")?)?;
            supervisor
                .answer_input(&info.thread_id, id, &answers)
                .map_err(|error| error.to_string())?;
            return Ok(ok());
        }
    }
    if !request.buttons {
        return Err("承認できません".into());
    }
    let allow = body
        .get("allow")
        .and_then(Value::as_bool)
        .ok_or("invalid request")?;
    if let (Some(info), Some(supervisor)) = (live.filter(|row| !row.status.is_exited()), supervisor)
    {
        use hisyocode_core::agent::ApprovalDecision;
        let decision = if allow {
            ApprovalDecision::Accept
        } else {
            ApprovalDecision::Decline
        };
        supervisor
            .approve(&info.thread_id, id, decision)
            .map_err(|error| error.to_string())?;
    } else {
        backend.decide(hisyocode_core::permit::DecideReq {
            runtime: provider(session),
            session_id: session.id.0.clone(),
            call_id: id.into(),
            action: if allow { "allow" } else { "deny" }.into(),
            cwd: session
                .cwd
                .as_ref()
                .map_or_else(String::new, |path| path.display().to_string()),
        })?;
    }
    Ok(ok())
}

fn matches_target(item: &Queued, key: &str, thread_id: Option<&ThreadId>) -> bool {
    item.key == key || thread_id.is_some_and(|id| item.thread_id.as_ref() == Some(&id.0))
}

fn queue_row(item: &Queued) -> QueueRow {
    QueueRow {
        id: item.id.clone(),
        text: item
            .parts
            .iter()
            .filter_map(|part| match part {
                AgentPromptPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        images: item
            .parts
            .iter()
            .filter(|part| matches!(part, AgentPromptPart::Image { .. }))
            .count(),
        error: item.error.clone(),
        sending: false,
    }
}

struct DeliveryError {
    item: Box<Queued>,
    message: String,
}

fn begin_snapshot(
    used: &[PathBuf],
    cwd: &Path,
    location: &Location,
    id: &SessionId,
    index: u32,
) -> Option<TurnSnapshot> {
    let repo = snapshot_repo(cwd, location)?;
    if used.contains(&repo) {
        return None;
    }
    let started = Instant::now();
    let baseline = checkpoint::save_safety(&repo, id);
    log_snapshot(id, index, "start", baseline.is_ok(), started);
    Some(TurnSnapshot {
        repo,
        index,
        baseline: baseline.ok()?,
    })
}

/// Anything that can wait for the agent, git, or the event log runs inside `Job::Later`.
fn delivery(
    used_repos: Vec<PathBuf>,
    backend: &mut impl Backend,
    session: &Session,
    live: Option<&ThreadInfo>,
    item: &Queued,
    steer: bool,
    during_turn: bool,
) -> Job {
    let prompt = |thread: String| AgentPromptBody {
        thread_id: thread,
        parts: item.parts.clone(),
        options: item.options.clone(),
    };
    let snapshot = {
        let (cwd, location, id) = (session.cwd.clone(), session.location.clone().unwrap_or_default(), session.id.clone());
        let index = session.turns.last().map_or(0, |turn| turn.index.saturating_add(1));
        move || begin_snapshot(&used_repos, cwd.as_deref()?, &location, &id, index)
    };
    if let (Some(info), Some(supervisor)) = (
        live.filter(|info| !info.status.is_exited()),
        backend.supervisor(),
    ) {
        let (supervisor, prompt) = (supervisor.handle(), prompt(info.thread_id.0.clone()));
        return Job::Later(Box::new(move || {
            let snapshot = if during_turn { None } else { snapshot() };
            (snapshot, deliver_prompt(&supervisor, prompt, steer))
        }));
    }
    if steer {
        return Job::Done(Err("今すぐ送れません".into()));
    }
    let Some(cwd) = session.cwd.clone() else {
        return Job::Done(Err("作業フォルダが見つかりません".into()));
    };
    if let (Some(supervisor), Some(home)) = (backend.supervisor(), backend.phone_home()) {
        if let Some(meta) = hisyocode_core::event_replay::load_meta(&home, &session.id.0) {
            let store = match backend.load_threads() {
                Ok(store) => store,
                Err(error) => return Job::Done(Err(error.into())),
            };
            let mode = store
                .threads
                .get(&ThreadKey::of(session))
                .and_then(|meta| meta.permission_mode.clone())
                .unwrap_or(hisyocode_core::session::PermissionMode::Supervised);
            let can_resume = resume_capabilities(backend, session).is_some();
            let (supervisor, thread) = (supervisor.handle(), ThreadId(session.id.0.clone()));
            let prompt = prompt(thread.0.clone());
            let model = item.options.model.clone().or_else(|| session.model.model.clone());
            let location = session.location.clone().unwrap_or_default();
            return Job::Later(Box::new(move || {
                let resume = || {
                    let native_id = hisyocode_core::event_replay::native_session_id(&home, &thread.0)
                        .ok_or("会話を再開できません")?;
                    let seq = hisyocode_core::events::load(&home, &thread.0)
                        .map_err(|_| "会話を読めません")?
                        .last()
                        .map_or(0, |event| event.seq);
                    let params = hisyocode_core::agent::StartParams {
                        project: None,
                        side_session: meta.side_session,
                        account_profile: meta.account_profile,
                        cwd,
                        additional_folders: Vec::new(),
                        model,
                        permission_mode: mode,
                        initial_prompt: None,
                        resume_native_id: Some(native_id),
                        service_tier: prompt.options.service_tier,
                        fork_from_native_id: None,
                        effort: prompt.options.effort.clone(),
                        location,
                    };
                    supervisor
                        .resume_owned(&hisyocode_core::agent::ProviderId(meta.agent), params, thread, seq)
                        .map_err(|error| error.to_string())?;
                    deliver_prompt(&supervisor, prompt, false)
                };
                let snapshot = if can_resume { snapshot() } else { None };
                (snapshot, resume())
            }));
        }
    }
    if item
        .parts
        .iter()
        .any(|part| matches!(part, AgentPromptPart::Image { .. }))
    {
        return Job::Done(Err("このスレッドに写真を送れません".into()));
    }
    Job::Done(backend
        .send(hisyocode_core::send::SendReq {
            runtime: provider(session),
            session_id: session.id.0.clone(),
            cwd: cwd.display().to_string(),
            text: queue_row(item).text,
            client_id: item.id.clone(),
            ..Default::default()
        })
        .map(drop))
}

fn diff(session: &Session, selected: Option<&str>) -> Result<Value, String> {
    let Some(cwd) = session.cwd.as_ref() else {
        return Ok(json!([]));
    };
    let project = ProjectDirectory::new(cwd, session.location.clone().unwrap_or_default())?;
    let Some(refresh) = project_git::refresh(&project, true, &[])? else {
        return Ok(json!([]));
    };
    let diff = refresh.diff.transpose()?.ok_or("差分を読めません")?;
    let repo = ProjectDirectory::new(&refresh.branches.root, project.location)?;
    let mut rows = Vec::new();
    for file in diff.files {
        if let Some(selected) = selected {
            if file.path != Path::new(selected) {
                continue;
            }
            let file = if file.untracked {
                project_git::untracked_patch(&repo, &file.path).result?
            } else {
                file
            };
            rows.push(diff_file(file, true));
        } else {
            rows.push(diff_file(file, false));
        }
    }
    Ok(json!(rows))
}

fn turn_diff(session: &Session, body: &Value) -> Result<Value, String> {
    let index: u32 = decode(body["turn"].clone())?;
    let turn = session
        .turns
        .iter()
        .find(|turn| turn.index == index)
        .ok_or("ターンが見つかりません")?;
    let selected = body.get("path").and_then(Value::as_str).map(Path::new);
    if let Some((started_at, repo)) = turn.started_at.zip(
        session
            .cwd
            .as_deref()
            .and_then(|cwd| snapshot_repo(cwd, &session.location.clone().unwrap_or_default())),
    ) {
        if let Some(files) =
            checkpoint::turn_patch(&repo, &session.id, index, started_at, selected)?
        {
            return Ok(
                json!({ "captured": true, "files": files.into_iter().map(|file| {
                let row = diff_file(file, selected.is_some());
                TurnDiffFile { path: row.path, added: Some(row.added), removed: Some(row.removed),
                    patch: selected.map(|_| row.patch) }
            }).collect::<Vec<_>>() }),
            );
        }
    }
    let mut files = BTreeMap::new();
    for item in &turn.items {
        if let TurnItem::FileChange {
            path,
            additions,
            deletions,
        } = item
        {
            if selected.is_none_or(|selected| selected == path) {
                files.insert(
                    path,
                    TurnDiffFile {
                        path: path.to_string_lossy().into_owned(),
                        added: additions.map(|n| n as usize),
                        removed: deletions.map(|n| n as usize),
                        patch: None,
                    },
                );
            }
        }
    }
    Ok(json!({ "captured": false, "files": files.into_values().collect::<Vec<_>>() }))
}

fn diff_file(file: project_git::FileDiff, contents: bool) -> DiffFile {
    let mut patch = String::new();
    if contents {
        if !file.hunks.is_empty() {
            let path = file.path.display();
            if file.untracked {
                patch.push_str(&format!("--- /dev/null\n+++ b/{path}\n"));
            } else if file.deleted {
                patch.push_str(&format!("--- a/{path}\n+++ /dev/null\n"));
            } else {
                patch.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
            }
        }
        for line in file.summary {
            patch.push_str(&line);
            patch.push('\n');
        }
        for hunk in file.hunks {
            patch.push_str(&hunk.header);
            patch.push('\n');
            for line in hunk.lines {
                patch.push(line.mark);
                patch.push_str(&line.text);
                patch.push('\n');
            }
        }
    }
    DiffFile {
        path: file.path.to_string_lossy().into_owned(),
        untracked: file.untracked,
        added: file.added,
        removed: file.removed,
        patch,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendNow {
    Steer,
    /// 作業中に送った文をアダプタが預かり、止めずに同じターンへ取り込む。
    Plain,
    Wait,
    Interrupted,
}

fn prepare_send_now(backend: &impl Backend, info: Option<&ThreadInfo>, force_interrupt: bool) -> Result<SendNow, String> {
    let info = info.ok_or("今すぐ送れません")?;
    let supervisor = backend.supervisor().ok_or("今すぐ送れません")?;
    let caps = supervisor
        .provider_capabilities(&info.provider)
        .ok_or("今すぐ送れません")?;
    if !force_interrupt && caps.steer {
        return Ok(SendNow::Steer);
    }
    if !force_interrupt && caps.mid_turn_prompt {
        return Ok(SendNow::Plain);
    }
    if !caps.interrupt {
        return Err("今すぐ送れません".into());
    }
    if !force_interrupt {
        return Ok(SendNow::Wait);
    }
    supervisor
        .interrupt(&info.thread_id)
        .map_err(|error| error.to_string())?;
    Ok(SendNow::Interrupted)
}

fn notification_status(home: &Path, device: &str) -> Result<Value, String> {
    let device = crate::phone_auth::get(home, device)?;
    Ok(json!({
        "filters": device.notifications,
        "registered": device.notifications_registered(),
    }))
}

fn set_notification(home: &Path, device: &str, body: &Value) -> Result<Value, String> {
    let kind = decode(body["kind"].clone())?;
    let enabled = decode(body["enabled"].clone())?;
    crate::phone_auth::set_notification(home, device, kind, enabled)?;
    notification_status(home, device)
}

fn push_token(body: &Value) -> Result<Option<String>, String> {
    let token: Option<String> = decode(body.get("token").cloned().ok_or("invalid request")?)?;
    if let Some(token) = &token {
        if !(32..=256).contains(&token.len())
            || token.len() % 2 != 0
            || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("通知を登録できませんでした".into());
        }
    }
    Ok(token)
}

fn push(home: &Path, device: &str, body: &Value) -> Result<Value, String> {
    let token = push_token(body)?;
    if token.is_some() && !crate::phone_push::configured(home) {
        return Err("プッシュ通知が未設定".into());
    }
    crate::phone_auth::register_push(home, device, token)?;
    Ok(ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, MemoryBackend};
    use hisyocode_core::session::{AgentKind, ApprovalRequest, TurnStatus};

    #[test]
    fn phone_projection_uses_each_work_block_time() {
        let mut session = session();
        let context = hisyocode_core::conversation_image::ImageContext::from(&session);
        let current = session.turns.last_mut().unwrap();
        current.status = TurnStatus::Running;
        current.items.extend([
            TurnItem::Reasoning { text: "思考".into() },
            TurnItem::AssistantMessage { text: "途中の返答".into() },
            TurnItem::OtherTool { name: "Search".into() },
        ]);
        current.item_times.extend([
            (3, hisyocode_core::session::ItemTime { started_at: 10_000, updated_at: 12_000 }),
            (4, hisyocode_core::session::ItemTime { started_at: 25_000, updated_at: 25_000 }),
            (5, hisyocode_core::session::ItemTime { started_at: 30_000, updated_at: 31_000 }),
        ]);
        let projection = turn(current, 0, None, true, "thread", &context, &crate::phone_images::PhoneImages::default());
        assert_eq!(projection.work_log_times[&2].elapsed.as_deref(), Some("0:15"));
        assert_eq!(projection.work_log_times[&5].started_at, Some(30_000));
    }

    #[test]
    fn huge_turn_is_paged_in_stable_parts_without_losing_items() {
        let mut session = session();
        let context = hisyocode_core::conversation_image::ImageContext::from(&session);
        let images = crate::phone_images::PhoneImages::default();
        let index = session.turns[0].index;
        let row = &mut session.turns[0];
        row.items = (0..2_050).map(|n| TurnItem::AssistantMessage { text: format!("{n:05}{}", "あ".repeat(400)) }).collect();
        row.items.push(TurnItem::Command {
            command: "cat log".into(), context: Default::default(), exit_code: Some(0), end: Default::default(),
            output: Some("出力".repeat(1_000_000)),
        });
        let project = |row: &hisyocode_core::session::Turn, part| turn(row, part, None, true, "thread", &context, &images);
        let newest = page_turns(&session.turns, None, 0, true, project);
        assert!(serde_json::to_vec(&newest).unwrap().len() <= PAGE_BYTES + 1_000);
        let last = newest.last().unwrap();
        assert!(!last.continues && last.part == 20);
        let output = last.items.last().unwrap().detail.as_ref().unwrap();
        assert!(output.len() < OUTPUT_BYTES + 100 && output.contains("\n…\n"));

        let mut seen = Vec::new();
        let mut page = newest;
        loop {
            let first = (page[0].index, page[0].part);
            seen.splice(0..0, page.iter().flat_map(|row| &row.items).map(|item| item.text.chars().take(5).collect::<String>()));
            if first == (index, 0) { break; }
            page = page_turns(&session.turns, Some(first.0.into()), first.1, true, project);
        }
        assert_eq!(seen.len(), 2_051);
        assert!(seen[..2_050].iter().enumerate().all(|(n, text)| *text == format!("{n:05}")));

        let app = page_turns(&session.turns, None, 0, false, |row, part| turn(row, part, None, false, "thread", &context, &images));
        assert_eq!(app.len(), 1, "native apps receive one entry per turn");
        assert!(app[0].items.len() > PART_ITEMS / 2);
    }

    #[test]
    fn phone_projection_omits_work_time_for_attachment_only_group() {
        let mut session = session();
        let context = hisyocode_core::conversation_image::ImageContext::from(&session);
        let current = session.turns.last_mut().unwrap();
        current.items = vec![TurnItem::Attachment { path: PathBuf::from("image.png") }];
        current.item_times.clear();
        current.item_times.insert(0, hisyocode_core::session::ItemTime { started_at: 10_000, updated_at: 10_000 });
        let projection = turn(current, 0, None, true, "thread", &context, &crate::phone_images::PhoneImages::default());
        assert!(projection.work_log_times.is_empty());
    }

    fn session() -> Session {
        let mut session = fixture_session("hisyocode/1", "日本語のスレッド", AgentKind::Codex);
        session.cwd = Some(PathBuf::from("project"));
        session.updated_at = Some(704);
        session.model.model = Some("gpt-test".into());
        session.turns.push(hisyocode_core::session::Turn {
            index: 1,
            status: TurnStatus::WaitingApproval,
            started_at: Some(700),
            completed_at: None,
            items: vec![
                TurnItem::UserMessage {
                    text: "テストを確認".into(),
                },
                TurnItem::AssistantMessage {
                    text: "**確認中**\n\n```sh\ncargo test\n```".into(),
                },
                TurnItem::Command {
                    command: "cargo test".into(),
                    context: Default::default(),
                    exit_code: None,
                    output: Some("running 1 test".into()),
                    end: Default::default(),
                },
            ],
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            usage: None,
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        session.pending_approvals.push(ApprovalRequest {
            kind: hisyocode_core::session::ApprovalKind::Command,
            detail: "cargo test".into(),
            requested_at: Some(704),
            call_id: "approval-1".into(),
        });
        session
    }

    fn call(
        phone: &mut Phone,
        backend: &mut Loopback<MemoryBackend>,
        home: &Path,
        method: &str,
        body: Value,
    ) -> RpcResponse {
        phone.call(
            backend,
            home,
            "fixture-device",
            RpcRequest {
                id: method.into(),
                method: method.into(),
                body,
            },
        )
    }

    fn live_fake(
        capabilities: hisyocode_core::agent::Capabilities,
    ) -> (Supervisor, ThreadId) {
        live_fake_with_events(
            capabilities,
            vec![hisyocode_core::agent::AgentEvent::TurnStarted {
                turn_id: "original".into(),
            }],
        )
    }

    fn live_fake_with_events(
        capabilities: hisyocode_core::agent::Capabilities,
        events: Vec<hisyocode_core::agent::AgentEvent>,
    ) -> (Supervisor, ThreadId) {
        use hisyocode_core::agent::{FakeAdapter, FakeRule, FakeScript, StartParams};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let mut script = FakeScript::new("phone-interrupt-test");
        script.capabilities = capabilities;
        script.rules.push(FakeRule {
            text: "working".into(),
            events,
        });
        let adapter = Arc::new(FakeAdapter::new(script));
        let supervisor = Supervisor::new(vec![adapter.clone()]);
        let thread = supervisor
            .handle()
            .start(
                &hisyocode_core::agent::ProviderId("fake".into()),
                StartParams {
                    project: None,
                    service_tier: None,
                    side_session: false,
                    account_profile: None,
                    cwd: std::env::temp_dir(),
                    additional_folders: Vec::new(),
                    model: None,
                    permission_mode: PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    fork_from_native_id: None,
                    effort: None,
                    location: Location::Native,
                },
            )
            .unwrap();
        supervisor.handle().send(&thread, "working").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(supervisor.handle().status(&thread),
            Some(SessionStatus::Running | SessionStatus::WaitingApproval)) {
            assert!(Instant::now() < deadline, "fake thread did not start");
            std::thread::yield_now();
        }
        (supervisor, thread)
    }

    fn live_session(thread: &ThreadId) -> Session {
        let mut row = session();
        row.id = SessionId(thread.0.clone());
        row.pending_approvals.clear();
        row.turns[0].status = TurnStatus::Running;
        row
    }


    #[test]
    fn phone_archive_status_reports_activity_and_git_inspection_before_archiving() {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "init"],
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        ] {
            let output = hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        }
        let worktree = hisyocode_core::worktrees::create_worktree(&repo, "archive", &home.path().join(".hisyocode")).unwrap();
        let mut row = session();
        row.cwd = Some(worktree.clone());
        row.turns[0].status = TurnStatus::Running;
        row.pending_approvals.clear();
        let key = ThreadKey::of(&row);
        let mut waiting = row.clone();
        waiting.id.0 = "waiting".into();
        waiting.turns[0].status = TurnStatus::WaitingApproval;
        let waiting_key = ThreadKey::of(&waiting);
        let mut backend = MemoryBackend::default();
        backend.insert_session(row);
        backend.insert_session(waiting);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();

        let mut status = |key: &ThreadKey| {
            let result = call(&mut phone, &mut backend, home.path(), "phone.archiveStatus", json!({ "key": key }));
            assert_eq!(result.error, None);
            result.body.unwrap()["warnings"].clone()
        };
        assert!(Phone::is_slow("phone.archiveStatus"));
        assert_eq!(status(&key), json!(["作業中", "未コミットの変更と未プッシュのコミットはありません"]));
        let commit = hisyocode_core::sys::cmd("git").args([
            "-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "local",
        ]).current_dir(&worktree).output().unwrap();
        assert!(commit.status.success(), "{}", String::from_utf8_lossy(&commit.stderr));
        std::fs::write(worktree.join("unsaved.txt"), "changes").unwrap();
        assert_eq!(status(&waiting_key), json!(["確認を待っています", "未コミットの変更 1 件", "未プッシュのコミット 1 件"]));
        std::fs::remove_file(worktree.join(".git")).unwrap();
        assert_eq!(status(&key), json!(["作業中", "変更の有無を確認できませんでした"]));
        let archived = call(&mut phone, &mut backend, home.path(), "phone.archive", json!({ "key": key }));
        assert_eq!(archived.error, None);
    }

    #[test]
    fn phone_set_permission_saves_only_modes_allowed_by_the_provider() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        let session = fixture_session("hisyocode/1", "スレッド", AgentKind::Claude);
        let key = ThreadKey::of(&session);
        backend.insert_session(session);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();

        let changed = call(&mut phone, &mut backend, home.path(), "phone.setPermission",
            json!({ "key": key, "mode": "FullAccess" }));
        assert_eq!(changed, json_ok("phone.setPermission".into(), ok()));
        let rejected = call(&mut phone, &mut backend, home.path(), "phone.setPermission",
            json!({ "key": key, "mode": "AutoReview" }));
        assert_eq!(rejected.error.as_deref(), Some("この承認方法は選べません"));

        let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }));
        assert_eq!(detail.body.unwrap()["permissionMode"], "FullAccess");
        assert_eq!(ui_prefs::load(home.path()).last_permission("claude"), Some(PermissionMode::FullAccess));
    }

    #[test]
    fn phone_detail_includes_provider_permissions_and_prefer_steer() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        let session = fixture_session("hisyocode/1", "スレッド", AgentKind::Claude);
        let key = ThreadKey::of(&session);
        backend.insert_session(session);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();

        let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
            .body.unwrap();
        assert_eq!(detail["permissions"], json!(["Supervised", "AutoEdits", "Auto", "FullAccess"]));
        assert_eq!(detail["permissionLabels"]["FullAccess"], "確認なし");
        assert_eq!(detail["preferSteer"], false);

        hisyocode_core::ui_prefs::save(home.path(), &hisyocode_core::ui_prefs::UiPrefs {
            prefer_steer: true,
            ..Default::default()
        }).unwrap();
        let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
            .body.unwrap();
        assert_eq!(detail["preferSteer"], true);
    }

    #[test]
    fn phone_detail_reports_current_progress_and_observed_limits() {
        use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};
        use hisyocode_core::usage_history::LimitCache;

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        let session = session();
        let key = ThreadKey::of(&session);
        backend.insert_session(session);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let now = backend.backend.now_ms();
        let mut limits = LimitCache::default();
        for (provider, account, used_percent) in [
            ("codex", None, 23.5), ("claude", None, 99.0), ("codex", Some("work"), 98.0),
        ] {
            limits.merge(None, &Location::default(), provider, account, &UsageState::Known {
                snapshot: RateLimitSnapshot {
                    plan: None,
                    windows: vec![
                        RateWindow { label: "5h".into(), used_percent, window_minutes: Some(300), resets_at_ms: Some(now + 60_000) },
                        RateWindow { label: "Expired".into(), used_percent, window_minutes: None, resets_at_ms: Some(now) },
                    ],
                },
                at_ms: now,
            });
        }
        limits.save(home.path()).unwrap();
        let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
            .body.unwrap();
        assert_eq!(detail["progress"]["phase"], "waitingApproval");
        assert_eq!(detail["progress"]["approvalCount"], 1);
        assert_eq!(detail["progress"]["commands"], 1);
        assert!(detail["progress"]["startedAtMs"].is_u64());
        assert_eq!(detail["limits"], json!([{ "label": "5h", "remainingPercent": 76.5, "resetsAtMs": now + 60_000 }]));
    }

    #[test]
    fn live_activity_waits_for_the_first_desktop_snapshot() {
        use crate::backend::{CoreBackend, IsolatedHome};
        use crate::phone_sidebar::PhoneSidebar;

        let _isolated = IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let device = crate::phone_auth::issue(&home, "iPhone".into(), "PC".into(), DeviceKind::App).unwrap();
        let key = "codex/missing";
        crate::phone_auth::register_activity(&home, &device.device_id, key.into(), Some("af".repeat(32))).unwrap();
        std::fs::write(home.join(".hisyocode/phone-apns.json"), "{}").unwrap();
        let sidebar = PhoneSidebar::default();
        let mut backend = CoreBackend::with_supervisor(Supervisor::new(vec![])).with_phone_sidebar(sidebar.clone());
        let mut phone = Phone::default();

        phone.tick(&mut backend);
        assert!(!phone.activities.contains_key(key));
        assert!(crate::phone_auth::get(&home, &device.device_id).unwrap().live_activities.contains_key(key));

        sidebar.publish(SidebarSnapshot {
            sections: Vec::new(),
            host_pins: false,
            collapsed_sections: Default::default(),
            groups: Vec::new(),
            projects: Vec::new(),
            sessions: Default::default(),
            thread_keys: Default::default(),
            project_boards: Default::default(),
            history: None,
        });
        phone.tick(&mut backend);
        assert_eq!(phone.activities[key].phase, "none");
    }

    #[test]
    fn live_activity_rpc_registers_rotates_ends_and_skips_unconfigured_apns() {
        let home = tempfile::tempdir().unwrap();
        let device = crate::phone_auth::issue(home.path(), "iPhone".into(), "PC".into(), DeviceKind::App).unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let row = session();
        let key = ThreadKey::of(&row);
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let request = |token: Value| RpcRequest {
            id: "liveActivity".into(),
            method: "phone.liveActivity".into(),
            body: json!({ "key": key, "token": token }),
        };
        let token = "af".repeat(32);
        assert_eq!(phone.call(&mut backend, home.path(), &device.device_id, request(json!(token))).body.unwrap()["registered"], false);
        assert!(crate::phone_auth::get(home.path(), &device.device_id).unwrap().live_activities.is_empty());
        // The RPC tracks activity tokens independently of the signing key.
        std::fs::write(home.path().join(".hisyocode/phone-apns.json"), "{}").unwrap();
        assert!(phone.call(&mut backend, home.path(), &device.device_id, request(json!("bad"))).error.is_some());
        for token in [token, "fe".repeat(32)] {
            assert_eq!(phone.call(&mut backend, home.path(), &device.device_id, request(json!(token))).body.unwrap()["registered"], true);
            let stored = crate::phone_auth::get(home.path(), &device.device_id).unwrap();
            assert_eq!(stored.live_activities[&key.0].token, token);
        }
        phone.tick(&mut backend.backend);
        assert_eq!(phone.activities[&key.0].phase, "waitingApproval");
        assert_eq!(phone.call(&mut backend, home.path(), &device.device_id, request(Value::Null)).body.unwrap()["registered"], false);
        assert!(crate::phone_auth::get(home.path(), &device.device_id).unwrap().live_activities[&key.0].ending);
    }

    #[test]
    fn overlap_respects_the_sessions_wsl_distribution() {
        let mut row = session();
        row.cwd = Some(PathBuf::from("/work/project/subdir"));
        row.location = Some(Location::Wsl { distro: "PhoneTestDistro".into() });
        #[cfg(windows)]
        {
            assert!(session_in_repo(&row, Path::new(r"\\wsl.localhost\PhoneTestDistro\work\project")));
            assert!(!session_in_repo(&row, Path::new(r"\\wsl.localhost\OtherDistro\work\project")));
        }
        #[cfg(not(windows))]
        {
            let local = std::env::var("WSL_DISTRO_NAME").is_ok_and(|name| name.eq_ignore_ascii_case("PhoneTestDistro"));
            assert_eq!(session_in_repo(&row, Path::new("/work/project")), local);
            row.location = None;
            assert!(session_in_repo(&row, Path::new("/work/project")));
        }
    }

    #[test]
    fn web_turn_diff_uses_the_saved_turn_instead_of_the_current_worktree() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = hisyocode_core::sys::cmd("git")
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        git(&["init", "-q"]);
        let write = |path, contents| std::fs::write(repo.path().join(path), contents).unwrap();
        write("edit[1].txt", "before\n");
        write("existing.txt", "already dirty\n");
        let mut row = session();
        row.cwd = Some(repo.path().to_owned());
        row.turns[0].status = TurnStatus::Completed;
        let mut phone = Phone::default();
        let snapshot = begin_snapshot(&[], repo.path(), &Location::Native, &row.id, 1)
            .unwrap();
        let temporary_ref = snapshot.baseline.git_ref.clone();
        phone.record_snapshot(row.id.clone(), Some(snapshot), true);
        write("edit[1].txt", "after\n");
        phone.sessions.push(row.clone());
        phone.finish_snapshots();
        assert!(phone.snapshots.is_empty());
        assert!(git(&["for-each-ref", &temporary_ref]).is_empty());
        write("edit[1].txt", "later edit\n");
        write("unrelated.txt", "later untracked\n");

        let mut backend = MemoryBackend::new();
        backend.insert_session(row.clone());
        let mut backend = Loopback::new(backend);
        let mut get = |fields| {
            call(
                &mut phone,
                &mut backend,
                home.path(),
                "phone.turnDiff",
                fields,
            )
        };
        let key = ThreadKey::of(&row);
        let listing = get(json!({ "key": key, "turn": 1 })).body.unwrap();
        assert_eq!(
            listing,
            json!({ "captured": true, "files": [
            { "path": "edit[1].txt", "added": 1, "removed": 1, "patch": null }
        ] })
        );
        let selected = get(json!({ "key": key, "turn": 1, "path": "edit[1].txt" }))
            .body
            .unwrap();
        let patch = selected["files"][0]["patch"].as_str().unwrap();
        assert!(patch.contains("@@ -1 +1 @@\n-before\n+after\n"));
        assert!(!patch.contains("later"));
        assert_eq!(
            get(json!({ "key": key, "turn": 1, "path": ":(glob)*" }))
                .body
                .unwrap()["files"],
            json!([])
        );
        assert!(get(json!({ "key": key, "turn": 99 })).error.is_some());
    }

    #[test]
    fn web_turn_diff_without_checkpoints_keeps_reported_files_and_unknown_counts() {
        let mut row = session();
        row.cwd = None;
        row.turns[0].items.push(TurnItem::FileChange {
            path: "edited.rs".into(),
            additions: None,
            deletions: Some(1),
        });
        assert_eq!(
            turn_diff(&row, &json!({ "turn": 1 })).unwrap(),
            json!({
                "captured": false, "files": [{ "path": "edited.rs", "added": null, "removed": 1, "patch": null }]
            })
        );
    }

    #[test]
    fn phone_project_orders_tasks_by_board_status_then_recent_activity() {
        use hisyocode_core::agent::ProviderId;

        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "開発".into(), "動作確認".into(), String::new(), vec![]).unwrap();
        let mut board = tasks::Board {
            delivery_error: Some("報告先が応答しません".into()),
            ..Default::default()
        };
        let entries = [
            ("終了", tasks::TaskState::Closed, 60, None),
            ("古い提案", tasks::TaskState::Proposed, 10, None),
            ("報告", tasks::TaskState::Open, 50, Some(tasks::ReportOutcome::Completed)),
            ("待機", tasks::TaskState::Open, 70, None),
            ("新しい提案", tasks::TaskState::Proposed, 20, None),
            ("要対応", tasks::TaskState::Open, 5, Some(tasks::ReportOutcome::Failed)),
        ];
        for (title, state, updated_at, outcome) in entries {
            let mut task = tasks::propose(home, &project.id, tasks::TaskRequest {
                title: title.into(),
                prompt: "確認してください".into(),
                launch: tasks::TaskLaunch {
                    provider: ProviderId("codex".into()), account: None, auto_account: false,
                    model: None, effort: None, permission: PermissionMode::Supervised,
                    location: Location::Native, folder: home.to_owned(),
                    additional_folders: vec![], worktree: false,
                },
            }).unwrap();
            task.state = state;
            task.updated_at = updated_at;
            if let Some(outcome) = outcome {
                task.reports.push(tasks::Report { seq: 1, at_ms: updated_at, outcome, body: String::new() });
            }
            board.tasks.push(task);
        }
        let path = home.join(".hisyocode/agent-projects").join(project.id.to_string()).join("tasks.json");
        std::fs::write(path, serde_json::to_vec(&board).unwrap()).unwrap();

        let mut phone = Phone::default();
        let mut backend = Loopback::new(MemoryBackend::default());
        let response = call(&mut phone, &mut backend, home, "phone.project", json!({ "id": project.id }));
        assert!(response.error.is_none(), "{:?}", response.error);
        let response = response.body.unwrap();
        assert_eq!(response["name"], "開発");
        assert_eq!(response["goal"], "動作確認");
        assert_eq!(response["coordinator"], Value::Null);
        assert_eq!(response["deliveryError"], "報告先が応答しません");
        let rows = response["tasks"].as_array().unwrap();
        let titles: Vec<_> = rows.iter().map(|row| row["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["要対応", "新しい提案", "古い提案", "報告", "待機", "終了"]);
        assert_eq!(rows[0]["status"], "attention");
        assert_eq!(rows[1]["prompt"], "確認してください");
        assert_eq!(rows[1]["agent"], "Codex");
        assert_eq!(rows[1]["updatedAt"], 20);
        assert!(rows[3].get("prompt").is_none());
    }

    #[test]
    fn phone_start_records_project_membership_and_coordinator() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        use std::sync::Arc;

        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home, "開発".into(), String::new(), String::new(),
            [&first, &second].into_iter().map(|folder| agent_projects::ProjectFolder {
                location: Location::Native, remote: None, path: folder.path().to_str().unwrap().into(),
            }).collect(),
        ).unwrap();
        agent_projects::update(home, &project.id, |project| project.folders.insert(0, agent_projects::ProjectFolder {
            location: Location::Native, remote: Some("other-pc".into()), path: "/other-pc/project".into(),
        })).unwrap();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("phone-project-test")))]);
        hisyocode_core::event_replay::persist_supervised(home.to_owned(), &supervisor);
        let mut backend = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
        let mut phone = Phone::default();

        let mut launch = |coordinator| {
            let response = call(&mut phone, &mut backend, home, "phone.start", json!({
                "provider": "fake", "cwd": second.path(), "project": project.id, "coordinator": coordinator,
            }));
            assert!(response.error.is_none(), "{:?}", response.error);
            let response = response.body.unwrap();
            let id = response["threadId"].as_str().unwrap();
            assert_eq!(supervisor.start_meta(&ThreadId(id.into())).unwrap().1.cwd, first.path());
            ThreadKey::for_runtime("fake", id)
        };

        let member = launch(false);
        assert_eq!(agent_projects::project_of(home, &member).unwrap(), Some(project.id.clone()));
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, None);

        let coordinator = launch(true);
        let members = agent_projects::members(home).unwrap();
        assert!(!members[&member].coordinator);
        assert_eq!(members[&coordinator].project.as_ref(), Some(&project.id));
        assert!(members[&coordinator].coordinator);
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(coordinator));
    }

    #[test]
    fn web_launch_options_and_first_prompt_use_the_supervisor() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        use std::sync::Arc;

        let home = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new(
            "phone-test",
        )))]);
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        let mut row = session();
        row.cwd = Some(folder.path().to_owned());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let options = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.options",
            json!({}),
        );
        assert_eq!(
            options.body.unwrap(),
            json!([
                { "id": "fake", "images": false, "accounts": [], "permissions": ["Supervised"],
                  "permissionLabels": {"Supervised": "毎回確認"} }
            ])
        );
        let launch = call(&mut phone, &mut backend, home.path(), "phone.options", json!({ "cwd": folder.path() }));
        assert_eq!(launch.body.unwrap()[0]["defaultPermission"], "Supervised");
        let body = json!({
            "provider": "fake", "cwd": folder.path(), "model": "selected-model", "effort": "high",
            "parts": [{ "type": "text", "text": "最初のメッセージ" }],
        });
        assert!(!account_profiles::supported("fake"));
        let started = phone.call_for_device(
            &mut backend,
            home.path(),
            "fixture-device",
            RpcRequest { id: "start".into(), method: "phone.start".into(), body },
            DeviceKind::Web,
        );
        assert!(started.error.is_none(), "{:?}", started.error);
        assert_eq!(ui_prefs::load(home.path()).last_permission("fake"), Some(PermissionMode::Supervised));
        let started = started.body.unwrap();
        assert!(started.get("sendError").is_none());
        let id = ThreadId(started["threadId"].as_str().unwrap().into());
        let (_, params, _) = supervisor.start_meta(&id).unwrap();
        assert_eq!(params.model.as_deref(), Some("selected-model"));
        assert_eq!(params.effort.as_deref(), Some("high"));
        assert_eq!(
            supervisor.list()[0].prompt_title.as_deref(),
            Some("最初のメッセージ")
        );

        let started = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.start",
            json!({
                "provider": "fake", "cwd": folder.path(), "parts": [], "accountProfile": null
            }),
        );
        assert!(started.error.is_none(), "{:?}", started.error);
        let id = ThreadId(started.body.unwrap()["threadId"].as_str().unwrap().into());
        let (_, params, _) = supervisor.start_meta(&id).unwrap();
        assert_eq!(params.account_profile, None);

        let additional = tempfile::tempdir().unwrap();
        assert!(hisyocode_core::sys::cmd("git").args(["init", "-q"])
            .current_dir(additional.path()).status().unwrap().success());
        hisyocode_core::project_repos::add_root(folder.path(), additional.path().to_str().unwrap()).unwrap();
        let extra = ProjectDirectory::new(additional.path(), Location::Native).unwrap();
        let root = project_git::branches(&extra).unwrap().unwrap().root;
        let started = call(&mut phone, &mut backend, home.path(), "phone.start", json!({
            "provider": "fake", "cwd": folder.path(), "repository": root,
        }));
        assert!(started.error.is_none(), "{:?}", started.error);
        let id = ThreadId(started.body.unwrap()["threadId"].as_str().unwrap().into());
        let (_, params, _) = supervisor.start_meta(&id).unwrap();
        assert_eq!(params.cwd, root);

        let unrelated = tempfile::tempdir().unwrap();
        let rejected = call(&mut phone, &mut backend, home.path(), "phone.start", json!({
            "provider": "fake", "cwd": folder.path(), "repository": unrelated.path(),
        }));
        assert!(rejected.error.is_some());
    }

    #[test]
    fn phone_options_include_recent_new_thread_choice_for_matching_provider() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        use std::sync::Arc;

        let home = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new(
            "phone-test",
        )))]);
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        let mut row = session();
        row.cwd = Some(folder.path().to_owned());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut prefs = hisyocode_core::ui_prefs::UiPrefs::default();
        prefs.new_thread = Some(hisyocode_core::ui_prefs::NewThreadChoice {
            project: None,
            account_profile: None,
            location: Location::Native,
            remote: None,
            provider: Some(hisyocode_core::agent::ProviderId("fake".into())),
            model: Some("m1".into()),
            effort: Some("high".into()),
            service_tier: None,
            ultracode: false,
            permission: hisyocode_core::session::PermissionMode::Supervised,
        });
        hisyocode_core::ui_prefs::save(home.path(), &prefs).unwrap();

        let result = call(
            &mut Phone::default(),
            &mut backend,
            home.path(),
            "phone.options",
            json!({ "cwd": folder.path() }),
        );
        assert_eq!(result.body.unwrap()[0]["recent"], json!({ "model": "m1", "effort": "high" }));

        prefs.new_thread = None;
        assert!(prefs.remember_permission("fake", PermissionMode::Supervised));
        ui_prefs::save(home.path(), &prefs).unwrap();
        let result = call(
            &mut Phone::default(),
            &mut backend,
            home.path(),
            "phone.options",
            json!({ "cwd": folder.path() }),
        );
        assert_eq!(result.body.unwrap()[0]["lastPermission"], "Supervised");
    }

    #[test]
    fn phone_detail_and_queue_now_offer_both_actions_for_steer_and_mid_turn_providers() {
        use hisyocode_core::agent::{AgentEvent, Capabilities, TurnOutcome};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        for capabilities in [
            Capabilities { steer: true, ..Capabilities::all() },
            Capabilities { steer: false, mid_turn_prompt: true, ..Capabilities::all() },
        ] {
            let home = tempfile::tempdir().unwrap();
            let (supervisor, thread) = live_fake(capabilities);
            let (tx, events) = std::sync::mpsc::channel();
            supervisor.handle().subscribe(Arc::new(move |record| {
                let _ = tx.send(record.event.clone());
            }));
            let row = live_session(&thread);
            let key = ThreadKey::of(&row).0;
            let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
            backend.phone_home = Some(home.path().to_path_buf());
            backend.insert_session(row);
            let mut backend = Loopback::new(backend);
            let mut phone = Phone::default();

            let detail = call(&mut phone, &mut backend, home.path(), "phone.detail", json!({ "key": key }))
                .body.unwrap();
            assert_eq!(detail["canSendDuringTurn"], true);
            assert_eq!(detail["canInterrupt"], true);

            let first = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
                "key": key, "parts": [{ "type": "text", "text": "先の項目" }]
            })).body.unwrap();
            let urgent = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
                "key": key, "parts": [{ "type": "text", "text": "中断後の項目" }]
            })).body.unwrap();
            let moved = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
                "id": urgent["id"], "interrupt": true
            }));
            assert!(moved.error.is_none(), "{:?}", moved.error);
            assert_eq!(phone.queue.front().unwrap().id, urgent["id"]);
            let deadline = Instant::now() + Duration::from_secs(3);
            while supervisor.handle().status(&thread) != Some(SessionStatus::Idle) {
                assert!(Instant::now() < deadline, "fake thread did not return to idle");
                std::thread::yield_now();
            }
            assert!(events.try_iter().any(|event| matches!(event,
                AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })));
            phone.tick(&mut backend.backend);
            assert!(events.try_iter().any(|event| matches!(event,
                AgentEvent::Item { text, .. } if text == "中断後の項目")));
            assert_eq!(phone.queue.front().unwrap().id, first["id"]);
        }
    }

    #[test]
    fn phone_now_prioritizes_queued_prompts_without_interrupting() {
        use hisyocode_core::agent::{AgentEvent, Capabilities, TurnOutcome};
        use std::sync::Arc;

        let home = tempfile::tempdir().unwrap();
        let (supervisor, thread) = live_fake(Capabilities {
            steer: false, mid_turn_prompt: false, interrupt: true, ..Capabilities::all()
        });
        let (tx, events) = std::sync::mpsc::channel();
        supervisor.handle().subscribe(Arc::new(move |event| {
            let _ = tx.send(event.event.clone());
        }));
        let row = live_session(&thread);
        let key = ThreadKey::of(&row).0;
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();

        let first = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "parts": [{ "type": "text", "text": "先の項目" }]
        })).body.unwrap();
        let urgent = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "now": true, "parts": [{ "type": "text", "text": "優先する項目" }]
        })).body.unwrap();
        assert_eq!(urgent["queued"], true);
        assert_eq!(supervisor.handle().status(&thread), Some(SessionStatus::Running));
        assert_eq!(phone.queue.front().unwrap().id, urgent["id"]);

        let moved = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
            "id": first["id"]
        }));
        assert!(moved.error.is_none(), "{:?}", moved.error);
        assert_eq!(phone.queue.len(), 2);
        assert_eq!(phone.queue.front().unwrap().id, first["id"]);
        assert_eq!(supervisor.handle().status(&thread), Some(SessionStatus::Running));
        assert!(!events.try_iter().any(|event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })));
    }

    #[test]
    fn phone_send_interrupt_queues_first_and_interrupt_on_idle_sends_directly() {
        use hisyocode_core::agent::{AgentEvent, Capabilities, TurnOutcome};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let home = tempfile::tempdir().unwrap();
        let (supervisor, thread) = live_fake(Capabilities::all());
        let (tx, events) = std::sync::mpsc::channel();
        supervisor.handle().subscribe(Arc::new(move |record| {
            let _ = tx.send(record.event.clone());
        }));
        let row = live_session(&thread);
        let key = ThreadKey::of(&row).0;
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let first = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "parts": [{ "type": "text", "text": "先の項目" }]
        })).body.unwrap();
        let urgent = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "interrupt": true, "parts": [{ "type": "text", "text": "中断して送信" }]
        }));
        assert!(urgent.error.is_none(), "{:?}", urgent.error);
        let urgent = urgent.body.unwrap();
        assert_eq!(urgent["queued"], true);
        assert_eq!(phone.queue.front().unwrap().id, urgent["id"]);
        let deadline = Instant::now() + Duration::from_secs(3);
        while supervisor.handle().status(&thread) != Some(SessionStatus::Idle) {
            assert!(Instant::now() < deadline, "fake thread did not return to idle");
            std::thread::yield_now();
        }
        assert!(events.try_iter().any(|event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })));
        phone.tick(&mut backend.backend);
        assert!(events.try_iter().any(|event| matches!(event,
            AgentEvent::Item { text, .. } if text == "中断して送信")));
        assert_eq!(phone.queue.front().unwrap().id, first["id"]);

        let mut idle = session();
        idle.pending_approvals.clear();
        idle.turns[0].status = TurnStatus::Completed;
        let mut idle_backend = MemoryBackend::new();
        idle_backend.insert_session(idle.clone());
        let result = Phone::default().send(&mut idle_backend, home.path(), &idle, None, json!({
            "interrupt": true, "parts": [{ "type": "text", "text": "待機中の送信" }]
        })).unwrap();
        assert_eq!(result["queued"], false);
    }

    #[test]
    fn phone_queue_now_can_interrupt_a_waiting_approval_but_default_still_rejects() {
        use hisyocode_core::agent::{AgentEvent, ApprovalKind, Capabilities, RunStatus, TurnOutcome};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let home = tempfile::tempdir().unwrap();
        let request = hisyocode_core::agent::ApprovalRequest {
            id: "approval-live".into(),
            turn_id: "original".into(),
            item_id: None,
            kind: ApprovalKind::Command { command: "cargo test".into(), cwd: std::env::temp_dir().display().to_string() },
            detail: Some("cargo test".into()),
            reason: None,
            diff: None,
        };
        let (supervisor, thread) = live_fake_with_events(
            Capabilities::all(),
            vec![
                AgentEvent::TurnStarted { turn_id: "original".into() },
                AgentEvent::Status { status: RunStatus::WaitingApproval },
                AgentEvent::Approval { request: request.clone() },
            ],
        );
        let (tx, events) = std::sync::mpsc::channel();
        supervisor.handle().subscribe(Arc::new(move |record| {
            let _ = tx.send(record.event.clone());
        }));
        let approval_deadline = Instant::now() + Duration::from_secs(3);
        while supervisor.handle().status(&thread) != Some(SessionStatus::WaitingApproval) {
            assert!(Instant::now() < approval_deadline, "fake thread did not wait for approval");
            std::thread::yield_now();
        }
        let mut row = live_session(&thread);
        row.pending_approvals.push(ApprovalRequest {
            kind: hisyocode_core::session::ApprovalKind::Command,
            detail: "cargo test".into(),
            requested_at: Some(704),
            call_id: "approval-live".into(),
        });
        let key = ThreadKey::of(&row).0;
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let queued = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "parts": [{ "type": "text", "text": "承認後の項目" }]
        })).body.unwrap();

        let rejected = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
            "id": queued["id"]
        }));
        assert_eq!(rejected.error.as_deref(), Some("承認に答えるまで送信できません"));
        let moved = call(&mut phone, &mut backend, home.path(), "phone.queueNow", json!({
            "id": queued["id"], "interrupt": true
        }));
        assert!(moved.error.is_none(), "{:?}", moved.error);
        assert_eq!(phone.queue.front().unwrap().id, queued["id"]);

        let deadline = Instant::now() + Duration::from_secs(3);
        while supervisor.handle().status(&thread) != Some(SessionStatus::Idle) {
            assert!(Instant::now() < deadline, "fake thread did not return to idle");
            std::thread::yield_now();
        }
        assert!(events.try_iter().any(|event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })));
        phone.tick(&mut backend.backend);
        assert!(phone.queue.is_empty());
    }


    #[test]
    fn phone_send_now_sends_mid_turn_without_interrupting_when_the_provider_takes_prompts() {
        use hisyocode_core::agent::{
            AgentEvent, Capabilities, FakeAdapter, FakeRule, FakeScript, SessionStatus, StartParams,
            TurnOutcome,
        };
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};

        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("phone-mid-turn");
        script.capabilities = Capabilities { steer: false, mid_turn_prompt: true, ..Capabilities::all() };
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let (tx, events) = mpsc::channel();
        supervisor.handle().subscribe(Arc::new(move |record| {
            let _ = tx.send(record.event.clone());
        }));
        let thread = supervisor.handle().start(&hisyocode_core::agent::ProviderId("fake".into()), StartParams {
            project: None,
            service_tier: None,
            side_session: false,
            account_profile: None,
            cwd: std::env::temp_dir(),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            location: hisyocode_core::agent::location::Location::Native,
        }).unwrap();
        supervisor.handle().send(&thread, "working").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap(), AgentEvent::TurnStarted { .. }) {}
        assert_eq!(supervisor.handle().status(&thread), Some(SessionStatus::Running));

        let mut row = session();
        row.id = hisyocode_core::session::SessionId(thread.0.clone());
        row.pending_approvals.clear();
        row.turns[0].status = TurnStatus::Running;
        let key = ThreadKey::of(&row).0;
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let result = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.send",
            json!({
                "key": key, "threadId": thread.0, "now": true,
                "parts": [{"type": "text", "text": "方向を変えて"}]
            }),
        );
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.body.unwrap()["queued"], false);
        assert!(phone.queue.is_empty());
        loop {
            let event = events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
            if matches!(&event, AgentEvent::Item { text, .. } if text == "方向を変えて") {
                break;
            }
        }
    }

    #[test]
    fn claude_phone_and_mcp_share_only_explicit_new_account_choices() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        use std::sync::Arc;

        let home = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let location = Location::Native;
        let profiles = account_profiles::AccountHome::for_location(home.path(), &location).unwrap();
        profiles.create("claude", "work").unwrap();
        let mut script = FakeScript::new("account-test");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        let mut row = session();
        row.cwd = Some(folder.path().to_owned());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let mut start = |name: Option<&str>, remember: bool| {
            let mut body = json!({"provider":"claude", "cwd":folder.path()});
            if remember || name.is_some() {
                body["accountProfile"] = json!(name);
                body["rememberAccount"] = json!(remember);
            }
            let response = call(&mut phone, &mut backend, home.path(), "phone.start", body);
            ThreadId(response.body.expect("phone start")["threadId"].as_str().unwrap().into())
        };
        let account = |id: &ThreadId| supervisor.start_meta(id).unwrap().1.account_profile;
        let mcp = || {
            let request = json!({"scope":"full", "tool":"thread_launch", "arguments":{
                "provider":"claude", "folder":folder.path(), "prompt":"hello", "permission_mode":"auto"
            }});
            let result = crate::mcp::call_linked(&supervisor, home.path(), request, || true, None).unwrap();
            ThreadId(result["thread_id"].as_str().unwrap().into())
        };
        assert_eq!(account(&mcp()), None);
        let original = start(Some("work"), true);
        assert_eq!(account(&mcp()).as_deref(), Some("work"));
        assert_eq!(account(&start(None, false)).as_deref(), Some("work"));
        assert_eq!(account(&start(None, true)), None);
        assert_eq!(hisyocode_core::defaults::load(home.path()).providers["claude"].account.as_deref(), Some(""));
        assert_eq!(account(&start(Some("work"), false)).as_deref(), Some("work"));
        assert_eq!(account(&mcp()), None);
        assert_eq!(account(&original).as_deref(), Some("work"));
    }

    #[test]
    fn web_push_uses_phone_notice_transitions_without_apns() {
        let home = tempfile::tempdir().unwrap();
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), crate::phone_auth::DeviceKind::Web).unwrap();
        crate::web_push::register(
            home.path(), &paired.device_id,
            &json!({ "subscription": crate::web_push::test_subscription() }),
        ).unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let mut row = session();
        row.pending_approvals.clear();
        row.turns[0].status = TurnStatus::Running;
        let key = ThreadKey::of(&row);
        backend.insert_session(row);
        let mut phone = Phone::default();
        assert!(phone.tick(&mut backend).is_empty());

        let mut reads = ThreadReads::default();
        reads.0.entry(key.clone()).or_default().observed = Some((704, 9));
        reads.save(home.path()).unwrap();
        let unread = phone.tick(&mut backend);
        assert_eq!(unread.len(), 1);
        assert_eq!((unread[0].status, &unread[0].key), ("unread", &key.0));
        assert!(phone.tick(&mut backend).is_empty());

        let approval = session();
        phone.sessions = vec![approval.clone()];
        let waiting = phone.tick(&mut backend);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].status, "waitingApproval");
        assert!(phone.tick(&mut backend).is_empty());

        let mut completed = approval;
        completed.pending_approvals.clear();
        completed.turns[0].status = TurnStatus::Completed;
        phone.sessions = vec![completed];
        let notices = phone.tick(&mut backend);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].status, "completed");
        assert!(phone.tick(&mut backend).is_empty());
    }

    #[test]
    fn phone_contract_matches_swift_fixtures() {
        use hisyocode_core::model_catalog::{Model, ModelCatalog, ModelList, ModelState};
        let home = tempfile::tempdir().unwrap();
        let session = session();
        let key = ThreadKey::of(&session);
        let mut reads = ThreadReads::default();
        reads.0.entry(key.clone()).or_default().observed = Some((704, 9));
        reads.save(home.path()).unwrap();
        let mut backend = MemoryBackend::new();
        backend.insert_session(session);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let list = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.list",
            json!({}),
        );
        let detail = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.detail",
            json!({ "key": key }),
        );
        let missing = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.detail",
            json!({ "key": "missing" }),
        );
        let status = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.status",
            json!({}),
        );
        let model = |id: &str, efforts: Vec<String>| Model {
            id: id.into(),
            name: id.into(),
            group: None,
            is_default: true,
            resolved_id: None,
            efforts,
            default_effort: None,
            service_tiers: Vec::new(),
            effort_labels: BTreeMap::new(),
        };
        let models = json_ok(
            "agent.models".into(),
            Some(ModelCatalog {
                revision: 3,
                refreshing: false,
                entries: vec![ModelList {
                    provider: "codex".into(),
                    location: Location::Native,
                    state: ModelState::Ready,
                    failure: None,
                    fetched_at_ms: Some(704),
                    models: vec![
                        model("gpt-test", vec!["high".into()]),
                        model("default", vec![]),
                    ],
                }],
            }),
        );
        let diff = diff_file(
            project_git::FileDiff {
                path: "main.rs".into(),
                deleted: false,
                untracked: false,
                added: 1,
                removed: 1,
                summary: Vec::new(),
                hunks: vec![project_git::Hunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        project_git::Line {
                            old: Some(1),
                            new: None,
                            mark: '-',
                            text: "old".into(),
                        },
                        project_git::Line {
                            old: None,
                            new: Some(1),
                            mark: '+',
                            text: "new".into(),
                        },
                    ],
                }],
            },
            true,
        );
        let actual = json!({
            "pair": crate::phone_auth::Paired {
                device_id: "fixture-device".into(), computer_name: "開発 PC".into(), token: "fixture-only-token".into(),
            },
            "list": list, "detail": detail, "error": missing, "status": status, "models": models,
            "diff": json_ok("phone.diff".into(), vec![diff]),
            "noModelUpdate": json_ok("agent.models".into(), Option::<ModelCatalog>::None),
        });
        let mut expected: Value = serde_json::from_str(include_str!(
            "../../../phone/HisyocodeKit/Tests/HisyocodeKitTests/Fixtures/contract.json"
        ))
        .unwrap();
        for project in expected["list"]["body"].as_array_mut().unwrap() {
            for thread in project["threads"].as_array_mut().unwrap() {
                thread["pin"] = Value::Null;
            }
        }
        let detail = &mut expected["detail"]["body"];
        detail["thread"]["pin"] = Value::Null;
        detail["permissions"] = json!(["Supervised", "AutoEdits", "AutoReview", "Auto", "FullAccess"]);
        detail["permissionLabels"] = json!({
            "Supervised": "毎回確認", "AutoEdits": "編集は自動", "AutoReview": "自動審査",
            "Auto": "自動判定", "FullAccess": "確認なし",
        });
        detail["preferSteer"] = json!(false);
        detail["canSendDuringTurn"] = json!(false);
        assert_eq!(actual, expected);
    }

    #[test]
    fn phone_prefers_generated_titles_and_keeps_manual_titles() {
        let home = tempfile::tempdir().unwrap();
        let session = session();
        let key = ThreadKey::of(&session);
        let path = hisyocode_core::threads::threads_path(home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json!({
            "threads": { key.0.clone(): { "generated_title": { "attempted": "Refined", "title": "自動タイトル" } } }
        }).to_string()).unwrap();
        let titles = GeneratedTitles::load(home.path());
        let mut meta = MetaStore::default();
        let reads = ThreadReads::default();
        assert_eq!(
            summary(&session, ThreadKey::of(&session), &meta, &reads, &titles, None, 0).title,
            "自動タイトル"
        );
        meta.set_title(key, "手動タイトル", 1);
        assert_eq!(
            summary(&session, ThreadKey::of(&session), &meta, &reads, &titles, None, 0).title,
            "手動タイトル"
        );
    }

    #[test]
    fn phone_mark_read_preserves_new_activity_and_desktop_updates() {
        let home = tempfile::tempdir().unwrap();
        let old = ThreadKey("codex/existing".into());
        let second = ThreadKey("codex/new".into());
        let mut base = ThreadReads::default();
        base.0.entry(old.clone()).or_default().observed = Some((704, 9));
        base.save(home.path()).unwrap();
        let mut changed = base.clone();
        changed.0.entry(second.clone()).or_default().observed = Some((710, 2));
        ThreadReads::mark_from_phone(home.path(), old.clone(), Some((704, 9))).unwrap();
        changed.save_changes(home.path(), &base).unwrap();
        let saved = ThreadReads::load(home.path());
        assert!(!saved.0[&old].unread());
        assert!(saved.0[&second].unread());
        ThreadReads::mark_from_phone(home.path(), second.clone(), Some((704, 9))).unwrap();
        assert!(ThreadReads::load(home.path()).0[&second].unread());
    }

    #[test]
    fn slow_delivery_is_accepted_shown_and_kept_when_it_fails() {
        let home = tempfile::tempdir().unwrap();
        let mut row = session();
        row.pending_approvals.clear();
        row.turns[0].status = TurnStatus::Completed;
        let key = ThreadKey::of(&row).0;
        let id = row.id.clone();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let item = |name: &str| Queued {
            id: name.into(), key: key.clone(), thread_id: None, options: Default::default(), error: None,
            parts: vec![AgentPromptPart::Text { text: name.into() }],
        };
        let (tx, order) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let first = tx.clone();
        let started = Instant::now();
        phone.dispatch(home.path(), id.clone(), item("first"), Job::Later(Box::new(move || {
            gate.recv().unwrap();
            first.send("first").unwrap();
            (None, Err("届きませんでした".into()))
        }))).map_err(|error| error.message).unwrap();
        phone.dispatch(home.path(), id, item("second"), Job::Later(Box::new(move || {
            tx.send("second").unwrap();
            (None, Ok(()))
        }))).map_err(|error| error.message).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));

        let detail = |phone: &mut Phone, backend: &mut Loopback<MemoryBackend>| call(phone, backend, home.path(),
            "phone.detail", json!({ "key": key, "web": true })).body.unwrap()["queue"].clone();
        let rows = detail(&mut phone, &mut backend);
        assert_eq!(rows[0]["id"], "first");
        assert_eq!(rows[0]["sending"], true);
        assert_eq!(rows[1]["id"], "second");
        let later = call(&mut phone, &mut backend, home.path(), "phone.send", json!({
            "key": key, "sendId": "third", "parts": [{ "type": "text", "text": "third" }]
        })).body.unwrap();
        assert_eq!(later, json!({ "queued": true, "id": "third" }));
        phone.tick(&mut backend.backend);
        assert_eq!(phone.queue.len(), 1, "a later prompt must wait for the ones on their way");
        let saved = Phone::load(Some(home.path()));
        assert_eq!(saved.queue.iter().map(|item| (item.id.as_str(), item.error.as_deref())).collect::<Vec<_>>(),
            [("first", Some(DELIVERY_LOST)), ("second", Some(DELIVERY_LOST)), ("third", None)]);

        release.send(()).unwrap();
        assert_eq!(order.recv_timeout(Duration::from_secs(3)), Ok("first"));
        assert_eq!(order.recv_timeout(Duration::from_secs(3)), Ok("second"));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !phone.delivering.is_empty() {
            assert!(Instant::now() < deadline, "deliveries did not finish");
            phone.collect_deliveries(home.path());
        }
        let rows = detail(&mut phone, &mut backend);
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[0]["id"], "first");
        assert_eq!(rows[0]["error"], "届きませんでした");
        assert_eq!(rows[1]["id"], "third");
    }

    #[test]
    fn send_during_a_turn_that_just_ended_starts_the_next_turn() {
        let home = tempfile::tempdir().unwrap();
        let mut row = session();
        row.pending_approvals.clear();
        row.turns[0].status = TurnStatus::Completed;
        let key = ThreadKey::of(&row).0;
        let mut backend = MemoryBackend::new();
        backend.insert_session(row);
        let mut backend = Loopback::new(backend);
        let reply = call(&mut Phone::default(), &mut backend, home.path(), "phone.send", json!({
            "key": key, "now": true, "parts": [{ "type": "text", "text": "続けて" }]
        }));
        assert_eq!(reply.body, Some(json!({ "queued": false })), "{:?}", reply.error);
        assert_eq!(backend.backend.recorded_sends().len(), 1);
    }

    #[test]
    fn retried_send_returns_original_reply_and_delivers_or_enqueues_once() {
        let home = tempfile::tempdir().unwrap();
        for queued in [false, true] {
            let mut row = session();
            if !queued {
                row.pending_approvals.clear();
                row.turns[0].status = TurnStatus::Completed;
            }
            let body = json!({
                "key": ThreadKey::of(&row), "sendId": "same-draft",
                "parts": [{"type": "text", "text": "次のタスク"}]
            });
            let mut backend = MemoryBackend::new();
            backend.insert_session(row);
            let mut backend = Loopback::new(backend);
            let mut phone = Phone::default();
            let first = call(&mut phone, &mut backend, home.path(), "phone.send", body.clone()).body.unwrap();
            let retry = call(&mut phone, &mut backend, home.path(), "phone.send", body).body.unwrap();
            assert_eq!(first["queued"], queued);
            assert_eq!(retry, first);
            assert_eq!(phone.queue.len(), usize::from(queued));
            assert_eq!(backend.backend.recorded_sends().len(), usize::from(!queued));
        }
    }

    #[test]
    fn queued_prompt_restores_photos_and_options_until_removed() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        let live = ThreadInfo {
            parent: None,
            delegated: false,
            account_profile: None,
            thread_id: ThreadId("thread-1".into()),
            provider: hisyocode_core::agent::ProviderId("codex".into()),
            native_session_id: None,
            status: SessionStatus::WaitingApproval,
            pending_approvals_count: 1,
            started_at_ms: 10,
            location: Location::Native,
            supports_images: true,
            prompt_title: None,
            available_commands: None, sidebar: None,
        };
        let mut phone = Phone::load(Some(home.path()));
        let parts = json!([
            {"type": "text", "text": "写真を確認"},
            {"type": "image", "name": "photo.jpg", "dataBase64": "YWJj"}
        ]);
        let result = phone.send(&mut backend, home.path(), &session(), Some(&live), json!({
            "parts": parts, "options": {"model": "selected", "effort": "high"}
        })).unwrap();
        drop(phone);

        let mut restored = Phone::load(Some(home.path()));
        let item = &restored.queue[0];
        assert_eq!(restored.queue.len(), 1);
        assert_eq!(item.id, result["id"]);
        assert_eq!(item.thread_id.as_deref(), Some("thread-1"));
        assert_eq!(item.key, ThreadKey::of(&session()).0);
        assert_eq!(json!(item.parts), parts);
        assert_eq!(item.options.model.as_deref(), Some("selected"));
        assert_eq!(item.options.effort.as_deref(), Some("high"));
        restored.edit_queue(&mut backend, home.path(), "phone.queueRemove", &result).unwrap();
        assert!(Phone::load(Some(home.path())).queue.is_empty());
    }

    #[test]
    fn queue_save_failure_leaves_draft_unaccepted_and_corrupt_file_intact() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".hisyocode");
        std::fs::write(&dir, "blocked").unwrap();
        let mut backend = MemoryBackend::new();
        let row = session();
        let body = json!({"parts": [{"type": "text", "text": "次のタスク"}]});
        let mut phone = Phone::default();
        assert_eq!(phone.send(&mut backend, home.path(), &row, None, body.clone()).unwrap_err(), "キューを保存できません");
        assert!(phone.queue.is_empty());

        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("phone-queue.json");
        std::fs::write(&path, "[").unwrap();
        let mut phone = Phone::load(Some(home.path()));
        assert!(phone.send(&mut backend, home.path(), &row, None, body).is_err());
        assert!(phone.queue.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"[");
    }

    #[test]
    fn phone_queue_delivers_after_approval_and_stops_after_send_failure() {
        let home = tempfile::tempdir().unwrap();
        let mut session = session();
        let key = ThreadKey::of(&session).0;
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(session.clone());
        let mut backend = Loopback::new(backend);
        let mut phone = Phone::default();
        let result = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.send",
            json!({
                "key": key, "parts": [{"type": "text", "text": "次のタスク"}]
            }),
        );
        assert_eq!(result.body.unwrap()["queued"], true);
        phone.tick(&mut backend.backend);
        assert!(backend.backend.recorded_sends().is_empty());
        session.turns[0].status = TurnStatus::Completed;
        session.pending_approvals.clear();
        phone.sessions = vec![session];
        backend.backend.set_send_result(Err("busy".into()));
        phone.tick(&mut backend.backend);
        phone.tick(&mut backend.backend);
        assert_eq!(backend.backend.recorded_sends().len(), 1);
        let item = &phone.queue[0];
        assert_eq!(item.error.as_deref(), Some("busy"));
        assert_eq!(Phone::load(Some(home.path())).queue[0].error.as_deref(), Some("busy"));
        let id = item.id.clone();
        backend.backend.set_send_result(Ok("sent".into()));
        let result = call(
            &mut phone,
            &mut backend,
            home.path(),
            "phone.queueNow",
            json!({ "id": id }),
        );
        assert!(result.error.is_none());
        assert_eq!(backend.backend.recorded_sends()[1].text, "次のタスク");
        assert!(phone.queue.is_empty());
        assert!(Phone::load(Some(home.path())).queue.is_empty());
    }
}
