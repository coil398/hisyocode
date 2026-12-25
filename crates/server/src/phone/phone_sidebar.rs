//! The desktop sidebar supplies the order and presentation. The server publishes it to Safari.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use hisyocode_core::{agent::location::Location, agent_projects::runner::Runner, session::{PermissionMode, Session}, threads::{self, MetaStore, Placement, ThreadKey}};
use serde::Serialize;

#[derive(Clone, Default)]
pub struct PhoneSidebar(Arc<State>);

#[derive(Default)]
struct State {
    snapshot: RwLock<Option<Arc<SidebarSnapshot>>>,
    settings: RwLock<Option<Arc<DesktopSettings>>>,
    edits: Mutex<Vec<EditRequest>>,
    project_runner: RwLock<Weak<Runner>>,
    https_origin: RwLock<Option<String>>,
}

pub enum Edit {
    Rename(String),
    Archive,
    McpArchive { own_thread: bool },
    Permission { provider: String, mode: PermissionMode },
    LastPermission { provider: String, mode: PermissionMode },
}

#[derive(Clone, Debug)]
pub struct EditReply {
    pub deadline: Instant,
    reply: mpsc::Sender<Result<(), String>>,
}

impl EditReply {
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub fn complete(self, result: Result<(), String>) {
        if !self.is_expired() {
            let _ = self.reply.send(result);
        }
    }
}

struct EditRequest {
    key: ThreadKey,
    edit: Edit,
    deadline: Instant,
    reply: mpsc::Sender<Result<(), String>>,
}

/// A bounded, display-only projection. No credentials, prompt text or command lines.
#[derive(Default)]
pub struct DesktopSettings {
    pub providers: Vec<ProviderSettingStatus>,
    pub resources: Option<ResourceSettingStatus>,
    pub usage: Option<UsageSettingStatus>,
    pub custom_themes: Vec<String>,
    pub running_servers: std::collections::BTreeMap<PathBuf, usize>,
}

#[derive(Serialize)]
pub struct ProviderSettingStatus {
    pub provider: String,
    pub location: Location,
    pub installed: Option<bool>,
    pub version: Option<String>,
    pub auth: hisyocode_core::providers::provider_status::AuthState,
}

#[derive(Serialize)]
pub struct UsageSettingStatus {
    pub tokens: u64,
    pub cost_usd: Option<f64>,
    pub estimated: bool,
}

#[derive(Serialize)]
pub struct ResourceSettingStatus {
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub total_host_memory_bytes: Option<u64>,
    pub sample_age_seconds: u64,
}

impl PhoneSidebar {
    pub fn set_project_runner(&self, runner: &Arc<Runner>) {
        *self.0.project_runner.write().unwrap() = Arc::downgrade(runner);
    }

    /// The HTTPS address that currently forwards to this server.
    pub fn set_https_origin(&self, origin: Option<String>) {
        *self.0.https_origin.write().unwrap() = origin;
    }

    pub(crate) fn https_origin(&self) -> Option<String> {
        self.0.https_origin.read().unwrap().clone()
    }

    pub(crate) fn wake_project_runner(&self) -> Result<(), String> {
        let runner = self.0.project_runner.read().unwrap().upgrade()
            .ok_or("報告の再送を開始できませんでした")?;
        runner.wake();
        Ok(())
    }

    pub fn publish_settings(&self, settings: DesktopSettings) {
        *self.0.settings.write().unwrap() = Some(Arc::new(settings));
    }

    pub(crate) fn settings(&self) -> Option<Arc<DesktopSettings>> {
        self.0.settings.read().unwrap().clone()
    }

    pub fn publish(&self, snapshot: SidebarSnapshot) {
        let previous = self.0.snapshot.write().unwrap().replace(Arc::new(snapshot));
        drop(previous);
    }

    pub(crate) fn snapshot(&self) -> Option<Arc<SidebarSnapshot>> {
        self.0.snapshot.read().unwrap().clone()
    }

    pub(crate) fn edit(&self, key: ThreadKey, edit: Edit) -> Result<(), String> {
        let (reply, result) = mpsc::channel();
        let timeout = Duration::from_secs(7);
        self.0.edits.lock().unwrap().push(EditRequest {
            key,
            edit,
            reply,
            deadline: Instant::now() + timeout,
        });
        result
            .recv_timeout(timeout)
            .map_err(|_| "PC が応答しませんでした".to_owned())?
    }

