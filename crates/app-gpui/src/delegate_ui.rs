use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

use gpui::{AnyElement, Context, MouseButton, SharedString, div, prelude::*};
use hisyocode_core::agent::{
    StartParams,
    delegate::{DelegateError, DelegateRequest, Delegated, RemoteDelegation, WorktreeChoice},
};
use hisyocode_core::{dlog, transfer};
use hisyocode_server::agent_rpc::RemoteDirectory;

use super::fanout_ui::Destination;
use super::text_input::{InputField, input_field};
use super::*;
use crate::remote::{RemoteAgent, RemoteStartError};
use crate::ui::{self, ButtonVariant};
use hisyocode_core::session::PermissionMode;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum DelegateField {
    Folder,
    Branch,
    Task,
}

#[derive(Clone)]
struct Target {
    destination: Destination,
    provider: ProviderId,
    model: Option<String>,
}

#[derive(Clone)]
enum DelegationDraft {
    Prefilled(String),
    Taken { text: String, reply: Option<String>, revision: u64, attachment_epoch: u64 },
}

impl DelegationDraft {
    fn restore_on_failure(&self, root: &mut RootView, key: &ThreadKey) -> bool {
        let Self::Taken { text, reply, revision, attachment_epoch } = self else { return false };
        let unedited = root.composer.draft_revision == *revision && root.composer.attachment_epoch == *attachment_epoch;
        (root.displayed_key().as_ref() != Some(key) || unedited) && root.restore_delegation_draft(key, text, reply.as_deref())
    }
}

pub(super) struct DelegateDialog {
    parent: ThreadKey,
    opened: Instant,
    target: Target,
    pub(super) field: DelegateField,
    folder: String,
    folders: Vec<String>,
    branch: String,
    task: String,
    worktree: bool,
    sending: bool,
    error: Option<String>,
    source_draft: Option<DelegationDraft>,
    open_new: bool,
}

impl DelegateDialog {
    pub(super) fn text(&self, field: DelegateField) -> &str {
        match field {
            DelegateField::Folder => &self.folder,
            DelegateField::Branch => &self.branch,
            DelegateField::Task => &self.task,
        }
    }

    pub(super) fn set_text(&mut self, field: DelegateField, text: String) {
        *match field {
            DelegateField::Folder => &mut self.folder,
            DelegateField::Branch => &mut self.branch,
            DelegateField::Task => &mut self.task,
        } = text;
    }
}

struct Parent {
    key: ThreadKey,
    remote: Option<String>,
    location: Location,
    thread: ThreadId,
    session: Session,
    permission: PermissionMode,
    client: Arc<dyn AgentClient>,
    remote_agent: Option<RemoteAgent>,
    remote_live: bool,
}

impl Parent {
    fn cwd(&self) -> Option<&Path> {
        self.session
            .cwd
            .as_deref()
            .filter(|cwd| !cwd.as_os_str().is_empty())
    }

    fn ensure_live(&self, home: &Path) -> Result<(ThreadId, bool), String> {
        if let Some(remote) = &self.remote_agent {
            return if self.remote_live {
                Ok((self.thread.clone(), false))
            } else {
                remote.resume_thread(&self.thread).map(|thread| (thread, true))
            };
        }
        let supervisor = self
            .client
            .supervisor_handle()
            .ok_or("親スレッドを再開できませんでした")?;
        if supervisor
            .status(&self.thread)
            .is_some_and(|status| !status.is_exited())
        {
            return Ok((self.thread.clone(), false));
        }
        LivePanel::resume_session_in(
            self.client.as_ref(),
            home,
            &self.session,
            &Default::default(),
            self.permission.clone(),
        ).map(|thread| (thread, true))
    }
}

fn same_folder(candidates: &[String], source: &Path) -> Option<String> {
    let name = source
        .to_str()?
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()?;
    let mut matches = candidates.iter().filter(|path| {
        path.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            == Some(name)
    });
    let matched = matches.next()?;
    matches.next().is_none().then(|| matched.clone())
}

pub(super) fn child_key(remote: Option<&str>, provider: &ProviderId, thread: &ThreadId) -> ThreadKey {
    if let Some(remote) = remote {
        return ThreadKey(format!("@{remote}:{}", thread.0));
    }
    let prefix = match provider.as_str() {
        "claude" | "codex" | "cursor" | "grok" | "opencode" | "devin" | "deepseek" | "sakana" => provider.0.clone(),
        other => format!("other:{}", other.to_lowercase()),
    };
    ThreadKey(format!("{prefix}/{}", thread.0))
}

fn show_delegate_success(
    root: &mut RootView,
    stopped: bool,
    revision: u64,
    key: &ThreadKey,
    child: &Delegated,
    source_draft: &Option<DelegationDraft>,
) {
    if !stopped && root.selection_revision == revision
        && root.displayed_key().as_ref() == Some(key)
    {
        root.thread_errors.remove(key);
        if matches!(source_draft, Some(DelegationDraft::Prefilled(draft)) if *draft == root.composer.draft) {
            root.composer.set_draft(String::new());
            root.reset_composer_input();
            root.persist_thread_drafts();
        }
        root.fill.note(format!("子スレッドを始めました: {}（{}）", child.child.0,
            child.branch.clone().unwrap_or_else(|| child.cwd.display().to_string())));
    }
}

fn start_cross_pc(
    home: &Path,
    client: &dyn AgentClient,
    remote: Option<&RemoteAgent>,
    permission: PermissionMode,
    req: DelegateRequest,
) -> Result<Delegated, DelegateError> {
    let project = RemoteDirectory {
        cwd: req.cwd,
        location: req.location,
    };
    let supervisor = client.supervisor_handle();
    let local_project = || ProjectDirectory::new(&project.cwd, project.location.clone());
    let tree = match req.worktree {
        Some(choice) => Some(match remote {
            Some(remote) => remote
                .create_worktree(&project, &req.task, choice.branch.as_deref(), None)
                .map_err(|error| match error {
                    RemoteStartError::Rejected(error) => DelegateError::Message(error),
                    RemoteStartError::Uncertain(error) => DelegateError::Uncertain(
                        format!("worktree を作成できたか確認できませんでした（{error}）")
                    ),
                })?,
            None => {
                transfer::create_worktree(home, &local_project()?, &req.task, choice.branch, None)?
            }
        }),
        None => None,
    };
    let cwd = tree
        .as_ref()
        .map_or_else(|| project.cwd.clone(), |tree| tree.cwd.clone());
    let declared = hisyocode_core::mode_filter::declared_for(req.provider.as_str());
    let permission_mode = hisyocode_core::mode_filter::allowed(declared.as_deref())
        .into_iter()
        .find(|mode| *mode == permission)
        .unwrap_or(PermissionMode::Supervised);
    let params = StartParams {
        project: None,
        side_session: false,
        account_profile: if remote.is_none() && req.provider.as_str() == "claude" {
            hisyocode_core::account_profiles::last_claude(home, &project.location)
        } else {
            None
        },
        cwd: cwd.clone(),
        additional_folders: Vec::new(),
        model: req.model,
        permission_mode,
        initial_prompt: Some(req.task),
        resume_native_id: None,
        fork_from_native_id: None,
        service_tier: None,
        effort: None,
        location: project.location.clone(),
    };
    let started = match remote {
        Some(remote) => remote.start_remote_child(&req.provider, params),
        None => supervisor
            .as_ref()
            .ok_or_else(|| RemoteStartError::Rejected("子スレッドを起動できませんでした".into()))
            .and_then(|supervisor| {
                supervisor
                    .start_remote_child(&req.provider, params)
                    .map_err(|error| RemoteStartError::Rejected(error.to_string()))
            }),
    };
    match started {
        Ok(child) => Ok(Delegated {
            child,
            cwd,
            branch: tree.map(|tree| tree.branch),
        }),
        Err(error @ RemoteStartError::Uncertain(_)) => Err(error.into_delegation_error()),
        Err(RemoteStartError::Rejected(mut error)) => {
            if let Some(tree) = tree.filter(|tree| tree.created) {
                let branch = tree.branch_created.then_some(tree.branch.as_str());
                let cleanup = match remote {
                    Some(remote) => remote.cleanup_worktree(&project, &tree.worktree_root, branch),
                    None => local_project().and_then(|project| {
                        transfer::cleanup_worktree(
                            home,
                            supervisor.as_ref(),
                            &project,
                            &tree.worktree_root,
                            branch,
                        )
                    }),
                };
                if let Err(cleanup) = cleanup {
                    error.push_str(&format!("（worktree の後始末にも失敗しました: {cleanup}）"));
                }
            }
            Err(DelegateError::Message(error))
        }
    }
}

const CHILD_REPLY_MISSING: &str = "子スレッドの最初の結果を取得できませんでした";

#[derive(Default)]
struct ReplyWatch {
    reply: delegate::FirstReply,
    saved_only: bool,
}

impl ReplyWatch {
    fn read(
        &mut self,
        child: &dyn AgentClient,
        remote: Option<&RemoteAgent>,
        link: &RemoteDelegation,
        home: &Path,
        label: &str,
        detail: &str,
    ) -> Option<String> {
        if let Ok(window) = child.events_since(&link.child_thread, self.reply.cursor) {
            let last = window.events.last().map(|event| event.seq);
            if !self.saved_only && !window.truncated {
                if let Ok(result) = self.reply.read(window.events) {
                    return result.map(|result| result.message(label, detail));
                }
            }
            self.saved_only = true;
            if let Some(seq) = last {
                self.reply.cursor = seq;
            }
        }
        // Read status before the log so a completion racing with this poll
        // cannot turn an earlier, incomplete log read into a missing reply.
        let running = child.list().ok().and_then(|threads| threads.iter()
            .find(|info| info.thread_id == link.child_thread)
            .map(|info| !info.status.is_exited()));
        let saved = match remote {
            Some(remote) => remote.first_reply(&link.child_thread),
            None => Ok(delegate::saved_first_reply(home, &link.child_thread, child.supervisor_handle().as_ref())),
        };
        match saved {
            Ok(Some(reply)) => Some(reply.message(label, detail)),
            Ok(None) if running == Some(false) => Some(CHILD_REPLY_MISSING.into()),
            _ => None,
        }
    }
}

#[derive(Default)]
struct WatchCancellation {
    cancelled: Arc<AtomicBool>,
    worker: std::sync::OnceLock<std::thread::Thread>,
}

