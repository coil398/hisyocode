use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hisyocode_core::agent::{
    location::Location, ApprovalKind, ProjectLaunch, SessionStatus, Supervisor, ThreadId, ThreadInfo,
};
use hisyocode_core::agent_projects::{self, tasks::{self, Task, TaskActivity, ThreadActivity}};
use hisyocode_core::project::work_split::UuidString;
use hisyocode_core::session::{PermissionMode, Session, SessionId, TurnItem, TurnStatus};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::session::tool_view;
use hisyocode_core::threads::{MetaStore, Placement, ThreadKey};
use hisyocode_core::providers::provider_switch::{self, ProviderSwitchStore};
use hisyocode_core::ui_prefs::{self, ThreadReads};
use hisyocode_core::{
    providers::account_profiles, git::checkpoint, providers::mode_filter, project::project_files, git::project_git, project::project_meta,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::rpc::agent_rpc::{deliver_prompt, AgentPromptBody, AgentPromptPart, AgentStartBody};
use crate::backend::Backend;
use crate::phone::phone_auth::DeviceKind;
use crate::phone::phone_push::{ActivityStates, Progress};
use crate::phone::phone_sidebar::{Edit, PhoneSidebar, SidebarSnapshot};
use crate::{fail, json_ok, Loopback, RpcRequest, RpcResponse};

mod workspace;

mod diff;
mod project;
mod thread;
mod view;

use diff::{diff, turn_diff};
#[cfg(test)]
use diff::diff_file;
use project::{GeneratedTitles, phone_options, remember_permission};
pub(crate) use project::{project_board, project_task};
use thread::{DeliveryError, SendNow, approve, begin_snapshot, delivery, matches_target, prepare_send_now};
use view::{
    approvals, before_part, busy, current_status, decode, find, hidden, ok, owned, page_turns,
    phone_limits, progress, provider, queue_row, summary, turn, Detail, DiffFile, Project, TurnDiffFile,
};
#[cfg(test)]
use view::{OUTPUT_BYTES, PAGE_BYTES, PART_ITEMS};
pub(crate) use view::{ArchiveInspection, tag_body};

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
    json!({ "ok": true, "push": crate::phone::phone_push::configured(home) })
}

#[derive(Default)]
pub(crate) struct Phone {
    /// Read before the request reached this thread.
    pub(crate) page: Option<HistoryPage>,
    pub(crate) images: crate::phone::phone_images::PhoneImages,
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

pub(crate) struct HistoryPage {
    id: String,
    before: Option<u64>,
    session: Session,
    total: usize,
}

// Poll the newest turn without replaying older turns from disk. A cursor within
// a long turn also needs only that turn. The reader fetches older turns on scroll.
fn web_page_limit(body: &Value) -> usize {
    if body.get("before").and_then(Value::as_u64).is_none() || before_part(body) > 0 { 1 } else { PAGE_TURNS }
}

fn page_before(body: &Value) -> Result<Option<u64>, String> {
    let before: Option<u64> = decode(body.get("before").cloned().unwrap_or(Value::Null))?;
    // The cursor can point into a turn, which then belongs to the page itself.
    Ok(before.map(|before| before + u64::from(before_part(body) > 0)))
}

pub(crate) fn read_page(sidebar: &SidebarSnapshot, body: &Value) -> Option<HistoryPage> {
    let _timer = hisyocode_core::dlog::slow("phone.page");
    let target: Target = decode(body.clone()).ok()?;
    let summary = sidebar.session(&target.key, target.thread_id.as_deref())?;
    let id = &summary.id.0;
    let before = page_before(body).ok()?;
    // No turn precedes index zero. The sidebar already has the composer state.
    let (session, total) = if before == Some(0) {
        (summary.clone(), summary.turns.len())
    } else {
        sidebar.history.as_ref()?(id, before, web_page_limit(body))?
    };
    Some(HistoryPage { id: id.clone(), before, session, total })
}

const PAGE_TURNS: usize = 25;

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
            "phone.revoke" => crate::phone::phone_auth::revoke(home, device).map(|()| ok()),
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
        use hisyocode_core::{providers::model_catalog, settings_catalog};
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
                body["additionalFolders"] = json!(project.additional_folders(
                    body["provider"].as_str().unwrap_or_default(), &folder.location, &folder.path,
                ));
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
            !hisyocode_core::project::project_providers::ProjectProviders::load(home).is_enabled(key, &incoming.provider)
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
        let response = crate::rpc::agent_rpc::dispatch(
            Some(supervisor),
            String::new(),
            "agent.start",
            json!({
                "provider": incoming.provider, "cwd": incoming.cwd, "location": incoming.location,
                "additionalFolders": incoming.additional_folders,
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
                    let before = page_before(&body)?;
                    let page = self.page.take().filter(|page| page.id == summary.id.0 && page.before == before);
                    let cached = (method == "phone.detail").then(|| match page {
                        Some(page) => Some((page.session, page.total)),
                        None => {
                            let limit = if web_device { web_page_limit(&body) } else { PAGE_TURNS };
                            snapshot.history.as_ref()?.as_ref()(&summary.id.0, before, limit)
                        }
                    }).flatten();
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
                let image_context = hisyocode_core::session::conversation_image::ImageContext::from(&session);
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
                        .map(|delivery| view::QueueRow { sending: true, ..queue_row(&delivery.item) })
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
                    .filter_map(|path| hisyocode_core::git::worktrees::managed_worktree_root(&base, path, &location))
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
        if token.is_some() && !crate::phone::phone_push::configured(home) {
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
        crate::phone::phone_auth::register_activity(home, device, target.key, token)?;
        Ok(json!({ "registered": registered }))
    }

    pub(crate) fn tick(&mut self, backend: &mut impl Backend) -> Vec<crate::phone::phone_push::Notice> {
        let Some(home) = backend.phone_home() else {
            return Vec::new();
        };
        self.collect_deliveries(&home);
        self.activities.clear();
        let apns = crate::phone::phone_push::configured(&home);
        let devices = crate::phone::phone_auth::list(&home).unwrap_or_default();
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
                    notices.push(crate::phone::phone_push::Notice {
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

fn notification_status(home: &Path, device: &str) -> Result<Value, String> {
    let device = crate::phone::phone_auth::get(home, device)?;
    Ok(json!({
        "filters": device.notifications,
        "registered": device.notifications_registered(),
    }))
}

fn set_notification(home: &Path, device: &str, body: &Value) -> Result<Value, String> {
    let kind = decode(body["kind"].clone())?;
    let enabled = decode(body["enabled"].clone())?;
    crate::phone::phone_auth::set_notification(home, device, kind, enabled)?;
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
    if token.is_some() && !crate::phone::phone_push::configured(home) {
        return Err("プッシュ通知が未設定".into());
    }
    crate::phone::phone_auth::register_push(home, device, token)?;
    Ok(ok())
}

#[cfg(test)]
mod tests;
