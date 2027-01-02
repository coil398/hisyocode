use crate::ui_diagnostics;
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{ExternalPaths, Animation, AnimationExt,
    App, Bounds, ClickEvent, Context, FocusHandle, KeyDownEvent, Keystroke, SharedString,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, rgb, size,
};
use hisyocode_core::desktop::deep_link::{self, DeepLink};
use hisyocode_core::queue::{AutoResume, QueueItem, QueueStore, ThreadState};
use hisyocode_core::session::{AgentKind, ErrorClass, Session, TurnItem, TurnStatus};
use hisyocode_core::agent::{parse_slash, ApprovalDecision, ApprovalKind, ApprovalRequest, Capabilities, ProviderId, SessionStatus, SlashCommand, SlashOp, StartParams, ThreadId, ThreadInfo, TurnOptions};
use hisyocode_core::agent::delegate;
use hisyocode_core::agent::location::Location;
use hisyocode_core::git::checkpoint::{RepoRestorePreview, RepoRestoreStatus, RepoTarget};
use hisyocode_core::text::edit::{RollbackEntry, RollbackScope, available_scopes, rollback_entries};
use hisyocode_core::text::links::{self, Remote};
use hisyocode_core::providers::model_catalog::{self, ModelCatalog};
use hisyocode_core::providers::model_prefs::{self, ModelPrefs};
use hisyocode_core::terminal::{ProjectDirectory, ProjectTerminal};
use hisyocode_core::project::project_actions;
use project_terminal::{is_terminal_only, ActionStart, CheckpointFolders, repo_targets};
use hisyocode_core::threads::{self, ThreadKey};
use hisyocode_core::usage::usage_history::{ThreadBreakdown, Totals};
use hisyocode_core::ui_prefs::ThreadInfoItem;
use hisyocode_core::git::worktrees::{self, ArchivedWorktree, WorktreeCandidate};

use crate::composer::{Attachment, Composer, PromptStash};
use crate::find::FindBar;
use crate::keys;
use crate::live::{AgentClient, LivePanel, ResumeAttempt};
use crate::palette::Palette;
use hisyocode_core::{i18n::{self, ui_label}, ui_prefs::UiLanguage};
use crate::remote::{RemoteAgent, RemotePanel};
use crate::session_list::{self, RowStatus, SessionList};
use crate::settings::Settings;
use crate::sidebar::{ARCHIVE_SECTION, DONE_SECTION, Sidebar};
use crate::theme::{Theme, ThemePreset};
use crate::ui::{icon, icon_button, ButtonVariant, Icon};
use hisyocode_core::ui_prefs::{TextSize, TranscriptDetail};

pub(crate) use pending_prompt::PendingPrompt;
pub(super) mod app_control_ui;
mod window_capture_ui;

mod automation;
mod composer;
mod git;
mod panel;
mod plugins;
mod preview;
mod project;
mod settings;
mod sidebar;
mod terminal;
mod thread_ops;
mod transcript;

use automation::{automation_ui, schedule_ui};
use composer::{
    composer_controls, composer_mention, image_annotate, limit_fallback, pending_prompt, thread_drafts,
    voice, voice_conversation_ui,
};
pub(crate) use composer::provider_switch_ui;
use git::{git_flow_view, github_panel, project_git};
use panel::{plan_panel, right_panel};
use plugins::{hermes, plugins_ui};
pub(crate) use plugins::plugin_host;
use preview::{file_preview, link_menu, project_files};
use project::{
    project_assignments, project_board, project_memory, project_thread_picker, projects,
    session_groups_ui, workspaces,
};
use settings::{app_update, guest_ui, ops, provider_config, resources_view, usage_view};
pub(crate) use settings::{provider_accounts, provider_updates, remote_routes_ui};
use sidebar::{sidebar_filter, sidebar_index, sidebar_reorder};
pub(crate) use sidebar::unread;
use terminal::{terminal_history_ui, terminal_worker};
pub(crate) use terminal::project_terminal;
use thread_ops::{
    child_controls_ui, delegate_ui, fanout_ui, finish_archive, thread_actions, transfer_ui,
    work_split_ui,
};
use transcript::{conversation_windows, session_grid, side_session, turn_spinner};
pub(crate) use transcript::{conversation_preview_view, live_duration};

