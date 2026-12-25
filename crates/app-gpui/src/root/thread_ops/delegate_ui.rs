use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

use gpui::{AnyElement, Context, MouseButton, SharedString, div, prelude::*};
use hisyocode_core::agent::{
    StartParams,
    delegate::{DelegateError, DelegateRequest, Delegated, RemoteDelegation, WorktreeChoice},
};
use hisyocode_core::{dlog, remote::transfer};
use hisyocode_server::rpc::agent_rpc::RemoteDirectory;

use super::fanout_ui::Destination;
use super::text_input::{InputField, input_field};
use super::*;
use crate::remote::{RemoteAgent, RemoteStartError};
use crate::ui::{self, ButtonVariant};
use hisyocode_core::session::PermissionMode;

mod launch;
mod mention;
mod reply_watch;

use reply_watch::{same_folder, show_delegate_success, start_cross_pc, watch_reply, WatchCancellation};
#[cfg(test)]
use reply_watch::ReplyWatch;
pub(in crate::root) use reply_watch::{DelegationWatch, child_key};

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

pub(in crate::root) struct DelegateDialog {
    parent: ThreadKey,
    opened: Instant,
    target: Target,
    pub(in crate::root) field: DelegateField,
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
    pub(in crate::root) fn text(&self, field: DelegateField) -> &str {
        match field {
            DelegateField::Folder => &self.folder,
            DelegateField::Branch => &self.branch,
            DelegateField::Task => &self.task,
        }
    }

    pub(in crate::root) fn set_text(&mut self, field: DelegateField, text: String) {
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

impl RootView {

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

    pub(in crate::root) fn delegation_composer_draft(&self) -> String {
        if self.composer_answers_question() || self.composer_secret() {
            String::new()
        } else {
            self.composer.draft.clone()
        }
    }

    pub(in crate::root) fn open_delegate_dialog(&mut self) -> Result<(), String> {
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

    pub(in crate::root) fn close_delegate_dialog(&mut self) {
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

    pub(in crate::root) fn close_delegate_on_selection(&mut self, key: &ThreadKey) {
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

    pub(in crate::root) fn delegate_dialog_key(&mut self, stroke: &str) -> Result<(), String> {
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

    pub(in crate::root) fn delegate_models_needed(&self, remote: &str) -> bool {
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

impl RootView {

    pub(in crate::root) fn render_delegate_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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

#[cfg(test)]
mod tests;
