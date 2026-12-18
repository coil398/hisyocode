//! Choose a destination and start a conversation with the source work carried over.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{AnyElement, MouseButton};
use hisyocode_core::agent::{Availability, ProviderInfo};
use hisyocode_core::project_git::Branches;
use hisyocode_core::provider_switch::SwitchChain;
use hisyocode_core::session::PermissionMode;
use hisyocode_core::transfer::{self, CreatedWorktree, WorkingTreeChanges, WorkingTreeSummary};
use hisyocode_server::agent_rpc::RemoteDirectory;

use super::*;
use crate::remote::RemoteStartError;
use crate::ui;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TransferField {
    Folder,
    Branch,
    Base,
    Message,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Folder,
    Worktree,
    Computer,
}

#[derive(Clone)]
struct Computer {
    id: Option<String>,
    name: String,
    remote: Option<RemoteAgent>,
    locations: Vec<Location>,
    providers: Vec<ProviderInfo>,
}

impl Computer {
    fn branches(&self, project: &RemoteDirectory) -> Result<Option<Branches>, String> {
        if let Some(remote) = &self.remote {
            Ok(remote
                .project_git(project, false, &[])?
                .map(|refresh| refresh.branches))
        } else {
            hisyocode_core::project_git::branches(&local_directory(project)?)
        }
    }

    fn changes_summary(
        &self,
        project: &RemoteDirectory,
    ) -> Result<Option<WorkingTreeSummary>, String> {
        if let Some(remote) = &self.remote {
            remote.changes_summary(project)
        } else {
            transfer::summarize_working_tree_changes(&local_directory(project)?)
        }
    }

    fn same_working_tree(
        &self,
        project: &RemoteDirectory,
        other: &RemoteDirectory,
    ) -> Result<bool, String> {
        if project.location != other.location {
            return Ok(false);
        }
        if let Some(remote) = &self.remote {
            remote.same_working_tree(project, other)
        } else {
            transfer::same_working_tree(&local_directory(project)?, &local_directory(other)?)
        }
    }

    fn capture(&self, project: &RemoteDirectory) -> Result<Option<WorkingTreeChanges>, String> {
        if let Some(remote) = &self.remote {
            remote.capture_changes(project)
        } else {
            transfer::capture_working_tree_changes(&local_directory(project)?)
        }
    }

    fn create(
        &self,
        home: &Path,
        project: &RemoteDirectory,
        title: &str,
        branch: Option<&str>,
        base: Option<&str>,
    ) -> Result<CreatedWorktree, TransferError> {
        if let Some(remote) = &self.remote {
            remote.create_worktree(project, title, branch, base).map_err(|error| {
                TransferError::remote(error, "移動先で worktree を作成できたか確認できませんでした。移動先の作業場所を確認してください")
            })
        } else {
            transfer::create_worktree(
                home,
                &local_directory(project)?,
                title,
                branch.map(str::to_owned),
                base,
            )
            .map_err(TransferError::from)
        }
    }

    fn cleanup(
        &self,
        home: &Path,
        project: &RemoteDirectory,
        tree: &CreatedWorktree,
        supervisor: Option<&hisyocode_core::agent::Supervisor>,
    ) -> Result<(), String> {
        let branch = tree.branch_created.then_some(tree.branch.as_str());
        if let Some(remote) = &self.remote {
            remote.cleanup_worktree(project, &tree.worktree_root, branch)
        } else {
            transfer::cleanup_worktree(
                home,
                supervisor,
                &local_directory(project)?,
                &tree.worktree_root,
                branch,
            )
        }
    }
}

fn local_directory(project: &RemoteDirectory) -> Result<ProjectDirectory, String> {
    ProjectDirectory::new(&project.cwd, project.location.clone())
}

struct TransferPreview {
    branches: Result<Option<Branches>, String>,
    changes: Result<Option<WorkingTreeSummary>, String>,
}

#[derive(Clone)]
struct SwitchHistory {
    anchor: Arc<Session>,
    chain: SwitchChain,
    snapshots: Vec<Option<Session>>,
}

#[derive(Clone)]
pub(super) struct TransferDialog {
    key: ThreadKey,
    opened: Instant,
    source: Computer,
    source_thread: Option<ThreadId>,
    original: RemoteDirectory,
    session: Arc<Session>,
    switch_history: Option<SwitchHistory>,
    provider: ProviderId,
    live: Option<hisyocode_core::agent::ThreadInfo>,
    title: String,
    computers: Vec<Computer>,
    computer: usize,
    destination: Destination,
    location: Location,
    target_provider: ProviderId,
    folder: String,
    branch: String,
    base: String,
    message: String,
    pub(super) field: TransferField,
    remote_worktree: bool,
    carry_changes: bool,
    budget: usize,
    preview: Option<Arc<TransferPreview>>,
    error: Option<String>,
}

impl TransferDialog {
    pub(super) fn text(&self, field: TransferField) -> &str {
        match field {
            TransferField::Folder => &self.folder,
            TransferField::Branch => &self.branch,
            TransferField::Base => &self.base,
            TransferField::Message => &self.message,
        }
    }

    pub(super) fn set_text(&mut self, field: TransferField, text: String) {
        match field {
            TransferField::Folder => self.folder = text,
            TransferField::Branch => self.branch = text,
            TransferField::Base => self.base = text,
            TransferField::Message => self.message = text,
        }
    }

    fn target(&self) -> &Computer {
        if self.destination == Destination::Computer {
            &self.computers[self.computer]
        } else {
            &self.source
        }
    }

    fn target_location(&self) -> &Location {
        if self.destination == Destination::Worktree {
            &self.original.location
        } else {
            &self.location
        }
    }

    fn worktree(&self) -> bool {
        self.destination == Destination::Worktree
            || (self.destination == Destination::Computer && self.remote_worktree)
    }

    fn same_folder(&self) -> bool {
        !self.worktree()
            && self.source.id == self.target().id
            && &self.original.location == self.target_location()
            && self.original.cwd == Path::new(self.folder.trim())
    }

    fn native_fork(&self, native_id: Option<&str>, status: Option<SessionStatus>) -> bool {
        self.switch_history.is_none()
            && self.source.remote.is_none()
            && self.target().remote.is_none()
            && self.provider == self.target_provider
            && &self.original.location == self.target_location()
            && native_id.is_some()
            && status.map_or_else(
                || {
                    !self
                        .session
                        .turns
                        .last()
                        .is_some_and(|turn| turn.status.is_active())
                },
                |status| status.is_exited() || status == SessionStatus::Idle,
            )
            && self
                .source
                .providers
                .iter()
                .any(|provider| provider.id == self.provider && provider.capabilities.fork)
    }