mod approval;
mod buttons;
mod confirm;
mod diff_prompt;
mod dispatch;
mod input_keys;
mod jobs;
mod palette_layer;
mod remotes;
mod render;
mod startup;
mod window_title;

use approval::{action_summary, approval_action_button, approval_command_label};
use approval::questions::collect_input_answer;
use buttons::{
    button, command_button_with_tooltip, disclosure_icon, dispatch_icon_button, progress_count,
    split_button_shortcut,
};
#[cfg(test)]
use buttons::toolbar_button_tooltip;
pub(crate) use buttons::{command_button, toolbar_button};
use composer::queue::{GoalAction, force_queued_prompt, queue_thread_busy};
pub use composer::render::usage_limited;
use composer::send::{AcceptedPrompt, DUPLICATE_QUEUE_WINDOW, LocalSendTarget, QueueDelivery, QueuedLocalSend};
pub(crate) use composer::send::QueueSendAction;
use confirm::confirm_ignores_enter;
use diff_prompt::{ComposerSend, DiffPromptBatch};
use git::repo_ops::{display_path, display_path_with_style, is_linux_path};
use input_keys::keystroke_label;
use settings::storage::format_storage_bytes;
use sidebar::tree::{SidebarContext, SidebarFold, SidebarThreadRow, project_label_path};
#[cfg(test)]
use startup::{observe_main_window_close, start_refresh_tick, start_terminal_tick, start_terminal_wakeup};
pub use startup::{open, open_urls};
use thread_ops::fork_rollback::{ForkDialog, RollbackDialog};
#[cfg(test)]
use thread_ops::fork_rollback::RollbackFilePreview;
use thread_ops::goal_compact::{log_queue_send, thread_scoped_command};
use thread_ops::navigation::MessageJump;
use thread_ops::worktree_ops::{WorktreeArchiveWait, WorktreeCheck};
use transcript::detail::DetailFollow;
use transcript::thread_info::{
    context_gauge_hover, thread_rate_limit_warning, THREAD_INFO_WIDTH, ThreadHeaderData,
};
#[cfg(test)]
use transcript::thread_info::THREAD_INFO_PILL_WIDTH;
pub use window_title::{window_title, window_title_with_status};

struct DiffCommentBatch {
    cwd: std::path::PathBuf,
    comments: Vec<hisyocode_core::git::diff_comments::DiffComment>,
    started: Instant,
}

pub(crate) mod refresh;
mod root_regions;

use root_regions::WindowRegions;

use sidebar_filter::{SidebarFilter, SidebarMenu, ThreadRename};
use hisyocode_core::settings::sidebar_plugins::SidebarBlock;

use sidebar_index::{SidebarIndex, SidebarRequest, SidebarStatuses};

use refresh::RefreshState;
#[cfg(feature = "bench")]
pub mod bench;

use turn_spinner::{TurnSpinner, TurnSpinnerWindow};

use side_session::SideSession;

use composer_controls::{ComposerMenu, FreshLaunch, FreshThread, Picker};

use project_terminal::{LoginTerminal, PendingLogin, ProjectTerminals};

use terminal_worker::{Started as TerminalStarted, Workers as TerminalWorkers};

use right_panel::{PanelTab, RightPanel};
pub(crate) use right_panel::lsp_panel::source_kind_label as lsp_source_kind_label;

pub(crate) use link_menu::{DragLink, LinkItem};

use project_files::ProjectFiles;

use file_preview::{FileDrafts, FileTabScope, FileTabs, PreviewImage};

mod text_input;
pub(crate) use text_input::{InputField, TextInput, SelectableSpan, SelectableText, TextRegion, composer_input_field, input_field, palette_input_field, plugin_url_field, settings_filter_field, settings_filter_field_with_hint, terminal_input_field};

#[derive(Clone, PartialEq, Eq)]
struct ClaudeCommandSource {
    location: Location,
    cwd: Option<std::path::PathBuf>,
    additional_folders: Vec<String>,
}