impl WatchCancellation {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

pub(super) struct DelegationWatch {
    parent_key: ThreadKey,
    delivery: Arc<Mutex<()>>,
    cancellation: Arc<WatchCancellation>,
    job: refresh::ThreadJob<Option<String>>,
}

fn watch_reply(
    parent: Arc<dyn AgentClient>,
    remote_parent: Option<RemoteAgent>,
    child: Arc<dyn AgentClient>,
    remote_child: Option<RemoteAgent>,
    link: &RemoteDelegation,
    home: &Path,
    delivery: &Mutex<()>,
    cancellation: &WatchCancellation,
) -> Result<Option<String>, String> {
    let _ = cancellation.worker.set(std::thread::current());
    let started = Instant::now();
    let label = format!(
        "{} / {}",
        link.target_label,
        crate::live::provider_label(&link.provider.0)
    );
    let detail = link.model.as_deref().or(link.branch.as_deref());
    let cwd = link.cwd.to_string_lossy();
    let detail = detail.unwrap_or(&cwd);
    let parent_deleted = || hisyocode_core::threads::MetaStore::load(home).is_ok_and(|store| {
        let deleted = |key| hisyocode_core::threads::is_deleted(store.threads.get(key));
        deleted(&link.parent_key) || (link.parent_remote.is_none()
            && hisyocode_core::event_replay::native_session_id(home, &link.parent_thread.0)
                .and_then(|native| link.parent_key.0.split_once('/').map(|(prefix, _)| ThreadKey(format!("{prefix}/{native}"))))
                .as_ref().is_some_and(deleted))
    });
    let mut reply = ReplyWatch::default();
    let result = loop {
        if cancellation.cancelled() {
            return Ok(None);
        }
        if parent_deleted() {
            break None;
        }
        if let Some(result) = reply.read(child.as_ref(), remote_child.as_ref(), link, home, &label, detail) {
            break Some(result);
        }
        if !cancellation.cancelled() {
            std::thread::park_timeout(Duration::from_secs(1));
        }
    };
    let lease = delegate::remote_delegation_lease(home, &link.child_key)?;
    let mut thread = link.parent_thread.clone();
    let mut resumed = false;
    let (outcome, error) = loop {
        if cancellation.cancelled() {
            return Ok(None);
        }
        let mut attempt = || -> Result<Option<(&'static str, Option<String>)>, String> {
            let Ok(_delivery) = delivery.try_lock() else { return Ok(None) };
            match lease.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            }
            let attempt = (|| {
                if cancellation.cancelled() {
                    return Ok(Some(("cancelled", None)));
                }
                if !delegate::remote_delegations(home)?.iter().any(|saved| {
                    saved.child_key == link.child_key && !saved.delivered
                }) {
                    return Ok(Some(("already_delivered", None)));
                }
                let result = match &result {
                    Some(message) if !parent_deleted() => deliver_reply(
                        parent.as_ref(), remote_parent.as_ref(), link, home,
                        &mut thread, &mut resumed, message, cancellation,
                    ),
                    _ => Some(("parent_deleted", None)),
                };
                if result.is_some() {
                    if let Err(error) = delegate::mark_remote_delegation_delivered(home, &link.child_key) {
                        dlog::err("delegate.reply.save", &error);
                        return Ok(Some(("save_failed", Some(format!("返却状態を保存できませんでした（{error}）")))));
                    }
                }
                Ok(result)
            })();
            let unlocked = lease.unlock().map_err(|error| error.to_string());
            unlocked.and(attempt)
        };
        if let Some(result) = attempt()? {
            break result;
        }
        if !cancellation.cancelled() {
            std::thread::park_timeout(Duration::from_secs(1));
        }
    };
    dlog::kv(
        "delegate.reply",
        &[
            ("parent", &link.parent_thread.0),
            ("child", &link.child_thread.0),
            ("outcome", outcome),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    Ok(error.map(|error| format!("子スレッドの結果を親に返せませんでした（{error}）")))
}

fn deliver_reply(
    parent: &dyn AgentClient,
    remote: Option<&RemoteAgent>,
    link: &RemoteDelegation,
    home: &Path,
    thread: &mut ThreadId,
    resumed: &mut bool,
    message: &str,
    cancellation: &WatchCancellation,
) -> Option<(&'static str, Option<String>)> {
    let threads = parent.list().ok()?;
    if cancellation.cancelled() {
        return None;
    }
    match threads.iter().find(|info| &info.thread_id == thread).map(|info| info.status) {
        Some(SessionStatus::Idle) => {
            let sent = match remote {
                Some(remote) => remote.send_delegate_reply(thread, message),
                None => parent.send(thread, message).map_err(RemoteStartError::Rejected),
            };
            match sent {
                Ok(()) => Some(("sent", None)),
                Err(RemoteStartError::Rejected(error)) => {
                    let lower = error.to_ascii_lowercase();
                    let busy = ["a prompt is already active", "busy", "処理中", "実行中", "停止中"]
                        .iter().any(|text| lower.contains(text));
                    if busy || (remote.is_some() && parent.list().is_err()) {
                        None
                    } else {
                        Some(("send_rejected", Some(error)))
                    }
                }
                Err(RemoteStartError::Uncertain(error)) => Some(("send_uncertain", Some(error))),
            }
        }
        Some(SessionStatus::Exited { .. }) | None if !*resumed => {
            let next = match remote {
                Some(remote) => remote.resume_thread(thread),
                None => resume_local_delegation_parent(parent, home, link),
            };
            match next {
                Ok(next) => {
                    *thread = next;
                    *resumed = true;
                    None
                }
                Err(error) if parent.list().is_err() => {
                    dlog::err("delegate.reply.resume", &error);
                    None
                }
                Err(error) => Some(("resume_failed", Some(error))),
            }
        }
        Some(SessionStatus::Exited { .. }) | None => {
            Some(("parent_exited", Some("親スレッドを再開できませんでした".into())))
        }
        _ => None,
    }
}

fn resume_local_delegation_parent(
    client: &dyn AgentClient,
    home: &Path,
    link: &RemoteDelegation,
) -> Result<ThreadId, String> {
    let supervisor = client.supervisor_handle().ok_or("親スレッドを再開できませんでした")?;
    let session = hisyocode_core::event_replay::replay(home, &link.parent_thread.0)?;
    let permission = supervisor.start_meta_current(&link.parent_thread).map_err(|error| error.to_string())?.map(|(_, params, _)| params.permission_mode)
        .or_else(|| {
            let store = hisyocode_core::threads::MetaStore::load(home).ok()?;
            store.threads.get(&link.parent_key)
                .or_else(|| store.threads.get(&ThreadKey::of(&session)))?.permission_mode.clone()
        }).unwrap_or(PermissionMode::Supervised);
    supervisor.resume_saved(home, link.parent_thread.clone(), &session, permission, &Default::default()).map_err(|error| error.to_string())
}

impl RootView {
    fn delegation_parent(&self) -> Result<Parent, String> {
        let key = self
            .displayed_key()
            .filter(|_| !self.displaying_hermes())
            .ok_or("任せる元のスレッドを選んでください")?;
        self.delegation_parent_for(&key)
    }

    fn delegation_parent_for(&self, key: &ThreadKey) -> Result<Parent, String> {
        let key = key.clone();
        if let Some((remote_id, thread_id)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
            let remote = self.remotes.iter().find(|remote| remote.remote.id == remote_id)
                .ok_or("親スレッドの PC に接続できませんでした")?;
            let thread = &ThreadId(thread_id.to_owned());
            if !remote.connected() {
                return Err("親スレッドの PC に接続できませんでした".into());
            }
            let session = remote
                .session_ref(thread)
                .ok_or("親スレッドの履歴がありません")?;
            let remote_live = remote
                .panel
                .thread_info(&thread.0)
                .is_some_and(|info| !info.status.is_exited());
            let permission = self
                .sidebar
                .store
                .threads
                .get(&key)
                .and_then(|meta| meta.permission_mode.clone())
                .unwrap_or(PermissionMode::Supervised);
            return Ok(Parent {
                key,
                remote: Some(remote.remote.id.clone()),
                location: remote.panel.session_location(&session),
                thread: thread.clone(),
                session: session_list::session_metadata(&session),
                permission,
                client: Arc::new(remote.agent()),
                remote_agent: Some(remote.agent()),
                remote_live,
            });
        }
        let session = self.list.selected_session().filter(|session| ThreadKey::of(session) == key)
            .or_else(|| self.sidebar_session(&key)).ok_or("任せる元のスレッドを選んでください")?;
        let active = self.active_switch_session(session);
        let id = self.active_switch_thread_id(session);
        let thread = self
            .live
            .thread_info(id)
            .map(|info| info.thread_id.clone())
            .unwrap_or_else(|| ThreadId(id.to_owned()));
        let mut metadata = session_list::session_metadata(active);
        if metadata
            .cwd
            .as_ref()
            .is_none_or(|cwd| cwd.as_os_str().is_empty())
            && self.displayed_key().as_ref() == Some(&key)
            && !self.live.cwd.is_empty()
        {
            metadata.cwd = Some(PathBuf::from(&self.live.cwd));
        }
        Ok(Parent {
            key,
            remote: None,
            location: self.live.session_location(active),
            thread,
            session: metadata,
            permission: self.session_permission(active),
            client: self.live.client(),
            remote_agent: None,
            remote_live: false,
        })
    }

    pub(super) fn start_typed_delegation(
        &mut self,
        provider: ProviderId,
        task: String,
        model: Option<String>,
        worktree: Option<WorktreeChoice>,
    ) -> Result<(), String> {
        let parent = self.delegation_parent()?;
        let cwd = parent.cwd().ok_or("フォルダがありません")?.to_owned();
        let destination = Destination {
            remote: parent.remote.clone(),
            location: parent.location.clone(),
        };
        self.launch_delegation(
            parent,
            Target {
                destination,
                provider,
                model,
            },
            cwd,
            task,
            worktree,
            None,
            None,
            false,
        )
    }

    pub(super) fn work_split_destination(&self, parent: &ThreadKey) -> Result<(Destination, String), String> {
        let parent = self.delegation_parent_for(parent)?;
        Ok((Destination { remote: parent.remote, location: parent.location }, parent.session.agent.runtime_name().to_owned()))
    }

    pub(super) fn launch_work_split_step(
        &mut self,
        parent: &ThreadKey,
        ticket: super::work_split_ui::Ticket,
        assignment: hisyocode_core::work_split::Assignment,
        prompt: String,
    ) -> Result<(), String> {
        let parent = self.delegation_parent_for(parent)?;
        let same_pc = assignment.remote == parent.remote;
        let destination = Destination {
            remote: assignment.remote,
            location: if same_pc { parent.location.clone() } else { Location::Native },
        };
        let cwd = match assignment.folder {
            Some(folder) => PathBuf::from(folder),
            None if same_pc => parent.cwd().ok_or("フォルダがありません")?.to_owned(),
            None => {
                let folders = self.folder_candidates(&destination).into_iter().collect::<Vec<_>>();
                parent.cwd().and_then(|source| {
                    folders.iter().find(|folder| Path::new(folder) == source).cloned()
                        .or_else(|| same_folder(&folders, source))
                }).map(PathBuf::from).ok_or("担当のフォルダを入力してください")?
            }
        };
        let target = Target { destination, provider: assignment.provider, model: assignment.model };
        self.launch_delegation_inner(parent, target, cwd, prompt, None, None, None, false, Some(ticket))
    }

    fn launch_delegation(
        &mut self,
        parent: Parent,
        target: Target,
        cwd: PathBuf,
        task: String,
        worktree: Option<WorktreeChoice>,
        source_draft: Option<DelegationDraft>,
        dialog: Option<Instant>,
        open_new: bool,
    ) -> Result<(), String> {
        self.launch_delegation_inner(parent, target, cwd, task, worktree, source_draft, dialog, open_new, None)
    }

    fn launch_delegation_inner(
        &mut self,
        parent: Parent,
        target: Target,
        cwd: PathBuf,
        task: String,
        worktree: Option<WorktreeChoice>,
        source_draft: Option<DelegationDraft>,
        dialog: Option<Instant>,
        open_new: bool,
        split: Option<super::work_split_ui::Ticket>,
    ) -> Result<(), String> {
        let managed = split.is_some();
        let work_split_attempt = split.as_ref().and_then(|ticket| ticket.attempt().cloned());
        let home = self.worktree_home();
        let child_remote = target.destination.remote.clone();
        let stopped_child_remote = child_remote.clone();
        let remote = self.delegation_remote(&target.destination)?;
        let client: Arc<dyn AgentClient> = remote.as_ref().map_or_else(
            || self.live.client(),
            |remote| Arc::new(remote.clone()) as Arc<dyn AgentClient>,
        );
        let location = &target.destination.location;
        let panel = child_remote.as_ref().and_then(|id| self.remotes.iter().find(|panel| panel.remote.id == *id));
        let target_label = panel.map_or_else(|| crate::live::location_label(location), |panel| panel.location_label(location));
        let launch_route = panel.and_then(RemotePanel::connected_route).cloned();
        let same_pc_route = launch_route.clone().filter(|_| parent.remote == child_remote);
        let same_pc_remote = child_remote.clone();
        let key = parent.key.clone();
        let cancellation = Arc::new(AtomicBool::new(false));
        self.delegation_cancellations.entry(key.clone()).or_default().push(cancellation.clone());
        let stop_revision = *self.delegation_stop_revisions.get(&key).unwrap_or(&0);
        let revision = self.selection_revision;
        let inactive: BTreeSet<_> = self.remote_delegations.iter().filter_map(|link| {
            let status = match &link.child_remote {
                Some(id) => self.remotes.iter().find(|panel| panel.connected() && panel.remote.id == *id)
                    .and_then(|panel| panel.panel.thread_info(&link.child_thread.0)).map(|info| info.status),
                None => self.live.supervisor_handle().and_then(|supervisor| supervisor.status(&link.child_thread)),
            };
            status.is_some_and(SessionStatus::is_exited).then(|| link.child_key.clone())
        }).collect();
        let prune_candidates = inactive.clone();
        self.background_transfer(
            "thread.delegate",
            move || {
                if cancellation.load(Ordering::Acquire) {
                    return Err(DelegateError::Message("親スレッドが停止しました".into()));
                }
                let (parent_thread, resumed) = if managed {
                    (parent.thread.clone(), false)
                } else {
                    parent.ensure_live(&home)?
                };
                if cancellation.load(Ordering::Acquire) {
                    if resumed {
                        let _ = parent.client.stop(&parent_thread);
                    }
                    return Err(DelegateError::Message("親スレッドが停止しました".into()));
                }
                dlog::kv(
                    "delegate.start",
                    &[
                        ("parent", &parent_thread.0),
                        ("target", &target_label),
                        ("provider", &target.provider.0),
                        (
                            "worktree",
                            if worktree.is_some() { "true" } else { "false" },
                        ),
                    ],
                );
                let request = DelegateRequest {
                    parent: parent_thread.clone(),
                    provider: target.provider.clone(),
                    task,
                    model: target.model.clone(),
                    location: target.destination.location,
                    cwd,
                    worktree,
                };
                if parent.remote == child_remote && !managed {
                    if cancellation.load(Ordering::Acquire) {
                        return Err(DelegateError::Message("親スレッドが停止しました".into()));
                    }
                    let launched = match client.supervisor_handle() {
                        Some(supervisor) => {
                            delegate::delegate_detailed_in(&home, &supervisor, request)
                        }
                        None => match &remote {
                            Some(remote) => remote.delegate_child(request).map_err(RemoteStartError::into_delegation_error),
                            None => client.delegate(request).map_err(DelegateError::Message),
                        },
                    };
                    return launched.map(|child| (child, None));
                }
                if cancellation.load(Ordering::Acquire) {
                    return Err(DelegateError::Message("親スレッドが停止しました".into()));
                }
                let child = start_cross_pc(
                    &home,
                    client.as_ref(),
                    remote.as_ref(),
                    parent.permission,
                    request,
                )?;
                let link = RemoteDelegation {
                    parent_key: parent.key,
                    parent_remote: parent.remote,
                    parent_thread,
                    child_key: child_key(child_remote.as_deref(), &target.provider, &child.child),
                    child_remote,
                    child_thread: child.child.clone(),
                    target_label,
                    launch_route,
                    provider: target.provider,
                    model: target.model,
                    cwd: child.cwd.clone(),
                    branch: child.branch.clone(),
                    created_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                    delivered: managed,
                    work_split_attempt,
                };
                let saved = delegate::save_remote_delegation(&home, link.clone(), &inactive);
                Ok((child, Some((link, saved))))
            },
            move |root, result| {
                let dialog_matches = root
                    .delegate_dialog
                    .as_ref()
                    .is_some_and(|state| Some(state.opened) == dialog);
                let (child, saved) = match result {
                    Ok(launched) => launched,
                    Err(error) => {
                        let uncertain = matches!(error, DelegateError::Uncertain(_));
                        let message = error.to_string();
                        if let Some(ticket) = split {
                            if uncertain {
                                dlog::kv("work_split.launch", &[("outcome", "uncertain")]);
                                root.work_split_launch_uncertain(&ticket);
                                return Ok(());
                            }
                            return root.finish_work_split_launch(ticket, Err(message));
                        }
                        if let DelegateError::WorktreeSetup(failure) = error {
                            root.last_worktree_setup_failure = Some(failure);
                        }
                        if dialog_matches {
                            if uncertain {
                                root.delegate_dialog.as_mut().unwrap().source_draft = None;
                                root.close_delegate_dialog();
                            } else if let Some(dialog) = &mut root.delegate_dialog {
                                dialog.sending = false;
                                dialog.error = Some(message);
                                return Ok(());
                            }
                        }
                        if !uncertain {
                            if let Some(draft) = source_draft {
                                draft.restore_on_failure(root, &key);
                            }
                        }
                        if uncertain || root.desktop_services {
                            return root.thread_failed(Some(key), message);
                        }
                        return Err(message);
                    }
                };
                if let (Some(remote_id), Some(route)) = (same_pc_remote, same_pc_route) {
                    let child_key = ThreadKey(format!("@{remote_id}:{}", child.child.0));
                    root.record_remote_launch_route(child_key, Some(route));
                }
                let stopped = root.delegation_stop_revisions.get(&key).copied().unwrap_or(0) != stop_revision;
                if stopped && !managed {
                    root.stop_launched_child(stopped_child_remote.clone(), child.child.clone(), key.clone());
                }
                let mut store_error = None;
                let split_child = saved.as_ref().map(|(link, _)| link.child_key.clone());
                if let Some((link, saved)) = saved {
                    let mut link = link;
                    if stopped { link.delivered = true; }
                    let stopped_child = (link.child_remote.clone(), link.child_thread.clone(), link.child_key.clone());
                    match saved {
                        Ok(links) => {
                            // A different launch or watcher may have finished after this write.
                            root.remote_delegations.retain(|existing| {
                                !prune_candidates.contains(&existing.child_key) || !existing.delivered
                                    || links.iter().any(|saved| saved.child_key == existing.child_key)
                            });
                            if !root.remote_delegations.iter().any(|existing| existing.child_key == link.child_key) {
                                root.remote_delegations.push(link);
                            }
                        }
                        Err(error) => {
                            dlog::kv(
                                "delegate.link",
                                &[("child", &link.child_thread.0), ("outcome", "save_failed")],
                            );
                            root.remote_delegations.push(link);
                            store_error = Some(format!(
                                "子スレッドのつながりを保存できませんでした（{error}）"
                            ));
                        }
                    }
                    if stopped {
                        let home = root.worktree_home();
                        let (_, _, delivered_child) = stopped_child;
                        if root.desktop_services {
                            std::thread::spawn(move || { let _ = delegate::mark_remote_delegation_delivered(&home, &delivered_child); });
                        } else { let _ = delegate::mark_remote_delegation_delivered(&home, &delivered_child); }
                    }
                }
                if !stopped { root.drive_delegation_watches(); }
                if dialog_matches {
                    root.delegate_dialog.as_mut().unwrap().source_draft = None;
                    root.close_delegate_dialog();
                }
                if !root.desktop_services {
                    root.live.refresh();
                }
                if let (Some(ticket), Some(child_key)) = (split, split_child) {
                    root.finish_work_split_launch(ticket, Ok(child_key))?;
                } else {
                    show_delegate_success(root, stopped, revision, &key, &child, &source_draft);
                }
                if open_new && root.displayed_key().as_ref() == Some(&key)
                    && root.composer.draft.is_empty() && root.composer.attachments.is_empty()
                    && root.selection_revision == revision
                {
                    root.open_new_thread()?;
                }
                if let Some(error) = store_error {
                    return root.thread_failed(Some(key), error);
                }
                Ok(())
            },
        )
    }

    pub(super) fn drive_delegation_watches(&mut self) -> bool {
        self.remember_live_delegation_ids();
        let mut finished = Vec::new();
        self.delegation_watches.retain(|key, watch| {
            if let Some(result) = watch.job.poll() {
                finished.push((key.clone(), watch.cancellation.cancelled(), result));
                false
            } else {
                true
            }
        });
        let changed = !finished.is_empty();
        for (key, cancelled, result) in finished {
            if cancelled { continue; }
            let Some(link) = self.remote_delegations.iter_mut().find(|link| link.child_key == key) else {
                continue;
            };
            let parent_key = link.parent_key.clone();
            let parent_thread = link.parent_thread.clone();
            let local_parent = link.parent_remote.is_none();
            let error = match result {
                Ok(error) => {
                    link.delivered = true;
                    error
                }
                Err(error) => Some(error),
            };
            if let Some(error) = error {
                let parent_key = if local_parent {
                    self.local_delegation_key(&parent_key, &parent_thread)
                } else {
                    parent_key
                };
                let _ = self.thread_failed(Some(parent_key), error);
            }
        }
        let home = self.worktree_home();
        for link in &self.remote_delegations {
            if link.delivered || self.delegation_watches.contains_key(&link.child_key) {
                continue;
            }
            let connected = |id: &str| self.remotes.iter().find(|panel| panel.connected() && !panel.is_updating() && panel.remote.id == id)
                .map(|panel| panel.agent());
            let remote_parent = match &link.parent_remote {
                Some(id) => match connected(id) { Some(remote) => Some(remote), None => continue },
                None => None,
            };
            let parent: Arc<dyn AgentClient> = match &remote_parent {
                Some(remote) => Arc::new(remote.clone()),
                None => self.live.client(),
            };
            let remote_child = match &link.child_remote {
                Some(id) => match connected(id) { Some(remote) => Some(remote), None => continue },
                None => None,
            };
            let child: Arc<dyn AgentClient> = match &remote_child {
                Some(remote) => Arc::new(remote.clone()),
                None => self.live.client(),
            };
            let delivery_key = link.parent_remote.as_ref().map_or_else(
                || ThreadKey(link.parent_thread.0.clone()),
                |id| ThreadKey(format!("@{id}:{}", link.parent_thread.0)),
            );
            let delivery = self.delegation_watches.values().find(|watch| watch.parent_key == delivery_key)
                .map(|watch| Arc::clone(&watch.delivery)).unwrap_or_default();
            let lock = Arc::clone(&delivery);
            let watched = link.clone();
            let home = home.clone();
            let cancellation = Arc::new(WatchCancellation::default());
            let worker_cancellation = Arc::clone(&cancellation);
            match refresh::ThreadJob::spawn("delegate.reply", move || {
                watch_reply(parent, remote_parent, child, remote_child, &watched, &home, &lock, &worker_cancellation)
            }) {
                Ok(job) => {
                    self.delegation_watches.insert(link.child_key.clone(), DelegationWatch {
                        parent_key: delivery_key, delivery, cancellation, job,
                    });
                }
                Err(error) => dlog::err("delegate.reply.spawn", &error),
            }
        }
        changed
    }

    pub(super) fn cancel_watches_for_remote(&self, id: &str) {
        for link in &self.remote_delegations {
            if link.parent_remote.as_deref() == Some(id) || link.child_remote.as_deref() == Some(id) {
                if let Some(watch) = self.delegation_watches.get(&link.child_key) {
                    watch.cancellation.cancel();
                }
            }
        }
    }

    pub(super) fn suppress_delegation_replies(
        &mut self,
        targets: &BTreeSet<(Option<String>, String)>,
    ) -> Result<(), String> {
        if targets.is_empty() {
            return Ok(());
        }
        let keys: BTreeSet<_> = self.remote_delegations.iter()
            .filter(|link| !link.delivered && (
                targets.contains(&(link.child_remote.clone(), link.child_thread.0.clone()))
                    || targets.contains(&(link.parent_remote.clone(), link.parent_thread.0.clone()))
            ))
            .map(|link| link.child_key.clone()).collect();
        for key in &keys {
            if let Some(watch) = self.delegation_watches.get(key) {
                watch.cancellation.cancel();
            }
        }
        for key in &keys {
            if let Some(link) = self.remote_delegations.iter_mut().find(|link| link.child_key == *key) {
                link.delivered = true;
            }
        }
        let home = self.worktree_home();
        if !self.desktop_services {
            let disk_links = delegate::remote_delegations(&home).unwrap_or_default();
            let keys: BTreeSet<_> = disk_links.iter().filter(|link| !link.delivered && (
                targets.contains(&(link.child_remote.clone(), link.child_thread.0.clone()))
                    || targets.contains(&(link.parent_remote.clone(), link.parent_thread.0.clone()))
            )).map(|link| link.child_key.clone()).collect();
            for key in keys { let _ = delegate::mark_remote_delegation_delivered(&home, &key); }
        } else {
            let targets = targets.clone();
            std::thread::spawn(move || {
                let disk_links = delegate::remote_delegations(&home).unwrap_or_default();
                let keys: BTreeSet<_> = disk_links.iter().filter(|link| !link.delivered && (
                    targets.contains(&(link.child_remote.clone(), link.child_thread.0.clone()))
                        || targets.contains(&(link.parent_remote.clone(), link.parent_thread.0.clone()))
                )).map(|link| link.child_key.clone()).collect();
                for key in keys { let _ = delegate::mark_remote_delegation_delivered(&home, &key); }
            });
        }
        Ok(())
    }

    fn delegation_remote(&self, destination: &Destination) -> Result<Option<RemoteAgent>, String> {
        destination
            .remote
            .as_ref()
            .map(|id| {
                self.remotes
                    .iter()
                    .find(|panel| panel.remote.id == *id && panel.connected())
                    .map(|panel| panel.agent())
                    .ok_or_else(|| "接続先 PC につながりませんでした".into())
            })
            .transpose()
    }

    fn folder_candidates(&self, destination: &Destination) -> BTreeSet<String> {
        let mut folders: BTreeSet<_> = self
            .recent_folders
            .folders(&destination.location, destination.remote.as_deref())
            .iter()
            .cloned()
            .collect();
        folders.extend(
            self.workspaces
                .workspaces
                .iter()
                .filter(|workspace| {
                    workspace.remote == destination.remote
                        && workspace.location == destination.location
                })
                .flat_map(|workspace| workspace.folders().map(str::to_owned)),
        );
        let paths = |panel: &LivePanel, session: &Session| {
            (panel.session_location(session) == destination.location)
                .then(|| session.cwd.as_ref()?.to_str().map(str::to_owned))
                .flatten()
        };
        if let Some(id) = &destination.remote {
            folders.extend(
                self.remotes
                    .iter()
                    .find(|remote| &remote.remote.id == id)
                    .into_iter()
                    .flat_map(|remote| {
                        remote.panel.threads.iter().filter_map(|info| {
                            paths(&remote.panel, remote.session(&info.thread_id)?)
                        })
                    }),
            );
        } else {
            folders.extend(
                self.list
                    .sessions
                    .iter()
                    .filter_map(|session| paths(&self.live, session)),
            );
        }
        folders
    }

    pub(super) fn delegation_composer_draft(&self) -> String {
        if self.composer_answers_question() || self.composer_secret() {
            String::new()
        } else {
            self.composer.draft.clone()
        }
    }

    pub(super) fn open_delegate_dialog(&mut self) -> Result<(), String> {
        let parent = self.delegation_parent()?;
        let destination = Destination {
            remote: parent.remote.clone(),
            location: parent.location.clone(),
        };
        let providers = self.fanout_providers(&destination);
        let preferred = parent.session.agent.runtime_name();
        let provider = providers
            .iter()
            .find(|id| *id == preferred)
            .cloned()
            .or_else(|| providers.into_iter().next())
            .unwrap_or_else(|| preferred.to_string());
        let draft = self.delegation_composer_draft();
        let source = (!draft.is_empty()).then(|| DelegationDraft::Prefilled(draft.clone()));
        self.show_delegate_dialog(
            parent,
            Target {
                destination,
                provider: ProviderId(provider),
                model: None,
            },
            draft,
            source,
            None,
            false,
        )
    }

    fn show_delegate_dialog(
        &mut self,
        parent: Parent,
        target: Target,
        task: String,
        source_draft: Option<DelegationDraft>,
        folders: Option<Vec<String>>,
        open_new: bool,
    ) -> Result<(), String> {
        let at = &target.destination;
        let same_location = parent.remote == at.remote && parent.location == at.location;
        let folder = if same_location {
            parent
                .cwd()
                .map(|cwd| cwd.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let already_loaded = folders.is_some();
        if self.delegate_dialog.is_some() {
            self.close_delegate_dialog();
        }
        self.leave_fullscreen_terminal();
        self.focus_composer();
        self.palette.close();
        self.delegate_dialog = Some(DelegateDialog {
            parent: parent.key,
            opened: Instant::now(),
            target,
            field: if folder.is_empty() {
                DelegateField::Folder
            } else {
                DelegateField::Task
            },
            folder,
            folders: folders.unwrap_or_default(),
            branch: String::new(),
            task,
            worktree: false,
            sending: false,
            error: None,
            source_draft,
            open_new,
        });
        if already_loaded {
            Ok(())
        } else {
            self.fetch_delegate_folders()
        }
    }

    fn fetch_delegate_folders(&mut self) -> Result<(), String> {
        let dialog = self
            .delegate_dialog
            .as_ref()
            .ok_or("依頼の画面がありません")?;
        let opened = dialog.opened;
        let at = dialog.target.destination.clone();
        let remote = self.delegation_remote(&at)?;
        let known = self.folder_candidates(&at);
        let source = self.delegation_parent()?.cwd().map(Path::to_owned);
        self.background_transfer(
            "delegate.folders",
            move || load_folders(remote.as_ref(), &at, known),
            move |root, (folders, error)| {
                if let Some(dialog) = root
                    .delegate_dialog
                    .as_mut()
                    .filter(|dialog| dialog.opened == opened)
                {
                    if dialog.folder.is_empty() {
                        dialog.folder = source
                            .as_deref()
                            .and_then(|path| same_folder(&folders, path))
                            .unwrap_or_default();
                    }
                    dialog.folders = folders;
                    dialog.error = error;
                }
                Ok(())
            },
        )
    }

    fn select_delegate_destination(&mut self, destination: Destination) -> Result<(), String> {
        let parent = self.delegation_parent()?;
        let providers = self.fanout_providers(&destination);
        let Some(dialog) = self
            .delegate_dialog
            .as_mut()
            .filter(|dialog| !dialog.sending)
        else {
            return Ok(());
        };
        if dialog.target.destination == destination {
            return Ok(());
        }
        let same_location =
            parent.remote == destination.remote && parent.location == destination.location;
        dialog.folder = if same_location {
            parent
                .cwd()
                .map(|cwd| cwd.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        dialog.folders.clear();
        dialog.error = None;
        dialog.opened = Instant::now();
        dialog.target.destination = destination;
        dialog.target.model = None;
        if !providers.contains(&dialog.target.provider.0) {
            dialog.target.provider = ProviderId(providers.into_iter().next().unwrap_or_default());
        }
        if dialog.folder.is_empty() {
            dialog.field = DelegateField::Folder;
        }
        self.fetch_delegate_folders()
    }

    pub(super) fn close_delegate_dialog(&mut self) {
        if let Some(dialog) = self.delegate_dialog.take() {
            if !dialog.sending {
                if let Some(DelegationDraft::Taken { text: draft, reply, .. }) = dialog.source_draft {
                    if !self.restore_delegation_draft(&dialog.parent, &draft, reply.as_deref()) {
                        let mut stashes = self.composer.take_prompt_stashes();
                        let mut composer = Composer::default();
                        composer.reply = reply;
                        composer.draft = draft;
                        let quoted = composer.prompt_text();
                        stashes.insert(0, PromptStash { draft: quoted, attachments: Vec::new() });
                        self.composer.set_prompt_stashes(stashes);
                        self.persist_thread_drafts();
                        self.fill.note("依頼文を入力の退避に保存しました");
                    }
                }
            }
        }
        for field in [
            DelegateField::Folder,
            DelegateField::Branch,
            DelegateField::Task,
        ] {
            self.reset_child_text_input(InputField::Delegate(field));
        }
        self.focus_composer();
    }

    pub(super) fn close_delegate_on_selection(&mut self, key: &ThreadKey) {
        if self
            .delegate_dialog
            .as_ref()
            .is_some_and(|dialog| &dialog.parent != key)
        {
            self.close_delegate_dialog();
        }
    }

    fn confirm_delegation(&mut self) -> Result<(), String> {
        let parent = self.delegation_parent()?;
        let Some(dialog) = self.delegate_dialog.as_mut() else {
            return Ok(());
        };
        if dialog.sending || dialog.parent != parent.key {
            return Ok(());
        }
        if dialog.folder.trim().is_empty()
            || dialog.task.trim().is_empty()
            || dialog.target.provider.0.is_empty()
        {
            dialog.error = Some("フォルダ、AI、依頼内容を入力してください".into());
            return Ok(());
        }
        let target = dialog.target.clone();
        let cwd = PathBuf::from(dialog.folder.trim());
        let task = dialog.task.trim().to_owned();
        let worktree = dialog.worktree.then(|| WorktreeChoice {
            branch: (!dialog.branch.trim().is_empty()).then(|| dialog.branch.trim().to_owned()),
        });
        let draft = dialog.source_draft.clone();
        let opened = dialog.opened;
        let open_new = dialog.open_new;
        if matches!(draft, Some(DelegationDraft::Taken { .. })) && !self.composer.attachments.is_empty() {
            dialog.error = Some("添付ファイルを外してから、子スレッドに任せてください".into());
            return Ok(());
        }
        dialog.sending = true;
        dialog.error = None;
        if let Err(error) =
            self.launch_delegation(parent, target, cwd, task, worktree, draft, Some(opened), open_new)
        {
            if let Some(dialog) = &mut self.delegate_dialog {
                dialog.sending = false;
                dialog.error = Some(error);
            }
        }
        Ok(())
    }

    pub(super) fn delegate_dialog_key(&mut self, stroke: &str) -> Result<(), String> {
        match stroke {
            "escape" => self.close_delegate_dialog(),
            "cmd-enter" | "ctrl-enter" => return self.confirm_delegation(),
            "tab" | "shift-tab" => {
                if let Some(dialog) = &mut self.delegate_dialog {
                    let fields = [
                        DelegateField::Folder,
                        DelegateField::Branch,
                        DelegateField::Task,
                    ];
                    let fields: Vec<_> = fields
                        .into_iter()
                        .filter(|field| *field != DelegateField::Branch || dialog.worktree)
                        .collect();
                    let index = fields
                        .iter()
                        .position(|field| field == &dialog.field)
                        .unwrap_or(0);
                    let step = if stroke == "tab" { 1 } else { fields.len() - 1 };
                    dialog.field = fields[(index + step) % fields.len()];
                }
            }
            "enter" | "shift-enter"
                if self.delegate_dialog.as_ref().is_some_and(|dialog| {
                    dialog.field == DelegateField::Task && !dialog.sending
                }) =>
            {
                self.insert_input(InputField::Delegate(DelegateField::Task), "\n");
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn delegate_models_needed(&self, remote: &str) -> bool {
        self.delegate_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.target.destination.remote.as_deref() == Some(remote))
            || (self.displayed_key().is_some()
                && !self.displaying_hermes()
                && self.composer.draft.starts_with('@'))
    }
}

fn load_folders(
    remote: Option<&RemoteAgent>,
    destination: &Destination,
    mut known: BTreeSet<String>,
) -> (Vec<String>, Option<String>) {
    let error = if let Some(remote) = remote {
        match remote.folders(&destination.location, None) {
            Ok(Some(listing)) => {
                known.insert(listing.path);
                known.extend(listing.rows.into_iter().map(|row| row.path));
                None
            }
            Ok(None) => None,
            Err(error) => Some(format!("接続先のフォルダを読み込めませんでした（{error}）")),
        }
    } else {
        None
    };
    (known.into_iter().collect(), error)
}

fn split_mention(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('@')?;
    let end = text.find(char::is_whitespace)?;
    let (token, task) = text.split_at(end);
    let task = task.trim();
    (!token.is_empty() && !task.is_empty() && !token.contains(['/', '\\'])).then_some((token, task))
}

impl RootView {
    fn delegation_tokens(&self) -> BTreeMap<String, Option<Target>> {
        let mut tokens = BTreeMap::new();
        if self.displayed_key().is_none()
            || self.displaying_hermes()
            || self.composer_answers_question()
            || self.queue_editing.is_some()
        {
            return tokens;
        }
        let location = if self.remote_selected.is_none() {
            self.composer_location()
        } else {
            Location::Native
        };
        let mut places = vec![(
            String::new(),
            Destination {
                location,
                remote: None,
            },
        )];
        let pc_token = |name: &str| {
            name.split_whitespace()
                .collect::<Vec<_>>()
                .join("-")
                .to_lowercase()
        };
        for panel in self.remotes.iter().filter(|panel| panel.connected()) {
            let remote = Some(panel.remote.id.clone());
            let destination = Destination {
                location: Location::Native,
                remote,
            };
            let name = pc_token(&panel.remote.name);
            if !name.is_empty() && !name.contains([':', '/', '\\']) {
                places.push((format!("{name}:"), destination.clone()));
            }
            let id = panel.remote.id.to_lowercase();
            if id != name {
                places.push((format!("{id}:"), destination));
            }
        }
        for (prefix, destination) in places {
            for provider in self.fanout_providers(&destination) {
                let target = Target {
                    destination: destination.clone(),
                    provider: ProviderId(provider.clone()),
                    model: None,
                };
                // An explicit provider token takes precedence over a model with the same name.
                let name = format!("{prefix}{}", provider.to_lowercase());
                insert_token(&mut tokens, name, target);
            }
        }
        let providers = tokens.clone();
        for (name, target) in providers
            .iter()
            .filter_map(|(name, target)| target.as_ref().map(|target| (name, target)))
        {
            let prefix = name
                .strip_suffix(&target.provider.0.to_lowercase())
                .unwrap_or("");
            if let Some(models) = self
                .fanout_catalog(&target.destination)
                .get(&target.provider.0, &target.destination.location)
            {
                for model in &models.models {
                    if model.id.contains(char::is_whitespace) || model.id.contains(['/', '\\']) {
                        continue;
                    }
                    let name = format!("{prefix}{}", model.id.to_lowercase());
                    if !providers.contains_key(&name) {
                        insert_token(
                            &mut tokens,
                            name,
                            Target {
                                model: Some(model.id.clone()),
                                ..target.clone()
                            },
                        );
                    }
                }
            }
        }
        tokens
    }

    fn delegate_mention_target(&self, token: &str) -> Option<Target> {
        self.delegation_tokens()
            .remove(&token.to_lowercase())
            .flatten()
    }

    fn delegation_path_collision(&self, token: &str) -> bool {
        let Some(cwd) = self.active_cwd() else {
            return false;
        };
        ProjectDirectory::new(&cwd, self.composer_location())
            .ok()
            .and_then(|project| hisyocode_core::project_files::filesystem_root(&project).ok())
            .is_some_and(|root| root.join(token).exists())
    }

    pub(super) fn delegate_mention_items(&self, query: &str) -> Vec<(String, String)> {
        let query = query.to_lowercase();
        self.delegation_tokens()
            .into_iter()
            .filter(|(token, _)| {
                token.starts_with(&query) && !self.indexed_mention_path_exists(token)
            })
            .filter_map(|(token, target)| {
                let target = target?;
                let label = self.fanout_location_label(
                    &target.destination.location,
                    target.destination.remote.as_deref(),
                );
                Some((
                    format!("@{token}"),
                    format!(
                        "子に任せる · {label} / {}",
                        crate::live::provider_label(&target.provider.0)
                    ),
                ))
            })
            .take(8)
            .collect()
    }

    pub(super) fn delegation_mention_notice(&self) -> Option<String> {
        let leading = self.composer.draft.strip_prefix('@')?;
        let token = leading
            .split(char::is_whitespace)
            .next()
            .filter(|token| !token.is_empty())?;
        if token.contains(['/', '\\']) || self.indexed_mention_path_exists(token) {
            return None;
        }
        let target = self.delegate_mention_target(token)?;
        let label = self.fanout_location_label(
            &target.destination.location,
            target.destination.remote.as_deref(),
        );
        let ai = crate::live::provider_label(&target.provider.0);
        let model = target
            .model
            .map_or_else(String::new, |model| format!("（{model}）"));
        Some(format!(
            "{label} · {ai}{model}の子スレッドに任せます。今の会話のモデルは変わりません"
        ))
    }

    pub(super) fn try_mention_delegation(&mut self, open_new: bool) -> Option<Result<(), String>> {
        let (token, task) = split_mention(&self.composer.draft)?;
        let target = self.delegate_mention_target(token)?;
        if self.delegation_path_collision(token)
            || (self.remote_selected.is_some() && self.indexed_mention_path_exists(token))
        {
            return None;
        }
        if !self.composer.attachments.is_empty() {
            return Some(Err("添付ファイルを外してから、子スレッドに任せてください".into()));
        }
        let parent = match self.delegation_parent() {
            Ok(parent) => parent,
            Err(error) => return Some(Err(error)),
        };
        let key = parent.key.clone();
        let draft = self.composer.draft.clone();
        let token = token.to_owned();
        let reply = self.composer.reply.clone();
        let mut quoted_task = self.composer.reply_quote();
        quoted_task.push_str(task);
        if let Err(error) = self.composer.take_sent() {
            return Some(Err(error));
        }
        self.reset_composer_input();
        self.persist_thread_drafts();
        let draft = DelegationDraft::Taken {
            text: draft,
            reply,
            revision: self.composer.draft_revision,
            attachment_epoch: self.composer.attachment_epoch,
        };
        let result = self.route_mention_delegation(parent, target, token, quoted_task, draft.clone(), open_new);
        if result.is_err() {
            draft.restore_on_failure(self, &key);
        }
        Some(result)
    }

    fn route_mention_delegation(
        &mut self,
        parent: Parent,
        target: Target,
        token: String,
        task: String,
        draft: DelegationDraft,
        open_new: bool,
    ) -> Result<(), String> {
        let at = target.destination.clone();
        let same_location = parent.remote == at.remote && parent.location == at.location;
        if same_location && parent.remote_agent.is_none() {
            if let Some(cwd) = parent.cwd().map(Path::to_owned) {
                return self.launch_delegation(parent, target, cwd, task, None, Some(draft), None, open_new);
            }
        }
        let known = self.folder_candidates(&at);
        let remote = self.delegation_remote(&at)?;
        let revision = self.selection_revision;
        let key = parent.key.clone();
        self.background_transfer(
            "delegate.mention",
            move || {
                let mut parent = parent;
                if let Some(source) = &parent.remote_agent {
                    let listing = source.project_files(
                        &parent.thread,
                        &[String::new(), token.clone()],
                        false,
                        true,
                    )?;
                    if parent.cwd().is_none() && !listing.root.is_empty() {
                        parent.session.cwd = Some(listing.root.into());
                    }
                    let mut listings = listing.listings.into_iter();
                    let rows = listings
                        .next()
                        .ok_or("親の作業フォルダを確認できませんでした")??;
                    if rows.iter().any(|row| row.path.eq_ignore_ascii_case(&token))
                        || listings.next().is_some_and(|rows| rows.is_ok())
                    {
                        return Ok((parent, None));
                    }
                }
                let direct = same_location.then(|| parent.cwd().map(Path::to_owned)).flatten();
                let resolved = if let Some(cwd) = direct {
                    (Some(cwd), Vec::new(), None)
                } else {
                    let (folders, error) = load_folders(remote.as_ref(), &at, known);
                    let matched = error
                        .is_none()
                        .then(|| parent.cwd().and_then(|cwd| same_folder(&folders, cwd)))
                        .flatten();
                    (matched.map(PathBuf::from), folders, error)
                };
                Ok((parent, Some(resolved)))
            },
            move |root, resolved: Result<_, String>| {
                let selected = root.selection_revision == revision
                    && root.displayed_key().as_ref() == Some(&key);
                let backup = draft.clone();
                let result = match resolved {
                    Err(error) => Err(error),
                    Ok((parent, Some((Some(cwd), _, _)))) => {
                        root.launch_delegation(parent, target, cwd, task, None, Some(draft), None, open_new)
                    }
                    Ok((parent, Some((None, folders, error)))) if selected => {
                        root.show_delegate_dialog(parent, target, task, Some(draft), Some(folders), open_new)
                            .map(|()| root.delegate_dialog.as_mut().unwrap().error = error)
                    }
                    Ok((_, None)) if selected => {
                        if draft.restore_on_failure(root, &key) {
                            root.send_remote(open_new)
                        } else {
                            Ok(())
                        }
                    }
                    Ok(_) => {
                        draft.restore_on_failure(root, &key);
                        Ok(())
                    }
                };
                if let Err(error) = result {
                    backup.restore_on_failure(root, &key);
                    return root.thread_failed(Some(key), error);
                }
                Ok(())
            },
        )
    }

    pub(super) fn render_delegate_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.delegate_dialog.as_ref()?;
        let theme = Theme::current();
        let row = || div().flex().flex_wrap().items_center().gap_1();
        let button = |id, label: SharedString, selected| {
            ui::compact_button(
                id,
                label,
                ButtonVariant::Secondary,
                selected,
                !dialog.sending,
                theme,
            )
        };
        let field = |field, label, cx: &mut Context<Self>| {
            ui::input_shell(
                SharedString::from(format!("delegate-input-{field:?}")),
                dialog.field == field,
                false,
                theme,
            )
            .px_2()
            .py_1()
            .child(input_field(
                &self.text_input,
                InputField::Delegate(field),
                dialog.text(field),
                label,
                cx,
            ))
        };
        let destinations = self
            .fanout_locations()
            .into_iter()
            .enumerate()
            .map(|(index, destination)| {
                let label = self
                    .fanout_location_label(&destination.location, destination.remote.as_deref());
                let connected = destination.remote.as_ref().is_none_or(|id| {
                    self.remotes.iter().any(|remote| remote.remote.id == *id && remote.connected())
                });
                button(
                    ("delegate-location", index),
                    label.into(),
                    dialog.target.destination == destination,
                )
                .when(connected, |choice| choice.on_click(cx.listener(move |root, _, window, cx| {
                    root.last_error = root.select_delegate_destination(destination.clone()).err();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            })
            .collect::<Vec<_>>();
        let folders = dialog
            .folders
            .iter()
            .enumerate()
            .map(|(index, folder)| {
                let value = folder.clone();
                button(
                    ("delegate-folder", index),
                    value.clone().into(),
                    dialog.folder == value,
                )
                .on_click(cx.listener(move |root, _, window, cx| {
                    if let Some(dialog) = root
                        .delegate_dialog
                        .as_mut()
                        .filter(|dialog| !dialog.sending)
                    {
                        dialog.folder = value.clone();
                        dialog.field = DelegateField::Folder;
                    }
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
            })
            .collect::<Vec<_>>();
        let available = self.fanout_providers(&dialog.target.destination);
        let providers = available
            .iter()
            .enumerate()
            .map(|(index, provider)| {
                let provider = ProviderId(provider.clone());
                button(
                    ("delegate-provider", index),
                    crate::live::provider_label(&provider.0).to_owned().into(),
                    dialog.target.provider == provider,
                )
                .on_click(cx.listener(move |root, _, _, cx| {
                    if let Some(dialog) = root
                        .delegate_dialog
                        .as_mut()
                        .filter(|dialog| !dialog.sending)
                    {
                        dialog.target.provider = provider.clone();
                        dialog.target.model = None;
                    }
                    cx.notify();
                }))
            })
            .collect::<Vec<_>>();
        let models = self.fanout_catalog(&dialog.target.destination).get(
            &dialog.target.provider.0,
            &dialog.target.destination.location,
        );
        let choices = std::iter::once((None, "既定"))
            .chain(models.into_iter().flat_map(|list| {
                list.models
                    .iter()
                    .map(|model| (Some(model.id.clone()), model.display_name()))
            }))
            .enumerate()
            .map(|(index, (model, name))| {
                button(
                    ("delegate-model", index),
                    SharedString::from(name.to_owned()),
                    dialog.target.model == model,
                )
                .on_click(cx.listener(move |root, _, _, cx| {
                    if let Some(dialog) = root
                        .delegate_dialog
                        .as_mut()
                        .filter(|dialog| !dialog.sending)
                    {
                        dialog.target.model = model.clone();
                    }
                    cx.notify();
                }))
            })
            .collect::<Vec<_>>();
        let worktree = [false, true]
            .into_iter()
            .enumerate()
            .map(|(index, worktree)| {
                let label = if worktree {
                    "新しい worktree"
                } else {
                    "同じフォルダ"
                };
                button(
                    ("delegate-worktree", index),
                    label.into(),
                    dialog.worktree == worktree,
                )
                .on_click(cx.listener(move |root, _, _, cx| {
                    if let Some(dialog) = root
                        .delegate_dialog
                        .as_mut()
                        .filter(|dialog| !dialog.sending)
                    {
                        dialog.worktree = worktree;
                        if !worktree && dialog.field == DelegateField::Branch {
                            dialog.field = DelegateField::Task;
                        }
                    }
                    cx.notify();
                }))
            })
            .collect::<Vec<_>>();
        let footer = div()
            .flex()
            .justify_end()
            .gap_2()
            .child(
                ui::compact_button(
                    "delegate-cancel",
                    "キャンセル",
                    ButtonVariant::Secondary,
                    false,
                    true,
                    theme,
                )
                .on_click(cx.listener(|root, _, _, cx| {
                    root.close_delegate_dialog();
                    cx.notify();
                })),
            )
            .child(
                ui::compact_button(
                    "delegate-send",
                    if dialog.sending {
                        "起動中…"
                    } else {
                        "子スレッドに任せる"
                    },
                    ButtonVariant::Primary,
                    false,
                    !dialog.sending && !dialog.target.provider.0.is_empty(),
                    theme,
                )
                .on_click(cx.listener(|root, _, _, cx| {
                    root.last_error = root.confirm_delegation().err();
                    cx.notify();
                })),
            );
        let surface = ui::modal_surface(theme)
            .w(px(640.))
            .max_w_full()
            .max_h_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_size(crate::theme::TEXT_LG)
                    .child("子スレッドに任せる"),
            )
            .child(
                div()
                    .id("delegate-options")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child("実行先")
                    .child(row().children(destinations))
                    .children(self.remotes.iter().filter_map(|remote| {
                        let routes = self.destination_route_buttons(&remote.remote.id, cx)?;
                        Some(div().flex().flex_col().child(remote.remote.name.clone()).child(routes))
                    }))
                    .child("フォルダ")
                    .child(field(DelegateField::Folder, "フォルダのパス", cx))
                    .child(row().children(folders))
                    .child("worktree")
                    .child(row().children(worktree))
                    .when(dialog.worktree, |body| {
                        body.child(field(DelegateField::Branch, "ブランチ名（任意）", cx))
                    })
                    .child("AI")
                    .child(row().children(providers))
                    .child("モデル")
                    .child(row().children(choices))
                    .child("依頼内容")
                    .child(field(DelegateField::Task, "依頼内容を入力", cx))
                    .children(
                        dialog
                            .error
                            .as_ref()
                            .map(|error| ui::error_banner_shell(theme).child(error.clone())),
                    ),
            )
            .child(footer);
        Some(
            div()
                .id("delegate-dialog")
                .debug_selector(|| "delegate-dialog".into())
                .absolute()
                .inset_0()
                .p_4()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::scrim("delegate-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|root, _, _, cx| {
                                root.close_delegate_dialog();
                                cx.notify();
                            }),
                        ),
                )
                .child(surface)
                .into_any_element(),
        )
    }
}

fn insert_token(tokens: &mut BTreeMap<String, Option<Target>>, name: String, target: Target) {
    tokens
        .entry(name)
        .and_modify(|existing| {
            if existing.as_ref().is_some_and(|old| {
                old.destination != target.destination
                    || old.provider != target.provider
                    || old.model != target.model
            }) {
                *existing = None;
            }
        })
        .or_insert(Some(target));
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, TurnOutcome, FakeAdapter, FakeScript, RunStatus, Supervisor, ThreadEvent};
    use hisyocode_server::{Loopback, RpcRequest, RpcResponse, backend::MemoryBackend};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn receive_replies(
        events: &mpsc::Receiver<ThreadEvent>, parent: &ThreadId, matches: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        let mut replies = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        while replies.len() < 2 {
            let event = events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = event.event {
                if event.thread_id == *parent && matches(&text) {
                    replies.push(text);
                }
            }
        }
        replies
    }

    struct TestPeer {
        remote: Remote,
        stop: mpsc::Sender<()>,
        server: std::thread::JoinHandle<Vec<String>>,
    }

    impl TestPeer {
        fn finish(self) -> Vec<String> {
            drop(self.stop);
            self.server.join().unwrap()
        }
    }

    fn test_peer(
        id: &str,
        name: &str,
        sup: &Supervisor,
        mut rpc_override: impl FnMut(&RpcRequest) -> Option<RpcResponse> + Send + 'static,
    ) -> TestPeer {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = mpsc::channel::<()>();
        listener.set_nonblocking(true).unwrap();
        let backend = sup.handle();
        let server = std::thread::spawn(move || {
            let mut rpc = Loopback::new(MemoryBackend::with_supervisor(backend));
            let mut methods = Vec::new();
            while matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut length = 0;
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                    if let Some((header, value)) = line.split_once(':') {
                        if header.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                use hisyocode_server::link_identity::{Challenge, PATH};
                if request_line.starts_with(&format!("POST {PATH} ")) {
                    let challenge: Challenge = serde_json::from_slice(&body).unwrap();
                    let link = hisyocode_core::links::Link {
                        id: "test".into(), name: "Test".into(), created_ms: 0,
                        // SHA-256 digest of the fixture's link token.
                        digest: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
                    };
                    let body = serde_json::to_vec(&challenge.prove(&[link]).unwrap()).unwrap();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                    stream.write_all(&body).unwrap();
                    continue;
                }
                let request: RpcRequest = serde_json::from_slice(&body).unwrap();
                methods.push(request.method.clone());
                let reply = rpc_override(&request).unwrap_or_else(|| rpc.call(request));
                let body = serde_json::to_vec(&reply).unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(&body).unwrap();
            }
            methods
        });
        TestPeer { remote: Remote { id: id.into(), name: name.into(), origin, token: "test".into(), routes: Vec::new() }, stop, server }
    }

    #[test]
    fn remote_same_pc_delegation_records_the_route_used_at_launch() {
        use hisyocode_core::links::Route;
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let (source, parent, _) = parent_fixture(home.path());
        let supervisor = source.live.supervisor_handle().unwrap();
        let peer = test_peer("lab", "Lab", &supervisor, |request| {
            (request.method == "agent.delegate").then(|| RpcResponse {
                id: request.id.clone(), error: None,
                body: Some(json!({"threadId": "same-pc-child", "cwd": "/project", "branch": null})),
            })
        });
        let mut root = RootView::with_sessions(Vec::new());
        root.set_remotes(vec![peer.remote.clone()]);
        refresh_peer(&mut root.remotes[0], 1_000);
        let expected = root.remotes[0].connected_route().unwrap().clone();
        root.select_remote("lab".into(), parent);
        let parent = root.delegation_parent().unwrap();
        root.desktop_services = true;
        root.launch_delegation(
            parent,
            Target { destination: Destination { remote: Some("lab".into()), location: Location::Native },
                provider: ProviderId("codex".into()), model: None },
            "/project".into(), "delegate".into(), None, None, None, false,
        ).unwrap();

        let key = ThreadKey("@lab:same-pc-child".into());
        let new_route = Route::direct("http://100.64.0.5:17475".into());
        root.remotes[0].switch_route(new_route.clone());
        root.remotes[0].state = crate::remote::RemoteState::Connected;
        assert_eq!(root.remotes[0].connected_route(), Some(&new_route));
        finish_delegate_job(&mut root, "thread.delegate");
        assert_eq!(root.remote_launch_route(&key), Some(&expected));
        root.sidebar.store.save(home.path()).unwrap();
        let stored = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(stored.threads[&key].launch_route, Some(expected));
        assert!(peer.finish().iter().any(|method| method == "agent.delegate"));
    }

    #[test]
    fn remote_failover_switches_live_routes_and_updates_work_destination() {
        use hisyocode_core::links::{Route, UrlRouteKind};
        use hisyocode_core::ui_prefs::UiLanguage;
        let supervisor = Supervisor::new(vec![]);
        let lan_peer = test_peer("lab", "Lab", &supervisor, |_| None);
        let tailnet_peer = test_peer("lab", "Lab", &supervisor, |_| None);
        let unavailable = Route::direct("http://127.0.0.1:0".into());
        let lan = Route::direct(lan_peer.remote.origin.clone());
        let tailnet = Route::Url { kind: UrlRouteKind::Tailnet, origin: tailnet_peer.remote.origin.clone() };
        let mut remote = lan_peer.remote.clone();
        remote.routes = vec![unavailable, lan.clone(), tailnet.clone()];
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.language = UiLanguage::En;
        root.set_remotes(vec![remote]);

        let poll = |root: &mut RootView, now| {
            let panel = &mut root.remotes[0];
            let poll = panel.begin_poll(now, false).unwrap();
            let generation = poll.generation;
            let mut result = poll.fetch();
            panel.restore_sidebar_changes(&mut result);
            assert!(panel.finish_poll(generation, result.snapshot, now, false));
        };
        poll(&mut root, 0);
        assert_eq!(root.fanout_location_label(&Location::Native, Some("lab")), "Lab · Reconnecting");
        assert!(root.fanout_locations().iter().any(|choice| choice.remote.as_deref() == Some("lab")));
        poll(&mut root, 1);
        assert_eq!(root.remotes[0].connected_route(), Some(&lan));
        assert_eq!(root.remotes[0].destination_label(&Location::Native, UiLanguage::En),
            format!("Lab · Connected · LAN · {}", lan.destination()));
        let pending = root.remotes[0].begin_poll(1_001, false).unwrap();
        root.remotes[0].switch_route(tailnet.clone());
        assert_eq!(root.remotes[0].connected_route(), Some(&lan));
        let generation = pending.generation;
        root.remotes[0].finish_poll(generation, pending.fetch().snapshot, 1_001, false);
        poll(&mut root, 1_002);
        assert_eq!(root.remotes[0].connected_route(), Some(&tailnet));
        assert_eq!(root.fanout_location_label(&Location::Native, Some("lab")),
            format!("Lab · Connected · Tailnet · {}", tailnet.destination()));

        assert!(tailnet_peer.finish().iter().any(|method| method == "agent.list"));
        poll(&mut root, 2_002);
        assert_eq!(root.remotes[0].connected_route(), Some(&tailnet));
        poll(&mut root, 2_003);
        poll(&mut root, 2_004);
        assert_eq!(root.remotes[0].connected_route(), Some(&lan));
        assert!(lan_peer.finish().iter().any(|method| method == "agent.list"));
    }

    fn refresh_peer(panel: &mut RemotePanel, now: u64) {
        let poll = panel.begin_poll(now, false).unwrap();
        let generation = poll.generation;
        assert!(panel.finish_poll(generation, poll.fetch().snapshot, now, false));
        assert!(panel.connected());
    }

    fn finish_delegate_job(root: &mut RootView, expected: &str) {
        let (name, work) = root.local_jobs.pop().unwrap();
        assert_eq!(name, expected);
        std::thread::spawn(work).join().unwrap().unwrap()(root).unwrap();
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !condition() {
            assert!(Instant::now() < deadline, "delegation did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn answer(text: &str) -> AgentEvent {
        AgentEvent::Item {
            turn_id: "first".into(), item_id: text.into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: text.into(), exit_code: None, outcome: None,
        }
    }

    fn first_answer(text: &str) -> Vec<AgentEvent> {
        vec![
            AgentEvent::TurnStarted { turn_id: "first".into() },
            answer("途中経過"),
            answer(text),
            AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Status { status: RunStatus::Idle },
        ]
    }

    fn parent_fixture(home: &Path) -> (RootView, ThreadId, std::sync::mpsc::Receiver<ThreadEvent>) {
        let mut script = FakeScript::new("native-parent");
        script.provider_id = Some("codex".into());
        let mut live = LivePanel::fake(script);
        hisyocode_core::event_replay::persist_supervised(home.to_owned(), &live.supervisor_handle().unwrap());
        let parent = live
            .client()
            .start(
                &ProviderId("codex".into()),
                StartParams {
                    project: None,
                    side_session: false,
                    account_profile: None,
                    cwd: home.to_owned(),
                    additional_folders: Vec::new(),
                    model: Some("parent-model".into()),
                    permission_mode: PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    fork_from_native_id: None,
                    effort: None,
                    service_tier: None,
                    location: Location::Native,
                },
            )
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        live.supervisor_handle()
            .unwrap()
            .subscribe(Arc::new(move |event| {
                let _ = tx.send(event.clone());
            }));
        live.refresh();
        let mut row = super::super::tests::session(&parent.0, "親", TurnStatus::Completed);
        row.cwd = Some(home.to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.to_owned());
        root.live = live;
        root.focus_composer();
        (root, parent, rx)
    }

    #[test]
    fn delegate_mention_requires_task_and_defers_to_a_real_file() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        root.composer.set_draft("@CODEX");
        assert!(root.delegation_mention_notice().is_some());
        assert!(root.try_mention_delegation(false).is_none());
        root.composer.set_draft("@codex/ task");
        assert!(root.try_mention_delegation(false).is_none());
        let collision = home.path().join("codex");
        std::fs::write(&collision, "notes").unwrap();
        root.composer.set_draft("@codex task");
        assert!(root.delegation_mention_notice().is_some());
        assert!(root.try_mention_delegation(false).is_none());
        std::fs::remove_file(collision).unwrap();
        let parent_key = root.displayed_key();
        root.send_composer().unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.displayed_key(), parent_key);
        let supervisor = root.live.supervisor_handle().unwrap();
        assert_eq!(
            supervisor.start_meta(&parent).unwrap().1.model.as_deref(),
            Some("parent-model")
        );
        let child = supervisor
            .list()
            .into_iter()
            .find(|info| info.parent.as_ref() == Some(&parent))
            .unwrap();
        assert!(child.delegated);
        assert_eq!(
            supervisor
                .start_meta(&child.thread_id)
                .unwrap()
                .1
                .initial_prompt
                .as_deref(),
            Some("task")
        );
    }

    #[gpui::test]
    fn delegate_dialog_accepts_text_tab_escape_and_ctrl_enter(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        root.dispatch("thread.delegate").unwrap();
        let (view, cx) = cx.add_window_view(move |_, _| root);
        cx.simulate_resize(gpui::size(px(1000.), px(760.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("delegate-dialog").is_some());
        cx.simulate_keystrokes("tab escape");
        assert!(view.read_with(cx, |root, _| root.delegate_dialog.is_none()));
        view.update(cx, |root, cx| {
            root.dispatch("thread.delegate").unwrap();
            cx.notify();
        });
        cx.simulate_keystrokes("a b");
        view.update(cx, |root, _| {
            // The platform key path and programmatic action use the same field.
            assert_eq!(root.delegate_dialog.as_ref().unwrap().task, "ab");
        });
        cx.simulate_keystrokes("enter c d");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_keystrokes("up x");
        view.read_with(cx, |root, _| {
            assert_eq!(root.delegate_dialog.as_ref().unwrap().task, "abx\ncd");
        });
        cx.simulate_keystrokes("ctrl-enter");
        view.read_with(cx, |root, _| {
            assert!(root.delegate_dialog.is_none());
            assert!(root.composer.draft.is_empty());
            let supervisor = root.live.supervisor_handle().unwrap();
            let child = supervisor
                .list()
                .into_iter()
                .find(|info| info.parent.as_ref() == Some(&parent))
                .unwrap();
            assert_eq!(
                supervisor
                    .start_meta(&child.thread_id)
                    .unwrap()
                    .1
                    .initial_prompt
                    .as_deref(),
                Some("abx\ncd")
            );
        });
    }

    #[test]
    fn delegate_cross_pc_mention_chooses_folder_and_returns_first_reply() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, events) = parent_fixture(home.path());
        let folder_name = home.path().file_name().unwrap().to_string_lossy();
        let folder = format!("/first/{folder_name}");
        let other_folder = format!("/second/{folder_name}");
        let listed_folders = serde_json::json!({
            "path": "/",
            "breadcrumbs": [],
            "rows": [
                {"name": folder_name, "path": folder, "git": true},
                {"name": folder_name, "path": other_folder, "git": true},
            ],
        });
        let mut script = FakeScript::new("native-child");
        script.provider_id = Some("claude".into());
        script.after_start = first_answer("接続先の結果");
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let peer = test_peer("peer", "Mac Mini", &supervisor, move |request| {
            (request.method == "agent.folders").then(|| RpcResponse {
                id: request.id.clone(), error: None, body: Some(listed_folders.clone()),
            })
        });
        root.set_remotes(vec![peer.remote.clone()]);
        root.remotes[0].state = crate::remote::RemoteState::Connected;
        use hisyocode_core::model_catalog::{Model, ModelList, ModelState};
        root.remotes[0].models.entries.push(ModelList {
            provider: "claude".into(),
            location: Location::Native,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: None,
            models: vec![Model {
                id: "sonnet-test".into(),
                name: "Sonnet test".into(),
                ..Model::default()
            }],
        });
        let key = root.displayed_key().unwrap();
        root.composer.set_draft("@MAC-MINI:sonnet-test 調べて");
        assert!(
            root.delegation_mention_notice()
                .unwrap()
                .contains("Mac Mini")
        );
        root.composer.attachments.push(Attachment { path: home.path().join("image.png"), bytes: 1, is_dir: false });
        assert!(root.send_composer().unwrap_err().contains("添付ファイル"));
        assert_eq!(root.composer.attachments.len(), 1);
        root.composer.attachments.clear();
        root.desktop_services = true;
        root.send_composer().unwrap();
        assert!(root.composer.draft.is_empty());
        root.send_composer().unwrap();
        assert_eq!(root.local_jobs.len(), 1);
        finish_delegate_job(&mut root, "delegate.mention");
        root.close_delegate_dialog();
        assert_eq!(root.composer.draft, "@MAC-MINI:sonnet-test 調べて");
        root.send_composer().unwrap();
        finish_delegate_job(&mut root, "delegate.mention");
        let dialog = root.delegate_dialog.as_mut().unwrap();
        assert_eq!(dialog.target.destination.remote.as_deref(), Some("peer"));
        assert_eq!(dialog.target.provider.as_str(), "claude");
        assert_eq!(dialog.target.model.as_deref(), Some("sonnet-test"));
        assert_eq!(dialog.task, "調べて");
        assert!(dialog.folder.is_empty());
        assert!(dialog.folders.contains(&folder) && dialog.folders.contains(&other_folder));
        dialog.folder = folder.clone();
        root.confirm_delegation().unwrap();
        finish_delegate_job(&mut root, "thread.delegate");
        assert!(root.delegate_dialog.is_none() && root.composer.draft.is_empty());
        let stored = delegate::remote_delegations(home.path()).unwrap();
        let [link] = stored.as_slice() else {
            panic!("expected one delegation")
        };
        assert_eq!(link.parent_key, key);
        assert_eq!(link.parent_thread, parent);
        assert_eq!(link.child_remote.as_deref(), Some("peer"));
        assert_eq!(root.remote_delegations[0].child_key, link.child_key);
        let params = supervisor.start_meta(&link.child_thread).unwrap().1;
        assert_eq!(params.model.as_deref(), Some("sonnet-test"));
        assert_eq!(params.initial_prompt.as_deref(), Some("調べて"));
        assert_eq!(params.cwd, PathBuf::from(folder));

        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if event.thread_id != parent {
                continue;
            }
            if let AgentEvent::Item {
                kind: ItemKind::UserMessage,
                text,
                ..
            } = event.event
            {
                if text.contains("接続先の結果") {
                    assert!(text.contains("Mac Mini / Claude / sonnet-test"), "{text}");
                    assert!(!text.contains("途中経過"), "{text}");
                    break;
                }
            }
        }
        wait_until(|| {
            root.drive_delegation_watches();
            root.remote_delegations[0].delivered
        });
        assert!(delegate::remote_delegations(home.path()).unwrap()[0].delivered);
        let methods = peer.finish();
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "agent.startRemoteChild")
                .count(),
            1
        );
        assert!(
            !methods
                .iter()
                .any(|method| method == "agent.sendPrompt" || method == "agent.send")
        );
        assert_eq!(root.displayed_key(), Some(key));
    }

    #[test]
    fn delegate_mention_clears_before_async_start_and_restores_rejected_draft() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        root.desktop_services = true;
        root.composer.set_draft("@codex first");
        root.composer.set_reply("前の返答");
        root.send_composer().unwrap();
        let (name, work) = root.local_jobs.pop().unwrap();
        assert_eq!(name, "thread.delegate");
        assert!(root.manual_jobs.is_empty());
        let (allow, ready) = mpsc::channel();
        let job = std::thread::spawn(move || { ready.recv().unwrap(); work() });
        assert!(root.composer.draft.is_empty());
        root.send_composer().unwrap();
        assert!(root.local_jobs.is_empty());
        allow.send(()).unwrap();
        job.join().unwrap().unwrap()(&mut root).unwrap();
        let sup = root.live.supervisor_handle().unwrap();
        let children: Vec<_> = sup.list().into_iter().filter(|row| row.parent.as_ref() == Some(&parent)).collect();
        assert_eq!(children.len(), 1);
        assert_eq!(sup.start_meta(&children[0].thread_id).unwrap().1.initial_prompt.as_deref(), Some("> 前の返答\n\nfirst"));

        root.composer.set_draft("@codex rejected");
        root.composer.set_reply("引用を戻す");
        root.send_composer().unwrap();
        assert!(root.composer.draft.is_empty());
        sup.shutdown();
        finish_delegate_job(&mut root, "thread.delegate");
        assert_eq!(root.composer.draft, "@codex rejected");
        assert_eq!(root.composer.reply.as_deref(), Some("引用を戻す"));
        root.composer.set_draft("@codex rejected again");
        root.send_composer().unwrap();
        root.composer.set_draft("edited");
        root.composer.set_draft("");
        finish_delegate_job(&mut root, "thread.delegate");
        assert!(root.composer.draft.is_empty());
    }

    #[test]
    fn delegate_mention_send_and_new_launches_child_then_opens_composer() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        root.desktop_services = true;
        root.composer.set_draft("@codex next");
        root.dispatch("composer.sendAndNew").unwrap();
        assert!(root.composer.draft.is_empty());
        assert!(!root.new_thread.open);
        finish_delegate_job(&mut root, "thread.delegate");
        assert!(root.new_thread.open);
        let sup = root.live.supervisor_handle().unwrap();
        assert!(sup.list().iter().any(|row| row.parent.as_ref() == Some(&parent)));
    }

    fn link_for_child(
        parent_key: ThreadKey, parent_thread: ThreadId, child: ThreadId, remote: Option<&str>,
    ) -> RemoteDelegation {
        let provider = ProviderId("codex".into());
        RemoteDelegation {
            parent_key, parent_thread, parent_remote: None,
            child_key: child_key(remote, &provider, &child),
            child_thread: child, child_remote: remote.map(str::to_owned),
            provider, target_label: "Child PC".into(), launch_route: None, model: None, cwd: std::env::temp_dir(),
            branch: None, created_at: 0, delivered: false, work_split_attempt: None,
        }
    }

    fn start_fake(sup: &Supervisor, path: &Path, prompt: &str) -> ThreadId {
        sup.start(&ProviderId("codex".into()), StartParams {
            project: None,
            side_session: false, account_profile: None, cwd: path.to_owned(), additional_folders: Vec::new(),
            model: None, permission_mode: PermissionMode::Supervised, initial_prompt: Some(prompt.into()),
            resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None,
            location: Location::Native,
        }).unwrap()
    }

    #[test]
    fn delegate_watch_restores_two_undelivered_links_and_resumes_stopped_parent() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, events) = parent_fixture(home.path());
        let sup = root.live.supervisor_handle().unwrap();
        sup.send(&parent, "親の依頼").unwrap();
        wait_until(|| hisyocode_core::event_replay::native_session_id(home.path(), &parent.0).is_some());
        sup.stop(&parent).unwrap();
        wait_until(|| sup.status(&parent).is_some_and(SessionStatus::is_exited));

        let mut script = FakeScript::new("native-child");
        script.provider_id = Some("codex".into());
        script.after_start = first_answer("返却本文");
        let child_sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let peer = test_peer("peer", "Child PC", &child_sup, |_| None);
        root.set_remotes(vec![peer.remote.clone()]);
        let parent_key = root.displayed_key().unwrap();
        for i in 0..2 {
            let child = start_fake(&child_sup, home.path(), &format!("child-{i}"));
            let mut link = link_for_child(parent_key.clone(), parent.clone(), child, Some("peer"));
            link.model = Some(format!("reply-{i}"));
            delegate::save_remote_delegation(home.path(), link, &BTreeSet::new()).unwrap();
        }

        root.remote_delegations = delegate::remote_delegations(home.path()).unwrap();
        root.drive_delegation_watches();
        assert!(root.delegation_watches.is_empty());
        refresh_peer(&mut root.remotes[0], 1_000);
        root.drive_delegation_watches();
        root.drive_delegation_watches();
        assert_eq!(root.delegation_watches.len(), 2);
        wait_until(|| {
            root.drive_delegation_watches();
            root.remote_delegations.iter().all(|link| link.delivered)
        });
        assert!(root.thread_errors.get(&parent_key).is_none(), "{:?}", root.thread_errors);
        let received = receive_replies(&events, &parent, |text| text.contains("返却本文"));
        assert!(received.iter().any(|text| text.contains("reply-0")));
        assert!(received.iter().any(|text| text.contains("reply-1")));
        assert!(!sup.status(&parent).unwrap().is_exited());
        assert!(delegate::remote_delegations(home.path()).unwrap().iter().all(|link| link.delivered));
        assert!(root.delegation_watches.is_empty());
        peer.finish();
    }

    #[test]
    fn delegate_waiting_remote_link_protects_unselected_parent_from_hibernation() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let sup = root.live.supervisor_handle().unwrap();
        let key = root.displayed_key().unwrap();
        root.list.selected = None;
        assert!(!root.hibernate_keep_threads().contains(&parent));
        root.remote_delegations.push(link_for_child(key, parent.clone(), ThreadId("child".into()), Some("peer")));
        let now = crate::sidebar::now_ms() + 60_001;
        assert!(sup.hibernate_idle(now, 60_000, &root.hibernate_keep_threads()).unwrap().is_empty());
        root.remote_delegations[0].delivered = true;
        assert_eq!(sup.hibernate_idle(now, 60_000, &root.hibernate_keep_threads()).unwrap(), [parent]);
    }

    #[test]
    fn delegate_watch_truncated_window_uses_saved_first_reply_on_both_pcs() {
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native-child");
        script.provider_id = Some("codex".into());
        script.after_start = first_answer("初回の最終結果");
        script.after_start.extend((0..hisyocode_core::agent::EVENT_RING).map(|_| answer("後続ターン")));
        script.after_start.push(AgentEvent::TurnCompleted { turn_id: "followup".into(), outcome: TurnOutcome::Completed });
        let live = LivePanel::fake(script);
        let sup = live.supervisor_handle().unwrap();
        hisyocode_core::event_replay::persist_supervised(home.path().to_owned(), &sup);
        let child = start_fake(&sup, home.path(), "task");
        wait_until(|| sup.events_since(&child, 0).is_ok_and(|window| window.events.iter().any(|event| {
            matches!(&event.event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "followup")
        })));
        wait_until(|| hisyocode_core::events::load(home.path(), &child.0).is_ok_and(|events| {
            events.iter().any(|event| matches!(&event.event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "followup"))
        }));
        assert!(sup.events_since(&child, 0).unwrap().truncated);
        let mut link = link_for_child(ThreadKey("codex/parent".into()), ThreadId("parent".into()), child, None);
        let body = ReplyWatch::default().read(live.client().as_ref(), None, &link, home.path(), "child", "model").unwrap();
        assert!(body.ends_with("初回の最終結果"), "{body}");
        assert!(!body.contains("途中経過") && !body.contains("後続ターン"));
        let peer = reply_peer(&sup, home.path());
        link.child_remote = Some(peer.remote.id.clone());
        let agent = RemoteAgent::new(&peer.remote.origin, &peer.remote.token);
        let other_home = tempfile::tempdir().unwrap();
        let body = ReplyWatch::default().read(&agent, Some(&agent), &link, other_home.path(), "child", "model").unwrap();
        assert!(body.ends_with("初回の最終結果"), "{body}");
        assert_eq!(peer.finish().iter().filter(|method| *method == "agent.firstReply").count(), 1);

        let missing_peer = reply_peer(&sup, other_home.path());
        let agent = RemoteAgent::new(&missing_peer.remote.origin, &missing_peer.remote.token);
        let missing = ReplyWatch::default().read(&agent, Some(&agent), &link, other_home.path(), "child", "model");
        assert!(missing.is_none(), "一覧にない子は状態不明として監視を継続する");
        missing_peer.finish();
    }

    #[test]
    fn suppress_delegation_cancels_known_watch_when_link_file_cannot_be_read() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let link = link_for_child(root.displayed_key().unwrap(), parent, ThreadId("child".into()), Some("peer"));
        let child_key = link.child_key.clone();
        root.remote_delegations.push(link.clone());
        let cancellation = Arc::new(WatchCancellation::default());
        let job = refresh::ThreadJob::spawn("delegate.cancel.test", || {
            std::thread::sleep(Duration::from_millis(100));
            Ok(None)
        }).unwrap();
        root.delegation_watches.insert(child_key.clone(), DelegationWatch {
            parent_key: link.parent_key.clone(), delivery: Arc::default(), cancellation: cancellation.clone(), job,
        });
        std::fs::create_dir_all(home.path().join(".hisyocode/remote-delegations.json")).unwrap();
        root.suppress_delegation_replies(&BTreeSet::from([(link.child_remote.clone(), link.child_thread.0.clone())])).unwrap();
        assert!(cancellation.cancelled());
        assert!(root.remote_delegations.iter().find(|saved| saved.child_key == child_key).unwrap().delivered);
    }