    fn native_hint(&self) -> Option<&str> {
        self.live
            .as_ref()
            .and_then(|info| info.native_session_id.as_deref())
            .or_else(|| {
                (!self.session.id.0.starts_with("h-")).then_some(self.session.id.0.as_str())
            })
    }

    fn select_destination(&mut self, destination: Destination) {
        self.destination = destination;
        self.location = self
            .target()
            .locations
            .iter()
            .find(|location| **location == self.original.location)
            .or_else(|| self.target().locations.first())
            .cloned()
            .unwrap_or_default();
        let providers = &self.target().providers;
        self.target_provider = providers
            .iter()
            .filter(|row| matches!(row.availability, Availability::Ready { .. }))
            .min_by_key(|row| row.id != self.provider)
            .map_or_else(|| self.provider.clone(), |row| row.id.clone());
        self.field = if destination == Destination::Worktree {
            TransferField::Branch
        } else {
            TransferField::Folder
        };
    }

    fn project(&self) -> RemoteDirectory {
        if self.destination == Destination::Worktree {
            self.original.clone()
        } else {
            RemoteDirectory {
                cwd: PathBuf::from(self.folder.trim()),
                location: self.location.clone(),
            }
        }
    }

    fn ready(&self) -> bool {
        !self.project().cwd.as_os_str().is_empty()
            && (self.same_folder() || self.preview.is_some())
            && (self.destination != Destination::Worktree || self.can_create_local_worktree())
            && (self.destination != Destination::Computer
                || self.target().providers.iter().any(|row| {
                    row.id == self.target_provider
                        && matches!(row.availability, Availability::Ready { .. })
                }))
    }

    fn can_create_local_worktree(&self) -> bool {
        self.preview.as_ref().is_some_and(
            |preview| matches!(&preview.branches, Ok(Some(branches)) if branches.has_head),
        )
    }
}

enum StartedTransfer {
    Local(hisyocode_core::event_replay::ThreadMeta, Option<String>),
    Remote {
        computer: String,
        name: String,
        thread: ThreadId,
        route: Option<hisyocode_core::links::Route>,
    },
}

