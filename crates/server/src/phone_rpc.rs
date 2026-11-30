use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hisyocode_core::agent::{
    location::Location, ApprovalKind, SessionStatus, Supervisor, ThreadId, ThreadInfo,
};
use hisyocode_core::session::{Session, TurnItem};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::threads::{MetaStore, Placement, ThreadKey};
use hisyocode_core::ui_prefs::ThreadReads;
use hisyocode_core::{project_git, project_meta};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_rpc::{deliver_prompt, AgentPromptBody, AgentPromptPart, AgentStartBody};
use crate::backend::Backend;
use crate::{fail, json_ok, Loopback, RpcRequest, RpcResponse};

pub(crate) const PHONE_WRITES: &[&str] = &[
    "phone.start",
    "phone.send",
    "phone.approve",
    "phone.interrupt",
    "phone.read",
    "phone.push",
    "phone.webPush",
    "phone.queueRemove",
    "phone.queueNow",
    "phone.revoke",
];

#[derive(Default)]
pub(crate) struct Phone {
    sessions: Vec<Session>,
    scanned: Option<Instant>,
    titles: GeneratedTitles,
    queue: VecDeque<Queued>,
    notices: Option<HashMap<String, NoticeState>>,
}

struct NoticeState {
    stamp: Option<String>,
    unread: bool,
}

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
    unread: bool,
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
struct Detail {
    thread: Summary,
    observed: Option<(u64, u64)>,
    turns: Vec<PhoneTurn>,
    approvals: Vec<Approval>,
    total_turns: usize,
    queue: Vec<QueueRow>,
    supports_images: bool,
    can_steer: bool,
    can_send_now: bool,
    can_interrupt: bool,
    can_send: bool,
    model: Option<String>,
}

#[derive(Serialize)]
struct PhoneTurn {
    index: u32,
    items: Vec<Item>,
}

#[derive(Serialize)]
struct Item {
    kind: &'static str,
    text: String,
    detail: Option<String>,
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
}

#[derive(Serialize)]
struct DiffFile {
    path: PathBuf,
    untracked: bool,
    added: usize,
    removed: usize,
    patch: String,
}

impl Phone {
    fn refresh(&mut self, backend: &impl Backend) {
        if self
            .scanned
            .is_none_or(|time| time.elapsed() >= Duration::from_millis(850))
        {
            self.sessions = backend.phone_sessions();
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
        let RpcRequest { id, method, body } = request;
        let backend = &mut loopback.backend;
        let result = match method.as_str() {
            "phone.status" => {
                Ok(json!({ "ok": true, "push": crate::phone_push::configured(home) }))
            }
            "phone.revoke" => crate::phone_auth::revoke(home, device).map(|()| ok()),
            "phone.push" => push(home, device, &body),
            "agent.providers" | "agent.models" => {
                return loopback.call(RpcRequest { id, method, body })
            }
            "phone.list" => {
                self.refresh(backend);
                backend.load_threads().map_err(str::to_owned).map(|meta| {
                    let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
                    let reads = ThreadReads::load(home);
                    json!(self.projects(&meta, &reads, &project_meta::load(home), &live))
                })
            }
            "phone.start" => self.start(backend, home, body),
            "phone.queueRemove" | "phone.queueNow" => self.edit_queue(backend, &method, &body),
            "phone.detail" | "phone.diff" | "phone.read" | "phone.send" | "phone.approve"
            | "phone.interrupt" => {
                if method == "phone.approve" {
                    self.scanned = None;
                }
                self.refresh(backend);
                self.thread_call(backend, home, &method, body)
            }
            _ => Err("unknown method".into()),
        };
        match result {
            Ok(value) => json_ok(id, value),
            Err(error) => fail(id, error),
        }
    }

    fn projects(
        &self,
        meta: &MetaStore,
        reads: &ThreadReads,
        projects: &project_meta::Store,
        live: &[ThreadInfo],
    ) -> Vec<Project> {
        let mut groups = BTreeMap::new();
        for session in &self.sessions {
            let key = ThreadKey::of(session);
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
            let row = summary(session, meta, reads, &self.titles, owned(session, live));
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
                    .sort_by_key(|thread| std::cmp::Reverse(thread.updated_at));
                project
            })
            .collect()
    }

