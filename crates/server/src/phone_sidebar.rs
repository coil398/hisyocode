//! The desktop sidebar supplies the order and presentation. The server publishes it to Safari.
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use hisyocode_core::{agent::location::Location, session::{PermissionMode, Session}, threads::ThreadKey};
use serde::Serialize;

#[derive(Clone, Default)]
pub struct PhoneSidebar(Arc<State>);

#[derive(Default)]
struct State {
    snapshot: RwLock<Option<Arc<SidebarSnapshot>>>,
    settings: RwLock<Option<Arc<DesktopSettings>>>,
    edits: Mutex<Vec<EditRequest>>,
}

pub enum Edit {
    Rename(String),
    Archive,
    Permission { provider: String, mode: PermissionMode },
    LastPermission { provider: String, mode: PermissionMode },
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
    pub auth: hisyocode_core::provider_status::AuthState,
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
        let timeout = Duration::from_secs(2);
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

    pub fn apply_edits(
        &self,
        mut apply: impl FnMut(ThreadKey, Edit) -> Result<(), String>,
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
                let result = apply(key, edit);
                changed |= result.is_ok();
                let _ = reply.send(result);
            }
        }
        changed
    }
}

pub type ReadHistory = Arc<dyn Fn(&str, Option<u64>) -> Option<(Session, usize)> + Send + Sync>;

pub struct SidebarSnapshot {
    pub sections: Vec<SidebarSection>,
    pub projects: Vec<LaunchProject>,
    pub sessions: Arc<Vec<Session>>,
    pub history: Option<ReadHistory>,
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

    pub(crate) fn response(&self, now: u64) -> serde_json::Value {
        let mut sections = self.sections.clone();
        for row in sections.iter_mut().flat_map(|section| &mut section.threads) {
            row.elapsed = row
                .started_at
                .map(|start| hisyocode_core::tool_view::elapsed_text(start, now));
            row.completed_ago = row
                .completed_at
                .map(|at| hisyocode_core::session::relative_time(at, now));
        }
        serde_json::json!({ "sections": sections, "projects": self.projects })
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarSection {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    pub unread_count: u64,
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
    pub depth: usize,
    #[serde(skip)]
    pub started_at: Option<u64>,
    pub elapsed: Option<String>,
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