fn start_transfer(
    dialog: TransferDialog,
    home: &Path,
    local: Arc<dyn AgentClient>,
    permission: PermissionMode,
) -> Result<(StartedTransfer, usize, bool), TransferError> {
    let _span = hisyocode_core::dlog::slow("transfer.start");
    let target = dialog.target();
    let mut project = dialog.project();
    if target.remote.is_none() {
        let normalized = local_directory(&project)?;
        if !hisyocode_core::project_files::filesystem_root(&normalized)?.is_dir() {
            return Err(TransferError::Rejected(
                "移動先の作業フォルダを開けませんでした".into(),
            ));
        }
        project = RemoteDirectory {
            cwd: normalized.cwd,
            location: normalized.location,
        };
    }

    let supervisor = local.supervisor_handle();
    let id = ThreadId(dialog.session.id.0.clone());
    let saved = dialog
        .source
        .remote
        .is_none()
        .then(|| hisyocode_core::event_replay::load_meta(home, &id.0))
        .flatten();
    let native_id = dialog
        .live
        .as_ref()
        .and_then(|info| info.native_session_id.clone())
        .or_else(|| {
            saved
                .as_ref()
                .and_then(|meta| meta.native_session_id.clone())
        })
        .or_else(|| dialog.native_hint().map(str::to_owned));
    let same_provider = dialog.target_provider == dialog.provider;
    let profile = (target.remote.is_none()
        && dialog.source.remote.is_none()
        && project.location == dialog.original.location
        && same_provider)
        .then(|| {
            supervisor
                .as_ref()
                .and_then(|sup| {
                    sup.start_meta(dialog.live.as_ref().map_or(&id, |live| &live.thread_id))
                })
                .and_then(|(_, params, _)| params.account_profile)
                .or_else(|| saved.and_then(|meta| meta.account_profile))
        })
        .flatten();
    let full = if dialog.source.remote.is_none() {
        session_list::load_thread(home, &id.0, supervisor.as_ref())
            .filter(|session| !session.turns.is_empty())
    } else {
        None
    };
    let session = full.as_ref().unwrap_or(&dialog.session);

    let same_tree = !dialog.worktree()
        && dialog.source.id == target.id
        && (dialog.same_folder()
            || dialog
                .source
                .same_working_tree(&dialog.original, &project)?);
    let changes = if dialog.carry_changes && !same_tree {
        dialog.source.capture(&dialog.original)?
    } else {
        None
    };
    let skipped = changes
        .as_ref()
        .map_or(0, |changes| changes.skipped_entries.len());
    hisyocode_core::dlog::kv(
        "transfer.start",
        &[
            ("thread", &id.0),
            ("provider", dialog.target_provider.as_str()),
            ("remote", &target.remote.is_some().to_string()),
            ("worktree", &dialog.worktree().to_string()),
            (
                "files",
                &changes
                    .as_ref()
                    .map_or(0, WorkingTreeChanges::total_files)
                    .to_string(),
            ),
        ],
    );
    let value = |s: &str| (!s.trim().is_empty()).then_some(s.trim().to_owned());
    let worktree = if dialog.worktree() {
        let base = if dialog.destination == Destination::Worktree {
            value(&dialog.base)
        } else {
            None
        };
        Some(target.create(
            home,
            &project,
            &dialog.title,
            value(&dialog.branch).as_deref(),
            base.as_deref(),
        )?)
    } else {
        None
    };
    let result = (|| -> Result<StartedTransfer, TransferError> {
        let mut dest = RemoteDirectory {
            cwd: worktree
                .as_ref()
                .map_or_else(|| project.cwd.clone(), |tree| tree.cwd.clone()),
            location: project.location.clone(),
        };
        let change_target = RemoteDirectory {
            cwd: worktree
                .as_ref()
                .map_or_else(|| dest.cwd.clone(), |tree| tree.worktree_root.clone()),
            location: dest.location.clone(),
        };
        let relative_subdir = worktree.as_ref().and_then(|tree| tree.relative_subdir.as_deref());
        let applied = match changes.as_ref().filter(|changes| !changes.is_empty()) {
            Some(changes) => {
                let report = if let Some(remote) = &target.remote {
                    remote
                        .apply_changes(&change_target, changes, relative_subdir)
                        .map_err(|error| {
                            TransferError::remote(error, "変更を適用できたか確認できませんでした")
                        })?
                } else {
                    transfer::apply_changes_with_subdir(
                        &local_directory(&change_target)?,
                        changes,
                        relative_subdir,
                    )?
                };
                if let Some(cwd) = report.resolved_cwd {
                    dest.cwd = cwd;
                }
                changes.total_files()
            }
            None => 0,
        };
        let declared = hisyocode_core::mode_filter::declared_for(dialog.target_provider.as_str());
        let permission = hisyocode_core::mode_filter::allowed(declared.as_deref())
            .into_iter()
            .find(|mode| *mode == permission)
            .unwrap_or(PermissionMode::Supervised);
        let mut params = StartParams {
            project: None,
            side_session: false,
            account_profile: profile.clone(),
            cwd: dest.cwd.clone(),
            additional_folders: Vec::new(),
            model: same_provider.then(|| session.model.model.clone()).flatten(),
            permission_mode: permission,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            service_tier: None,
            effort: None,
            location: dest.location.clone(),
        };
        let status = supervisor
            .as_ref()
            .and_then(|sup| sup.status(dialog.live.as_ref().map_or(&id, |live| &live.thread_id)))
            .or_else(|| dialog.live.as_ref().map(|info| info.status));
        let native = native_id
            .filter(|native| {
                dest.location == dialog.original.location
                    && dialog.native_fork(Some(native), status)
            })
            .zip(supervisor.as_ref());
        let fork = native.is_some();
        hisyocode_core::dlog::kv(
            "transfer.conversation",
            &[("thread", &id.0), ("fork", &fork.to_string())],
        );
        let thread = if let Some((native_id, supervisor)) = native {
            let native_history = hisyocode_core::event_replay::fork_history_fallback(home, session)?;
            if dialog.target_provider.as_str() == "claude" && dialog.original.cwd != dest.cwd {
                thread_actions::copy_claude_fork_history(
                    home,
                    &dest.location,
                    profile.as_deref(),
                    &dialog.original.cwd,
                    &dest.cwd,
                    &native_id,
                )?;
            }
            params.fork_from_native_id = Some(native_id);
            supervisor
                .fork_owned(
                    home,
                    &dialog.target_provider,
                    params.clone(),
                    id.clone(),
                    dialog.title.clone(),
                    native_history,
                )
                .map_err(|error| error.to_string())?
        } else {
            let composed = dialog.switch_history.as_ref().map(|history| {
                provider_switch_ui::compose_switch_history(
                    &history.anchor,
                    Some(&history.chain),
                    &history.snapshots,
                    |key| provider_switch_ui::load_switch_segment(home, supervisor.as_ref(), key),
                )
                .0
            });
            params.initial_prompt = Some(transfer::build_transfer_prompt(
                composed.as_ref().unwrap_or(session),
                &dialog.original.cwd,
                applied,
                dialog.budget,
                &dialog.message,
            ));
            let client: &dyn AgentClient = target
                .remote
                .as_ref()
                .map_or(local.as_ref(), |remote| remote);
            let thread = if let Some(remote) = &target.remote {
                remote
                    .start_for_transfer(&dialog.target_provider, params.clone())
                    .map_err(|error| {
                        TransferError::remote(error, "移動先の起動結果を確認できませんでした")
                    })?
            } else {
                local.start(&dialog.target_provider, params.clone())?
            };
            if let Err(error) = client.set_name(&thread, &dialog.title) {
                hisyocode_core::dlog::kv(
                    "transfer.title",
                    &[("thread", &thread.0), ("error", &error)],
                );
            }
            thread
        };

        if let Some(computer) = &target.id {
            return Ok(StartedTransfer::Remote {
                computer: computer.clone(),
                name: target.name.clone(),
                thread,
                route: target.remote.as_ref().and_then(|remote| remote.route().cloned()),
            });
        }
        // The fork has already started. A send failure must leave its worktree and conversation intact.
        let send_error = (fork && !dialog.message.trim().is_empty())
            .then(|| local.send(&thread, &dialog.message).err())
            .flatten();
        let native_session_id = supervisor
            .as_ref()
            .and_then(|sup| sup.start_meta(&thread))
            .and_then(|(_, _, native)| native);
        Ok(StartedTransfer::Local(
            hisyocode_core::event_replay::ThreadMeta {
                side_session: false,
                account_profile: profile,
                thread_id: thread.0,
                agent: dialog.target_provider.0.clone(),
                cwd: Some(dest.cwd.to_string_lossy().into_owned()),
                location: Some(dest.location),
                title: Some(dialog.title.clone()),
                native_session_id,
                model: params.model,
                parent: dialog.source.id.is_none().then_some(id.0.clone()),
            },
            send_error,
        ))
    })();
    result
        .map(|started| (started, skipped, same_tree))
        .map_err(|error| match error {
            TransferError::Uncertain(mut message) => {
                if let Some(tree) = worktree.as_ref().filter(|tree| tree.created) {
                    message = format!(
                        "{message}。作成した worktree はそのまま残しています（{}）",
                        tree.worktree_root.display()
                    );
                }
                TransferError::Uncertain(message)
            }
            TransferError::Rejected(mut error) => {
                if let Some(tree) = worktree.as_ref().filter(|tree| tree.created) {
                    if let Err(cleanup) = target.cleanup(home, &project, tree, supervisor.as_ref())
                    {
                        error = format!("{error}（worktree の後始末にも失敗しました: {cleanup}）");
                    }
                }
                TransferError::Rejected(error)
            }
        })
}

#[derive(Debug)]
enum TransferError {
    Rejected(String),
    Uncertain(String),
}

impl From<String> for TransferError {
    fn from(error: String) -> Self {
        Self::Rejected(error)
    }
}

impl TransferError {
    fn remote(error: RemoteStartError, message: &str) -> Self {
        match error {
            RemoteStartError::Rejected(error) => Self::Rejected(error),
            RemoteStartError::Uncertain(error) => Self::Uncertain(format!("{message}（{error}）")),
        }
    }
}