    fn start(&mut self, backend: &impl Backend, home: &Path, body: Value) -> Result<Value, String> {
        let incoming: AgentStartBody = decode(body)?;
        let supervisor = backend.supervisor().ok_or("起動できない")?;
        self.refresh(backend);
        let projects = project_meta::load(home);
        let known = self.sessions.iter().any(|session| {
            session.cwd.as_ref() == Some(&incoming.cwd)
                && session.location.clone().unwrap_or_default() == incoming.location
        }) || (incoming.location == Location::Native
            && project_meta::get(&projects, &incoming.cwd).is_some());
        if !known || project_meta::get(&projects, &incoming.cwd).is_some_and(|meta| meta.archived) {
            return Err("プロジェクトが見つからない".into());
        }
        let response = crate::agent_rpc::dispatch(
            Some(supervisor),
            String::new(),
            "agent.start",
            json!({
                "provider": incoming.provider, "cwd": incoming.cwd, "location": incoming.location,
                "model": incoming.model, "effort": incoming.effort, "initialPrompt": incoming.initial_prompt,
            }),
        );
        self.scanned = None;
        response
            .body
            .ok_or_else(|| response.error.unwrap_or_else(|| "起動できない".into()))
    }

    fn thread_call(
        &mut self,
        backend: &mut impl Backend,
        home: &Path,
        method: &str,
        body: Value,
    ) -> Result<Value, String> {
        let target: Target = decode(body.clone())?;
        let meta = backend.load_threads().map_err(str::to_owned)?;
        let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
        let mut session = find(&self.sessions, &target, &live).cloned();
        if session.is_none() {
            if let Some(info) = target
                .thread_id
                .as_ref()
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
        let session = session.ok_or("スレッドが見つからない")?;
        let key = ThreadKey::of(&session);
        if hidden(&meta, &key) {
            return Err("スレッドが見つからない".into());
        }
        let live = owned(&session, &live);
        let thread_id = live.map(|row| row.thread_id.clone());
        match method {
            "phone.detail" => {
                let reads = ThreadReads::load(home);
                let before = body.get("before").and_then(Value::as_u64);
                let turns = session
                    .turns
                    .iter()
                    .rev()
                    .filter(|turn| before.is_none_or(|before| u64::from(turn.index) < before))
                    .take(25)
                    .map(turn)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let caps =
                    live.and_then(|row| backend.supervisor()?.provider_capabilities(&row.provider));
                let detail = Detail {
                    thread: summary(&session, &meta, &reads, &self.titles, live),
                    observed: reads.0.get(&key).and_then(|read| read.observed),
                    turns,
                    approvals: approvals(&session, backend.supervisor(), live),
                    total_turns: session.turns.len(),
                    queue: self
                        .queue
                        .iter()
                        .filter(|item| matches_target(item, &key.0, thread_id.as_ref()))
                        .map(queue_row)
                        .collect(),
                    supports_images: live
                        .is_some_and(|row| row.supports_images && !row.status.is_exited()),
                    can_steer: caps.as_ref().is_some_and(|caps| caps.steer)
                        && live.is_some_and(|row| row.status == SessionStatus::Running),
                    can_send_now: caps
                        .as_ref()
                        .is_some_and(|caps| caps.steer || caps.interrupt)
                        && live.is_some_and(|row| row.status == SessionStatus::Running),
                    can_interrupt: caps.as_ref().is_some_and(|caps| caps.interrupt)
                        && live.is_some_and(|row| busy(row.status)),
                    can_send: live.is_some_and(|row| !row.status.is_exited())
                        || backend
                            .supervisor()
                            .and_then(|supervisor| {
                                supervisor.provider_capabilities(
                                    &hisyocode_core::agent::ProviderId(provider(&session)),
                                )
                            })
                            .is_some_and(|caps| caps.resume)
                        || matches!(
                            provider(&session).as_str(),
                            "codex" | "claude" | "opencode" | "grok" | "cursor" | "devin"
                        ),
                    model: session.model.model,
                };
                Ok(json!(detail))
            }
            "phone.diff" => diff(&session, body.get("path").and_then(Value::as_str)),
            "phone.read" => {
                let observed = decode(body.get("observed").cloned().unwrap_or(Value::Null))?;
                ThreadReads::mark_from_phone(home, key, observed)?;
                Ok(ok())
            }
            "phone.send" => self.send(backend, &session, live, body),
            "phone.approve" => approve(backend, &session, live, &body),
            "phone.interrupt" => {
                let id = thread_id.ok_or("停止できない")?;
                backend
                    .supervisor()
                    .ok_or("停止できない")?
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
        session: &Session,
        live: Option<&ThreadInfo>,
        mut body: Value,
    ) -> Result<Value, String> {
        let steer = body.get("now").and_then(Value::as_bool).unwrap_or(false);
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
            return Err("メッセージが空".into());
        }
        if parts
            .iter()
            .any(|part| matches!(part, AgentPromptPart::Image { .. }))
            && !live.is_some_and(|info| !info.status.is_exited() && info.supports_images)
        {
            return Err("このスレッドに写真を送れない".into());
        }
        let key = ThreadKey::of(session).0;
        let item = Queued {
            id: uuid::Uuid::new_v4().to_string(),
            key,
            thread_id,
            parts,
            options,
            error: None,
        };
        let running = current_status(session, live);
        if steer && running != "running" {
            return Err("実行中のターンがない".into());
        }
        let waiting = matches!(running, "running" | "waitingApproval");
        let earlier = self
            .queue
            .iter()
            .any(|queued| matches_target(queued, &item.key, live.map(|row| &row.thread_id)));
        if steer && !prepare_send_now(backend, live)? {
            let id = item.id.clone();
            self.queue.push_front(item);
            return Ok(json!({ "queued": true, "id": id }));
        }
        if !steer && (waiting || earlier) {
            let id = item.id.clone();
            self.queue.push_back(item);
            return Ok(json!({ "queued": true, "id": id }));
        }
        deliver(backend, session, live, item, steer).map_err(|error| error.message)?;
        self.scanned = None;
        Ok(json!({ "queued": false }))
    }

    fn edit_queue(
        &mut self,
        backend: &mut impl Backend,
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
            .ok_or("キュー項目が見つからない")?;
        if method == "phone.queueRemove" {
            self.queue.remove(pos);
            return Ok(ok());
        }
        self.refresh(backend);
        let item = &self.queue[pos];
        let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
        let target = Target {
            key: item.key.clone(),
            thread_id: item.thread_id.clone(),
        };
        let session = find(&self.sessions, &target, &live).ok_or("スレッドが見つからない")?;
        let info = owned(session, &live);
        let meta = backend.load_threads().map_err(str::to_owned)?;
        if hidden(&meta, &ThreadKey::of(session)) {
            return Err("スレッドが見つからない".into());
        }
        let status = current_status(session, info);
        if status == "waitingApproval" {
            return Err("承認待ち".into());
        }
        if status == "running" && !prepare_send_now(backend, info)? {
            let mut item = self.queue.remove(pos).expect("queue position");
            item.error = None;
            self.queue.push_front(item);
            return Ok(ok());
        }
        let item = self.queue.remove(pos).expect("queue position");
        let result = deliver(backend, session, info, item, status == "running");
        self.finish_delivery(pos, result)
    }

    fn finish_delivery(
        &mut self,
        pos: usize,
        result: Result<(), DeliveryError>,
    ) -> Result<Value, String> {
        match result {
            Ok(()) => {
                self.scanned = None;
                Ok(ok())
            }
            Err(DeliveryError { mut item, message }) => {
                item.error = Some(message.clone());
                self.queue.insert(pos, *item);
                Err(message)
            }
        }
    }

    pub(crate) fn tick(&mut self, backend: &mut impl Backend) -> Vec<crate::phone_push::Notice> {
        let Some(home) = backend.phone_home() else {
            return Vec::new();
        };
        let apns = crate::phone_push::configured(&home);
        let push = crate::phone_auth::list(&home).is_ok_and(|devices| {
            devices
                .iter()
                .any(|device| device.web_push.is_some() || (apns && device.push_token.is_some()))
        });
        if !push {
            self.notices = None;
        }
        if !push && self.queue.is_empty() {
            return Vec::new();
        }
        self.refresh(backend);
        let live = backend.supervisor().map_or_else(Vec::new, Supervisor::list);
        let Ok(meta) = backend.load_threads() else {
            return Vec::new();
        };
        let mut visited = std::collections::HashSet::new();
        let next = self.queue.iter().position(|item| {
            let target = Target {
                key: item.key.clone(),
                thread_id: item.thread_id.clone(),
            };
            let Some(session) = find(&self.sessions, &target, &live) else {
                return false;
            };
            let key = ThreadKey::of(session);
            visited.insert(key.clone())
                && item.error.is_none()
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
            let result = deliver(backend, session, owned(session, &live), item, false);
            if self.finish_delivery(pos, result).is_err() {
                hisyocode_core::dlog::err("phone.queue", "delivery failed");
            }
        }
        if !push {
            return Vec::new();
        }
        let reads = ThreadReads::load(&home);
        let mut current = HashMap::new();
        let mut notices = Vec::new();
        for session in &self.sessions {
            let row = summary(session, &meta, &reads, &self.titles, owned(session, &live));
            if hidden(&meta, &ThreadKey(row.key.clone())) {
                continue;
            }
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
        self.notices = Some(current);
        notices
    }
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
        if let Some(session) = sessions
            .iter()
            .find(|session| owned(session, live).is_some_and(|row| row.thread_id.0 == *id))
        {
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
    meta: &MetaStore,
    reads: &ThreadReads,
    titles: &GeneratedTitles,
    live: Option<&ThreadInfo>,
) -> Summary {
    let key = ThreadKey::of(session);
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
        key: key.0,
        provider: provider(session),
        cwd: session.cwd.clone(),
        location: session.location.clone().unwrap_or_default(),
        parent: session.parent.as_ref().map(|parent| parent.0.clone()),
        status,
        approval_count: live.map_or(session.pending_approvals.len(), |info| {
            info.pending_approvals_count
        }),
        notice,
        updated_at: session.updated_at,
        thread_id: live.map(|info| info.thread_id.0.clone()),
    }
}

fn turn(turn: &hisyocode_core::session::Turn) -> PhoneTurn {
    PhoneTurn {
        index: turn.index,
        items: turn
            .items
            .iter()
            .map(|item| {
                let (kind, text, detail) = match item {
                    TurnItem::UserMessage { text } => ("user", text.clone(), None),
                    TurnItem::AssistantMessage { text } => ("assistant", text.clone(), None),
                    TurnItem::Notice { text } => ("notice", text.clone(), None),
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
                Item { kind, text, detail }
            })
            .collect(),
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
        .ok_or("承認が見つからない")?;
    if let (Some(info), Some(supervisor)) = (live.filter(|row| !row.status.is_exited()), supervisor)
    {
        if request.kind == "input" {
            let answers = decode(body.get("answers").cloned().ok_or("回答が空")?)?;
            supervisor
                .answer_input(&info.thread_id, id, &answers)
                .map_err(|error| error.to_string())?;
            return Ok(ok());
        }
    }
    if !request.buttons {
        return Err("承認できない".into());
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
    }
}

struct DeliveryError {
    item: Box<Queued>,
    message: String,
}

fn deliver(
    backend: &mut impl Backend,
    session: &Session,
    live: Option<&ThreadInfo>,
    item: Queued,
    steer: bool,
) -> Result<(), DeliveryError> {
    let result = deliver_parts(backend, session, live, &item, steer);
    result.map_err(|message| DeliveryError {
        item: Box::new(item),
        message,
    })
}

fn deliver_parts(
    backend: &mut impl Backend,
    session: &Session,
    live: Option<&ThreadInfo>,
    item: &Queued,
    steer: bool,
) -> Result<(), String> {
    if let (Some(info), Some(supervisor)) = (
        live.filter(|info| !info.status.is_exited()),
        backend.supervisor(),
    ) {
        return deliver_prompt(
            supervisor,
            AgentPromptBody {
                thread_id: info.thread_id.0.clone(),
                parts: item.parts.clone(),
                options: item.options.clone(),
            },
            steer,
        );
    }
    if steer {
        return Err("今すぐ送れない".into());
    }
    if item
        .parts
        .iter()
        .any(|part| matches!(part, AgentPromptPart::Image { .. }))
    {
        return Err("再接続して写真を送り直す".into());
    }
    let text = queue_row(item).text;
    let cwd = session.cwd.as_ref().ok_or("作業フォルダが見つからない")?;
    let provider = provider(session);
    if let (Some(supervisor), Some(home)) = (backend.supervisor(), backend.phone_home()) {
        if let Some(meta) = hisyocode_core::event_replay::load_meta(&home, &session.id.0) {
            let native_id = hisyocode_core::event_replay::native_session_id(&home, &session.id.0)
                .ok_or("会話を再開できない")?;
            let provider = hisyocode_core::agent::ProviderId(meta.agent);
            let thread = ThreadId(session.id.0.clone());
            let seq = hisyocode_core::events::load(&home, &thread.0)
                .map_err(|_| "会話を読めない")?
                .last()
                .map_or(0, |event| event.seq);
            let mode = backend
                .load_threads()
                .map_err(str::to_owned)?
                .threads
                .get(&ThreadKey::of(session))
                .and_then(|meta| meta.permission_mode.clone())
                .unwrap_or(hisyocode_core::session::PermissionMode::Supervised);
            let params = hisyocode_core::agent::StartParams {
                account_profile: None,
                cwd: cwd.clone(),
                additional_folders: Vec::new(),
                model: item
                    .options
                    .model
                    .clone()
                    .or_else(|| session.model.model.clone()),
                permission_mode: mode,
                initial_prompt: None,
                resume_native_id: Some(native_id),
                fork_from_native_id: None,
                effort: item.options.effort.clone(),
                location: session.location.clone().unwrap_or_default(),
            };
            supervisor
                .resume_owned(&provider, params, thread.clone(), seq)
                .map_err(|error| error.to_string())?;
            return deliver_prompt(
                supervisor,
                AgentPromptBody {
                    thread_id: thread.0,
                    parts: item.parts.clone(),
                    options: item.options.clone(),
                },
                false,
            );
        }
    }
    backend
        .send(hisyocode_core::send::SendReq {
            runtime: provider,
            session_id: session.id.0.clone(),
            cwd: cwd.display().to_string(),
            text,
            client_id: item.id.clone(),
            ..Default::default()
        })
        .map(drop)
}

fn diff(session: &Session, selected: Option<&str>) -> Result<Value, String> {
    let Some(cwd) = session.cwd.as_ref() else {
        return Ok(json!([]));
    };
    let project = ProjectDirectory::new(cwd, session.location.clone().unwrap_or_default())?;
    let Some(refresh) = project_git::refresh(&project, true, &[])? else {
        return Ok(json!([]));
    };
    let diff = refresh.diff.transpose()?.ok_or("差分を読めない")?;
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
        path: file.path,
        untracked: file.untracked,
        added: file.added,
        removed: file.removed,
        patch,
    }
}

// Providers without steer can interrupt before draining the front of the queue.
fn prepare_send_now(backend: &impl Backend, info: Option<&ThreadInfo>) -> Result<bool, String> {
    let info = info.ok_or("今すぐ送れない")?;
    let supervisor = backend.supervisor().ok_or("今すぐ送れない")?;
    let caps = supervisor
        .provider_capabilities(&info.provider)
        .ok_or("今すぐ送れない")?;
    if caps.steer {
        return Ok(true);
    }
    if !caps.interrupt {
        return Err("今すぐ送れない".into());
    }
    supervisor
        .interrupt(&info.thread_id)
        .map_err(|error| error.to_string())?;
    Ok(false)
}

fn push(home: &Path, device: &str, body: &Value) -> Result<Value, String> {
    let token: Option<String> = decode(body.get("token").cloned().ok_or("invalid request")?)?;
    if let Some(token) = &token {
        if !(32..=256).contains(&token.len())
            || token.len() % 2 != 0
            || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("通知の登録に失敗".into());
        }
        if !crate::phone_push::configured(home) {
            return Err("プッシュ通知が未設定".into());
        }
    }
    crate::phone_auth::register_push(home, device, token)?;
    Ok(ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, MemoryBackend};
    use hisyocode_core::session::{AgentKind, ApprovalRequest, TurnStatus};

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

    #[test]
    fn web_push_uses_phone_notice_transitions_without_apns() {
        let home = tempfile::tempdir().unwrap();
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into()).unwrap();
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
        let expected: Value = serde_json::from_str(include_str!(
            "../../../phone/HisyocodeKit/Tests/HisyocodeKitTests/Fixtures/contract.json"
        ))
        .unwrap();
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
            summary(&session, &meta, &reads, &titles, None).title,
            "自動タイトル"
        );
        meta.set_title(key, "手動タイトル", 1);
        assert_eq!(
            summary(&session, &meta, &reads, &titles, None).title,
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
    }
}