#[derive(Clone)]
struct QueueEdit {
    key: ThreadKey,
    id: String,
    previous: PromptStash,
    previous_was_secret: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    List,
    Composer,
    Palette,
    Terminal,
    TerminalSearch,
    Files,
    FileFilter,
    DiffSearch,
    CommitMessage,
    PlanEditor,
    FileDocument,
    BrowserAddress,
    PreviewField(right_panel::PreviewField),
    DeviceText,
    IssueSearch,
    GithubDraft,
    HermesPanel,
    LoginTerminal,
    Settings,
    Find,
    Side,
    SidebarFilter,
    ThreadRename,
    ForkBranch,
    ChildFollowUp,
    ChildApprovalAnswer,
}

impl Focus {
    pub fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Composer => "composer",
            Self::Palette => "palette",
            Self::Terminal | Self::TerminalSearch | Self::LoginTerminal => "terminal",
            Self::Files | Self::FileFilter | Self::DiffSearch | Self::CommitMessage | Self::PlanEditor | Self::FileDocument | Self::BrowserAddress | Self::PreviewField(_) | Self::DeviceText | Self::IssueSearch | Self::GithubDraft => "files",
            Self::HermesPanel => "hermes",
            Self::Settings => "settings",
            Self::Find => "find",
            Self::Side => "side",
            Self::SidebarFilter | Self::ThreadRename => "list",
            Self::ForkBranch | Self::ChildFollowUp | Self::ChildApprovalAnswer => "composer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListMode {
    #[default]
    Status,
    Project,
}

impl ListMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Status => Self::Project,
            Self::Project => Self::Status,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Status => "状態で並べる",
            Self::Project => "フォルダで並べる",
        }
    }
}