    pub fn edit_mcp_archive(&self, key: ThreadKey, own_thread: bool) -> Result<(), String> {
        let (reply, result) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(30);
        self.0.edits.lock().unwrap().push(EditRequest {
            key,
            edit: Edit::McpArchive { own_thread },
            reply,
            deadline,
        });
        result.recv_timeout(Duration::from_secs(30))
            .map_err(|_| "PC が応答しませんでした".to_owned())?
    }

    pub fn apply_edits(
        &self,
        mut apply: impl FnMut(ThreadKey, Edit, EditReply) -> Result<(), String>,
    ) -> bool {
        let edits = std::mem::take(&mut *self.0.edits.lock().unwrap());
        let mut changed = false;
        for EditRequest {
            key,
            edit,
            deadline,
            reply,
        } in edits
        {
            if Instant::now() < deadline {
                let deferred = matches!(&edit, Edit::McpArchive { .. });
                let result = apply(key, edit, EditReply { deadline, reply: reply.clone() });
                changed |= result.is_ok();
                if !deferred || result.is_err() {
                    let _ = reply.send(result);
                }
            }
        }
        changed
    }
}

/// スレッドの ID、読み終わりのターン番号、件数から、その範囲の会話と全体のターン数を返す。
pub type ReadHistory = Arc<dyn Fn(&str, Option<u64>, usize) -> Option<(Session, usize)> + Send + Sync>;

pub struct ProjectBoardThreads {
    pub coordinator: Option<(ThreadKey, Option<ThreadKey>)>,
    pub tasks: BTreeMap<
        hisyocode_core::project::work_split::UuidString,
        (Option<hisyocode_core::agent::ThreadId>, hisyocode_core::agent_projects::tasks::TaskActivity),
    >,
}

pub struct SidebarSnapshot {
    /// Includes the rows of closed sections. `response` leaves those out until the client opens them.
    pub sections: Vec<SidebarSection>,
    pub host_pins: bool,
    pub collapsed_sections: BTreeSet<String>,
    /// Group headings in desktop order, including groups whose only rows are host pins.
    pub groups: Vec<SidebarGroup>,
    pub projects: Vec<LaunchProject>,
    pub project_boards: BTreeMap<hisyocode_core::project::work_split::UuidString, ProjectBoardThreads>,
    pub sessions: Arc<Vec<Session>>,
    /// Conversation keys in the sidebar layout before sections are collapsed.
    pub thread_keys: BTreeSet<ThreadKey>,
    pub history: Option<ReadHistory>,
}

pub struct SidebarGroup {
    pub id: String,
    pub name: String,
    pub open: bool,
}

impl SidebarSnapshot {
    pub(crate) fn thread(&self, key: &str, thread_id: Option<&str>) -> Option<&SidebarThread> {
        self.sections
            .iter()
            .flat_map(|section| &section.threads)
            .find(|row| {
                if key.is_empty() {
                    thread_id == Some(row.thread_id.as_str())
                } else {
                    row.key.0 == key
                }
            })
    }

    /// The session shown for a conversation, whether its row or only its parent is in the list.
    pub(crate) fn session(&self, key: &str, thread_id: Option<&str>) -> Option<&Session> {
        match self.thread(key, thread_id) {
            Some(row) => self.sessions.iter().find(|session| row.key == ThreadKey::of(session)),
            None => self.collapsed_session(key, thread_id),
        }
    }

    pub(crate) fn collapsed_session(&self, key: &str, thread_id: Option<&str>) -> Option<&Session> {
        self.sessions.iter().find(|session| {
            let session_key = ThreadKey::of(session);
            (if key.is_empty() { thread_id == Some(session.id.0.as_str()) } else { session_key.0 == key })
                && self.thread_keys.contains(&session_key)
        })
    }