    #[test]
    fn stopped_delegate_completion_keeps_error_and_does_not_show_success() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, _, _) = parent_fixture(home.path());
        let key = root.displayed_key().unwrap();
        root.thread_errors.insert(key.clone(), "停止しました".into());
        let before = root.fill.status.clone();
        let revision = root.selection_revision;
        show_delegate_success(&mut root, true, revision, &key,
            &Delegated { child: ThreadId("child".into()), cwd: home.path().into(), branch: None }, &None);
        assert_eq!(root.thread_errors.get(&key).map(String::as_str), Some("停止しました"));
        assert_eq!(root.fill.status, before);
    }

    #[test]
    fn stopping_child_from_its_own_screen_suppresses_its_reply() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let link = link_for_child(ThreadKey("codex/upstream".into()), ThreadId("upstream".into()), parent.clone(), None);
        root.remote_delegations.push(link);
        root.control_thread_with_children(true).unwrap();
        assert!(root.remote_delegations[0].delivered);
    }

    fn reply_peer(sup: &Supervisor, home: &Path) -> TestPeer {
        let home = home.to_owned();
        let history_tail = sup.handle();
        test_peer("peer", "Child PC", sup, move |request| {
            (request.method == "agent.firstReply").then(|| {
                let thread: ThreadId = serde_json::from_value(request.body["threadId"].clone()).unwrap();
                RpcResponse {
                    id: request.id.clone(), error: None,
                    body: Some(serde_json::to_value(delegate::saved_first_reply(&home, &thread, Some(&history_tail))).unwrap()),
                }
            })
        })
    }

    #[test]
    fn delegate_watch_waits_through_truncation_and_remote_turn_completion() {
        use hisyocode_core::agent::FakeRule;
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native-child");
        script.provider_id = Some("codex".into());
        script.after_start = vec![AgentEvent::TurnStarted { turn_id: "first".into() }];
        script.after_start.extend((0..=hisyocode_core::agent::EVENT_RING).map(|_| answer("処理中")));
        script.after_start.push(AgentEvent::Status { status: RunStatus::Running });
        script.rules.push(FakeRule { text: "finish".into(), events: first_answer("初回の結果") });
        let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        hisyocode_core::event_replay::persist_supervised(home.path().to_owned(), &sup);
        let child = start_fake(&sup, home.path(), "task");
        wait_until(|| sup.events_since(&child, 0).is_ok_and(|window| window.truncated)
            && sup.status(&child) == Some(SessionStatus::Running));
        let peer = reply_peer(&sup, home.path());
        let agent = RemoteAgent::new(&peer.remote.origin, &peer.remote.token);
        let link = link_for_child(ThreadKey("codex/parent".into()), ThreadId("parent".into()), child.clone(), Some("peer"));
        let local = tempfile::tempdir().unwrap();
        let mut watch = ReplyWatch::default();
        assert!(watch.read(&agent, Some(&agent), &link, local.path(), "child", "model").is_none());
        assert!(watch.reply.cursor > 2_000);
        peer.finish();
        assert!(watch.read(&agent, Some(&agent), &link, local.path(), "child", "model").is_none());
        sup.send(&child, "finish").unwrap();
        wait_until(|| delegate::saved_first_reply(home.path(), &child, None).is_some());
        let reconnected = reply_peer(&sup, home.path());
        let agent = RemoteAgent::new(&reconnected.remote.origin, &reconnected.remote.token);
        assert!(watch.read(&agent, Some(&agent), &link, local.path(), "child", "model").unwrap().ends_with("初回の結果"));
        reconnected.finish();
    }

    #[test]
    fn delegate_pending_child_stop_is_notified_and_runs_after_reconnect() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let mut script = FakeScript::new("native-child");
        script.provider_id = Some("codex".into());
        let child_sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let child = start_fake(&child_sup, home.path(), "child");
        let peer = test_peer("peer", "Child PC", &child_sup, |_| None);
        root.set_remotes(vec![peer.remote.clone()]);
        let key = root.displayed_key().unwrap();
        root.remote_delegations.push(link_for_child(key.clone(), parent.clone(), child.clone(), Some("peer")));
        root.control_thread_with_children(true).unwrap();
        root.stop_all_children().unwrap();
        assert!(root.remote_delegations[0].delivered);
        assert!(root.thread_errors.get(&key).unwrap().contains("再接続時に停止します"));
        assert!(!root.drive_pending_remote_stops());
        assert!(!child_sup.status(&child).unwrap().is_exited());
        wait_until(|| {
            root.finish_thread_controls();
            root.live.supervisor_handle().unwrap().status(&parent).unwrap().is_exited()
        });
        refresh_peer(&mut root.remotes[0], 1_000);
        wait_until(|| root.drive_pending_remote_stops());
        root.drive_delegation_watches();
        assert!(child_sup.status(&child).unwrap().is_exited());
        assert!(root.remote_delegations[0].delivered);
        assert!(!root.thread_errors.contains_key(&key));
        assert_eq!(peer.finish().iter().filter(|method| *method == "agent.stop").count(), 1);
    }

    #[test]
    fn delegate_parent_stop_cancels_watch_before_remote_child_exits() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, events) = parent_fixture(home.path());
        let parent_sup = root.live.supervisor_handle().unwrap();
        parent_sup.send(&parent, "親の依頼").unwrap();
        wait_until(|| hisyocode_core::event_replay::native_session_id(home.path(), &parent.0).is_some());
        let mut script = FakeScript::new("remote");
        script.provider_id = Some("codex".into());
        let child_sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let child = start_fake(&child_sup, home.path(), "task");
        let peer = test_peer("peer", "Child PC", &child_sup, |_| None);
        root.set_remotes(vec![peer.remote.clone()]);
        refresh_peer(&mut root.remotes[0], 1_000);
        let link = link_for_child(root.displayed_key().unwrap(), parent.clone(), child.clone(), Some("peer"));
        delegate::save_remote_delegation(home.path(), link.clone(), &BTreeSet::new()).unwrap();
        root.remote_delegations.push(link.clone());
        root.drive_delegation_watches();
        let cancel = root.delegation_watches[&link.child_key].cancellation.clone();
        root.control_thread_with_children(true).unwrap();
        assert!(cancel.cancelled());
        wait_until(|| {
            root.finish_thread_controls();
            root.drive_pending_remote_stops();
            root.drive_delegation_watches();
            root.delegation_watches.is_empty() && child_sup.status(&child).unwrap().is_exited()
                && parent_sup.status(&parent).unwrap().is_exited()
        });
        root.drive_delegation_watches();
        assert!(root.delegation_watches.is_empty());
        assert!(parent_sup.status(&parent).unwrap().is_exited());
        assert!(delegate::remote_delegations(home.path()).unwrap()[0].delivered);
        assert!(!events.try_iter().any(|ev| matches!(ev.event, AgentEvent::Item { text, .. } if text.contains("子スレッド（"))));
        peer.finish();
    }

    #[test]
    fn stopped_parent_stops_two_local_children_with_distinct_control_keys() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let sup = root.live.supervisor_handle().unwrap();
        let first = start_fake(&sup, home.path(), "first");
        let second = start_fake(&sup, home.path(), "second");
        let parent_key = root.displayed_key().unwrap();
        root.delegation_stop_revisions.insert(parent_key.clone(), 1);
        root.stop_launched_child(None, first.clone(), parent_key.clone());
        root.stop_launched_child(None, second.clone(), parent_key);
        wait_until(|| {
            root.finish_thread_controls();
            sup.status(&first).unwrap().is_exited() && sup.status(&second).unwrap().is_exited()
        });
        assert!(sup.status(&parent).is_some_and(|status| !status.is_exited()));
    }

    #[test]
    fn delegate_reply_lease_allows_one_delivery_for_two_watchers() {
        let home = tempfile::tempdir().unwrap();
        let (root, parent, _) = parent_fixture(home.path());
        let mut script = FakeScript::new("remote");
        script.provider_id = Some("codex".into());
        script.after_start = first_answer("配送本文");
        let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let child = start_fake(&sup, home.path(), "task");
        let peer = test_peer("peer", "Child PC", &sup, |_| None);
        let agent = RemoteAgent::new(&peer.remote.origin, &peer.remote.token);
        let link = link_for_child(root.displayed_key().unwrap(), parent.clone(), child, Some("peer"));
        delegate::save_remote_delegation(home.path(), link.clone(), &BTreeSet::new()).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let parent_peer = test_peer("parent", "Parent PC", &root.live.supervisor_handle().unwrap(), |_| None);
        let parent_agent = RemoteAgent::new(&parent_peer.remote.origin, &parent_peer.remote.token);
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..2).map(|_| scope.spawn(|| {
                barrier.wait();
                watch_reply(Arc::new(parent_agent.clone()), Some(parent_agent.clone()), Arc::new(agent.clone()), Some(agent.clone()),
                    &link, home.path(), &Mutex::new(()), &WatchCancellation::default())
            })).collect();
            for job in jobs {
                assert_eq!(job.join().unwrap(), Ok(None));
            }
        });
        assert_eq!(parent_peer.finish().iter().filter(|method| *method == "agent.send").count(), 1);
        assert!(delegate::remote_delegations(home.path()).unwrap()[0].delivered);
        peer.finish();
    }

    #[test]
    fn delegate_stop_transport_failure_is_retried_on_reconnection() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let mut script = FakeScript::new("remote");
        script.provider_id = Some("codex".into());
        let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let child = start_fake(&sup, home.path(), "task");
        let first = test_peer("peer", "Child PC", &sup, |_| None);
        root.set_remotes(vec![first.remote.clone()]);
        refresh_peer(&mut root.remotes[0], 1_000);
        let key = root.displayed_key().unwrap();
        root.remote_delegations.push(link_for_child(key.clone(), parent, child.clone(), Some("peer")));
        first.finish();
        assert!(root.remotes[0].connected());
        root.stop_all_children().unwrap();
        wait_until(|| root.drive_pending_remote_stops());
        assert!(root.thread_errors[&key].contains("再接続時に停止します"));
        assert!(!sup.status(&child).unwrap().is_exited());
        let second = test_peer("peer", "Child PC", &sup, |_| None);
        root.set_remotes(vec![second.remote.clone()]);
        refresh_peer(&mut root.remotes[0], 2_000);
        wait_until(|| root.drive_pending_remote_stops());
        assert!(sup.status(&child).unwrap().is_exited());
        assert!(!root.thread_errors.contains_key(&key));
        assert_eq!(second.finish().iter().filter(|method| *method == "agent.stop").count(), 1);
    }

    #[test]
    fn delegate_stop_disconnected_child_and_grandchild_excludes_exited_and_removed() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let mut script = FakeScript::new("remote");
        script.provider_id = Some("codex".into());
        let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let child = start_fake(&sup, home.path(), "child");
        let descendant = |task: &str| delegate::delegate_detailed_in(home.path(), &sup, DelegateRequest {
            parent: child.clone(), provider: ProviderId("codex".into()), task: task.into(), model: None,
            location: Location::Native, cwd: home.path().to_owned(), worktree: None,
        }).unwrap().child;
        let grandchild = descendant("grandchild");
        let exited = descendant("exited");
        sup.stop(&exited).unwrap();
        wait_until(|| sup.status(&exited).unwrap().is_exited());
        let peer = test_peer("peer", "Child PC", &sup, |_| None);
        root.set_remotes(vec![peer.remote.clone()]);
        refresh_peer(&mut root.remotes[0], 1_000);
        let failed_poll = root.remotes[0].begin_poll(2_000, false).unwrap();
        root.remotes[0].finish_poll(failed_poll.generation, Err("切断".into()), 2_000, false);
        let key = root.displayed_key().unwrap();
        root.remote_delegations.push(link_for_child(key.clone(), parent.clone(), child.clone(), Some("peer")));
        root.remote_delegations.push(link_for_child(key.clone(), parent, ThreadId("removed".into()), Some("removed")));
        root.stop_all_children().unwrap();
        let pending = root.pending_remote_stop_ids();
        assert_eq!(pending, BTreeSet::from([("peer".into(), child.0.clone()), ("peer".into(), grandchild.0.clone())]));
        refresh_peer(&mut root.remotes[0], 60_000);
        wait_until(|| {
            root.drive_pending_remote_stops();
            root.pending_remote_stop_ids().is_empty()
        });
        for id in [child, grandchild] {
            assert!(sup.status(&id).unwrap().is_exited());
        }
        assert!(!root.thread_errors.contains_key(&key));
        assert_eq!(peer.finish().iter().filter(|method| *method == "agent.stop").count(), 2);
    }

    #[test]
    fn delegate_local_claude_child_uses_last_account_for_remote_parent() {
        let home = tempfile::tempdir().unwrap();
        let source_home = tempfile::tempdir().unwrap();
        let (source, parent, _) = parent_fixture(source_home.path());
        let sup = source.live.supervisor_handle().unwrap();
        let peer = test_peer("peer", "Parent PC", &sup, |_| None);
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(home.path().to_owned());
        let mut script = FakeScript::new("claude-child");
        script.provider_id = Some("claude".into());
        root.live = LivePanel::fake(script);
        let accounts = hisyocode_core::account_profiles::AccountHome::for_location(home.path(), &Location::Native).unwrap();
        accounts.create("claude", "work").unwrap();
        hisyocode_core::account_profiles::remember_claude(home.path(), &Location::Native, Some("work")).unwrap();
        root.set_remotes(vec![peer.remote.clone()]);
        refresh_peer(&mut root.remotes[0], 1_000);
        root.select_remote("peer".into(), parent);
        let parent = root.delegation_parent().unwrap();
        root.launch_delegation(parent, Target {
            destination: Destination { remote: None, location: Location::Native },
            provider: ProviderId("claude".into()), model: None,
        }, home.path().to_owned(), "作業".into(), None, None, None, false).unwrap();
        let child = &root.remote_delegations[0].child_thread;
        let params = root.live.supervisor_handle().unwrap().start_meta(child).unwrap().1;
        assert_eq!(params.account_profile.as_deref(), Some("work"));
        root.set_remotes(Vec::new());
        wait_until(|| {
            root.drive_delegation_watches();
            root.delegation_watches.is_empty()
        });
        assert!(!root.remote_delegations[0].delivered);
        peer.finish();
    }

    #[test]
    fn delegate_watch_restarts_on_remote_update_and_cancels_on_removal() {
        let home = tempfile::tempdir().unwrap();
        let (mut root, parent, _) = parent_fixture(home.path());
        let mut script = FakeScript::new("remote");
        script.provider_id = Some("codex".into());
        let sup = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let child = start_fake(&sup, home.path(), "task");
        let first = test_peer("peer", "Child PC", &sup, |_| None);
        let second = test_peer("peer", "New PC", &sup, |_| None);
        let link = link_for_child(root.displayed_key().unwrap(), parent, child, Some("peer"));
        delegate::save_remote_delegation(home.path(), link.clone(), &BTreeSet::new()).unwrap();
        root.remote_delegations.push(link.clone());
        root.set_remotes(vec![first.remote.clone()]);
        refresh_peer(&mut root.remotes[0], 1_000);
        root.drive_delegation_watches();
        let first_watch = root.delegation_watches[&link.child_key].cancellation.clone();
        root.set_remotes(vec![second.remote.clone()]);
        assert!(first_watch.cancelled());
        refresh_peer(&mut root.remotes[0], 1_000);
        wait_until(|| {
            root.drive_delegation_watches();
            root.delegation_watches.get(&link.child_key).is_some_and(|watch| !watch.cancellation.cancelled())
        });
        let second_watch = root.delegation_watches[&link.child_key].cancellation.clone();
        root.set_remotes(Vec::new());
        assert!(second_watch.cancelled());
        wait_until(|| {
            root.drive_delegation_watches();
            root.delegation_watches.is_empty()
        });
        assert!(!delegate::remote_delegations(home.path()).unwrap()[0].delivered);
        first.finish();
        second.finish();
    }

    #[test]
    fn delegate_remote_parent_routes_to_local_and_second_peer_then_resumes_for_both_replies() {
        use hisyocode_core::agent::FakeRule;
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let source_home = tempfile::tempdir().unwrap();
        let (source, parent, events) = parent_fixture(source_home.path());
        let source_sup = source.live.supervisor_handle().unwrap();
        let server_sup = source_sup.handle();
        let save_home = source_home.path().to_owned();
        let mut busy_once = true;
        let peer_a = test_peer("a", "PC A", &source_sup, move |request| {
            let id = request.id.clone();
            match request.method.as_str() {
                "agent.resumeThread" => {
                    let thread: ThreadId = serde_json::from_value(request.body["threadId"].clone()).unwrap();
                    let session = hisyocode_core::event_replay::replay(&save_home, &thread.0).unwrap();
                    let resumed = server_sup.resume_saved(&save_home, thread, &session, PermissionMode::Supervised, &Default::default()).unwrap();
                    Some(RpcResponse { id, error: None, body: Some(json!({"threadId": resumed})) })
                }
                "agent.send" if std::mem::take(&mut busy_once) => {
                    Some(RpcResponse { id, error: Some("a prompt is already active".into()), body: None })
                }
                _ => None,
            }
        });
        let mut script = FakeScript::new("b-native");
        script.provider_id = Some("codex".into());
        script.rules = vec![FakeRule { text: "finish".into(), events: first_answer("結果 B") }];
        let sup_b = Supervisor::new(vec![Arc::new(FakeAdapter::new(script.clone()))]);
        let folder = format!("/projects/{}", source_home.path().file_name().unwrap().to_string_lossy());
        let folders = json!({"path": "/", "breadcrumbs": [], "rows": [{"name": "project", "path": folder, "git": false}]});
        let peer_b = test_peer("b", "PC B", &sup_b, move |request| {
            (request.method == "agent.folders").then(|| RpcResponse {
                id: request.id.clone(), error: None, body: Some(folders.clone()),
            })
        });

        script.native_session_id = "local-native".into();
        script.rules[0].events = first_answer("手元の結果");
        let (mut root, _, _) = parent_fixture(home.path());
        root.live = LivePanel::fake(script);
        root.set_remotes(vec![peer_a.remote.clone(), peer_b.remote.clone()]);
        for peer in &mut root.remotes {
            refresh_peer(peer, 1_000);
        }
        root.select_remote("a".into(), parent.clone());

        // No same-named local folder is known, so the task continues in the folder dialog.
        root.composer.set_draft("@codex local");
        root.send_composer().unwrap();
        let dialog = root.delegate_dialog.as_mut().unwrap();
        assert_eq!(dialog.task, "local");
        dialog.folder = home.path().display().to_string();
        root.confirm_delegation().unwrap();
        root.composer.set_draft("@b:codex remote");
        root.send_composer().unwrap();
        assert!(root.delegate_dialog.is_none());
        assert_eq!(root.remote_delegations.len(), 2);
        assert!(root.remote_delegations.iter().all(|link| link.parent_remote.as_deref() == Some("a")));
        let local = root.remote_delegations.iter().find(|link| link.child_remote.is_none()).unwrap().child_thread.clone();
        let child_b = root.remote_delegations.iter().find(|link| link.child_remote.as_deref() == Some("b")).unwrap().child_thread.clone();
        assert_eq!(root.live.supervisor_handle().unwrap().start_meta(&local).unwrap().1.initial_prompt.as_deref(), Some("local"));
        let params_b = sup_b.start_meta(&child_b).unwrap().1;
        assert_eq!(params_b.initial_prompt.as_deref(), Some("remote"));
        assert_eq!(params_b.cwd, PathBuf::from(folder));

        source_sup.send(&parent, "親の依頼").unwrap();
        wait_until(|| hisyocode_core::event_replay::native_session_id(source_home.path(), &parent.0).is_some());
        source_sup.stop(&parent).unwrap();
        wait_until(|| source_sup.status(&parent).is_some_and(SessionStatus::is_exited));
        root.live.client().send(&local, "finish").unwrap();
        sup_b.send(&child_b, "finish").unwrap();
        wait_until(|| {
            root.drive_delegation_watches();
            root.remote_delegations.iter().all(|link| link.delivered)
        });
        assert!(root.thread_errors.is_empty(), "{:?}", root.thread_errors);
        let replies = receive_replies(&events, &parent, |text| text.contains("の結果:"));
        assert!(replies.iter().any(|text| text.ends_with("手元の結果")));
        assert!(replies.iter().any(|text| text.ends_with("結果 B")));
        assert!(!source_sup.status(&parent).unwrap().is_exited());
        let methods = peer_a.finish();
        assert_eq!(methods.iter().filter(|method| *method == "agent.resumeThread").count(), 1);
        assert_eq!(methods.iter().filter(|method| *method == "agent.send").count(), 3);
        assert_eq!(peer_b.finish().iter().filter(|method| *method == "agent.startRemoteChild").count(), 1);
    }

    #[test]
    fn delegate_folder_resolution_requires_a_unique_name() {
        let source = Path::new("C:\\projects\\example");
        let folder = "/home/peer/projects/example".to_owned();
        assert_eq!(
            same_folder(std::slice::from_ref(&folder), source),
            Some(folder.clone())
        );
        assert_eq!(
            same_folder(&[folder, "/home/peer/other/example".into()], source),
            None
        );
        assert_eq!(same_folder(&["/home/peer/other".into()], source), None);
    }
}