impl RootView {
    pub(super) fn open_transfer_dialog(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("会話を選んでください")?;
        if key.0.starts_with("hermes:") {
            return Err("この会話は引き継げませんでした".into());
        }
        let local = Computer {
            id: None,
            name: "この PC".into(),
            remote: None,
            locations: self.live.locations.clone(),
            providers: self.live.providers.clone(),
        };
        let computer = |panel: &RemotePanel| Computer {
            id: Some(panel.remote.id.clone()),
            name: panel.remote.name.clone(),
            remote: Some(panel.agent()),
            locations: panel.panel.locations.clone(),
            providers: panel.panel.providers.clone(),
        };
        let (source, source_thread, session, info, location) =
            if let Some((remote, thread)) = self.selected_remote() {
                if !remote.connected() {
                    return Err("移動元の PC に接続できませんでした".into());
                }
                let session = remote
                    .session_ref(thread)
                    .ok_or("会話履歴を開けませんでした")?;
                let info = remote.panel.thread_info(&thread.0).cloned();
                let location = remote.panel.session_location(&session);
                (
                    computer(remote),
                    Some(thread.clone()),
                    session,
                    info,
                    location,
                )
            } else {
                let session = self
                    .list
                    .selected_snapshot()
                    .ok_or("会話を選んでください")?;
                let active = self.active_switch_session(&session);
                let location = self.live.session_location(active);
                let info = self.live.thread_info(&active.id.0).cloned();
                let active = if active.id == session.id {
                    session
                } else {
                    Arc::new(active.clone())
                };
                (local.clone(), None, active, info, location)
            };
        let cwd = session.cwd.clone().ok_or("作業フォルダがありません")?;
        let original = RemoteDirectory { cwd, location };
        let mut computers = Vec::new();
        if source.remote.is_some() {
            computers.push(local);
        }
        computers.extend(
            self.remotes
                .iter()
                .filter(|panel| panel.connected() && Some(&panel.remote.id) != source.id.as_ref())
                .map(computer),
        );
        let provider = info.as_ref().map_or_else(
            || thread_actions::session_provider(&session),
            |info| info.provider.clone(),
        );
        let switch_history = source
            .id
            .is_none()
            .then(|| self.transfer_switch_history(&key))
            .flatten();
        let title = self
            .presented_title(
                switch_history
                    .as_ref()
                    .map_or(&session, |history| &history.anchor),
            )
            .to_owned();
        let folder = original.cwd.to_string_lossy().into_owned();
        self.leave_fullscreen_terminal();
        self.focus_composer();
        let opened = Instant::now();
        self.transfer_dialog = Some(TransferDialog {
            key,
            opened,
            source: source.clone(),
            source_thread,
            original: original.clone(),
            session,
            switch_history,
            provider: provider.clone(),
            live: info,
            title,
            computers,
            computer: 0,
            destination: Destination::Folder,
            location: original.location.clone(),
            target_provider: provider,
            folder,
            branch: String::new(),
            base: String::new(),
            message: String::new(),
            field: TransferField::Folder,
            remote_worktree: false,
            carry_changes: false,
            budget: 8 * 1024,
            preview: None,
            error: None,
        });
        self.load_transfer_preview(source, original, opened)
    }

    fn load_transfer_preview(
        &mut self,
        source: Computer,
        project: RemoteDirectory,
        opened: Instant,
    ) -> Result<(), String> {
        self.background_transfer(
            "transfer.preview",
            move || TransferPreview {
                branches: source.branches(&project),
                changes: source.changes_summary(&project),
            },
            move |root, preview| {
                if let Some(dialog) = root.transfer_dialog.as_mut().filter(|dialog| dialog.opened == opened) {
                    dialog.carry_changes = matches!(&preview.changes, Ok(Some(summary)) if summary.tracked_count + summary.untracked_count + summary.skipped_entries.len() > 0);
                    dialog.preview = Some(Arc::new(preview));
                }
                Ok(())
            },
        )
    }

    fn transfer_switch_history(&self, key: &ThreadKey) -> Option<SwitchHistory> {
        let anchor = self.provider_switch.store.resolve_anchor(key);
        let chain = self.provider_switch.store.chains.get(&anchor)?;
        if chain.segments.len() < 2 {
            return None;
        }
        Some(SwitchHistory {
            anchor: self.list.selected_snapshot()?,
            snapshots: self.provider_switch_snapshots(chain),
            chain: chain.clone(),
        })
    }

    pub(super) fn close_transfer_dialog(&mut self) {
        if self.transfer_dialog.take().is_some() {
            self.focus_composer();
        }
    }

    pub(super) fn close_transfer_on_selection(&mut self, key: &ThreadKey) {
        if self
            .transfer_dialog
            .as_ref()
            .is_some_and(|dialog| &dialog.key != key)
        {
            self.close_transfer_dialog();
        }
    }

