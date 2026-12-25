//! 入力欄のポップオーバーと、最初の送信まで実プロセスを持たない新規スレッド。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{ScrollHandle, ScrollStrategy, UniformListScrollHandle};
use hisyocode_core::agent::{Availability, CodexSpeed, StartParams};
use hisyocode_core::providers::model_catalog::Model;
use hisyocode_core::providers::model_prefs::FavoriteModel;
use hisyocode_core::session::PermissionMode;
use hisyocode_core::project::workspaces::same_folder;

use super::*;

mod view;
mod folder_browser;

pub(in crate::root) use view::permission_icon;

use folder_browser::FolderBrowser;

mod attachments;
mod fresh;
mod fresh_launch;
mod options;
mod picker;

use attachments::AttachmentResult;
pub(in crate::root) use attachments::{AttachmentJobs, AttachmentTarget};
pub(crate) use options::parse_reasoning_effort;
pub(in crate::root) use options::supports_ultracode;
use picker::{jump_row, model_matches, provider_disabled, PickerFocus, PickerRow, ProviderTab};
#[cfg(test)]
use picker::{adjacent_provider, ranked_models, ThreadAccount};
pub(in crate::root) use picker::{ModelRow, Picker, ranked_catalog_models};

pub(in crate::root) fn live_model_options(provider: &str) -> bool {
    matches!(provider, "codex" | "claude" | "opencode" | "agy" | "grok" | "cursor" | "devin" | "deepseek")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::root) enum ComposerMenu {
    Model,
    Approval,
    Actions,
    Overflow,
    Folder,
    WorkspaceFolders,
    Project,
    Location,
    Stashes,
}

#[derive(Default)]
pub(in crate::root) struct FreshThread {
    pub(in crate::root) account_profile: Option<String>,
    pub(in crate::root) provider_accounts: BTreeMap<String, Option<String>>,
    link_provider: bool,
    link_model: bool,
    pub(in crate::root) open: bool,
    pub(in crate::root) plan_mode: bool,
    pub(in crate::root) cwd: String,
    pub(in crate::root) workspace: Option<u64>,
    pub(in crate::root) project: Option<hisyocode_core::project::work_split::UuidString>,
    /// 調整役がいないプロジェクトで、普通のスレッドを選んだ。
    pub(in crate::root) ordinary: bool,
    pub(in crate::root) provider: Option<ProviderId>,
    pub(in crate::root) location: Location,
    pub(in crate::root) remote: Option<String>,
    pub(in crate::root) previous_composer: Option<Composer>,
    empty_initialized: bool,
    pub(in crate::root) waiting_default_permission: bool,
    pub(in crate::root) permission_overridden: bool,
    pub(in crate::root) worktree: Option<bool>,
    pub(in crate::root) worktree_base: Option<String>,
    pub(in crate::root) worktree_branch: Option<String>,
}

pub(in crate::root) struct FreshFollowup {
    draft: PromptStash,
    text: String,
    images: Vec<PathBuf>,
    at_ms: u64,
}

#[derive(Clone)]
struct FreshLaunchRequest {
    provider: ProviderId,
    params: StartParams,
    worktree: Option<FreshWorktree>,
    checkpoint_folders: super::CheckpointFolders,
    started: bool,
}

#[derive(Clone)]
enum FreshWorktree {
    Create { project: hisyocode_core::terminal::ProjectDirectory, branch: Option<String>, base: Option<String> },
    RetrySetup { source: hisyocode_core::terminal::ProjectDirectory, main_repo: hisyocode_core::terminal::ProjectDirectory, worktree_root: hisyocode_core::terminal::ProjectDirectory, action_target: hisyocode_core::terminal::ProjectDirectory },
}

pub(in crate::root) struct FreshLaunch {
    pub(in crate::root) preview: Session,
    pub(in crate::root) project: Option<hisyocode_core::project::work_split::UuidString>,
    pub(in crate::root) workspace: Option<u64>,
    coordinator: bool,
    state: FreshLaunchState,
}

enum FreshLaunchState {
    Starting,
    Sent,
    Failed {
        error: String,
        setup_failure: Option<hisyocode_core::git::worktrees::WorktreeSetupFailure>,
        draft: Option<PromptStash>,
        request: Box<FreshLaunchRequest>,
    },
}

impl FreshLaunch {
    pub(in crate::root) fn starting_coordinator(&self, project: &hisyocode_core::project::work_split::UuidString) -> bool {
        self.coordinator && self.project.as_ref() == Some(project) && matches!(self.state, FreshLaunchState::Starting)
    }

    pub(in crate::root) fn sent(&self) -> bool {
        matches!(self.state, FreshLaunchState::Sent)
    }

    pub(in crate::root) fn history_ready(&self, session: &Session) -> bool {
        session.turns.iter().flat_map(|turn| &turn.items)
            .any(|item| matches!(item, TurnItem::UserMessage { .. } | TurnItem::Attachment { .. }))
    }
}

#[cfg(test)]
mod tests;