    pub(crate) fn response(&self, now: u64, meta: &MetaStore, opened: &[String]) -> serde_json::Value {
        let closed = |id: &str| !opened.iter().any(|open| open == id)
            && (self.collapsed_sections.contains(id) || self.groups.iter().any(|group| group.id == id && !group.open));
        let mut sections = self.sections.clone();
        let sessions: HashMap<_, _> = self.sessions.iter().map(|session| (ThreadKey::of(session), session)).collect();
        let mut moved = Vec::new();
        let mut removed_from_groups = HashMap::<String, u64>::new();
        for section in &mut sections {
            let source = section_kind(&section.id);
            let mut rows = std::mem::take(&mut section.threads).into_iter().peekable();
            while let Some(mut parent) = rows.next() {
                let saved = meta.threads.get(&parent.key);
                let placement = sessions.get(&parent.key).map_or_else(
                    || saved.map_or(Placement::Active, |saved| threads::effective_placement(saved, now)),
                    |session| threads::resolved(session, saved, now),
                );
                parent.pin = if parent.depth == 0 && parent.active
                    && matches!(source, "pinned" | "active" | "working" | "settled")
                    && placement == Placement::Active
                {
                    saved.and_then(|saved| saved.pin)
                } else {
                    None
                };
                let (group, kind) = if parent.pin.is_some() {
                    let origin = parent.origin_group.clone();
                    let host_pin = self.host_pins && !origin.as_deref().is_some_and(|group| group.starts_with("agent-project:"));
                    (if host_pin { None } else { origin }, "pinned")
                } else if source == "pinned" {
                    let origin = parent.origin_group.clone();
                    match placement {
                        Placement::Deleted { .. } => {
                            let unread = u64::from(parent.unread) + parent.unread_children;
                            while rows.next_if(|row| row.depth > 0).is_some() {}
                            section.unread_count = section.unread_count.saturating_sub(unread);
                            if let Some(group) = &section.group {
                                *removed_from_groups.entry(group.clone()).or_default() += unread;
                            }
                            continue;
                        }
                        Placement::Archived { .. } => (None, "archive"),
                        Placement::Settled { .. } if origin.as_deref().is_some_and(|group| group.starts_with("agent-project:")) => (origin, "settled"),
                        Placement::Settled { .. } => (None, "done"),
                        Placement::Snoozed { .. } if !origin.as_deref().is_some_and(|group| group.starts_with("workspace:") || group.starts_with("agent-project:")) => (origin, "snoozed"),
                        _ => (origin, parent.origin_kind),
                    }
                } else {
                    (section.group.clone(), source)
                };
                let mut block = vec![parent];
                while let Some(mut child) = rows.next_if(|row| row.depth > 0) {
                    child.pin = None;
                    block.push(child);
                }
                if kind == source && group == section.group {
                    section.threads.extend(block);
                } else {
                    let unread = u64::from(block[0].unread) + block[0].unread_children;
                    section.unread_count = section.unread_count.saturating_sub(unread);
                    let changed_group = group != section.group;
                    if changed_group {
                        if let Some(source_group) = &section.group {
                            *removed_from_groups.entry(source_group.clone()).or_default() += unread;
                        }
                    }
                    moved.push((group, kind.to_owned(), block, unread, changed_group));
                }
            }
        }
        for section in &mut sections {
            if let Some(unread) = removed_from_groups.get(&section.id) {
                section.unread_count = section.unread_count.saturating_sub(*unread);
            }
        }
        for (group, kind, block, unread, changed_group) in moved {
            if let Some(group) = &group {
                if let Some(rank) = self.groups.iter().position(|entry| entry.id == *group) {
                    let heading = &self.groups[rank];
                    let index = sections.iter().position(|section| section.id == *group).unwrap_or_else(|| {
                        let index = sections.iter().position(|section| {
                            matches!(section.id.as_str(), "done" | "archive")
                                || self.groups[rank + 1..].iter().any(|entry| entry.id == section.id)
                        }).unwrap_or(sections.len());
                        sections.insert(index, SidebarSection {
                            id: group.clone(), name: heading.name.clone(),
                            group: None, unread_count: 0, collapsed: false, threads: Vec::new(),
                        });
                        index
                    });
                    if changed_group {
                        sections[index].unread_count += unread;
                    }
                }
            }
            let index = match sections.iter().position(|section| section.group == group && section_kind(&section.id) == kind) {
                Some(index) => index,
                None => {
                    let index = if let Some(group) = &group {
                        sections.iter().rposition(|section| section.id == *group
                            || (section.group.as_ref() == Some(group)
                                && section_order(section_kind(&section.id), Some(group)) < section_order(&kind, Some(group))))
                            .map_or(sections.len(), |index| index + 1)
                    } else if kind == "pinned" && self.host_pins {
                        sections.iter().take_while(|section| section.id.starts_with("agent-project:")).count()
                    } else {
                        sections.iter().position(|section| section.group.is_none()
                            && section_order(section_kind(&section.id), None) > section_order(&kind, None))
                            .unwrap_or(sections.len())
                    };
                    let id = match &group {
                        Some(group) => format!("{group}/{kind}"),
                        None if kind == "pinned" && self.host_pins => "host/pinned".into(),
                        None => kind.clone(),
                    };
                    let name = match kind.as_str() {
                        "pinned" if group.is_none() => "ピン留め",
                        "pinned" => "ピン",
                        "working" => "実行中",
                        "settled" => "返答あり",
                        "snoozed" => "スヌーズ",
                        "done" => "完了",
                        "archive" => "アーカイブ",
                        _ => "要対応",
                    };
                    sections.insert(index, SidebarSection {
                        id, name: name.into(), group, unread_count: 0, collapsed: false, threads: Vec::new(),
                    });
                    index
                }
            };
            sections[index].unread_count += unread;
            sections[index].threads.extend(block);
        }
        let folded: BTreeSet<_> = sections.iter().filter_map(|section| section.group.clone())
            .filter(|group| closed(group)).collect();
        sections.retain_mut(|section| {
            if section.group.as_ref().is_some_and(|group| folded.contains(group)) {
                return false;
            }
            if section_kind(&section.id) == "pinned" {
                if section.threads.is_empty() {
                    return self.collapsed_sections.contains(&section.id)
                        || self.sections.iter().any(|original| original.id == section.id && original.threads.is_empty());
                }
                let mut blocks = Vec::<Vec<SidebarThread>>::new();
                for row in std::mem::take(&mut section.threads) {
                    if row.depth == 0 || blocks.is_empty() {
                        blocks.push(Vec::new());
                    }
                    blocks.last_mut().unwrap().push(row);
                }
                blocks.sort_by(|a, b| (a[0].pin, &a[0].key).cmp(&(b[0].pin, &b[0].key)));
                section.threads = blocks.into_iter().flatten().collect();
            }
            section.collapsed = folded.contains(&section.id) || (closed(&section.id) && !section.threads.is_empty());
            if section.collapsed {
                section.threads.clear();
            }
            for row in &mut section.threads {
                row.sleeping = row.sleeping_since.map(|since| hisyocode_core::session::tool_view::sleeping_text(since, now));
                // The turn clock keeps running while the agent sleeps, so show only the pause.
                row.elapsed = row.started_at.filter(|_| row.sleeping_since.is_none())
                    .map(|start| hisyocode_core::session::tool_view::elapsed_text(start, now));
                row.completed_ago = row.completed_at.map(|at| hisyocode_core::session::relative_time(at, now));
            }
            true
        });
        serde_json::json!({ "sections": sections, "projects": self.projects })
    }
}