    pub(super) fn transfer_dialog_key(&mut self, stroke: &str) -> Result<(), String> {
        match stroke {
            "escape" => {
                if self.context_menu.take().is_none() {
                    self.close_transfer_dialog();
                }
            }
            "enter" => self.confirm_transfer()?,
            "tab" | "shift-tab" => {
                if let Some(dialog) = &mut self.transfer_dialog {
                    let fields: &[TransferField] = match dialog.destination {
                        Destination::Folder => &[TransferField::Folder, TransferField::Message],
                        Destination::Worktree => &[
                            TransferField::Branch,
                            TransferField::Base,
                            TransferField::Message,
                        ],
                        Destination::Computer if dialog.remote_worktree => &[
                            TransferField::Folder,
                            TransferField::Branch,
                            TransferField::Message,
                        ],
                        Destination::Computer => &[TransferField::Folder, TransferField::Message],
                    };
                    let index = fields
                        .iter()
                        .position(|field| field == &dialog.field)
                        .unwrap_or(0);
                    let step = if stroke == "tab" { 1 } else { fields.len() - 1 };
                    dialog.field = fields[(index + step) % fields.len()];
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn background_transfer<T: Send + 'static>(
        &mut self,
        name: &'static str,
        work: impl FnOnce() -> T + Send + 'static,
        complete: impl FnOnce(&mut Self, T) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.desktop_services {
            self.local_jobs.push((
                name,
                Box::new(move || {
                    let result = work();
                    Ok(Box::new(move |root| complete(root, result)))
                }),
            ));
            Ok(())
        } else {
            complete(self, work())
        }
    }

    fn confirm_transfer(&mut self) -> Result<(), String> {
        if !self
            .transfer_dialog
            .as_ref()
            .is_some_and(TransferDialog::ready)
        {
            return Ok(());
        }
        let mut snapshot = self.transfer_dialog.take().expect("ready transfer dialog");
        snapshot.error = None;
        self.focus_composer();
        let mut dialog = snapshot.clone();
        if let Some((source_id, source_thread)) =
            dialog.source.id.as_ref().zip(dialog.source_thread.as_ref())
        {
            if let Some(session) = self
                .remotes
                .iter()
                .find(|panel| &panel.remote.id == source_id)
                .and_then(|panel| panel.session_ref(source_thread))
            {
                dialog.session = session;
            }
        } else if self.displayed_key().as_ref() == Some(&dialog.key) {
            dialog.switch_history = self
                .transfer_switch_history(&dialog.key)
                .or(dialog.switch_history);
        }
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let local = self.live.client();
        let permission = self.current_permission();
        let generation = self.selection_revision;
        let key = dialog.key.clone();
        let parent = dialog.source.id.is_none().then(|| key.clone());
        self.background_transfer(
            "thread.transfer",
            move || start_transfer(dialog, &home, local, permission),
            move |root, result| {
                let current = root.selection_revision == generation
                    && root.displayed_key().as_ref() == Some(&key);
                let (started, skipped, same_tree) = match result {
                    Ok(started) => started,
                    Err(error) => {
                        let (retry, message) = match error {
                            TransferError::Rejected(message) => (true, message),
                            TransferError::Uncertain(message) => (false, message),
                        };
                        hisyocode_core::dlog::err("transfer.start", &message);
                        if retry && current && root.transfer_dialog.is_none()
                            && !root.fullscreen_terminal() && root.composer.draft.is_empty()
                        {
                            snapshot.error = Some(message);
                            let preview = snapshot.preview.is_none().then(|| {
                                snapshot.opened = Instant::now();
                                (
                                    snapshot.source.clone(),
                                    snapshot.original.clone(),
                                    snapshot.opened,
                                )
                            });
                            root.transfer_dialog = Some(snapshot);
                            root.focus_composer();
                            if let Some((source, original, opened)) = preview {
                                root.load_transfer_preview(source, original, opened)?;
                            }
                        } else {
                            root.fill.announce_error(&message);
                            root.last_error = Some(message);
                        }
                        return Ok(());
                    }
                };
                let suffix = if skipped > 0 {
                    format!("（対象外 {skipped} 件）")
                } else if same_tree {
                    "（同じ作業ツリーの変更はそのままです）".into()
                } else {
                    String::new()
                };
                match started {
                    StartedTransfer::Local(meta, send_error) => {
                        let session = root.provisional_session(&meta);
                        let key = ThreadKey::of(&session);
                        if let Some(title) = &meta.title {
                            let undo = root.sidebar.store.set_title(
                                key.clone(),
                                title,
                                root.sidebar.now_ms.max(1),
                            );
                            root.sidebar.persist_title_change(undo);
                        }
                        if root.list.index_of(&key).is_none() {
                            root.provisional_owned.insert(meta.thread_id.clone(), meta);
                            root.list.push(session);
                        }
                        if let Some(parent) = parent {
                            root.sidebar.store.set_parent(
                                key.clone(),
                                Some(parent),
                                root.sidebar.now_ms,
                            );
                            root.sidebar.persist_now();
                        }
                        if current && root.transfer_dialog.is_none() {
                            root.select_key(&key);
                            root.focus_composer();
                        }
                        if let Some(error) = send_error {
                            root.thread_failed(
                                Some(key),
                                format!("再開時のメッセージを送信できませんでした（{error}）"),
                            )?;
                        }
                        root.sidebar
                            .show_toast(&format!("作業場所を移しました{suffix}"), false);
                    }
                    StartedTransfer::Remote {
                        computer,
                        name,
                        thread,
                        route,
                    } => {
                        let key = ThreadKey(format!("@{computer}:{}", thread.0));
                        root.record_remote_launch_route(key, route);
                        if let Some(remote) = root
                            .remotes
                            .iter_mut()
                            .find(|remote| remote.remote.id == computer)
                        {
                            remote.poll_soon();
                        }
                        if current && root.transfer_dialog.is_none() {
                            root.select_remote(computer, thread);
                            root.focus_composer();
                        }
                        root.sidebar
                            .show_toast(&format!("{name} に作業を移しました{suffix}"), false);
                    }
                }
                Ok(())
            },
        )
    }

    pub(super) fn render_transfer_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.transfer_dialog.as_ref()?;
        let lang = self.fill.prefs.language;
        let theme = Theme::current();
        let button = |id: (&'static str, usize), label: SharedString, active, available| {
            ui::compact_button(
                id,
                label,
                ButtonVariant::Secondary,
                active,
                available,
                theme,
            )
        };
        let row = || div().flex().flex_wrap().items_center().gap_1();
        let field = |field, label, hint: &str, cx: &mut Context<Self>| {
            let shell = ui::input_shell(
                SharedString::from(format!("transfer-input-{field:?}")),
                dialog.field == field,
                false,
                theme,
            )
            .px_2()
            .py_1();
            let shell = shell.child(input_field(
                &self.text_input,
                InputField::Transfer(field),
                dialog.text(field),
                hint,
                cx,
            ));
            div().flex().flex_col().gap_1().child(label).child(shell)
        };
        let options = [
            (Destination::Folder, "同じフォルダ", true),
            (
                Destination::Worktree,
                "別の worktree",
                dialog.can_create_local_worktree(),
            ),
            (
                Destination::Computer,
                "接続先 PC",
                !dialog.computers.is_empty(),
            ),
        ];
        let mut surface = ui::modal_surface(theme)
            .id("transfer-body")
            .w(crate::theme::SHEET_W)
            .max_w_full()
            .max_h_full()
            .overflow_y_scroll()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.stop_propagation()),
            )
            .child(
                div()
                    .text_size(crate::theme::TEXT_BASE)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("作業場所を移す"),
            )
            .child(row().children(options.into_iter().enumerate().map(
                |(i, (destination, label, available))| {
                    button(
                        ("transfer-destination", i),
                        label.into(),
                        dialog.destination == destination,
                        available,
                    )
                    .on_click(cx.listener(move |root, _, window, cx| {
                        if available {
                            root.context_menu = None;
                            if let Some(dialog) = root.transfer_dialog.as_mut() {
                                dialog.select_destination(destination);
                            }
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        }
                    }))
                },
            )));
        if !dialog.can_create_local_worktree() {
            let reason = match dialog.preview.as_ref().map(|preview| &preview.branches) {
                None => "移動元を確認しています…".into(),
                Some(Ok(None)) => "移動元に Git リポジトリがありません".into(),
                Some(Ok(Some(_))) => "移動元にコミットがありません".into(),
                Some(Err(error)) => format!("移動元のブランチを確認できませんでした（{error}）"),
            };
            surface = surface.child(reason);
        }
        if dialog.destination == Destination::Computer {
            surface = surface.child(row().children(dialog.computers.iter().enumerate().map(
                |(i, computer)| {
                    button(
                        ("transfer-computer", i),
                        computer.name.clone().into(),
                        i == dialog.computer,
                        true,
                    )
                    .on_click(cx.listener(move |root, _, window, cx| {
                        if let Some(dialog) = root.transfer_dialog.as_mut() {
                            dialog.computer = i;
                            dialog.select_destination(Destination::Computer);
                        }
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
                },
            )));
        }
        if dialog.destination != Destination::Worktree {
            surface = surface
                .child(
                    row().children(dialog.target().locations.iter().enumerate().map(
                        |(i, location)| {
                            let target = dialog.target();
                            let label = if target.remote.is_some() {
                                RemotePanel::location_label_for(&target.name, location)
                            } else {
                                crate::live::location_label(location)
                            };
                            let selected = *location == dialog.location;
                            let location = location.clone();
                            button(("transfer-location", i), label.into(), selected, true).on_click(
                                cx.listener(move |root, _, window, cx| {
                                    if let Some(dialog) = root.transfer_dialog.as_mut() {
                                        dialog.location = location.clone();
                                    }
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            )
                        },
                    )),
                )
                .child(field(
                    TransferField::Folder,
                    "作業フォルダ",
                    "作業フォルダのパス",
                    cx,
                ));
        }
        let ready_providers = dialog
            .target()
            .providers
            .iter()
            .filter(|row| matches!(row.availability, Availability::Ready { .. }));
        surface = surface.child(row().children(ready_providers.enumerate().map(
            |(i, provider)| {
                let selected = provider.id == dialog.target_provider;
                let id = provider.id.clone();
                button(
                    ("transfer-provider", i),
                    crate::live::provider_label(id.as_str()).to_owned().into(),
                    selected,
                    true,
                )
                .on_click(cx.listener(move |root, _, window, cx| {
                    if let Some(dialog) = root.transfer_dialog.as_mut() {
                        dialog.target_provider = id.clone();
                    }
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
            },
        )));
        if dialog.destination == Destination::Computer {
            if !dialog
                .target()
                .providers
                .iter()
                .any(|row| matches!(row.availability, Availability::Ready { .. }))
            {
                surface = surface.child("移動先で使えるエージェントがありません");
            }
            surface = surface.child(
                ui::compact_button(
                    "transfer-new-worktree",
                    "新しい worktree を作る",
                    ButtonVariant::Secondary,
                    dialog.remote_worktree,
                    true,
                    theme,
                )
                .on_click(cx.listener(|root, _, window, cx| {
                    if let Some(dialog) = root.transfer_dialog.as_mut() {
                        dialog.remote_worktree = !dialog.remote_worktree;
                        dialog.field = if dialog.remote_worktree {
                            TransferField::Branch
                        } else {
                            TransferField::Folder
                        };
                    }
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
            );
        }
        if dialog.worktree() {
            surface = surface.child(field(
                TransferField::Branch,
                "ブランチ名",
                "空欄なら自動で付けます",
                cx,
            ));
        }
        if dialog.destination == Destination::Worktree {
            surface = surface.child(field(
                TransferField::Base,
                "起点ブランチ",
                "空欄なら現在のブランチ",
                cx,
            ));
            if let Some(Ok(Some(branches))) =
                dialog.preview.as_ref().map(|preview| &preview.branches)
            {
                surface = surface.child(row().children(branches.local.iter().enumerate().map(
                    |(i, branch)| {
                        let selected = dialog.base == *branch
                            || (dialog.base.is_empty()
                                && branches.current.as_ref() == Some(branch));
                        let branch = branch.clone();
                        button(("transfer-base", i), branch.clone().into(), selected, true)
                            .on_click(cx.listener(move |root, _, window, cx| {
                                if let Some(dialog) = root.transfer_dialog.as_mut() {
                                    dialog.base.clone_from(&branch);
                                }
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }))
                    },
                )));
            }
        }

        if dialog.same_folder()
            || (!dialog.worktree()
                && dialog.source.id == dialog.target().id
                && dialog.original.location == *dialog.target_location()
                && matches!(dialog.preview.as_ref().map(|preview| &preview.branches),
                Some(Ok(Some(branches))) if branches.root == dialog.project().cwd))
        {
            surface = surface.child("同じ作業ツリーの変更はそのまま残ります");
        } else {
            match dialog.preview.as_ref().map(|preview| &preview.changes) {
                Some(Ok(Some(summary))) if summary.tracked_count + summary.untracked_count > 0 => {
                    let tracked = summary.tracked_count;
                    let new = summary.untracked_count;
                    surface = surface.child(
                        row()
                            .child(
                                ui::compact_button(
                                    "transfer-carry",
                                    "未コミット変更を引き継ぐ",
                                    ButtonVariant::Secondary,
                                    dialog.carry_changes,
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |root, _, window, cx| {
                                        if let Some(dialog) = root.transfer_dialog.as_mut() {
                                            dialog.carry_changes = !dialog.carry_changes;
                                        }
                                        root.ensure_focus(cx).focus(window);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(format!("変更 {tracked} 件・新規 {new} 件")),
                    );
                }
                Some(Ok(_)) => surface = surface.child("未コミット変更はありません"),
                Some(Err(error)) => surface = surface.child(error.clone()),
                None => surface = surface.child("未コミット変更を確認しています…"),
            }
        }
        if let Some(Ok(Some(summary))) = dialog.preview.as_ref().map(|preview| &preview.changes) {
            if !summary.skipped_entries.is_empty() {
                surface = surface.child(format!(
                    "対象外 {} 件（リンク・入れ子リポジトリなど）",
                    summary.skipped_entries.len()
                ));
            }
        }
        if dialog.native_fork(
            dialog.native_hint(),
            dialog.live.as_ref().map(|info| info.status),
        ) {
            surface = surface.child("会話履歴をそのまま引き継ぎます");
        } else {
            surface = surface.child(row().child("会話の抜粋を引き継ぎます").children(
                [4, 8, 16].into_iter().map(|kb| {
                    button(
                        ("transfer-budget", kb),
                        format!("{kb} KB").into(),
                        dialog.budget == kb * 1024,
                        true,
                    )
                    .on_click(cx.listener(move |root, _, window, cx| {
                        if let Some(dialog) = root.transfer_dialog.as_mut() {
                            dialog.budget = kb * 1024;
                        }
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
                }),
            ));
        }
        if let Some(error) = &dialog.error {
            surface = surface.child(ui::error_banner_shell(theme).child(hisyocode_core::i18n::format_error(lang, error)));
        }
        surface = surface
            .child(field(
                TransferField::Message,
                "再開時のメッセージ",
                "任意",
                cx,
            ))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        ui::compact_button(
                            "transfer-cancel",
                            "キャンセル",
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(|root, _, _, cx| {
                            root.close_transfer_dialog();
                            cx.notify();
                        })),
                    )
                    .child(
                        ui::compact_button(
                            "transfer-confirm",
                            "移して再開",
                            ButtonVariant::Primary,
                            false,
                            dialog.ready(),
                            theme,
                        )
                        .on_click(cx.listener(|root, _, _, cx| {
                            root.last_error = root.confirm_transfer().err();
                            cx.notify();
                        })),
                    ),
            );
        Some(
            div()
                .id("transfer-dialog")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::scrim("transfer-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|root, _, _, cx| {
                                root.close_transfer_dialog();
                                cx.notify();
                            }),
                        ),
                )
                .child(surface)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::InputHandler;
    use hisyocode_core::agent::FakeScript;

    fn fixture(cwd: &Path, home: &Path) -> RootView {
        let mut session =
            super::super::tests::session("source-conversation", "元の会話", TurnStatus::Completed);
        session.cwd = Some(cwd.to_owned());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.term_base = Some(home.to_owned());
        root
    }

    #[gpui::test]
    fn transfer_dialog_accepts_platform_text_and_closes_on_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| fixture(temp.path(), temp.path()));
        view.update(cx, |root, cx| {
            root.dispatch("thread.transfer").unwrap();
            root.transfer_dialog.as_mut().unwrap().field = TransferField::Message;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "つづき", Some(3..3), window, cx);
            assert_eq!(input.marked_text_range(window, cx), Some(0..3));
            input.replace_text_in_range(None, "続き", window, cx);
        });
        view.update(cx, |root, _| {
            assert_eq!(root.transfer_dialog.as_ref().unwrap().message, "続き");
            let other = super::super::tests::session(
                "other-conversation",
                "他の会話",
                TurnStatus::Completed,
            );
            let key = ThreadKey::of(&other);
            root.list.push(other);
            root.select_key(&key);
            assert!(root.transfer_dialog.is_none());
        });
    }

    #[test]
    fn transfer_failure_keeps_submitted_fields_and_allows_retry() {
        let temp = tempfile::tempdir().unwrap();
        let mut root = fixture(temp.path(), temp.path());
        root.dispatch("thread.transfer").unwrap();
        let dialog = root.transfer_dialog.as_mut().unwrap();
        dialog.folder = temp.path().join("missing").to_string_lossy().into_owned();
        dialog.message = "続きを確認して".into();
        root.desktop_services = true;
        root.confirm_transfer().unwrap();
        assert!(root.transfer_dialog.is_none());
        assert!(!matches!(
            root.input_target(),
            Some(InputField::Transfer(_))
        ));
        root.close_transfer_dialog();
        root.confirm_transfer().unwrap();
        assert_eq!(root.local_jobs.len(), 1);

        let (_, job) = root.local_jobs.pop().unwrap();
        job().unwrap()(&mut root).unwrap();
        let dialog = root.transfer_dialog.as_ref().unwrap();
        assert!(dialog.ready());
        assert!(dialog.folder.ends_with("missing"));
        assert_eq!(dialog.message, "続きを確認して");
        assert!(dialog.error.is_some());
    }

    #[test]
    fn transfer_ui_notifies_on_failure_without_interrupting_the_composer_or_terminal() {
        let temp = tempfile::tempdir().unwrap();
        for (fullscreen, draft) in [(false, "次のメッセージ"), (true, "")] {
            let mut root = fixture(temp.path(), temp.path());
            root.dispatch("thread.transfer").unwrap();
            root.transfer_dialog.as_mut().unwrap().folder =
                temp.path().join("missing").to_string_lossy().into_owned();
            root.desktop_services = true;
            root.confirm_transfer().unwrap();
            if fullscreen {
                root.toggle_fullscreen_terminal(true).unwrap();
            }
            root.composer.draft = draft.into();

            let (_, job) = root.local_jobs.pop().unwrap();
            job().unwrap()(&mut root).unwrap();
            assert!(root.transfer_dialog.is_none());
            assert_eq!(root.composer.draft, draft);
            assert_eq!(root.fullscreen_terminal(), fullscreen);
            assert!(root.last_error.unwrap().contains("移動先の作業フォルダ"));
        }
    }

    #[test]
    fn transfer_ui_leaves_a_new_conversation_and_dialog_open_after_a_failure() {
        let temp = tempfile::tempdir().unwrap();
        let mut root = fixture(temp.path(), temp.path());
        root.dispatch("thread.transfer").unwrap();
        root.transfer_dialog.as_mut().unwrap().folder =
            temp.path().join("missing").to_string_lossy().into_owned();
        root.desktop_services = true;
        root.confirm_transfer().unwrap();

        let mut other =
            super::super::tests::session("other-conversation", "他の会話", TurnStatus::Completed);
        other.cwd = Some(temp.path().to_owned());
        let key = ThreadKey::of(&other);
        root.list.push(other);
        root.select_key(&key);
        root.dispatch("thread.transfer").unwrap();
        let (_, job) = root.local_jobs.remove(0);
        job().unwrap()(&mut root).unwrap();
        assert_eq!(root.displayed_key(), Some(key.clone()));
        let dialog = root.transfer_dialog.as_ref().unwrap();
        assert_eq!(dialog.key, key);
        assert!(dialog.error.is_none());
        assert!(root
            .last_error
            .as_deref()
            .unwrap()
            .contains("移動先の作業フォルダ"));
    }

    #[test]
    fn switched_conversation_uses_all_segments_even_without_the_composed_cache() {
        use hisyocode_core::provider_switch::SwitchSegment;

        let temp = tempfile::tempdir().unwrap();
        let mut root = fixture(temp.path(), temp.path());
        let mut anchor = (*root.list.selected_snapshot().unwrap()).clone();
        anchor.turns[0].items.push(TurnItem::UserMessage {
            text: "最初のAIへの依頼".into(),
        });
        let mut active = super::super::tests::session("active", "後の会話", TurnStatus::Completed);
        active.cwd = Some(temp.path().to_owned());
        active.turns[0].items.push(TurnItem::UserMessage {
            text: "次のAIへの依頼".into(),
        });
        let segments = [&anchor, &active].map(|session| SwitchSegment {
            key: ThreadKey::of(session),
            provider: "codex".into(),
            model: None,
            started_at: None,
        });
        let mut script = FakeScript::new("target");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        root.dispatch("thread.transfer").unwrap();
        let mut dialog = root.transfer_dialog.take().unwrap();
        assert!(dialog.native_fork(dialog.native_hint(), Some(SessionStatus::Idle)));
        root.provider_switch.store.chains.insert(
            dialog.key.clone(),
            SwitchChain {
                anchor: dialog.key.clone(),
                segments: segments.to_vec(),
                pending: None,
            },
        );
        let mut history = root.transfer_switch_history(&dialog.key).unwrap();
        history.anchor = Arc::new(anchor);
        history.snapshots = vec![Some(active)];
        dialog.switch_history = Some(history);
        assert!(!dialog.native_fork(dialog.native_hint(), Some(SessionStatus::Idle)));
        let (started, _, _) = start_transfer(
            dialog,
            temp.path(),
            root.live.client(),
            PermissionMode::Supervised,
        )
        .unwrap();
        let StartedTransfer::Local(meta, _) = started else {
            panic!("local transfer expected")
        };
        let supervisor = root.live.supervisor_handle().unwrap();
        let thread = ThreadId(meta.thread_id);
        let params = supervisor.start_meta(&thread).unwrap().1;
        assert!(params.fork_from_native_id.is_none());
        let prompt = params.initial_prompt.unwrap();
        assert!(
            prompt.contains("最初のAIへの依頼") && prompt.contains("次のAIへの依頼"),
            "{prompt}"
        );
        assert_eq!(
            supervisor
                .list()
                .into_iter()
                .find(|info| info.thread_id == thread)
                .unwrap()
                .prompt_title
                .as_deref(),
            Some("元の会話")
        );
    }

    #[test]
    fn remote_start_result_controls_cleanup_and_title_setting() {
        use serde_json::{json, Value};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;
        use std::time::Duration;

        fn read_request(stream: &mut TcpStream) -> hisyocode_server::RpcRequest {
            let mut reader = BufReader::new(stream);
            let mut length = None;
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
                if let Some(value) = header.strip_prefix("Content-Length: ") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        let temp = tempfile::tempdir().unwrap();
        for case in ["disconnect", "rejected", "started"] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let done = AtomicBool::new(false);
            let mut root = fixture(temp.path(), temp.path());
            root.dispatch("thread.transfer").unwrap();
            let mut dialog = root.transfer_dialog.take().unwrap();
            dialog.computers.push(Computer {
                id: Some("remote".into()),
                name: "接続先".into(),
                remote: Some(RemoteAgent::new(format!("http://{address}"), "test")),
                locations: vec![Location::Native],
                providers: vec![ProviderInfo {
                    id: dialog.target_provider.clone(),
                    capabilities: hisyocode_core::agent::Capabilities::none(),
                    availability: Availability::Ready {
                        version: "test".into(),
                    },
                }],
            });
            dialog.destination = Destination::Computer;
            dialog.remote_worktree = true;
            root.transfer_dialog = Some(dialog);
            let (result, requests) = thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut requests = Vec::new();
                    while !done.load(Ordering::Acquire) {
                        let mut stream = match listener.accept() {
                            Ok((stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                stream
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(1));
                                continue;
                            }
                            Err(error) => panic!("{error}"),
                        };
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let request = read_request(&mut stream);
                        let answer: Option<Value> = match (request.method.as_str(), request.body["op"].as_str()) {
                            ("agent.projectGit", Some("createWorktree")) => Some(json!({
                                "id": request.id, "body": {
                                    "worktree_root": "/remote/worktree",
                                    "cwd": "/remote/worktree/sub", "branch": "task", "created": true, "branch_created": true,
                                },
                            })),
                            ("agent.start", _) if case == "disconnect" => None,
                            ("agent.start", _) if case == "rejected" => Some(json!({"id": request.id, "error": "拒否"})),
                            ("agent.start", _) => Some(json!({"id": request.id, "body": {"threadId": "remote-thread"}})),
                            _ => Some(json!({"id": request.id, "body": null})),
                        };
                        requests.push(request);
                        if let Some(answer) = answer {
                            let body = answer.to_string();
                            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
                        }
                    }
                    requests
                });
                let result = root.confirm_transfer();
                done.store(true, Ordering::Release);
                (result, worker.join().unwrap())
            });

            assert!(result.is_ok());
            assert_eq!(requests[0].body["op"], "createWorktree");
            assert_eq!(requests[1].method, "agent.start");
            assert_eq!(requests[1].body["cwd"], "/remote/worktree/sub");
            match case {
                "disconnect" => {
                    assert!(root.transfer_dialog.is_none());
                    let error = root.last_error.as_deref().unwrap();
                    assert!(
                        error.contains("起動結果を確認できませんでした")
                            && error.contains("/remote/worktree")
                    );
                    assert_eq!(requests.len(), 2);
                }
                "rejected" => {
                    assert_eq!(
                        root.transfer_dialog.as_ref().unwrap().error.as_deref(),
                        Some("拒否")
                    );
                    assert_eq!(requests[2].body["op"], "cleanupWorktree");
                    assert_eq!(requests[2].body["deleteBranch"], "task");
                    assert_eq!(requests[2].body["path"], "/remote/worktree");
                }
                _ => {
                    assert!(root.transfer_dialog.is_none());
                    assert_eq!(requests[2].method, "agent.setName");
                    assert_eq!(requests[2].body["name"], "元の会話");
                }
            }
        }
    }

    #[test]
    fn starts_worktree_with_handoff_and_preserves_the_source() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let git = |args: &[&str]| {
            let output = hisyocode_core::sys::cmd("git")
                .current_dir(&source)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "core.autocrlf", "false"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(source.join("tracked"), "base\n").unwrap();
        git(&["add", "tracked"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "initial",
        ]);
        std::fs::write(source.join("tracked"), "source change\n").unwrap();
        std::fs::write(source.join("untracked"), "new file").unwrap();

        let mut root = fixture(&source, temp.path());
        let mut script = FakeScript::new("native-target");
        script.provider_id = Some("codex".into());
        script.capabilities.fork = false;
        root.live = LivePanel::fake(script);
        root.dispatch("thread.transfer").unwrap();
        let dialog = root.transfer_dialog.as_mut().unwrap();
        assert!(dialog.carry_changes);
        assert!(dialog.same_folder());
        dialog.select_destination(Destination::Worktree);
        dialog.branch = "transfer-test".into();
        dialog.base = "main".into();
        dialog.message = "続きを確認して".into();
        root.handle_key("enter").unwrap();

        let dest = root.list.selected_snapshot().unwrap();
        let cwd = dest.cwd.as_deref().unwrap();
        assert_ne!(cwd, source);
        let title = root
            .sidebar
            .store
            .threads
            .get(&ThreadKey::of(&dest))
            .unwrap()
            .title
            .as_deref();
        assert_eq!(title, Some("元の会話"));
        assert_eq!(
            std::fs::read_to_string(cwd.join("tracked")).unwrap(),
            "source change\n"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("untracked")).unwrap(),
            "new file"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("tracked")).unwrap(),
            "source change\n"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("untracked")).unwrap(),
            "new file"
        );
        let supervisor = root.live.supervisor_handle().unwrap();
        let params = supervisor
            .start_meta(&ThreadId(dest.id.0.clone()))
            .unwrap()
            .1;
        let prompt = params.initial_prompt.unwrap();
        assert_eq!(
            hisyocode_core::provider_switch::strip_handoff_prompt(&prompt),
            "続きを確認して"
        );
        assert!(prompt.contains("引き継いだ変更: 2 件"));
    }
}