type RemoteCompletion = Box<dyn FnOnce(&mut RootView) -> Result<(), String> + Send>;
type RemoteJob = Box<dyn FnOnce() -> Result<RemoteCompletion, String> + Send>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingConfirm {
    pub command: String,
    pub title: String,
    pub detail: String,
    thread_keys: Vec<ThreadKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusView {
    pub branch: Option<String>,
    pub worktree: Option<std::path::PathBuf>,
    pub changes: Vec<hisyocode_core::git::checkpoint::WorkingChange>,
    pub ahead_behind: Option<(u64, u64)>,
}

type SidebarLayout = (
    Vec<(String, String, Vec<ThreadKey>)>,
    BTreeMap<ThreadKey, ThreadKey>,
    BTreeMap<ThreadKey, Vec<ThreadKey>>,
);

pub(crate) struct TurnProgress {
    files: usize,
    commands: usize,
    activity: SharedString,
    activity_monospace: bool,
    reconnecting: bool,
}

impl TurnProgress {
    pub(crate) fn from_turn(turn: &hisyocode_core::session::Turn) -> Self {
        use hisyocode_core::session::tool_view::{activity_counts, turn_activity};
        let _span = hisyocode_core::dlog::slow("transcript.progress");
        let (files, commands) = activity_counts(turn);
        let activity = turn_activity(turn);
        Self { files, commands, activity: activity.text.into(), activity_monospace: activity.monospace, reconnecting: false }
    }
}

pub struct RootView {
    conversations: conversation_windows::ConversationWindows,
    session_grid: session_grid::SessionGrid,
    per_thread_revision: BTreeMap<ThreadKey, u64>,
    companion: Option<conversation_windows::Companion>,
    provider_switch: provider_switch_ui::ProviderSwitchUi,
    fork_dialog: Option<ForkDialog>,
    transfer_dialog: Option<transfer_ui::TransferDialog>,
    delegate_dialog: Option<delegate_ui::DelegateDialog>,
    work_splits: work_split_ui::WorkSplits,
    remote_delegations: Vec<delegate::RemoteDelegation>,
    delegation_watches: BTreeMap<ThreadKey, delegate_ui::DelegationWatch>,
    delegation_stop_revisions: BTreeMap<ThreadKey, u64>,
    delegation_cancellations: BTreeMap<ThreadKey, Vec<Arc<std::sync::atomic::AtomicBool>>>,
    fork_dialog_thread: Option<ThreadKey>,
    rollback_dialog: Option<RollbackDialog>,
    rollback_dialog_thread: Option<ThreadKey>,
    rollback_preview_generation: u64,
    turn_spinner: Option<TurnSpinner>,
    live_durations: Option<live_duration::LiveDurations>,
    window_regions: Option<WindowRegions>,
    region_notify_mask: Option<u8>,
    sidebar_inputs: Option<root_regions::SidebarInputs>,
    sidebar_layout_cache: Option<Rc<SidebarIndex>>,
    sidebar_order_saving: bool,
    sidebar_request: Option<Arc<SidebarRequest>>,
    sidebar_task: Option<gpui::Task<()>>,
    turn_progress_cache: OnceCell<TurnProgress>,
    fill_panel_cache: OnceCell<Vec<(&'static str, String)>>,
    /// 会話の詳細の追従スクロール。下端にいる間は、新しい発言が来たら下端へ送る。
    detail_scroll: gpui::ScrollHandle,
    detail_row_tops: Vec<gpui::Pixels>,
    detail_list: gpui::ListState,
    detail_list_widths: Option<(gpui::Pixels, gpui::Pixels)>,
    detail_rows: Arc<Vec<session_list::TranscriptRow>>,
    presented_transcript: Option<(ThreadKey, Arc<Vec<session_list::TranscriptRow>>)>,
    transcript_entrances: BTreeMap<session_list::TranscriptAppearance, Instant>,
    transcript_switch: Option<Instant>,
    detail_row_stamps: Vec<u64>,
    detail_list_key: Option<ThreadKey>,
    detail_list_hit: Option<(u32, usize)>,
    /// 直前の描画で仮想リストが並べた最初の行。下端に追従している間の可視範囲に使う。
    detail_list_drawn: Option<usize>,
    sidebar_scroll: gpui::ScrollHandle,
    keyboard_navigation: bool,
    list_stop_focused: bool,
    sidebar_filter: SidebarFilter,
    sidebar_menu: Option<SidebarMenu>,
    thread_rename: Option<ThreadRename>,
    thread_history: Vec<ThreadKey>,
    history_pos: usize,
    history_navigating: bool,
    sidebar_folds: std::cell::RefCell<BTreeMap<String, SidebarFold>>,
    sidebar_rows_seen: std::cell::RefCell<Option<BTreeMap<ThreadKey, Instant>>>,
    sidebar_drag: Option<(gpui::Pixels, u32)>,
    reveal_sidebar_selection: std::cell::Cell<bool>,
    reveal_sidebar_archive: std::cell::Cell<bool>,
    detail_follow: DetailFollow,
    follow_work_log: bool,
    pub title: SharedString,
    pub version: SharedString,
    pub list: SessionList,
    pub live: LivePanel,
    pub(crate) remotes: Vec<RemotePanel>,
    pub(crate) remote_selected: Option<(String, ThreadId)>,
    pub(crate) hermes: hermes::HermesPanel,
    pub(crate) plugins: plugins_ui::PluginsPanel,
    remote_jobs: VecDeque<RemoteJob>,
    remote_send_queues: BTreeMap<ThreadKey, VecDeque<RemoteJob>>,
    remote_sending: BTreeSet<ThreadKey>,
    send_job_context: Option<(gpui::WeakEntity<Self>, gpui::AsyncApp)>,
    pub(crate) archived_worktrees: BTreeMap<String, ArchivedWorktree>,
    archived_worktree_previews: BTreeMap<ThreadKey, std::path::PathBuf>,
    worktree_checks: (mpsc::Sender<WorktreeCheck>, mpsc::Receiver<WorktreeCheck>),
    deferred_worktree_archives: BTreeMap<ThreadKey, WorktreeArchiveWait>,
    pending_archive_checks: VecDeque<(Vec<ThreadKey>, BTreeMap<ThreadKey, String>)>,
    local_jobs: Vec<(&'static str, RemoteJob)>,
    manual_jobs: VecDeque<(&'static str, RemoteJob)>,
    manual_job_busy: bool,
    selection_revision: u64,
    thread_drafts: thread_drafts::ThreadDrafts,
    pending_action_project: Option<(ProjectDirectory, Option<ActionStart>)>,
    pending_merge_project: Option<ProjectDirectory>,
    pending_child_worktree: Option<ProjectDirectory>,
    sending_threads: BTreeMap<ThreadKey, ComposerSend>,
    queued_local_sends: BTreeMap<ThreadKey, VecDeque<QueuedLocalSend>>,
    recent_sent_prompts: BTreeMap<ThreadKey, AcceptedPrompt>,
    pending_prompts: BTreeMap<ThreadKey, Vec<PendingPrompt>>,
    next_pending_prompt: usize,
    reveal_pending_prompt: Option<(ThreadKey, usize)>,
    failed_send_drafts: BTreeMap<ThreadKey, (PromptStash, String)>,
    approval_answers: BTreeMap<(ThreadKey, String), bool>,
    input_answers: BTreeMap<(ThreadKey, String), BTreeMap<String, Vec<String>>>,
    /// 複数選択の質問で選んだ選択肢。（質問の番号, 選択肢の番号）。
    input_choices: BTreeMap<(ThreadKey, String), (usize, BTreeSet<usize>)>,
    /// 伏せ字で聞いている質問。閉じたときに入力欄を空にする目印。
    secret_question: Option<(ThreadKey, String, usize)>,
    remote_busy: bool,
    pub composer: Composer,
    composer_menu: Option<ComposerMenu>,
    picker: Picker,
    folder_anchor: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    turn_options: BTreeMap<ThreadKey, TurnOptions>,
    launched_efforts: BTreeMap<String, String>,
    fresh_starting: bool,
    fresh_reservations: BTreeMap<u64, Vec<composer_controls::FreshFollowup>>,
    fresh_launches: BTreeMap<ThreadKey, FreshLaunch>,
    pub(crate) models: ModelCatalog,
    thread_actions_open: bool,
    guest: guest_ui::GuestUi,
    thread_info_open: bool,
    thread_info_items_open: bool,
    thread_info_card_wide: bool,
    thread_info_animation_started: Option<Instant>,
    thread_info_animation_revision: u64,
    context_gauge_hovered: bool,
    thread_submenu: Option<thread_actions::ThreadSubmenu>,
    sidebar_context: Option<(SidebarContext, gpui::Point<gpui::Pixels>)>,
    unread: unread::Unread,
    context_menu: Option<link_menu::ContextMenu>,
    pub palette: Palette,
    palette_scroll: gpui::ScrollHandle,
    slash_scroll: gpui::ScrollHandle,
    slash_highlight: usize,
    slash_draft: String,
    mention_index: Option<composer_mention::MentionIndex>,
    hash_mention_dismissed: Option<(String, usize)>,
    palette_shortcuts: BTreeMap<String, String>,
    pub sidebar: Sidebar,
    app_update: app_update::AppUpdate,
    workspaces: hisyocode_core::project::workspaces::Workspaces,
    selected_repos: HashMap<(Option<ThreadKey>, String), String>,
    recent_folders: hisyocode_core::project::workspaces::RecentFolders,
    workspace_editor: Option<workspaces::WorkspaceEditor>,
    project_editor: Option<projects::ProjectEditor>,
    project_memory: Option<project_memory::Dialog>,
    project_assignments: Option<project_assignments::Dialog>,
    project_board: Option<project_board::Dialog>,
    project_thread_picker: Option<project_thread_picker::Dialog>,
    project_board_starts: BTreeSet<(hisyocode_core::project::work_split::UuidString, hisyocode_core::project::work_split::UuidString)>,
    project_memory_revision: u64,
    agent_projects: Arc<projects::Projects>,
    agent_projects_revision: u64,
    session_groups: Arc<hisyocode_core::project::session_groups::SessionGroups>,
    session_group_editor: Option<session_groups_ui::SessionGroupEditor>,
    session_group_picker: Option<session_groups_ui::SessionGroupPicker>,
    workspace_error: Option<String>,
    open_children: BTreeMap<ThreadKey, bool>,
    pub focus: Focus,
    pub marked: Vec<ThreadKey>,
    pub last_error: Option<String>,
    pub(crate) last_worktree_setup_failure: Option<hisyocode_core::git::worktrees::WorktreeSetupFailure>,
    /// スレッドに対する操作のエラー。そのスレッドを表示している間だけ出す。
    pub thread_errors: BTreeMap<ThreadKey, String>,
    expanded_error: Option<String>,
    login_terminals: BTreeMap<String, LoginTerminal>,
    pending_login: Option<PendingLogin>,
    terminal_workers: TerminalWorkers,
    active_login_terminal: Option<String>,
    project_terminals: ProjectTerminals,
    project_files: ProjectFiles,
    right_panel: RightPanel,
    github: github_panel::GithubPanel,
    discovered_slash: Option<(ClaudeCommandSource, Vec<SlashCommand>)>,
    term_base: Option<std::path::PathBuf>,
    terminal_history: Option<terminal_history_ui::TerminalHistoryUi>,
    new_thread: FreshThread,
    plan: plan_panel::PlanPanel,
    pub settings: Settings,
    usage_page: usage_view::UsagePage,
    thread_accounts: BTreeMap<ThreadKey, Option<String>>,
    limit_fallback: BTreeMap<ThreadKey, limit_fallback::FallbackState>,
    limit_fallback_busy: bool,
    voice: voice::VoiceState,
    voice_conversation: voice_conversation_ui::VoiceConversation,
    resources: resources_view::ResourcesView,
    ops: ops::Ops,
    pub fanout_models: String,
    fanout_ui: fanout_ui::FanoutUi,
    child_controls: child_controls_ui::ChildControlsUi,
    pub export_dest: Option<std::path::PathBuf>,
    pub last_export: Option<std::path::PathBuf>,
    pub(crate) last_thread_export: Option<std::path::PathBuf>,
    pub(super) desktop_services: bool,
    /// 作ったばかりの起動中スレッド。一覧に載った時点で選んで、会話を詳細に出す。
    provisional_owned: BTreeMap<String, hisyocode_core::event_replay::ThreadMeta>,
    refresh: RefreshState,
    focus_handle: Option<FocusHandle>,
    pub(crate) text_input: TextInput,
    pub(crate) side: SideSession,
    pub find: FindBar,
    pub list_mode: ListMode,
    message_jump: Option<MessageJump>,
    conversation_preview: Option<conversation_preview_view::Panel>,
    conversation_preview_version: u64,
    conversation_preview_images_to_drop: Vec<Arc<gpui::RenderImage>>,
    pub(crate) markdown_cache: std::cell::RefCell<crate::transcript::cache::MarkdownCache>,
    pub queue: QueueStore,
    started_at_ms: u64,
    auto_resume_finished: BTreeSet<(ThreadKey, u64)>,
    auto_resume_queue_head: BTreeMap<ThreadKey, String>,
    external_resume_queue_head: BTreeMap<ThreadKey, String>,
    pub queue_selected: Option<String>,
    queue_editing: Option<QueueEdit>,
    queue_collapsed: BTreeSet<ThreadKey>,
    queue_send_now_item: BTreeMap<ThreadKey, String>,
    queue_explicit_front: BTreeSet<(ThreadKey, String)>,
    queue_interrupt_item: BTreeMap<ThreadKey, String>,
    pub last_copied: Option<String>,
    state_writer: Option<refresh::StateWriter>,
    thread_controls: BTreeMap<(String, bool), (Option<ThreadKey>, std::sync::mpsc::Receiver<Result<(), String>>)>,
    pub providers: hisyocode_core::project::project_providers::ProjectProviders,
    providers_dir: Option<std::path::PathBuf>,
    pub git_status: Option<GitStatusView>,
    project_git: project_git::ProjectGit,
    git_status_cwd: Option<std::path::PathBuf>,
    git_status_at: u64,
    pending_open: Option<std::path::PathBuf>,
    pending_open_frames: u8,
    pending_deep_link: Option<(DeepLink, Instant)>,
    file_tabs: BTreeMap<FileTabScope, FileTabs>,
    file_drafts: FileDrafts,
    file_preview_image: Option<PreviewImage>,
    preview_loading: file_preview::PreviewLoading,
    pub(crate) lightbox: Option<crate::transcript::image::Lightbox>,
    annotation: Option<image_annotate::Annotation>,
    attachment_jobs: composer_controls::AttachmentJobs,
    window_picker: Option<window_capture_ui::WindowPicker>,
    pub(super) app_control: app_control_ui::AppControlUi,
    pub last_action: Option<hisyocode_core::project::project_actions::ActionOutput>,
    pub running_actions: BTreeMap<(Option<std::path::PathBuf>, String), std::process::Child>,
    pub last_pr: Option<String>,
    pr_watches: BTreeMap<(std::path::PathBuf, u64), refresh::WatchedPull>,
    deferred_pr_actions: BTreeSet<ThreadKey>,
    pub(crate) finish_archive: finish_archive::FinishArchive,
    pr_watch_generation: u64,
    last_review_threads: Vec<hisyocode_core::git::pr_open::ReviewThread>,
    last_review_threads_cwd: Option<std::path::PathBuf>,
    pub repo_message: Option<String>,
    last_issues: Option<(std::path::PathBuf, String)>,
    pub last_probes: Option<String>,
    pub last_schedule: Option<String>,
    schedule_ui: schedule_ui::ScheduleUi,
    provider_config: Option<provider_config::Dialog>,
    provider_config_generation: u64,
    automation_ui: automation_ui::AutomationUi,
    pub last_prune: Option<u32>,
    pub last_service: Option<hisyocode_core::remote::resident::Status>,
    pub suggestions: Vec<String>,
    pub expanded_tools: BTreeSet<(u32, usize)>,
    work_logs: BTreeMap<ThreadKey, session_list::WorkLogs>,
    expanded_reasoning: BTreeSet<(u32, usize, bool)>,
    tool_expansion_thread: Option<ThreadKey>,
    pub pending_confirm: Option<PendingConfirm>,
    pending_storage_plan: Option<Arc<hisyocode_core::storage::CleanupPlan>>,
    pub(crate) storage_freed: Option<u64>,
    pub auto_compacted: BTreeSet<String>,
    pub last_rollback: Option<String>,
    pub last_compact: Option<String>,
    pub fill: crate::fill::FillState,
}

#[derive(Clone)]
pub(crate) enum TranscriptRevision {
    Local(u64, u64),
    Snapshot(std::sync::Weak<Session>),
    Hermes(u64),
}

impl PartialEq for TranscriptRevision {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(list, detail), Self::Local(other_list, other_detail)) =>
                (list, detail) == (other_list, other_detail),
            (Self::Snapshot(session), Self::Snapshot(other)) => session.ptr_eq(other),
            (Self::Hermes(revision), Self::Hermes(other)) => revision == other,
            _ => false,
        }
    }
}

const REFRESH_TICK_MS: u64 = 500;
const TRANSCRIPT_OVERDRAW: gpui::Pixels = px(256.);

#[cfg(test)]
pub(super) use tests::session as test_session;

#[cfg(test)]
pub(crate) fn assert_displayed_transcript_find(
    cx: &mut gpui::TestAppContext, root: RootView, first: (u32, usize), second: (u32, usize),
) {
    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| root);
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    let search_button = cx.debug_bounds("find.open").expect("search button");
    cx.simulate_click(search_button.center(), gpui::Modifiers::default());
    assert!(view.read_with(cx, |root, _| root.find.open));
    cx.simulate_keystrokes("escape ctrl-f");
    view.update(cx, |root, cx| {
        assert!(root.find.open);
        root.type_text("検索対象");
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    draw(cx);
    let assert_hit = |cx: &mut gpui::VisualTestContext, hit: (u32, usize), status: &str| {
        draw(cx);
        let bounds = cx.debug_bounds("find-current-hit").expect("highlighted match");
        let viewport = view.read_with(cx, |root, _| {
            assert_eq!(root.detail_list_hit, Some(hit));
            assert_eq!(root.find.status(), status);
            if root.detail_list_key.is_some() {
                root.detail_list.viewport_bounds()
            } else {
                root.detail_scroll.bounds()
            }
        });
        assert!(bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top(),
            "match {hit:?} at {bounds:?} outside {viewport:?}");
    };
    assert_hit(cx, first, "1 / 2");

    let next = cx.debug_bounds("find-next").expect("next after jump");
    cx.simulate_click(next.center(), gpui::Modifiers::default());
    draw(cx);
    assert_hit(cx, second, "2 / 2");

    let previous = cx.debug_bounds("find-prev").expect("previous after jump");
    cx.simulate_click(previous.center(), gpui::Modifiers::default());
    draw(cx);
    assert_hit(cx, first, "1 / 2");
}

#[cfg(test)]
#[path = "../tests/desktop_background/root_view.rs"]
mod desktop_background_tests;

#[cfg(test)]
mod tests;