fn section_kind(id: &str) -> &str {
    id.rsplit_once('/').map_or(id, |(_, kind)| kind)
}

fn section_order(kind: &str, group: Option<&str>) -> usize {
    let order = if group.is_some_and(|group| group.starts_with("workspace:") || group.starts_with("agent-project:")) {
        ["coordinator", "pinned", "working", "active", "settled", "snoozed", "done", "archive"]
    } else {
        ["coordinator", "pinned", "active", "working", "settled", "snoozed", "done", "archive"]
    };
    order.iter().position(|status| *status == kind).unwrap_or(2)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarSection {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    pub unread_count: u64,
    /// Closed on the desktop. The client can open it by naming the section in its next request.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    pub threads: Vec<SidebarThread>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarThread {
    pub key: ThreadKey,
    pub thread_id: String,
    pub title: String,
    pub provider: String,
    pub agent: String,
    pub subtitle: String,
    pub status: &'static str,
    pub status_label: &'static str,
    pub status_hint: Option<String>,
    pub unread: bool,
    #[serde(skip)]
    pub unread_children: u64,
    pub pin: Option<u32>,
    #[serde(skip)]
    pub active: bool,
    #[serde(skip)]
    pub origin_group: Option<String>,
    #[serde(skip)]
    pub origin_kind: &'static str,
    pub depth: usize,
    /// 子がある行だけに入る、開閉の既定。閉じた子の行も続けて渡す。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children_open: Option<bool>,
    #[serde(skip)]
    pub started_at: Option<u64>,
    pub elapsed: Option<String>,
    #[serde(skip)]
    pub sleeping_since: Option<u64>,
    pub sleeping: Option<String>,
    #[serde(skip)]
    pub completed_at: Option<u64>,
    pub completed_ago: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchProject {
    pub id: String,
    pub name: String,
    pub cwd: PathBuf,
    pub location: Location,
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::threads::ThreadMeta;
    use serde_json::{json, Value};

    fn row(key: &str, status: &'static str, depth: usize, active: bool) -> SidebarThread {
        SidebarThread {
            key: ThreadKey(key.into()), thread_id: key.into(), title: key.into(),
            provider: "codex".into(), agent: "Codex".into(), subtitle: String::new(),
            status, status_label: "", status_hint: None, unread: true, unread_children: 0,
            depth, active, pin: None, children_open: None,
            origin_group: Some("folder:example".into()),
            origin_kind: match status { "running" => "working", "completed" => "settled", _ => "active" },
            started_at: None, completed_at: None,
            elapsed: None, sleeping_since: None, sleeping: None, completed_ago: None,
        }
    }

    fn section(id: &str, group: Option<&str>, threads: Vec<SidebarThread>) -> SidebarSection {
        SidebarSection { id: id.into(), name: id.into(), group: group.map(str::to_owned), unread_count: 99, collapsed: false, threads }
    }

    #[test]
    fn sleeping_row_reports_the_pause_instead_of_the_turn_clock() {
        let now = 41 * 3_600_000;
        let sidebar = SidebarSnapshot {
            sections: vec![section("folder:example/working", None, vec![
                SidebarThread { started_at: Some(0), sleeping_since: Some(now - 47 * 60_000), ..row("asleep", "running", 0, true) },
                SidebarThread { started_at: Some(0), ..row("busy", "running", 0, true) },
            ])],
            host_pins: true, collapsed_sections: BTreeSet::new(), groups: Vec::new(),
            projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: BTreeSet::new(), project_boards: Default::default(), history: None,
        };
        let response = sidebar.response(now, &MetaStore::default(), &[]);
        let threads = &response["sections"][0]["threads"];
        assert_eq!(threads[0]["sleeping"], "スリープ 47 分");
        assert_eq!(threads[0]["elapsed"], Value::Null);
        assert_eq!(threads[1]["sleeping"], Value::Null);
        assert_eq!(threads[1]["elapsed"], "41:00:00");
    }

    #[test]
    fn project_group_keeps_its_name_order_and_pins_with_workspace_grouping_off() {
        let group = "agent-project:example";
        let mut thread = row("project-thread", "running", 0, true);
        thread.origin_group = Some(group.into());
        let sidebar = SidebarSnapshot {
            sections: vec![
                SidebarSection { name: "Release".into(), ..section(group, None, vec![]) },
                section("agent-project:example/working", Some(group), vec![thread]),
                section("folder:example", None, vec![]),
            ],
            host_pins: true,
            collapsed_sections: BTreeSet::new(),
            groups: vec![SidebarGroup { id: group.into(), name: "Release".into(), open: true }],
            projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: BTreeSet::new(), project_boards: Default::default(), history: None,
        };
        let mut meta = MetaStore::default();
        meta.threads.insert(ThreadKey("project-thread".into()), ThreadMeta { pin: Some(1), ..Default::default() });
        let response = sidebar.response(5, &meta, &[]);
        assert_eq!(response["sections"][0]["name"], "Release");
        assert_eq!(response["sections"][1]["group"], group);
        assert_eq!(response["sections"][1]["threads"][0]["key"], "project-thread");
        assert_eq!(response["sections"][2]["group"], group);
        assert_eq!(response["sections"][3]["id"], "folder:example");
    }

    #[test]
    fn cached_host_pin_uses_the_original_folder_in_both_directions() {
        let group = "folder:example";
        let mut sidebar = SidebarSnapshot {
            sections: vec![
                section("host/pinned", None, vec![row("old-pin", "running", 0, true)]),
                section("folder:example", None, vec![]),
                section("folder:example/working", Some(group), vec![row("new-pin", "running", 0, true)]),
            ],
            collapsed_sections: BTreeSet::new(),
            host_pins: true, groups: vec![SidebarGroup { id: group.into(), name: "example".into(), open: true }],
            projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: BTreeSet::new(), project_boards: Default::default(), history: None,
        };
        let mut meta = MetaStore::default();
        meta.pin(ThreadKey("new-pin".into()), 5);
        let response = sidebar.response(5, &meta, &[]);
        let sections = response["sections"].as_array().unwrap();
        assert_eq!(sections[0]["id"], "host/pinned");
        assert_eq!(sections[0]["threads"][0]["key"], "new-pin");
        assert_eq!(sections[1]["id"], group);
        assert_eq!(sections[1]["unreadCount"], 99);
        assert_eq!(sections[2]["id"], "folder:example/working");
        assert_eq!(sections[2]["threads"][0]["key"], "old-pin");

        sidebar.sections.pop();
        sidebar.groups[0].open = false;
        let response = sidebar.response(5, &MetaStore::default(), &[]);
        assert_eq!(response["sections"].as_array().unwrap().len(), 1);
        assert_eq!(response["sections"][0]["id"], group);
        assert_eq!(response["sections"][0]["unreadCount"], 100);

        sidebar.sections.remove(0);
        sidebar.sections.push(section("folder:example/working", Some(group), vec![row("new-pin", "running", 0, true)]));
        sidebar.groups[0].open = true;
        let response = sidebar.response(5, &meta, &[]);
        assert_eq!(response["sections"][0]["id"], "host/pinned");
        assert_eq!(response["sections"][0]["threads"][0]["key"], "new-pin");
        assert_eq!(response["sections"][1]["unreadCount"], 98);
    }

    #[test]
    fn cached_pin_removal_keeps_closed_folder_section_collapsed() {
        let group = "folder:example";
        let working = "folder:example/working";
        for has_working_section in [true, false] {
            let mut sections = vec![
                section("host/pinned", None, vec![SidebarThread {
                    unread_children: 2, ..row("pin", "running", 0, true)
                }]),
                section(group, None, vec![]),
            ];
            if has_working_section {
                sections.push(section(working, Some(group), vec![]));
            }
            let sidebar = SidebarSnapshot {
                sections, host_pins: true, collapsed_sections: BTreeSet::from([working.into()]),
                groups: vec![SidebarGroup { id: group.into(), name: "example".into(), open: true }],
                projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: BTreeSet::new(), project_boards: Default::default(), history: None,
            };
            let response = sidebar.response(5, &MetaStore::default(), &[]);
            let sections = response["sections"].as_array().unwrap();
            assert_eq!(sections.len(), 2);
            assert_eq!(sections[0]["id"], group);
            assert_eq!(sections[0]["unreadCount"], 102);
            assert_eq!(sections[1]["id"], working);
            assert_eq!(sections[1]["unreadCount"], if has_working_section { 102 } else { 3 });
            assert_eq!(sections[1]["threads"], json!([]));
        }
    }

    #[test]
    fn closed_sections_and_folders_send_rows_only_when_opened() {
        let group = "folder:example";
        let active = "folder:example/active";
        let sidebar = SidebarSnapshot {
            sections: vec![
                section(group, None, vec![]),
                section(active, Some(group), vec![row("inside", "attention", 0, false)]),
                section("archive", None, vec![row("old", "completed", 0, false)]),
            ],
            host_pins: true, collapsed_sections: BTreeSet::from([active.into(), "archive".into()]),
            groups: vec![SidebarGroup { id: group.into(), name: "example".into(), open: false }],
            projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: BTreeSet::new(), project_boards: Default::default(), history: None,
        };
        let view = |opened: &[&str]| {
            let opened = opened.iter().map(|id| id.to_string()).collect::<Vec<_>>();
            json!(sidebar.response(5, &MetaStore::default(), &opened)["sections"].as_array().unwrap().iter()
                .map(|section| json!([section["id"], section["collapsed"] == true, section["threads"].as_array().unwrap().len()]))
                .collect::<Vec<_>>())
        };
        assert_eq!(view(&[]), json!([[group, true, 0], ["archive", true, 0]]));
        assert_eq!(view(&["archive"]), json!([[group, true, 0], ["archive", false, 1]]));
        assert_eq!(view(&[group]), json!([[group, false, 0], [active, true, 0], ["archive", true, 0]]));
        assert_eq!(view(&[group, active]), json!([[group, false, 0], [active, false, 1], ["archive", true, 0]]));
    }

    #[test]
    fn cached_pin_sections_move_parent_blocks_and_keep_non_active_rows() {
        let group = Some("folder:example");
        let sidebar = SidebarSnapshot {
            sections: vec![
                section("folder:example", None, vec![]),
                section("folder:example/pinned", group, vec![
                    SidebarThread { unread_children: 1, ..row("running", "running", 0, true) }, row("child", "completed", 1, true),
                    row("completed", "completed", 0, true),
                    SidebarThread { unread_children: 1, ..row("still-pinned", "completed", 0, true) }, row("still-child", "completed", 1, true),
                ]),
                section("folder:example/active", group, vec![
                    SidebarThread { unread_children: 1, ..row("b", "attention", 0, true) }, row("grandchild", "attention", 1, true),
                    row("a", "attention", 0, true), row("fresh-archive", "attention", 0, true),
                    row("hidden", "attention", 0, false),
                ]),
                section("snoozed", None, vec![row("snoozed", "completed", 0, false)]),
                section("done", None, vec![row("done", "completed", 0, false)]),
                section("archive", None, vec![row("archive", "completed", 0, false)]),
            ],
            collapsed_sections: BTreeSet::new(),
            host_pins: false, groups: vec![SidebarGroup { id: "folder:example".into(), name: "example".into(), open: true }],
            projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: BTreeSet::new(), project_boards: Default::default(), history: None,
        };
        let mut meta = MetaStore::default();
        for (key, placement) in [
            ("a", Placement::Active), ("b", Placement::Active), ("still-pinned", Placement::Active),
            ("grandchild", Placement::Active), ("hidden", Placement::Active),
            ("fresh-archive", Placement::Archived { at: 1 }),
            ("snoozed", Placement::Snoozed { until: 10 }),
            ("done", Placement::Settled { at: 1 }),
            ("archive", Placement::Archived { at: 1 }),
        ] {
            meta.threads.insert(ThreadKey(key.into()), ThreadMeta { pin: Some(0), placement, ..Default::default() });
        }
        let response = sidebar.response(5, &meta, &[]);
        let rows = |section: &Value| -> Value {
            json!(section["threads"].as_array().unwrap().iter().map(|row| {
                json!([row["key"], row["depth"], row["pin"]])
            }).collect::<Vec<_>>())
        };
        let sections = response["sections"].as_array().unwrap();
        assert_eq!(sections.iter().map(|section| section["id"].as_str().unwrap()).collect::<Vec<_>>(), [
            "folder:example", "folder:example/pinned", "folder:example/active",
            "folder:example/working", "folder:example/settled", "snoozed", "done", "archive",
        ]);
        assert_eq!(rows(&sections[1]), json!([
            ["a", 0, 0], ["b", 0, 0], ["grandchild", 1, null],
            ["still-pinned", 0, 0], ["still-child", 1, null],
        ]));
        assert_eq!(rows(&sections[2]), json!([["fresh-archive", 0, null], ["hidden", 0, null]]));
        assert_eq!(rows(&sections[3]), json!([["running", 0, null], ["child", 1, null]]));
        assert_eq!(rows(&sections[4]), json!([["completed", 0, null]]));
        for (section, key) in sections[5..].iter().zip(["snoozed", "done", "archive"]) {
            assert_eq!(rows(section), json!([[key, 0, null]]));
        }
        assert_eq!(sections.iter().map(|section| section["unreadCount"].as_u64().unwrap()).collect::<Vec<_>>(),
            [99, 99, 96, 2, 1, 99, 99, 99]);

        meta.unpin(ThreadKey("a".into()), 6);
        meta.unpin(ThreadKey("b".into()), 6);
        meta.unpin(ThreadKey("still-pinned".into()), 6);
        assert!(sidebar.response(6, &meta, &[])["sections"].as_array().unwrap().iter()
            .all(|section| section["id"] != "folder:example/pinned"));
    }
}
