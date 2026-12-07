use crate::ui_diagnostics;
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{ExternalPaths, Animation, AnimationExt,
    App, Bounds, ClickEvent, Context, FocusHandle, KeyDownEvent, Keystroke, SharedString,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, rgb, size,
};
use hisyocode_core::deep_link::{self, DeepLink};
use hisyocode_core::queue::{AutoResume, QueueItem, QueueStore, ThreadState};
use hisyocode_core::session::{AgentKind, ErrorClass, Session, TurnItem, TurnStatus};
use hisyocode_core::agent::{parse_slash, ApprovalDecision, ApprovalKind, ApprovalRequest, Capabilities, ProviderId, SessionStatus, SlashCommand, SlashOp, StartParams, ThreadId, ThreadInfo, TurnOptions};
use hisyocode_core::agent::delegate;
use hisyocode_core::agent::location::Location;
use hisyocode_core::checkpoint::{RepoRestorePreview, RepoRestoreStatus, RepoTarget};
use hisyocode_core::edit::{RollbackEntry, RollbackScope, available_scopes, rollback_entries};
use hisyocode_core::links::{self, Remote};
use hisyocode_core::model_catalog::{self, ModelCatalog};
use hisyocode_core::model_prefs::{self, ModelPrefs};
use hisyocode_core::terminal::{ProjectDirectory, Terminal};
use hisyocode_core::project_actions;
use project_terminal::{is_terminal_only, ActionStart, CheckpointFolders, repo_targets};
use hisyocode_core::threads::{self, ThreadKey};
use hisyocode_core::usage_history::{ThreadBreakdown, Totals};
use hisyocode_core::ui_prefs::ThreadInfoItem;
use hisyocode_core::worktrees::{self, ArchivedWorktree, WorktreeCandidate};

use crate::composer::{Attachment, Composer, PromptStash};
use crate::find::FindBar;
use crate::keys;
use crate::live::{AgentClient, LivePanel};
use crate::palette::Palette;
use hisyocode_core::{i18n::{self, ui_label}, ui_prefs::UiLanguage};
use crate::remote::{RemoteAgent, RemotePanel};
use crate::session_list::{self, RowStatus, SessionList};
use crate::settings::Settings;
use crate::sidebar::{ARCHIVE_SECTION, DONE_SECTION, Sidebar};
use crate::theme::{Theme, ThemePreset};
use crate::ui::{icon, icon_button, ButtonVariant, Icon};
use hisyocode_core::ui_prefs::{TextSize, TranscriptDetail};

#[path = "pending_prompt.rs"]
mod pending_prompt;
pub(crate) use pending_prompt::PendingPrompt;
#[path = "thread_drafts.rs"]
mod thread_drafts;

struct DiffCommentBatch {
    cwd: std::path::PathBuf,
    comments: Vec<hisyocode_core::diff_comments::DiffComment>,
    started: Instant,
}

impl DiffCommentBatch {
    fn log_result(&self, result: &str) {
        hisyocode_core::dlog::kv("diff.comment.send", &[
            ("cwd", &self.cwd.to_string_lossy()),
            ("count", &self.comments.len().to_string()),
            ("result", result),
            ("ms", &self.started.elapsed().as_millis().to_string()),
        ]);
    }
}

enum DiffPromptBatch {
    Comments(DiffCommentBatch),
    Review(project_git::DiffReviewBatch),
    GithubFix(github_panel::FixSend),
}

impl DiffPromptBatch {
    fn log_result(&self, result: &str) {
        match self {
            Self::Comments(batch) => batch.log_result(result),
            Self::Review(batch) => batch.log_result(result),
            Self::GithubFix(batch) => batch.log_result(result),
        }
    }
}

struct ComposerSend {
    job: refresh::ThreadJob<(AcceptedPrompt, Option<String>)>,
    draft: Option<PromptStash>,
    pending: Option<usize>,
    open_new: bool,
    diff_prompt: Option<DiffPromptBatch>,
}

struct AcceptedPrompt {
    text: String,
    at: Instant,
}

const DUPLICATE_QUEUE_WINDOW: Duration = Duration::from_secs(3);

enum LocalSendTarget {
    SwitchProvider {
        anchor: ThreadKey,
        pending: Box<hisyocode_core::provider_switch::PendingSwitch>,
        handoff_prompt: String,
        params: Box<StartParams>,
        finished: provider_switch_ui::SwitchAcknowledgements,
    },
    Active { thread: ThreadId, home: std::path::PathBuf, folders: CheckpointFolders },
    Saved {
        home: std::path::PathBuf,
        session: Box<Session>,
        permission: hisyocode_core::session::PermissionMode,
        folders: CheckpointFolders,
    },
}

impl LocalSendTarget {
    fn send(
        self, client: &dyn AgentClient, text: &str, images: &[std::path::PathBuf], options: TurnOptions,
        idle_cutoff_ms: Option<u64>, reason: &str,
    ) -> Result<(ThreadId, Option<String>), String> {
        let (thread, home, options, folders) = match self {
            Self::SwitchProvider { anchor, pending, handoff_prompt, params, finished } =>
                return provider_switch_ui::send_provider_switch(client, anchor, *pending, &handoff_prompt, *params, finished, text, images, options),
            Self::Active { thread, home, folders } => (thread, home, options, folders),
            Self::Saved { home, session, permission, folders } => {
                let result = LivePanel::resume_session_in(client, &home, &session, &options, permission);
                hisyocode_core::dlog::kv("agent.resume", &[
                    ("thread", &session.id.0), ("provider", session_list::runtime_name(&session.agent)),
                    ("reason", reason), ("result", if result.is_ok() { "connected" } else { "failed" }),
                ]);
                (result?, home, TurnOptions { service_tier: options.service_tier, send_id: options.send_id, plan_mode: options.plan_mode, permission_mode: options.plan_mode.and(options.permission_mode), ..TurnOptions::default() }, folders)
            }
        };
        let compact_error = LivePanel::send_existing_input(client, &thread, text, images, &options, idle_cutoff_ms, Some((&home, &folders)))?;
        Ok((thread, compact_error))
    }
}

enum QueueDelivery {
    Sent(Option<String>),
    Steered,
    Interrupted,
    Ready,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueSendAction {
    Send,
    Wait,
    Steer,
    Interrupt,
}

impl QueueSendAction {
    fn for_busy(supervisor: &hisyocode_core::agent::Supervisor, thread: &ThreadId) -> Result<Self, &'static str> {
        match supervisor.thread_capabilities(thread) {
            Some(caps) if caps.steer || caps.mid_turn_prompt => Ok(Self::Steer),
            Some(caps) if caps.interrupt => Ok(Self::Interrupt),
            _ => Err("このスレッドはアプリから操作できません"),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Send => "今すぐ送る",
            Self::Wait => "送信を予約",
            Self::Steer => "作業中に送る",
            Self::Interrupt => "中断して送る",
        }
    }

    fn acts_on_running_turn(self) -> bool {
        matches!(self, Self::Steer | Self::Interrupt)
    }
}

fn queue_thread_busy(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Running | SessionStatus::WaitingApproval)
}

/// 作業中に送った文をアダプタが預かって同じターンへ取り込み、steer は持たないプロバイダーか。
fn queue_mid_turn_prompt(supervisor: &hisyocode_core::agent::Supervisor, thread: &ThreadId) -> bool {
    supervisor.list().iter().find(|info| &info.thread_id == thread)
        .and_then(|info| supervisor.provider_capabilities(&info.provider))
        .is_some_and(|caps| caps.mid_turn_prompt && !caps.steer)
}

fn force_queued_prompt(
    supervisor: &hisyocode_core::agent::Supervisor, thread: &ThreadId, item: &QueueItem,
    action: QueueSendAction,
) -> Result<QueueDelivery, String> {
    use hisyocode_core::agent::AgentError;
    let ready = || supervisor.status(thread).is_some_and(|status| !queue_thread_busy(status));
    if ready() {
        return Ok(QueueDelivery::Ready);
    }
    let delivery = match action {
        QueueSendAction::Steer => {
            let parts = LivePanel::prompt_parts(&item.text, &item.images);
            supervisor.steer_prompt(thread, &parts).map(|()| QueueDelivery::Steered)
        }
        QueueSendAction::Interrupt => supervisor.interrupt(thread).map(|()| QueueDelivery::Interrupted),
        QueueSendAction::Send | QueueSendAction::Wait => return Ok(QueueDelivery::Ready),
    };
    match delivery {
        Err(AgentError::NotRunning) if ready() => Ok(QueueDelivery::Ready),
        result => result.map_err(|error| error.to_string()),
    }
}

#[derive(Clone, Copy)]
enum GoalAction {
    Pause,
    Resume,
    Clear,
}

impl GoalAction {
    fn from_slash(text: &str) -> Option<Self> {
        match parse_slash(text)? {
            SlashOp::GoalPause => Some(Self::Pause),
            SlashOp::GoalResume => Some(Self::Resume),
            SlashOp::GoalClear => Some(Self::Clear),
            _ => None,
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Pause => "thread.goalPause",
            Self::Resume => "thread.goalResume",
            Self::Clear => "thread.goalClear",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Pause => "一時停止",
            Self::Resume => "再開",
            Self::Clear => "解除",
        }
    }

    fn notice(self) -> String {
        format!("目標を{}しました", self.label())
    }

    fn error(self, error: &str) -> String {
        format!("目標を{}できませんでした（{error}）", self.label())
    }

    fn run(self, client: &dyn crate::live::AgentClient, thread: &ThreadId) -> Result<(), String> {
        let result = match self {
            Self::Pause => client.pause_goal(thread),
            Self::Resume => client.resume_goal(thread),
            Self::Clear => client.clear_goal(thread),
        };
        result.map_err(|error| self.error(&error))
    }
}

/// 表示中のスレッドへの操作。失敗はそのスレッドを開いている間だけ出す。
fn thread_scoped_command(command: &str) -> bool {
    matches!(command, "composer.send" | "composer.sendAndNew" | "composer.steer" | "composer.cyclePermission"
        | "composer.cycleEffort" | "events.rollback")
        || command.starts_with("queue.") || command.starts_with("approval.")
        || (command.starts_with("thread.")
            && !matches!(command, "thread.new" | "thread.importTerminal" | "thread.newClose" | "thread.select" | "thread.undo" | "thread.settleRange"))
            && !command.starts_with("thread.goto")
            && !matches!(command, "thread.prev" | "thread.next" | "thread.nextAttention" | "thread.back" | "thread.forward")
}

fn log_queue_send(item: &QueueItem, result: &str) {
    hisyocode_core::dlog::kv("queue.send", &[
        ("thread", &item.thread.0), ("item", &item.id), ("result", result),
    ]);
}

#[path = "root_refresh.rs"]
pub(crate) mod refresh;
#[path = "root_regions.rs"]
mod root_regions;
#[path = "provider_switch_ui.rs"]
pub(crate) mod provider_switch_ui;
use root_regions::WindowRegions;
#[path = "sidebar_index.rs"]
mod sidebar_index;
#[path = "sidebar_reorder.rs"]
mod sidebar_reorder;
#[path = "sidebar_filter.rs"]
mod sidebar_filter;
use sidebar_filter::{SidebarFilter, SidebarMenu, ThreadRename};
use hisyocode_core::sidebar_plugins::SidebarBlock;
#[path = "unread.rs"]
pub(crate) mod unread;
use sidebar_index::{SidebarIndex, SidebarRequest, SidebarStatuses};
#[path = "hermes.rs"]
mod hermes;
#[path = "plugin_host.rs"]
pub(crate) mod plugin_host;
#[path = "plugins_ui.rs"]
mod plugins_ui;
use refresh::RefreshState;
#[cfg(feature = "bench")]
#[path = "bench.rs"]
pub mod bench;
#[path = "app_update.rs"]
mod app_update;
#[path = "workspaces.rs"]
mod workspaces;
#[path = "usage_view.rs"]
mod usage_view;
#[path = "turn_spinner.rs"]
mod turn_spinner;
use turn_spinner::{TurnSpinner, TurnSpinnerWindow};
#[path = "live_duration.rs"]
pub(crate) mod live_duration;

#[path = "resources_view.rs"]
mod resources_view;
#[path = "ops.rs"]
mod ops;

#[path = "side_session.rs"]
mod side_session;
use side_session::SideSession;

#[path = "limit_fallback.rs"]
mod limit_fallback;
#[path = "voice.rs"]
mod voice;
#[path = "composer_controls.rs"]
mod composer_controls;
#[path = "composer_mention.rs"]
mod composer_mention;
#[path = "image_annotate.rs"]
mod image_annotate;
use composer_controls::{ComposerMenu, FreshLaunch, FreshThread, Picker};

#[path = "provider_accounts.rs"]
pub(crate) mod provider_accounts;
#[path = "provider_updates.rs"]
pub(crate) mod provider_updates;

#[path = "project_terminal.rs"]
pub(crate) mod project_terminal;
use project_terminal::{LoginTerminal, PendingLogin, ProjectTerminals};
#[path = "terminal_worker.rs"]
mod terminal_worker;
use terminal_worker::{Backend as TerminalBackend, Started as TerminalStarted, Workers as TerminalWorkers};

#[path = "right_panel.rs"]
mod right_panel;
#[path = "fanout_ui.rs"]
mod fanout_ui;
#[path = "child_controls_ui.rs"]
mod child_controls_ui;
#[path = "delegate_ui.rs"]
mod delegate_ui;
#[path = "terminal_history_ui.rs"]
mod terminal_history_ui;
#[path = "transfer_ui.rs"]
mod transfer_ui;
#[path = "plan_panel.rs"]
mod plan_panel;
use right_panel::{PanelTab, RightPanel};
#[path = "github_panel.rs"]
mod github_panel;
#[path = "github_review.rs"]
mod github_review;
#[path = "github_projects.rs"]
mod github_projects;
#[path = "tracker_panel.rs"]
mod tracker_panel;
#[path = "link_menu.rs"]
mod link_menu;
pub(crate) use link_menu::{DragLink, LinkItem};

#[path = "project_files.rs"]
mod project_files;
use project_files::ProjectFiles;

#[path = "thread_actions.rs"]
mod thread_actions;

#[path = "project_git.rs"]
mod project_git;

#[path = "git_flow_view.rs"]
mod git_flow_view;

#[path = "queue_view.rs"]
mod queue_view;

#[path = "file_preview.rs"]
mod file_preview;
use file_preview::{FileTabScope, FileTabs};

#[path = "text_input.rs"]
mod text_input;
pub(crate) use text_input::{InputField, TextInput, SelectableSpan, SelectableText, TextRegion, composer_input_field, input_field, plugin_url_field, settings_filter_field, terminal_input_field};

#[derive(Clone, PartialEq, Eq)]
struct ClaudeCommandSource {
    location: Location,
    cwd: Option<std::path::PathBuf>,
    additional_folders: Vec<String>,
}

struct QueueEdit {
    key: ThreadKey,
    id: String,
    previous: PromptStash,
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
    BrowserAddress,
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
            Self::Files | Self::FileFilter | Self::DiffSearch | Self::CommitMessage | Self::PlanEditor | Self::BrowserAddress | Self::DeviceText | Self::IssueSearch | Self::GithubDraft => "files",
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
            Self::Project => "プロジェクトで並べる",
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

fn format_storage_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024. && unit < UNITS.len() - 1 { value /= 1024.; unit += 1; }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

#[derive(Clone, Copy)]
struct SidebarFold {
    open: bool,
    started: Instant,
    from: f32,
}

impl SidebarFold {
    fn progress(self, now: Instant) -> (f32, bool) {
        let duration = if self.open { crate::theme::MOTION_BASE } else { crate::theme::MOTION_FAST };
        let progress = now.saturating_duration_since(self.started).as_secs_f32() / duration.as_secs_f32();
        let (to, progress) = if self.open { (1., crate::theme::ease_out(progress.min(1.))) }
            else { (0., crate::theme::ease_exit(progress.min(1.))) };
        (self.from + (to - self.from) * progress, progress < 1.)
    }
}

struct SidebarThreadRow {
    key: ThreadKey,
    depth: usize,
    kid_count: usize,
    unread_children: u64,
    open: bool,
    selected: bool,
    archived: bool,
    status: RowStatus,
    subtitle: String,
}

enum SidebarContext {
    Thread(ThreadKey),
    Folder(String),
    Unread { keys: Vec<ThreadKey>, web: Vec<String>, workspace: Option<u64>, group: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusView {
    pub branch: Option<String>,
    pub worktree: Option<std::path::PathBuf>,
    pub changes: Vec<hisyocode_core::checkpoint::WorkingChange>,
    pub ahead_behind: Option<(u64, u64)>,
}

/// 詳細の追従スクロールの状態。画面の外へ出た最新の発言を見失わないための判定だけを持つ。
#[derive(Default)]
struct DetailFollow {
    last_key: std::cell::RefCell<Option<String>>,
    keep_offset: std::cell::Cell<bool>,
}

#[derive(Clone, Copy)]
struct HeaderContextUsage {
    used: u64,
    max: Option<u64>,
    threshold: Option<u64>,
}

struct ThreadHeaderUsage {
    context: Option<HeaderContextUsage>,
    agy_tokens: Option<u64>,
    breakdown: Option<Arc<ThreadBreakdown>>,
    turns: usize,
    lines: Vec<String>,
}

struct ThreadHeaderData<'a> {
    session: Option<&'a Session>,
    remote: Option<(&'a RemotePanel, &'a ThreadId)>,
    live: Option<&'a hisyocode_core::agent::ThreadInfo>,
    agent: Option<(&'a str, String)>,
    limits: Option<usage_view::ThreadLimit<'a>>,
    usage: Option<ThreadHeaderUsage>,
}

const THREAD_INFO_ITEMS: [(&str, &str, ThreadInfoItem); 9] = [
    ("identity", "エージェントと場所", ThreadInfoItem::Identity),
    ("account", "アカウント", ThreadInfoItem::Account),
    ("folder", "フォルダ", ThreadInfoItem::Folder),
    ("branch", "ブランチ", ThreadInfoItem::Branch),
    ("changes", "変更", ThreadInfoItem::Changes),
    ("editor", "エディタで開く", ThreadInfoItem::Editor),
    ("model", "モデルとコンテキスト", ThreadInfoItem::Model),
    ("usage", "使用量", ThreadInfoItem::Usage),
    ("cost", "費用の内訳", ThreadInfoItem::Cost),
];

const THREAD_INFO_WIDTH: f32 = 320.;
const THREAD_INFO_PILL_WIDTH: f32 = 272.;
impl DetailFollow {
    /// 描画前の位置が下端なら、次のレイアウトでも下端へ送る。
    fn step(&self, key: Option<String>, offset: f32, max: f32) -> bool {
        let changed = *self.last_key.borrow() != key;
        if changed {
            *self.last_key.borrow_mut() = key;
        }
        let keep_offset = self.keep_offset.replace(false);
        changed || (!keep_offset && offset + max <= 1.0)
    }

    fn keep_offset(&self) {
        self.keep_offset.set(true);
    }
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
}

impl TurnProgress {
    pub(crate) fn from_turn(turn: &hisyocode_core::session::Turn) -> Self {
        use hisyocode_core::tool_view::{activity_counts, turn_activity};
        let _span = hisyocode_core::dlog::slow("transcript.progress");
        let (files, commands) = activity_counts(turn);
        let activity = turn_activity(turn);
        Self { files, commands, activity: activity.text.into(), activity_monospace: activity.monospace }
    }
}

type WorktreePaths = Vec<(std::path::PathBuf, Location)>;

struct WorktreeCandidates {
    primary: Vec<WorktreeCandidate>,
    protected_threads: HashSet<ThreadId>,
    protected_folders: WorktreePaths,
}

enum WorktreeCheck {
    Archive {
        manual: Option<ThreadKey>,
        archived: Option<ThreadKey>,
        reply: mpsc::Sender<Option<WorktreeCandidates>>,
    },
    Restore {
        key: ThreadKey,
        reply: mpsc::Sender<(WorktreePaths, HashSet<ThreadId>)>,
    },
}

struct MessageJump {
    thread: ThreadKey,
    target: session_list::TranscriptRow,
    backwards: bool,
    needs_reveal: bool,
}

pub struct RootView {
    provider_switch: provider_switch_ui::ProviderSwitchUi,
    fork_dialog: Option<ForkDialog>,
    transfer_dialog: Option<transfer_ui::TransferDialog>,
    delegate_dialog: Option<delegate_ui::DelegateDialog>,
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
    remote_job: Option<RemoteJob>,
    pub(crate) archived_worktrees: BTreeMap<String, ArchivedWorktree>,
    archived_worktree_previews: BTreeMap<ThreadKey, std::path::PathBuf>,
    worktree_checks: (mpsc::Sender<WorktreeCheck>, mpsc::Receiver<WorktreeCheck>),
    deferred_worktree_archives: BTreeSet<ThreadKey>,
    local_jobs: Vec<(&'static str, RemoteJob)>,
    manual_jobs: VecDeque<(&'static str, RemoteJob)>,
    manual_job_busy: bool,
    selection_revision: u64,
    thread_drafts: thread_drafts::ThreadDrafts,
    pending_action_project: Option<(ProjectDirectory, Option<ActionStart>)>,
    pending_merge_project: Option<ProjectDirectory>,
    pending_child_worktree: Option<ProjectDirectory>,
    sending_threads: BTreeMap<ThreadKey, ComposerSend>,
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
    fresh_launches: BTreeMap<ThreadKey, FreshLaunch>,
    pub(crate) models: ModelCatalog,
    thread_actions_open: bool,
    thread_info_open: bool,
    thread_info_items_open: bool,
    thread_info_chip_open: bool,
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
    workspaces: hisyocode_core::workspaces::Workspaces,
    selected_repos: HashMap<(Option<ThreadKey>, String), project_terminal::ProjectTarget>,
    recent_folders: hisyocode_core::workspaces::RecentFolders,
    workspace_editor: Option<workspaces::WorkspaceEditor>,
    workspace_error: Option<String>,
    open_children: BTreeMap<ThreadKey, bool>,
    pub focus: Focus,
    pub marked: Vec<ThreadKey>,
    pub last_error: Option<String>,
    pub(crate) last_worktree_setup_failure: Option<hisyocode_core::worktrees::WorktreeSetupFailure>,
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
    pub(crate) markdown_cache: std::cell::RefCell<crate::transcript_cache::MarkdownCache>,
    pub queue: QueueStore,
    started_at_ms: u64,
    auto_resume_finished: BTreeSet<(ThreadKey, u64)>,
    auto_resume_queue_head: BTreeMap<ThreadKey, String>,
    pub queue_selected: Option<String>,
    queue_editing: Option<QueueEdit>,
    queue_collapsed: BTreeSet<ThreadKey>,
    queue_send_now_item: BTreeMap<ThreadKey, String>,
    pub last_copied: Option<String>,
    state_writer: Option<refresh::StateWriter>,
    thread_controls: BTreeMap<(String, bool), (Option<ThreadKey>, std::sync::mpsc::Receiver<Result<(), String>>)>,
    pub providers: hisyocode_core::project_providers::ProjectProviders,
    providers_dir: Option<std::path::PathBuf>,
    pub git_status: Option<GitStatusView>,
    project_git: project_git::ProjectGit,
    git_status_cwd: Option<std::path::PathBuf>,
    git_status_at: u64,
    pending_open: Option<std::path::PathBuf>,
    pending_open_frames: u8,
    pending_deep_link: Option<(DeepLink, Instant)>,
    file_tabs: BTreeMap<FileTabScope, FileTabs>,
    preview_loading: file_preview::PreviewLoading,
    pub(crate) lightbox: Option<crate::transcript_image::Lightbox>,
    annotation: Option<image_annotate::Annotation>,
    attachment_jobs: composer_controls::AttachmentJobs,
    pub last_action: Option<hisyocode_core::project_actions::ActionOutput>,
    pub running_actions: BTreeMap<(Option<std::path::PathBuf>, String), std::process::Child>,
    pub last_pr: Option<String>,
    pr_watches: BTreeMap<(std::path::PathBuf, u64), refresh::WatchedPull>,
    pr_watch_generation: u64,
    last_review_threads: Vec<hisyocode_core::pr_open::ReviewThread>,
    last_review_threads_cwd: Option<std::path::PathBuf>,
    pub repo_message: Option<String>,
    last_issues: Option<(std::path::PathBuf, String)>,
    pub last_probes: Option<String>,
    pub last_schedule: Option<String>,
    pub last_prune: Option<u32>,
    pub last_service: Option<hisyocode_core::resident::Status>,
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

#[derive(Clone, Debug)]
struct ForkDialog {
    use_worktree: bool,
    branch: String,
    git_available: bool,
    current_branch: Option<String>,
    base_branch: Option<String>,
    branches: Vec<String>,
}

enum RollbackFilePreview {
    Loading,
    Repos(Vec<RepoRestorePreview>),
    Unavailable(String),
}

struct RollbackDialog {
    session: Arc<Session>,
    repos: Vec<RepoTarget>,
    entries: Vec<RollbackEntry>,
    selected: usize,
    scope: Option<RollbackScope>,
    user_chose_scope: bool,
    can_conversation: bool,
    conversation_reason: Option<String>,
    file_preview: RollbackFilePreview,
    fill_composer: bool,
    provider: String,
    scroll: gpui::ScrollHandle,
}

impl RollbackDialog {
    fn scopes(&self) -> Vec<RollbackScope> {
        let can_restore = match &self.file_preview {
            RollbackFilePreview::Repos(repos) => repos.iter().any(|repo| matches!(repo.status, RepoRestoreStatus::Ready { .. })),
            _ => false,
        };
        available_scopes(self.can_conversation, can_restore)
    }

    fn executable_scope(&self) -> Option<RollbackScope> {
        self.scope.filter(|scope| !matches!(self.file_preview, RollbackFilePreview::Loading) && self.scopes().contains(scope))
    }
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

impl RootView {
    pub(crate) fn refresh_provider_status(&mut self, cx: &mut Context<Self>) {
        if self.settings.provider_status_loading > 0 || self.settings.provider_updates.values().any(provider_updates::UpdateRow::pending) { return; }
        self.settings.provider_checked = Some(std::time::Instant::now());
        self.settings.provider_status.clear();
        model_catalog::request_refresh(true);
        for remote in self.remotes.iter_mut().filter(|remote| remote.connected()) {
            remote.refresh_models();
        }
        self.extend_provider_status_inner(true, cx);
    }

    fn extend_provider_status(&mut self, cx: &mut Context<Self>) {
        self.extend_provider_status_inner(false, cx);
    }

    fn extend_provider_status_inner(&mut self, fresh: bool, cx: &mut Context<Self>) {
        use hisyocode_core::{agent::location::Location, provider_status};
        let locations = if self.live.locations.is_empty() { vec![Location::Native] } else { self.live.locations.clone() };
        for location in locations {
            for (name, kind) in provider_status::providers() {
                if self.settings.provider_status.iter().any(|(existing, place, _)| *existing == name && *place == location) {
                    continue;
                }
                self.settings.provider_status_loading += 1;
                let index = self.settings.provider_status.len();
                self.settings.provider_status.push((name, location.clone(), None));
                self.settings.request_accounts(name, &location);
                let location = location.clone();
                let result = cx.background_executor().spawn(async move {
                    provider_status::probe(kind, &location)
                });
                cx.spawn(async move |this, cx| {
                    let status = result.await;
                    let key = provider_updates::terminal_key(name, &status.location);
                    let place = status.location.clone();
                    let installed = status.version.clone();
                    let _ = this.update(cx, |root, cx| {
                        root.settings.provider_status[index].2 = Some(status);
                        cx.notify();
                    });
                    let latest = match installed {
                        Some(installed) => cx.background_executor().spawn(async move {
                            provider_updates::latest_version_fresh(kind, &place, &installed, fresh)
                        }).await,
                        None => None,
                    };
                    let _ = this.update(cx, |root, cx| {
                        root.settings.provider_updates.entry(key).or_default().latest = latest;
                        root.settings.provider_status_loading -= 1;
                        root.settings.provider_status_loaded = root.settings.provider_status_loading == 0;
                        cx.notify();
                    });
                }).detach();
            }
        }
    }

    pub(crate) fn login_provider_at(&mut self, name: &str, location: hisyocode_core::agent::location::Location, cx: &mut Context<Self>) -> Result<(), String> {
        let kind = hisyocode_core::provider_login::from_name(name).ok_or("プロバイダーが分かりません")?;
        self.start_provider_login(name, location.clone(), false)?;
        self.poll_provider_auth(kind, location, 40, cx);
        Ok(())
    }

    /// 未導入の AI をこの場所へ入れ、そのままログインまで進める。
    pub(crate) fn install_provider_at(&mut self, name: &str, location: hisyocode_core::agent::location::Location, cx: &mut Context<Self>) -> Result<(), String> {
        let kind = hisyocode_core::provider_login::from_name(name).ok_or("プロバイダーが分かりません")?;
        let label = hisyocode_core::provider_login::login_cmd(kind).label.replace("のログイン", "のインストール");
        let cwd = self.active_cwd().unwrap_or_else(hisyocode_core::sys::home_dir);
        let place = location.clone();
        let key = format!("install:{}:{}", name.to_ascii_lowercase(), match &location {
            Location::Native => "native",
            Location::Wsl { distro } => distro,
        });
        self.start_login_worker(move || {
            let launch = hisyocode_core::provider_install::launch(kind, &place, &cwd)?;
            Self::open_login_terminal(key, &label, launch, &[], false, false)
        })?;
        self.poll_provider_auth(kind, location, 120, cx);
        Ok(())
    }

    /// ログイン端末の裏で、導入とログインの状態を見に行く。
    fn poll_provider_auth(&mut self, kind: hisyocode_core::provider_login::ProviderLogin, probe_location: Location, attempts: usize, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..attempts {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                let probe_location = probe_location.clone();
                let status = cx.background_executor().spawn(async move {
                    hisyocode_core::provider_status::probe(kind, &probe_location)
                }).await;
                let authenticated = status.auth == hisyocode_core::provider_status::AuthState::Authenticated;
                let _ = this.update(cx, |root, cx| {
                    if let Some((_, _, current)) = root.settings.provider_status.iter_mut().find(|(name, location, _)| *name == status.provider && *location == status.location) {
                        match current {
                            Some(current) if status.installed != Some(true) || current.installed == Some(true) => {
                                current.auth = status.auth;
                                if current.installed == Some(true) {
                                    current.message = status.message;
                                }
                            }
                            current => *current = Some(status),
                        }
                    }
                    cx.notify();
                });
                if authenticated {
                    model_catalog::request_refresh(true);
                    break;
                }
            }
        }).detach();
    }

    pub(crate) fn start_provider_login(&mut self, name: &str, location: Location, announce: bool) -> Result<(), String> {
        use hisyocode_core::provider_login;
        let kind = provider_login::from_name(name).ok_or("プロバイダーが分かりません")?;
        let name = name.to_ascii_lowercase();
        let cwd = self.active_cwd();
        self.start_login_worker(move || {
            let cmd = provider_login::login_cmd(kind);
            let (launch, loc) = match &location {
                Location::Native => {
                    if !provider_login::available(&cmd) {
                        return Err(format!("{} がありません", cmd.official_name));
                    }
                    let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                    (hisyocode_core::agent::location::LaunchSpec {
                        program: cmd.program, args: cmd.args, cwd: Some(cwd), env: Vec::new(),
                    }, "native".to_string())
                }
                Location::Wsl { distro } => {
                    let cwd = cwd.as_ref().map_or_else(|| "~".into(), |path| path.to_string_lossy());
                    let spec = provider_login::wsl_launch(distro, &cwd, &cmd)?;
                    (spec, distro.clone())
                }
            };
            Self::open_login_terminal(
                format!("login:{name}:{loc}"), cmd.label, launch, &[], announce, false,
            )
        })
    }

    fn open_login_terminal(
        key: String,
        label: &str,
        launch: hisyocode_core::agent::location::LaunchSpec,
        remove_env: &[&str],
        announce: bool,
        git: bool,
    ) -> Result<(TerminalBackend, Option<TerminalStarted>), String> {
        let mut terminal = Terminal::new(key.clone(), launch.cwd.clone());
        terminal.start_command(&key, &launch, remove_env)?;
        let note = announce.then(|| format!("{label} を起動しました"));
        Ok((TerminalBackend::Login(terminal), Some(TerminalStarted::Login { key, note, git })))
    }

    pub fn new() -> Self {
        Self::with_sessions(Vec::new())
    }

    pub fn with_sessions(sessions: Vec<Session>) -> Self {
        let fill = crate::fill::FillState::load();
        Self::with_startup(sessions, fill, Settings::new())
    }

    fn with_startup(sessions: Vec<Session>, fill: crate::fill::FillState, settings: Settings) -> Self {
        let mut composer = Composer::new();
        let usage_tab = match fill.prefs.usage_tab {
            hisyocode_core::ui_prefs::UsageTab::Trend => usage_view::Tab::Trend,
            hisyocode_core::ui_prefs::UsageTab::Breakdown => usage_view::Tab::Breakdown,
            hisyocode_core::ui_prefs::UsageTab::Limits => usage_view::Tab::Limits,
        };
        if fill.prefs.prefer_steer {
            composer.send_mode = "steer".into();
        }
        Self {
            provider_switch: Default::default(),
            fork_dialog: None,
            transfer_dialog: None,
            delegate_dialog: None,
            remote_delegations: Vec::new(),
            delegation_watches: BTreeMap::new(),
            delegation_stop_revisions: BTreeMap::new(),
            delegation_cancellations: BTreeMap::new(),
            fork_dialog_thread: None,
            rollback_dialog: None,
            rollback_dialog_thread: None,
            rollback_preview_generation: 0,
            turn_spinner: None,
            live_durations: None,
            title: hisyocode_core::app_name().into(),
            version: hisyocode_core::version().into(),
            list: SessionList::new(sessions),
            live: LivePanel::empty(),
            remotes: Vec::new(),
            remote_selected: None,
            hermes: hermes::HermesPanel::new(),
            plugins: plugins_ui::PluginsPanel::new(),
            remote_job: None,
            archived_worktrees: BTreeMap::new(),
            archived_worktree_previews: BTreeMap::new(),
            worktree_checks: mpsc::channel(),
            deferred_worktree_archives: BTreeSet::new(),
            local_jobs: Vec::new(),
            manual_jobs: VecDeque::new(),
            manual_job_busy: false,
            selection_revision: 0,
            thread_drafts: Default::default(),
            pending_action_project: None,
            pending_merge_project: None,
            pending_child_worktree: None,
            sending_threads: BTreeMap::new(),
            recent_sent_prompts: BTreeMap::new(),
            pending_prompts: BTreeMap::new(),
            next_pending_prompt: 0,
            reveal_pending_prompt: None,
            failed_send_drafts: BTreeMap::new(),
            approval_answers: BTreeMap::new(),
            input_answers: BTreeMap::new(),
            input_choices: BTreeMap::new(),
            secret_question: None,
            remote_busy: false,
            composer,
            composer_menu: None,
            picker: Picker::default(),
            folder_anchor: Default::default(),
            turn_options: BTreeMap::new(),
            launched_efforts: BTreeMap::new(),
            fresh_starting: false,
            fresh_launches: BTreeMap::new(),
            models: ModelCatalog::default(),
            thread_actions_open: false,
            thread_info_open: false,
            thread_info_items_open: false,
            thread_info_chip_open: false,
            thread_info_card_wide: false,
            thread_info_animation_started: None,
            thread_info_animation_revision: 0,
            context_gauge_hovered: false,
            thread_submenu: None,
            sidebar_context: None,
            unread: unread::Unread::default(),
            context_menu: None,
            palette: Palette::new(),
            palette_scroll: gpui::ScrollHandle::new(),
            slash_scroll: gpui::ScrollHandle::new(),
            slash_highlight: 0,
            slash_draft: String::new(),
            mention_index: None,
            hash_mention_dismissed: None,
            palette_shortcuts: BTreeMap::new(),
            sidebar: Sidebar::empty(),
            app_update: app_update::AppUpdate::default(),
            workspaces: Default::default(),
            selected_repos: Default::default(),
            recent_folders: Default::default(),
            workspace_editor: None,
            workspace_error: None,
            open_children: BTreeMap::new(),
            focus: Focus::Composer,
            marked: Vec::new(),
            last_error: None,
            last_worktree_setup_failure: None,
            thread_errors: BTreeMap::new(),
            expanded_error: None,
            login_terminals: BTreeMap::new(),
            pending_login: None,
            terminal_workers: TerminalWorkers::default(),
            active_login_terminal: None,
            project_terminals: ProjectTerminals::default(),
            project_files: ProjectFiles::default(),
            right_panel: RightPanel::default(),
            github: github_panel::GithubPanel::default(),
            discovered_slash: None,
            term_base: None,
            terminal_history: None,
            new_thread: FreshThread::default(),
            plan: plan_panel::PlanPanel::default(),
            settings,
            thread_accounts: BTreeMap::new(),
            limit_fallback: BTreeMap::new(),
            limit_fallback_busy: false,
            voice: voice::VoiceState::default(),
            usage_page: usage_view::UsagePage::with_tab(usage_tab),
            resources: Default::default(),
            ops: Default::default(),
            fanout_models: String::new(),
            fanout_ui: fanout_ui::FanoutUi::default(),
            child_controls: child_controls_ui::ChildControlsUi::default(),
            export_dest: None,
            last_export: None,
            last_thread_export: None,
            desktop_services: false,
            provisional_owned: BTreeMap::new(),
            detail_scroll: gpui::ScrollHandle::new(),
            detail_row_tops: Vec::new(),
            detail_list: gpui::ListState::new(0, gpui::ListAlignment::Bottom, TRANSCRIPT_OVERDRAW),
            detail_list_widths: None,
            detail_rows: Default::default(),
            presented_transcript: None,
            transcript_entrances: BTreeMap::new(),
            transcript_switch: None,
            detail_row_stamps: Vec::new(),
            detail_list_key: None,
            detail_list_drawn: None,
            window_regions: None,
            sidebar_layout_cache: None,
            sidebar_order_saving: false,
            sidebar_request: None,
            sidebar_task: None,
            turn_progress_cache: Default::default(),
            fill_panel_cache: Default::default(),
            detail_list_hit: None,
            sidebar_scroll: gpui::ScrollHandle::new(),
            keyboard_navigation: false,
            list_stop_focused: false,
            sidebar_filter: SidebarFilter::default(),
            sidebar_menu: None,
            thread_rename: None,
            thread_history: Vec::new(),
            history_pos: 0,
            history_navigating: false,
            sidebar_folds: Default::default(),
            sidebar_rows_seen: Default::default(),
            sidebar_drag: None,
            reveal_sidebar_selection: std::cell::Cell::new(false),
            reveal_sidebar_archive: std::cell::Cell::new(false),
            detail_follow: DetailFollow::default(),
            follow_work_log: false,
            refresh: RefreshState::default(),
            focus_handle: None,
            text_input: TextInput::default(),
            side: SideSession::default(),
            find: FindBar::default(),
            list_mode: ListMode::Status,
            message_jump: None,
            markdown_cache: Default::default(),
            queue: QueueStore::default(),
            started_at_ms: unread::now_ms(),
            auto_resume_finished: BTreeSet::new(),
            auto_resume_queue_head: BTreeMap::new(),
            queue_selected: None,
            queue_editing: None,
            queue_collapsed: BTreeSet::new(),
            queue_send_now_item: BTreeMap::new(),
            last_copied: None,
            state_writer: None,
            thread_controls: BTreeMap::new(),
            providers: hisyocode_core::project_providers::ProjectProviders::default(),
            providers_dir: None,
            git_status: None,
            project_git: project_git::ProjectGit::default(),
            git_status_cwd: None,
            git_status_at: 0,
            pending_open: None,
            pending_open_frames: 0,
            pending_deep_link: None,
            file_tabs: BTreeMap::new(),
            preview_loading: Default::default(),
            lightbox: None,
            annotation: None,
            attachment_jobs: Default::default(),
            last_action: None,
            running_actions: BTreeMap::new(),
            last_pr: None,
            pr_watches: BTreeMap::new(),
            pr_watch_generation: 0,
            last_review_threads: Vec::new(),
            last_review_threads_cwd: None,
            repo_message: None,
            last_issues: None,
            last_probes: None,
            last_schedule: None,
            last_prune: None,
            last_service: None,
            suggestions: Vec::new(),
            expanded_tools: BTreeSet::new(),
            work_logs: BTreeMap::new(),
            expanded_reasoning: BTreeSet::new(),
            tool_expansion_thread: None,
            pending_confirm: None,
            pending_storage_plan: None,
            storage_freed: None,
            auto_compacted: BTreeSet::new(),
            last_rollback: None,
            last_compact: None,
            fill,
        }
    }

    pub(crate) fn apply_color_theme(&mut self, preset: ThemePreset) -> Result<(), String> {
        self.settings.set_theme_preset(preset);
        self.save_state_file("preferences.theme.save", self.settings.theme_save())?;
        self.fill.note(format!("カラーセット: {}", preset.label()));
        Ok(())
    }

    pub fn set_language(&mut self, lang: UiLanguage, cx: &mut Context<Self>) {
        self.last_error = self.change_language(lang).err();
        if let Some(error) = &self.last_error {
            self.fill.announce_error(error);
        }
        crate::app_menu::apply_language(self.fill.prefs.language, cx);
        cx.notify();
    }

    fn change_language(&mut self, lang: UiLanguage) -> Result<(), String> {
        if lang == self.fill.prefs.language {
            return Ok(());
        }
        self.fill.prefs.language = lang;
        if self.palette.open && self.palette.argument.is_none() {
            self.palette.invalidate_search();
        }
        self.save_ui_preferences()?;
        self.fill.note(i18n::t(lang, "表示言語を日本語にしました", "Display language set to English."));
        Ok(())
    }

    fn refresh_language(&mut self, cx: &mut Context<Self>) {
        if self.palette.open && self.palette.argument.is_none() {
            self.palette.invalidate_search();
        }
        crate::app_menu::apply_language(self.fill.prefs.language, cx);
    }

    pub(crate) fn label(&self, ja: &'static str) -> &'static str {
        ui_label(self.fill.prefs.language, ja)
    }

    pub(crate) fn set_text_size(&mut self, size: TextSize) -> Result<(), String> {
        if self.fill.prefs.text_size != size {
            self.fill.prefs.text_size = size;
            if self.desktop_services {
                self.save_ui_preferences()?;
            }
        }
        Ok(())
    }

    pub(crate) fn set_editor(&mut self, editor: &str) {
        self.fill.prefs.editor = editor.to_owned();
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
    }

    fn refresh_system_motion(&self, cx: &mut Context<Self>) {
        let preference = cx.background_executor().spawn(async { crate::motion_preference::system_reduced_motion() });
        cx.spawn(async move |root, cx| {
            let system = preference.await;
            let _ = root.update(cx, |root, cx| {
                cx.set_global(crate::theme::MotionPreference { system, setting: root.fill.prefs.reduced_motion });
                cx.notify();
            });
        }).detach();
    }

    pub(crate) fn set_chat_width(&mut self, width: hisyocode_core::ui_prefs::ChatWidth, cx: &mut Context<Self>) {
        self.fill.prefs.chat_width = width;
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    /// 空の名前は標準の書体に戻す。
    pub(crate) fn set_conversation_font(&mut self, code: bool, family: &str, cx: &mut Context<Self>) {
        let target = if code { &mut self.fill.prefs.code_font } else { &mut self.fill.prefs.body_font };
        *target = family.to_owned();
        crate::theme::remeasure_text_rows(&self.detail_list, 1.);
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    pub(crate) fn set_reduced_motion(&mut self, setting: hisyocode_core::ui_prefs::ReducedMotion, cx: &mut Context<Self>) {
        self.fill.prefs.reduced_motion = setting;
        let system = cx.try_global::<crate::theme::MotionPreference>().is_some_and(|preference| preference.system);
        cx.set_global(crate::theme::MotionPreference { system, setting });
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    pub(crate) fn set_notify_sound(&mut self, sound: &str, cx: &mut Context<Self>) {
        self.fill.prefs.notify_sound = sound.to_owned();
        hisyocode_core::notify::set_sound(sound);
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    pub fn is_fresh_thread(&self) -> bool {
        self.new_thread.open
    }

    pub fn selected_key(&self) -> Option<ThreadKey> {
        self.list.selected_session().map(ThreadKey::of)
    }

    fn lookup_key(&self, stroke: &str) -> Option<String> {
        if self.desktop_services {
            keys::assigned_command(&self.frame_data().key_bindings, stroke, self.focus.name()).map(str::to_owned)
        } else {
            keys::lookup_for(stroke, self.focus.name())
        }
    }

    pub fn handle_key(&mut self, keystroke: &str) -> Result<(), String> {
        let normalized = keys::normalize(keystroke);
        if self.terminal_history.is_some() {
            self.terminal_history_key(&normalized);
            return Ok(());
        }
        if self.fanout_modal_open() {
            if normalized == "escape" { self.close_fanout_modal(); }
            return Ok(());
        }
        if self.provider_switch.dialog.is_some() {
            return match normalized.as_str() {
                "escape" => { self.close_provider_switch_dialog(); Ok(()) }
                "enter" => self.confirm_provider_switch(),
                _ => Ok(()),
            };
        }
        if let Some(dialog) = &self.rollback_dialog {
            return match normalized.as_str() {
                "escape" => { self.close_rollback_dialog(); self.focus_composer(); Ok(()) }
                "up" => self.select_rollback_entry(dialog.selected.saturating_sub(1)),
                "down" => self.select_rollback_entry((dialog.selected + 1).min(dialog.entries.len() - 1)),
                _ => Ok(()),
            };
        }
        if self.delegate_dialog.is_some() {
            return self.delegate_dialog_key(&normalized);
        }
        if self.transfer_dialog.is_some() {
            return self.transfer_dialog_key(&normalized);
        }
        if self.fork_dialog.is_some() {
            return match normalized.as_str() {
                "escape" => { self.fork_dialog = None; self.fork_dialog_thread = None; self.focus_composer(); Ok(()) }
                "enter" => self.confirm_fork_dialog(),
                _ => Err("unbound".into()),
            };
        }
        if let Some(pending) = &self.pending_confirm {
            return match normalized.as_str() {
                "enter" if !confirm_ignores_enter(&pending.command) => self.dispatch("confirm"),
                "escape" => self.dispatch("palette.close"),
                _ => Ok(()),
            };
        }
        if let Some(result) = self.terminal_search_key(&normalized) {
            return result;
        }
        if self.lookup_key(&normalized).as_deref() == Some("terminal.fullscreen") {
            return self.toggle_fullscreen_terminal(false);
        }
        if let Some(command) = self.terminal_shortcut(&normalized) {
            return self.dispatch(&command);
        }
        if self.fullscreen_terminal() {
            return self.write_terminal_key(&normalized);
        }
        if normalized == "escape" && self.thread_info_open {
            if !std::mem::take(&mut self.project_git.picker) {
                self.close_thread_info();
            }
            return Ok(());
        }
        if normalized == "escape" && self.settings.open && self.settings.menu.take().is_some() {
            return Ok(());
        }
        if normalized == "escape" && self.settings.open && !self.palette.open && self.pending_confirm.is_none() {
            if self.settings.account_form.take().is_some() {
                return Ok(());
            }
            if self.settings.search_focused && !self.settings.query.is_empty() {
                self.settings.set_query(String::new());
                return Ok(());
            }
            if self.settings.focused_filter.is_some() && !self.settings.filter_text().is_empty() {
                self.settings.set_filter_text(String::new());
                return Ok(());
            }
            return self.dispatch("settings.close");
        }
        if self.usage_page.open && !self.settings.open && !self.palette.open {
            let command = if normalized == "escape" {
                Some("usage.close".to_string())
            } else {
                self.lookup_key(keystroke).filter(|command| matches!(
                    command.as_str(), "palette.open" | "settings.open" | "thread.new" | "sidebar.toggle"
                ))
            };
            return self.dispatch(&command.ok_or("unbound")?);
        }
        if self.terminal_input_focused() {
            if let Some(command) = self.lookup_key(keystroke)
                .filter(|command| {
                    matches!(command.as_str(), "terminal.toggle" | "files.toggle")
                        || (command == "palette.open"
                            && (self.focus == Focus::LoginTerminal || normalized == "cmd-k"))
                })
            {
                return self.dispatch(&command);
            }
            return self.write_terminal_key(&normalized);
        }
        if self.settings.open && !self.palette.open && self.pending_confirm.is_none() {
            return self.handle_settings_key(&normalized);
        }
        if let Some(result) = self.github_search_key(&normalized) {
            return result;
        }
        if let Some(result) = self.device_text_key(&normalized) {
            return result;
        }
        if let Some(result) = self.github_draft_key(&normalized) {
            return result;
        }
        if let Some(result) = self.browser_address_key(&normalized) {
            return result;
        }
        if let Some(result) = self.handle_web_plugin_page_key(&normalized) {
            return result;
        }
        if self.focus == Focus::HermesPanel && self.panel_tab() == Some(PanelTab::Hermes) {
            if let Some(result) = self.handle_hermes_editing_key(&normalized) {
                return result;
            }
        }
        if self.focus == Focus::DiffSearch && self.diff_search_open() && !self.palette.open {
            match normalized.as_str() {
                "escape" => return self.dispatch("diff.search"),
                "enter" => return self.dispatch("diff.searchNext"),
                "shift-enter" => return self.dispatch("diff.searchPrev"),
                "backspace" => return Ok(()),
                _ => {}
            }
        }
        if let Some(result) = self.project_files_key(&normalized) {
            return result;
        }
        if normalized == "escape" && (self.thread_actions_open || self.sidebar_context.is_some()
            || self.context_menu.is_some() || self.project_git.picker)
        {
            self.thread_actions_open = false;
            self.sidebar_context = None;
            self.context_menu = None;
            self.project_git.picker = false;
            return Ok(());
        }
        if !self.palette.open && !self.settings.open && self.pending_confirm.is_none()
            && self.composer_menu_key(&normalized)
        {
            return Ok(());
        }
        if let Some(result) = self.side_session_key(&normalized) {
            return result;
        }
        if normalized == "escape" && self.dismiss_hash_mention() {
            return Ok(());
        }
        if self.new_thread.open && self.file_view().is_none()
            && !self.palette.open && self.pending_confirm.is_none() && normalized == "escape"
        {
            self.close_new_thread();
            return Ok(());
        }
        if self.focus == Focus::ThreadRename && !self.palette.open && self.pending_confirm.is_none() {
            match normalized.as_str() {
                "escape" => {
                    self.cancel_thread_rename();
                    return Ok(());
                }
                "enter" => return self.commit_thread_rename(),
                "backspace" => {
                    if let Some(rename) = &mut self.thread_rename {
                        rename.text.pop();
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        if self.focus == Focus::SidebarFilter && !self.palette.open && self.pending_confirm.is_none() {
            match normalized.as_str() {
                "escape" => {
                    if self.sidebar_filter.text.is_empty() {
                        self.focus = Focus::List;
                    } else {
                        self.sidebar_filter.text.clear();
                    }
                    return Ok(());
                }
                "enter" => {
                    self.focus = Focus::List;
                    return Ok(());
                }
                "backspace" => {
                    self.sidebar_filter.text.pop();
                    return Ok(());
                }
                _ => {}
            }
        }
        if self.find.open
            && self.focus == Focus::Find
            && !self.palette.open
            && self.pending_confirm.is_none()
        {
            if normalized == "escape" && !self.find.query.is_empty() {
                self.set_find_query(String::new());
                return Ok(());
            }
            if normalized == "backspace" {
                let mut query = self.find.query.clone();
                query.pop();
                self.set_find_query(query);
                return Ok(());
            }
            if normalized == "enter" {
                self.find.next();
                return Ok(());
            }
            if normalized == "shift-enter" {
                self.find.prev();
                return Ok(());
            }
        }
        if self.palette.open {
            if normalized == "escape" && !self.palette.query.is_empty() {
                self.palette.edit_query(String::new());
                self.palette_scroll.scroll_to_item(0);
                return Ok(());
            }
            match normalized.as_str() {
                "up" => self.palette.move_up(),
                "down" => self.palette.move_down(),
                "enter" => return self.dispatch("confirm"),
                "backspace" => self.palette.delete_last(),
                _ => {
                    return self.lookup_key(keystroke)
                        .ok_or_else(|| "unbound".to_string())
                        .and_then(|command| self.dispatch(&command));
                }
            }
            self.palette_scroll.scroll_to_item(self.palette.selected);
            return Ok(());
        }
        if let Some(result) = self.child_input_key(&normalized) { return result; }
        if self.child_input_returned_to_list() && matches!(normalized.as_str(), "enter" | "shift-enter" | "backspace") {
            return Ok(());
        }
        if normalized == "escape" && self.input_target() == Some(InputField::Composer) && self.queue_editing.is_some() {
            self.cancel_queue_edit();
            return Ok(());
        }
        if normalized == "enter" && self.slash_keys_active() && self.slash_highlight == 0
            && !self.fill.prefs.shift_enter_sends && self.app_slash_route().is_some()
        {
            return self.dispatch("composer.send");
        }
        if normalized == "enter" && self.apply_highlighted_completion() {
            return Ok(());
        }
        if let Some(command) = self.lookup_key(keystroke).filter(|command| !is_terminal_only(command)) {
            if self.child_input_returned_to_list() && self.is_parent_composer_command(&command) {
                return Ok(());
            }
            return self.dispatch(&command);
        }
        if matches!(normalized.as_str(), "enter" | "shift-enter") && self.input_target() == Some(InputField::Composer) {
            // 送信と改行のどちらに Shift を付けるかは設定で入れ替える。
            if (normalized == "shift-enter") == self.fill.prefs.shift_enter_sends {
                return self.dispatch("composer.send");
            }
            self.type_text("\n");
            return Ok(());
        }
        if matches!(self.focus, Focus::Files | Focus::FileFilter) {
            return Err("unbound".into());
        }
        if normalized == "backspace" {
            self.composer.backspace();
            return Ok(());
        }
        if normalized == "enter" {
            return self.dispatch("composer.send");
        }
        Err("unbound".into())
    }

    fn handle_hermes_editing_key(&mut self, key: &str) -> Option<Result<(), String>> {
        let field = self.hermes.editing?;
        match key {
            "escape" => {
                self.hermes.editing = None;
                if !self.settings.open {
                    self.focus_composer();
                }
                Some(Ok(()))
            }
            "enter" => Some(if self.settings.open {
                self.dispatch("hermes.save")
            } else {
                self.reconnect_hermes()
            }),
            "backspace" => {
                match field {
                    InputField::HermesHost => self.hermes.host.pop(),
                    _ => self.hermes.profile.pop(),
                };
                Some(Ok(()))
            }
            _ => None,
        }
    }

    fn handle_settings_key(&mut self, key: &str) -> Result<(), String> {
        if let Some(result) = self.handle_plugin_settings_key(key) {
            return result;
        }
        if self.settings.focused_filter.is_none() && !self.settings.search_focused {
            if let Some(result) = self.handle_hermes_editing_key(key) {
                return result;
            }
        }
        match key {
            "enter" if self.input_target() == Some(InputField::ProviderAccountName) => return self.add_provider_account(),
            "up" | "down" => {
                let delta = if key == "up" { -1 } else { 1 };
                if self.settings.query.trim().is_empty() {
                    self.settings.move_page(delta);
                    self.remember_settings_page();
                } else {
                    crate::settings::move_search(self, delta);
                }
            }
            "enter" if self.settings.search_focused => crate::settings::submit_search(self),
            "backspace" if self.settings.focused_filter.is_some() => {
                let mut query = self.settings.filter_text().to_owned();
                query.pop();
                self.settings.set_filter_text(query);
            }
            "backspace" if self.settings.search_focused => {
                let mut query = self.settings.query.clone();
                query.pop();
                self.settings.set_query(query);
            }
            _ if self.settings.scroll_key(key) => {}
            _ => return self.lookup_key(key)
                .filter(|command| matches!(command.as_str(), "palette.open" | "settings.open"))
                .ok_or_else(|| "unbound".to_string())
                .and_then(|command| self.dispatch(&command)),
        }
        Ok(())
    }

    pub fn dispatch(&mut self, command: &str) -> Result<(), String> {
        self.dispatch_with_queue_action(command, None)
    }

    fn dispatch_with_queue_action(&mut self, command: &str, shown: Option<QueueSendAction>) -> Result<(), String> {
        let resolves_confirmation = self.pending_confirm.is_some()
            && matches!(command, "confirm" | "palette.close");
        if self.fullscreen_terminal() && !resolves_confirmation
            && !matches!(command, "terminal.fullscreen" | "terminal.add" | "terminal.split" | "terminal.splitDown"
                | "terminal.focusNext" | "terminal.search" | "sidebar.toggle")
        {
            self.leave_fullscreen_terminal();
        }
        if self.block_parent_composer_command(command) {
            return Ok(());
        }
        let editing_queue = self.queue_editing.is_some();
        let sends_prompt = matches!(command, "composer.send" | "composer.sendAndNew")
            || (command == "confirm" && self.pending_confirm.is_none() && !self.palette.open);
        let app_slash = sends_prompt && self.app_slash_route().is_some();
        let attachment_send = match command {
            "composer.sendAndNew" => Some("composer.sendAndNew"),
            "queue.applyEdit" => Some("queue.applyEdit"),
            _ if sends_prompt => Some("composer.send"),
            _ => None,
        };
        if !app_slash && attachment_send.is_some_and(|command| self.defer_send_for_attachments(command)) {
            return Ok(());
        }
        if sends_prompt && !editing_queue && !app_slash {
            if let Some(key) = self.queue_key().filter(|key| self.thread_send_pending(key)) {
                // A new input event can arrive before the next UI tick consumes the result.
                if self.poll_thread_send(&key) != Some(true) || self.queue_key().as_ref() != Some(&key) {
                    return Ok(());
                }
            }
        }
        let category = match command.split_once('.').map(|(group, _)| group) {
            Some("queue") => "command.queue",
            Some("approval") => "command.approval",
            Some("git" | "repo" | "pr" | "issue" | "github") => "command.git_gh",
            Some("settings" | "model") => "command.preferences",
            Some("plugins" | "plugin") => "command.plugins",
            Some("thread" | "composer") => "command.thread",
            _ => "command",
        };
        let _span = ui_diagnostics::span(category);
        self.sidebar_context = None;
        self.thread_submenu = None;
        self.context_menu = None;
        if command != "detail.actions" {
            self.thread_actions_open = false;
        }
        if command != "detail.info" {
            self.close_thread_info();
        }
        if !command.starts_with("palette.") {
            // 前の操作の結果やエラーを次の操作まで残さない。
            self.fill.status = None;
            self.fill.announcement = None;
            self.last_error = None;
            self.live.last_error = None;
            if let Some(key) = self.displayed_key() {
                self.thread_errors.remove(&key);
            }
        }
        // スレッドへの操作のエラーは、そのスレッドを開いている間だけ出す。
        let error_owner = (sends_prompt || thread_scoped_command(command)).then(|| self.displayed_key()).flatten();
        let result = match command {
            "queue.sendNow" => self.queue_send_now(shown),
            _ => self.dispatch_inner(command),
        };
        match &result {
            Ok(()) => {
                self.last_error = None;
                if !app_slash && !editing_queue && self.remote_selected.is_none() && !self.displaying_hermes() && !self.displaying_web_plugin()
                    && matches!(command, "composer.send" | "composer.sendAndNew")
                    && self.composer.draft.is_empty() && self.composer.attachments.is_empty()
                    && !self.selected_key().is_some_and(|key| self.thread_send_pending(&key) || self.fresh_launch_waiting(&key))
                    && !self.fresh_starting
                {
                    self.fill.announce(hisyocode_core::announce::sent());
                }
            }
            Err(error) => {
                match error_owner.filter(|key| self.displayed_key().as_ref() == Some(key)) {
                    Some(key) => { self.thread_errors.insert(key, error.clone()); }
                    None => self.last_error = Some(error.clone()),
                }
                if !command.starts_with("palette.") {
                    self.fill.announce_error(error);
                }
            }
        }
        if !command.starts_with("palette.") && result.is_ok() {
            self.sync_announce();
        }
        result
    }

    fn dispatch_inner(&mut self, command: &str) -> Result<(), String> {
        if let Some(code) = command.strip_prefix("language.set:") {
            return self.change_language(UiLanguage::from_code(code).ok_or("表示言語を選んでください")?);
        }
        match command {
            "palette.open" | "palette.searchThreads" => {
                self.clear_diff_comment_target();
                self.project_git.picker = false;
                let shortcut_focus = if self.palette.open { Focus::Composer } else { self.focus };
                if !self.settings.open {
                    if !self.palette.open {
                        self.settings.return_focus = self.focus;
                    }
                    self.composer_menu = None;
                    self.fill.cards_for = None;
                    self.close_diff_discard();
                    self.pending_confirm = None;
                    self.pending_child_worktree = None;
                }
                self.palette.begin(command == "palette.searchThreads");
                self.last_error = None;
                self.palette.shortcut_focus = Some(shortcut_focus.name());
                self.palette_shortcuts.clear();
                self.palette_scroll.set_offset(gpui::point(px(0.), px(0.)));
                self.focus = Focus::Palette;
                Ok(())
            }
            "palette.close" => {
                self.clear_diff_comment_target();
                if let Some(pending) = self.pending_confirm.take() {
                    self.pending_child_worktree = None;
                    if pending.command == project_git::DISCARD_CONFIRM { self.close_diff_discard(); }
                    if pending.command == "action.trust" { self.record_action_permission(false)?; }
                    if pending.command == "storage.cleanup" { self.pending_storage_plan = None; }
                    if pending.command == "resource.stop" { self.resources.pending_stop = None; }
                    self.settings.account_delete = None;
                    self.focus = if self.fullscreen_terminal() { Focus::Terminal }
                        else if self.settings.open { Focus::Settings } else { Focus::Composer };
                    self.settings.focus_nav = self.settings.open;
                    return Ok(());
                }
                if std::mem::take(&mut self.project_git.picker) {
                    return Ok(());
                }
                if self.palette.open {
                    if self.pending_login.as_ref().is_some_and(|pending| pending.palette_query.is_some()) {
                        self.pending_login = None;
                    }
                    self.palette.close();
                    self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
                    self.settings.focus_nav = self.settings.open;
                } else if self.settings.open {
                    self.close_settings();
                } else if self.usage_page.open {
                    return self.dispatch_inner("usage.close");
                } else if self.focus == Focus::PlanEditor {
                    self.focus_composer();
                } else if self.file_preview_visible() {
                    self.show_conversation();
                } else if self.new_thread.open {
                    return self.dispatch_inner("thread.newClose");
                } else if self.find.open {
                    self.find.close();
                    self.focus = Focus::Composer;
                } else if self.fill.cards_for.is_some() {
                    self.fill.cards_for = None;
                } else {
                    self.sidebar.dismiss_toast();
                }
                Ok(())
            }
            "usage.open" => {
                self.open_usage();
                Ok(())
            }
            "usage.close" => {
                self.close_usage();
                Ok(())
            }
            "settings.open" => {
                if self.settings.open {
                    self.palette.close();
                    self.close_settings();
                } else {
                    self.open_settings();
                }
                Ok(())
            }
            "settings.resources" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Resources);
                self.remember_settings_page();
                Ok(())
            }
            "settings.data" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Data);
                self.remember_settings_page();
                Ok(())
            }
            "settings.toggleResources" => {
                self.fill.prefs.show_resources = !self.fill.prefs.show_resources;
                self.resources.close_card();
                self.save_ui_preferences()
            }
            "settings.toggleKeepAwake" => {
                self.fill.prefs.keep_awake = !self.fill.prefs.keep_awake;
                self.sync_keep_awake();
                self.save_ui_preferences()
            }
            "settings.toggleKeepRunning" => {
                self.fill.prefs.keep_running = !self.fill.prefs.keep_running;
                self.save_ui_preferences()
            }
            "settings.toggleResumeWork" => {
                self.fill.prefs.resume_work = !self.fill.prefs.resume_work;
                self.save_ui_preferences()
            }
            "settings.toggleHibernate" => {
                self.fill.prefs.hibernate = !self.fill.prefs.hibernate;
                self.save_ui_preferences()
            }
            "notify.toggleApproval" => { self.fill.prefs.notify.approval = !self.fill.prefs.notify.approval; self.save_ui_preferences() }
            "notify.toggleQuestion" => { self.fill.prefs.notify.question = !self.fill.prefs.notify.question; self.save_ui_preferences() }
            "notify.toggleScreenReader" => {
                self.fill.prefs.screen_reader_announce ^= true;
                self.fill.sync_screen_reader_setting();
                self.save_ui_preferences()
            }
            "notify.toggleFailed" => { self.fill.prefs.notify.failed = !self.fill.prefs.notify.failed; self.save_ui_preferences() }
            "notify.completed.otherThread" | "notify.completed.always" | "notify.completed.off" => {
                self.fill.prefs.notify.completed = match command {
                    "notify.completed.always" => hisyocode_core::ui_prefs::CompletedNotify::Always,
                    "notify.completed.off" => hisyocode_core::ui_prefs::CompletedNotify::Off,
                    _ => hisyocode_core::ui_prefs::CompletedNotify::OtherThread,
                };
                self.save_ui_preferences()
            }
            "settings.decreaseHibernate" | "settings.increaseHibernate" => {
                self.fill.prefs.hibernate_minutes = hisyocode_core::ui_prefs::step_hibernate_minutes(
                    self.fill.prefs.hibernate_minutes, command == "settings.increaseHibernate",
                );
                self.save_ui_preferences()
            }
            "app.quit" => {
                self.ops.quit_now = true;
                Ok(())
            }
            "settings.close" => {
                self.close_settings();
                Ok(())
            }
            "mcp.sharing" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Sharing);
                self.remember_settings_page();
                Ok(())
            }
            "settings.start" => {
                if !self.settings.open {
                    self.open_settings();
                    self.settings.select_page(crate::settings::Page::Connection);
                    self.remember_settings_page();
                }
                let supervisor = self.live.supervisor_handle().ok_or_else(|| "接続サーバーを起動できません".to_string())?;
                self.settings.start(supervisor)
            }
            "settings.stop" => {
                self.settings.stop_background();
                Ok(())
            }
            "settings.phone" => {
                let supervisor = self.live.supervisor_handle().ok_or("接続サーバーを起動できません")?;
                self.settings.connect_phone(supervisor)
            }
            "settings.toggleAutostart" => {
                let enabled = !self.settings.connection_enabled();
                self.settings.set_autostart(enabled);
                Ok(())
            }
            "hermes.toggle" => self.toggle_hermes(),
            "hermes.save" => self.save_hermes(self.hermes.enabled()),
            "hermes.reconnect" => self.reconnect_hermes(),
            "hermes.refresh" => self.refresh_hermes(),
            "hermes.panel" => self.toggle_hermes_panel(),
            "hermes.create" => self.create_hermes(),
            "hermes.approvalSession" => self.respond_hermes("session".into()),
            "settings.link" => self.settings.issue_link_url(),
            "settings.toggleLan" => {
                let supervisor = self.live.supervisor_handle().ok_or("接続サーバーを起動できません")?;
                self.settings.toggle_lan(supervisor);
                Ok(())
            }
            "confirm" => {
                if self.pending_confirm.is_some() {
                    self.confirm_pending()
                } else if self.palette.open {
                    self.submit_palette()
                } else {
                    self.send_composer()
                }
            }
            "composer.send" => self.send_composer(),
            "composer.recallPrevious" => {
                if !self.composer_secret() {
                    self.composer.recall_previous();
                }
                Ok(())
            }
            "composer.recallNext" => {
                self.composer.recall_next();
                Ok(())
            }
            "composer.cyclePermission" => self.cycle_allowed_permission(),
            "composer.cycleEffort" => self.cycle_picker_effort(),
            "composer.toggleFast" => self.toggle_or_set_fast_speed(""),
            "composer.locationPicker" => {
                if !self.new_composer() { self.open_new_thread()?; }
                self.toggle_composer_menu(ComposerMenu::Location);
                Ok(())
            }
            "plan.toggle" => self.toggle_plan_mode(),
            "panel.plan" => { self.show_panel_tab(PanelTab::Plan); Ok(()) }
            "plan.start" => self.start_work_from_plan(),
            "composer.permissionPicker" => { self.toggle_composer_menu(ComposerMenu::Approval); Ok(()) },
            "git.branchPicker" => {
                let Some(project) = self.project_git.project.as_ref() else { return Err("Git リポジトリがありません".into()); };
                let has_repo = match project {
                    project_terminal::ProjectTarget::Local(project) => hisyocode_core::project_git::branches(project).ok().flatten().is_some(),
                    project_terminal::ProjectTarget::Remote { .. } => self.project_git.branches.is_some(),
                };
                if !has_repo { return Err("Git リポジトリがありません".into()); }
                self.project_git.picker = true;
                if !self.new_composer() { self.thread_info_open = true; }
                Ok(())
            }
            "composer.modelPicker" if self.focus != Focus::Terminal => {
                self.open_model_picker();
                Ok(())
            }
            "composer.effortPicker" if self.focus != Focus::Terminal => {
                self.focus_effort_picker();
                Ok(())
            }
            "composer.stash" if !self.composer_secret() => {
                self.composer.stash_prompt()?;
                self.reset_composer_input();
                self.persist_thread_drafts();
                Ok(())
            }
            "composer.restoreStash" if !self.composer_secret() => {
                self.composer.restore_stash()?;
                self.reset_composer_input();
                self.persist_thread_drafts();
                Ok(())
            }
            "composer.stashes" if !self.composer_secret() => {
                if self.composer.prompt_stashes().is_empty() && !self.composer_has_prompt() {
                    return Err("退避した入力がありません".into());
                }
                self.toggle_composer_menu(ComposerMenu::Stashes);
                Ok(())
            }
            "composer.cite" => self.cite_current(),
            "composer.cycleSendMode" => {
                self.composer.cycle_send_mode();
                Ok(())
            }
            "composer.sendAndNew" => self.send_and_new(),
            "side.toggle" => {
                self.toggle_side_session();
                Ok(())
            }
            "side.sendDraft" => self.send_draft_to_side_session(),
            "side.discard" => self.discard_side_session(),
            "find.open" => {
                if self.displaying_web_plugin() || self.new_thread.open {
                    return Err("この画面では検索できません".into());
                }
                self.palette.close();
                self.settings.open = false;
                self.find.open = true;
                self.refresh_find();
                self.focus = Focus::Find;
                Ok(())
            }
            "find.next" => {
                self.find.next();
                Ok(())
            }
            "find.prev" => {
                self.find.prev();
                Ok(())
            }
            "list.toggleGroup" => {
                self.list_mode = self.list_mode.toggle();
                Ok(())
            }
            "workspace.toggleGrouping" => self.toggle_workspace_grouping(),
            "folder.remove" => self.request_folder_removal(None),
            "detail.cycleTools" => self.set_transcript_detail(self.fill.prefs.transcript_detail.next()),
            "detail.modeReplies" => self.set_transcript_detail(TranscriptDetail::Replies),
            "detail.modeThinking" => self.set_transcript_detail(TranscriptDetail::Thinking),
            "detail.modeTools" => self.set_transcript_detail(TranscriptDetail::Tools),
            "detail.prevMessage" | "detail.nextMessage" => {
                self.jump_to_message(command == "detail.prevMessage");
                Ok(())
            }
            "detail.actions" => {
                self.composer_menu = None;
                self.close_thread_info();
                self.thread_actions_open = !self.thread_actions_open && self.displayed_key().is_some();
                Ok(())
            }
            "detail.info" => {
                if self.displaying_hermes() || self.displaying_web_plugin() || self.displayed_key().is_none() {
                    return Err("スレッドを選んでください".into());
                }
                self.composer_menu = None;
                self.thread_actions_open = false;
                if self.thread_info_open {
                    self.close_thread_info();
                } else {
                    self.project_git.picker = false;
                    self.thread_info_open = true;
                }
                Ok(())
            }
            "thread.copyRef" => self.copy_thread_ref(),
            "thread.copyLink" => {
                let key = self.displayed_key().ok_or("コピーする会話を選んでください")?;
                self.fill.clipboard = Some(deep_link::thread_url(&key));
                self.fill.note("会話リンクをコピーしました");
                Ok(())
            }
            "queue.hold" => self.queue_hold(true),
            "queue.resume" => self.queue_hold(false),
            "queue.remove" => self.queue_remove(),
            "queue.moveUp" => self.queue_move(-1),
            "queue.moveDown" => self.queue_move(1),
            "queue.edit" => self.queue_edit(),
            "queue.applyEdit" => self.queue_apply_edit(),
            "settings.toggleTheme" => {
                self.settings.toggle_light();
                self.save_state_file("preferences.theme.save", self.settings.theme_save())
            }
            "settings.cycleColorTheme" => self.apply_color_theme(self.settings.theme_preset.next()),
            "settings.cycleTextSize" => {
                let size = self.fill.prefs.text_size.next();
                self.set_text_size(size)?;
                self.fill.note(format!("文字の大きさ: {}", size.label()));
                Ok(())
            }
            "settings.colorTheme.default" => self.apply_color_theme(ThemePreset::Default),
            "settings.colorTheme.claude" => self.apply_color_theme(ThemePreset::Claude),
            "settings.colorTheme.codex" => self.apply_color_theme(ThemePreset::Codex),
            "settings.colorTheme.antigravity" => self.apply_color_theme(ThemePreset::Antigravity),
            "settings.colorTheme.grok" => self.apply_color_theme(ThemePreset::Grok),
            "features.toggleAutoWorktree" => self.toggle_feature("worktree"),
            "features.toggleAutoTitle" => self.toggle_feature("title"),
            "features.toggleAutoPrLink" => self.toggle_feature("pr"),
            "features.toggleSuggest" => self.toggle_feature("suggest"),
            "features.toggleAutoSettle" => self.toggle_feature("settle"),
            "features.toggleAutoCompact" => self.toggle_feature("compact"),
            "features.setCompactThreshold" => self.set_compact_threshold(),
            "features.decreaseCompactThreshold" => {
                self.save_compact_threshold(self.refresh.frame.features.auto_compact_threshold.saturating_sub(1))
            }
            "features.increaseCompactThreshold" => {
                self.save_compact_threshold(self.refresh.frame.features.auto_compact_threshold.saturating_add(1))
            }
            "features.toggleAutoArchive" => self.toggle_feature("archive"),
            "features.setArchiveAfter" => self.set_archive_after(),
            "features.decreaseArchiveAfter" => self.save_archive_after(
                hisyocode_core::extra::step_archive_hours(self.refresh.frame.features.auto_archive_hours, false),
            ),
            "features.increaseArchiveAfter" => self.save_archive_after(
                hisyocode_core::extra::step_archive_hours(self.refresh.frame.features.auto_archive_hours, true),
            ),
            "thread.rollback" => self.rollback_thread(),
            "thread.rollbackChoose" => self.open_rollback_dialog(),
            "thread.export" => self.export_thread(false),
            "thread.exportMessages" => self.export_thread(true),
            "thread.transfer" => self.open_transfer_dialog(),
            "thread.fork" => self.fork_thread(),
            "thread.forkWorktree" => self.fork_thread_with_options(Some(thread_actions::ForkWorktreeOptions::default())),
            "thread.switchProvider" => self.open_provider_switch_picker(),
            "thread.forkChoose" => self.open_fork_dialog(),
            "thread.compact" => self.compact_thread(),
            "thread.goalPause" => self.change_thread_goal(GoalAction::Pause, None),
            "thread.goalResume" => self.change_thread_goal(GoalAction::Resume, None),
            "thread.goalClear" => self.change_thread_goal(GoalAction::Clear, None),
            "pr.review" => self.review_pull_request(),
            "pr.merge" => self.request_merge_pull_request(),
            "pr.merge.confirm" => self.confirm_pending(),
            "pr.stack" => self.list_pr_stack(),
            "pr.status" => self.show_pr_status(),
            "pr.ciFix" => self.open_branch_ci_fix(),
            "pr.logs" => self.show_pr_logs(),
            "pr.rerun" => self.rerun_pr_checks(),
            "pr.watch" => self.watch_pr(),
            "pr.unwatch" => self.unwatch_pr(),
            "pr.threads" => self.list_review_threads(),
            "pr.reply" => self.reply_review_thread(),
            "pr.resolve" => self.resolve_review_thread(),
            "thread.retitle" => self.retitle_thread(),
            "thread.rename" => self.rename_thread(),
            "thread.renameInline" => self.begin_thread_rename(),
            "sidebar.filter" => {
                self.sidebar_menu = None;
                self.focus = Focus::SidebarFilter;
                Ok(())
            }
            "sidebar.filterClear" => {
                self.clear_sidebar_filter();
                Ok(())
            }
            "list.sortRecent" => self.set_thread_sort(hisyocode_core::sidebar_layout::ThreadSort::Recent),
            "list.sortCreated" => self.set_thread_sort(hisyocode_core::sidebar_layout::ThreadSort::Created),
            "list.sortManual" => self.set_thread_sort(hisyocode_core::sidebar_layout::ThreadSort::Manual),
            "titles.setInstructions" => self.set_title_instructions(),
            "git.setBranchPrefix" => self.set_branch_prefix(),
            "git.setBranchInstructions" => self.set_branch_instructions(),
            "git.login" => self.login_git_host(),
            "folder.open" => self.open_folder_from_palette(),
            "files.toggle" => self.toggle_panel_tab(PanelTab::Files),
            "diff.search" => {
                self.toggle_diff_search();
                Ok(())
            }
            "diff.searchNext" | "diff.searchPrev" => {
                self.step_diff_search(command == "diff.searchNext");
                Ok(())
            }
            "diff.modeWorking" => self.select_diff_mode(project_git::DiffMode::Working),
            "diff.modeStaged" => self.select_diff_mode(project_git::DiffMode::Staged),
            "diff.modeUnstaged" => self.select_diff_mode(project_git::DiffMode::Unstaged),
            "diff.modeTurn" => self.select_diff_mode(project_git::DiffMode::Turn),
            "diff.modeBranch" => self.select_diff_mode(project_git::DiffMode::Branch),
            "diff.modeCommit" => self.select_diff_mode(project_git::DiffMode::Commit),
            "diff.openCommit" => self.open_diff_commit(false),
            "diff.generateCommit" => self.open_diff_commit(true),
            "diff.nextChange" | "diff.previousChange" => {
                self.step_diff_change(command == "diff.nextChange");
                Ok(())
            }
            "diff.layout" => {
                self.fill.prefs.diff_split = !self.fill.prefs.diff_split;
                self.save_right_panel();
                Ok(())
            }
            "diff.ignoreWhitespace" => {
                self.fill.prefs.diff_ignore_whitespace = !self.fill.prefs.diff_ignore_whitespace;
                self.save_right_panel();
                self.refresh_diff_search();
                Ok(())
            }
            "file.open" => self.open_file_from_palette(),
            "file.close" => {
                self.close_active_file_tab();
                Ok(())
            }
            "file.conversation" => {
                self.show_conversation();
                Ok(())
            }
            "file.nextTab" | "file.previousTab" => {
                self.cycle_file_tabs(command == "file.previousTab");
                Ok(())
            }
            "models.setPrice" => self.set_model_price(),
            "models.clearPrice" => self.clear_model_price(),
            "models.hide" => self.hide_model(),
            "models.show" => self.show_model(),
            "repo.clone" => self.clone_repo(),
            "repo.init" => self.init_repo(),
            "repo.publish" => self.publish_repo(),
            "project.addRepo" => self.add_project_repo(),
            "project.removeRepo" => self.remove_project_repo(),
            "project.addExclude" => self.add_project_exclude(),
            "repos.switch" => self.cycle_project_repo(),
            "diff.toggle" => self.toggle_panel_tab(PanelTab::Diff),
            "git.createBranch" => self.create_branch(),
            "git.worktreeBase" => self.set_worktree_base(),
            "diff.comment" => self.add_diff_comment(),
            "diff.deleteComment" => self.delete_diff_comment(),
            "diff.openReview" => self.open_diff_review(false, None),
            "diff.runReview" => self.open_diff_review(true, None),
            "diff.insertComments" => self.insert_diff_comments(),
            "diff.sendComments" => self.send_diff_comments(),
            "diff.clearComments" => self.clear_diff_comments(),
            "action.add" => self.add_project_action(),
            "action.run" => self.run_project_action(),
            "action.stop" => self.stop_project_action(),
            "action.remove" => self.remove_project_action(),
            "pr.create" => self.create_pull_request(),
            "settings.resetProject" => self.reset_project_settings(),
            "thread.mention" => self.mention_selected(),
            "thread.openTerminal" => {
                let key = self.list.selected_session().map(ThreadKey::of).ok_or("未選択")?;
                self.continue_in_terminal(&key)
            }
            "thread.addToChat" => self.add_to_chat(),
            "thread.pinUp" => self.move_selected_pin(-1),
            "thread.pinDown" => self.move_selected_pin(1),
            "thread.neverSettle" => self.set_selected_never_settle(true),
            "thread.followSettle" => self.set_selected_never_settle(false),
            "thread.snoozeFor" => self.snooze_selected_for(),
            "prompt.use" => self.use_suggestion(),
            "issue.list" => self.list_issues(),
            "issue.create" => self.create_issue(),
            "providers.probe" => self.probe_providers(),
            "action.start" => self.start_project_action(),
            "action.setWhen" => self.set_action_when(),
            "worktree.addInclude" => self.add_worktree_include(),
            "worktree.removeInclude" => self.remove_worktree_include(),
            "worktree.openInclude" => self.open_worktree_include(),
            "worktree.openSetupError" => self.open_last_worktree_setup_failure(),
            "schedule.add" => self.add_schedule(),
            "schedule.remove" => self.remove_schedule(),
            "project.setName" => self.set_project_name(),
            "project.setIcon" => self.set_project_icon(),
            "project.pin" => self.set_project_pin(true),
            "project.unpin" => self.set_project_pin(false),
            "project.archive" => self.set_project_archived(true),
            "project.unarchive" => self.set_project_archived(false),
            "keys.bind" => self.bind_key(),
            "keys.replace" => self.replace_settings_key(),
            "keys.unassign" => self.unassign_key(),
            "keys.reset" => self.reset_keys(),
            "keys.list" => self.list_keys(),
            "storage.prune" => self.prune_storage(),
            "sidebar.toggle" => {
                self.sidebar.collapsed = !self.sidebar.collapsed;
                self.resources.close_card();
                let _ = self.save_sidebar_width();
                Ok(())
            }
            "sidebar.openArchive" => {
                self.reveal_sidebar_section(ARCHIVE_SECTION)?;
                if self.sidebar.collapsed {
                    self.sidebar.collapsed = false;
                    self.save_sidebar_width()?;
                }
                self.reveal_sidebar_archive.set(true);
                self.focus = Focus::List;
                Ok(())
            }
            "service.install" => self.install_service(),
            "service.remove" => self.remove_service(),
            "service.status" => self.refresh_service(),
            "thread.pin" => self.with_selected_key(|root, key| root.sidebar.pin(&root.list.sessions, &key)),
            "thread.unpin" => self.with_selected_key(|root, key| root.sidebar.unpin(&root.list.sessions, &key)),
            "thread.settle" => self.settle_selected(),
            "thread.unsettle" => self.with_selected_key(|root, key| root.sidebar.unsettle(&root.list.sessions, &key)),
            "thread.snooze" => self.snooze_keys(&self.action_keys()),
            "thread.wake" => self.with_selected_key(|root, key| root.sidebar.wake(&root.list.sessions, &key)),
            "worktree.archive" => self.archive_selected_worktree(),
            "worktree.showArchivedDiff" => self.show_archived_worktree_diff(),
            "worktree.restore" => self.restore_selected_worktree(),
            "worktree.cleanup" => self.queue_worktree_archive(None, false),
            "worktree.cleanup.toggle" | "worktree.cleanup.count" | "worktree.cleanup.age" => self.update_worktree_cleanup(command),
            "thread.archive" => self.archive_keys(&self.action_keys()),
            "thread.unarchive" => self.with_selected_key(|root, key| root.sidebar.unarchive(&root.list.sessions, &key)),
            "thread.delete" => self.delete_keys(&self.action_keys()),
            "thread.addLabel" | "thread.removeLabel" => {
                let labels: Vec<String> = self.palette_query().split([',', '、']).map(|label| label.trim().trim_start_matches('#').trim().to_owned())
                    .filter(|label| !label.is_empty()).collect();
                if labels.is_empty() {
                    return Err("ラベルを入力してください".into());
                }
                let keys = self.action_keys();
                if command == "thread.addLabel" {
                    self.sidebar.change_labels(&self.list.sessions, &keys, &labels, &[])?;
                } else {
                    self.sidebar.change_labels(&self.list.sessions, &keys, &[], &labels)?;
                }
                self.palette.close();
                Ok(())
            }
            terminal_history_ui::COMMAND => {
                self.open_terminal_history();
                Ok(())
            }
            "thread.new" => {
                self.repo_message = None;
                self.open_new_thread()
            },
            "thread.newClose" => {
                self.close_new_thread();
                Ok(())
            }
            "thread.interrupt" => self.control_thread(false),
            "thread.stop" => self.control_thread(true),
            "thread.stopChildren" => self.stop_all_children(),
            "thread.toggleChildControls" => self.toggle_child_controls(),
            "thread.restart" => self.restart_thread(),
            "thread.fanout" => self.fanout(),
            "thread.fanoutDialog" => { self.open_fanout_dialog(); Ok(()) }
            "thread.fanoutCompare" => self.open_fanout_comparison(),
            "thread.delegate" => self.delegate_thread(),
            "composer.editFrom" => self.edit_from_here(),
            "composer.commitMessage" => self.commit_message_draft(),
            "approval.answer" => self.answer_user_input(),
            "diagnostics.export" => self.export_diagnostics(),
            "thread.undo" => self.sidebar.undo(),
            "thread.settleRange" => {
                let keys = self.action_keys();
                self.settle_keys(&keys)
            }
            "toast.dismiss" => {
                self.sidebar.dismiss_toast();
                Ok(())
            }
            "approval.allow" | "approval.once" => self.decide_current_approval("allow"),
            "approval.always" => self.decide_current_approval("always"),
            "approval.deny" => self.decide_current_approval("deny"),
            "terminal.fullscreen" => self.toggle_fullscreen_terminal(false),
            "terminal.toggle" => self.toggle_project_terminal(),
            "terminal.add" => self.add_project_terminal(),
            "terminal.split" => self.split_project_terminal(false),
            "terminal.splitDown" => self.split_project_terminal(true),
            "terminal.focusNext" => self.focus_next_terminal_pane(),
            "terminal.search" => self.open_terminal_search(),
            "cursor.up" => {
                if self.palette.open {
                    self.palette.move_up();
                } else if !self.move_slash_highlight(-1) {
                    self.move_selection(-1);
                }
                Ok(())
            }
            "cursor.down" => {
                if self.palette.open {
                    self.palette.move_down();
                } else if !self.move_slash_highlight(1) {
                    self.move_selection(1);
                }
                Ok(())
            }
            "thread.prev" => {
                self.step_thread(-1);
                Ok(())
            }
            "thread.next" => {
                self.step_thread(1);
                Ok(())
            }
            "thread.nextAttention" => {
                self.next_attention();
                Ok(())
            }
            "sidebar.unreadOnly" => {
                self.sidebar_filter.unread_only = !self.sidebar_filter.unread_only;
                Ok(())
            }
            "thread.markAllRead" => {
                let keys: Vec<_> = self.unread.threads().iter().cloned().collect();
                self.mark_all_read(&keys);
                Ok(())
            }
            "thread.back" => {
                self.step_thread_history(-1);
                Ok(())
            }
            "thread.forward" => {
                self.step_thread_history(1);
                Ok(())
            }
            goto if goto.strip_prefix("thread.goto").and_then(|n| n.parse::<usize>().ok()).is_some_and(|n| (1..=9).contains(&n)) => {
                self.goto_thread(goto["thread.goto".len()..].parse::<usize>().unwrap() - 1);
                Ok(())
            }
            "cursor.extendUp" => {
                self.extend_selection(-1);
                Ok(())
            }
            "cursor.extendDown" => {
                self.extend_selection(1);
                Ok(())
            }
            "focus.next" => {
                if self.apply_highlighted_completion() {
                    return Ok(());
                }
                if self.apply_next_suggestion() {
                    return Ok(());
                }
                self.cycle_focus()
            }
            "focus.prev" => {
                // 入力欄では他のエージェント UI と同じく Shift+Tab で承認方法を切り替える。
                if self.focus == Focus::Composer {
                    return self.cycle_allowed_permission();
                }
                self.focus = match self.focus {
                    Focus::Composer | Focus::Terminal | Focus::TerminalSearch | Focus::LoginTerminal | Focus::Settings | Focus::Find | Focus::Side | Focus::SidebarFilter | Focus::ThreadRename | Focus::ForkBranch | Focus::ChildFollowUp | Focus::ChildApprovalAnswer => Focus::List,
                    Focus::List | Focus::Palette | Focus::Files | Focus::FileFilter | Focus::DiffSearch | Focus::CommitMessage | Focus::PlanEditor | Focus::BrowserAddress | Focus::DeviceText | Focus::IssueSearch | Focus::GithubDraft | Focus::HermesPanel => Focus::Composer,
                };
                Ok(())
            }
            "thread.select" => self.submit_palette(),
            other => {
                if let Some(result) = self.dispatch_plugin_command(other) {
                    return result;
                }
                if let Some(result) = self.dispatch_fill(other) {
                    return result;
                }
                Err(format!("コマンドが見つかりません（{other}）"))
            }
        }
    }

    fn open_settings(&mut self) {
        self.resources.close_card();
        if !self.palette.open && self.focus != Focus::Palette {
            self.settings.return_focus = self.focus;
        }
        self.palette.close();
        self.composer_menu = None;
        self.pending_confirm = None;
        self.pending_child_worktree = None;
        self.settings.refresh_ips();
        self.settings.data_generation += 1;
        self.settings.open = true;
        self.settings.focus_nav = true;
        self.focus = Focus::Settings;
    }

    pub(crate) fn remember_settings_page(&mut self) {
        self.hermes.editing = None;
        if self.settings.page() != crate::settings::Page::Providers {
            self.settings.account_form = None;
        }
        self.plugins.settings_editing = None;
        let id = self.settings.page().id();
        if self.desktop_services && self.fill.prefs.settings_page != id {
            self.fill.prefs.settings_page = id.to_owned();
            self.last_error = self.save_ui_preferences().err();
        }
    }

    fn close_settings(&mut self) {
        self.hermes.editing = None;
        self.settings.account_form = None;
        self.plugins.settings_editing = None;
        self.settings.mcp.issued = None;
        if self.settings.open {
            self.settings.open = false;
            self.settings.select_page(self.settings.page());
            self.settings.focus_nav = true;
            self.focus = self.settings.return_focus;
        } else {
            self.focus = Focus::Composer;
        }
    }

    pub(crate) fn activate_command(&mut self, command: &'static str) -> Result<(), String> {
        if crate::palette::argument_prompt(command).is_some() {
            self.edit_settings_key(command);
            Ok(())
        } else {
            self.dispatch(command)
        }
    }

    pub(crate) fn command_with_value(&mut self, command: &str, value: &str) -> Result<(), String> {
        self.palette.query = value.to_owned();
        let result = self.dispatch(command);
        self.palette.query.clear();
        result
    }

    pub(crate) fn edit_settings_key(&mut self, command: &'static str) {
        let _ = self.dispatch("palette.open");
        self.settings.key_edit = None;
        self.palette.argument = crate::palette::argument_prompt(command);
        self.palette.edit_query(String::new());
    }

    pub(crate) fn set_default_permission(&mut self, mode: hisyocode_core::session::PermissionMode) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        self.manual_command("preferences.defaults.save", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::settings_catalog::set_permission(&home, mode.clone()))?;
            Ok(mode)
        }, |root, mode| {
            root.refresh.frame.default_permission = Some(mode);
            root.settings.data_generation += 1;
            Ok(())
        })
    }

    pub(crate) fn close_overlays(&mut self) {
        self.workspace_editor = None;
        self.composer_menu = None;
        self.plugins.bookmarks_open = false;
        self.plugins.page_editing = None;
        self.thread_actions_open = false;
        self.close_thread_info();
        self.sidebar_context = None;
        self.context_menu = None;
        self.project_git.picker = false;
        self.clear_diff_comment_target();
        // Esc で詳細カードを閉じる。計画カードは本文の代わりなので残す。
        self.fill.cards_for = None;
        self.palette.close();
        self.settings.open = false;
        self.pending_confirm = None;
        self.pending_child_worktree = None;
    }

    fn close_thread_info(&mut self) {
        if std::mem::take(&mut self.thread_info_open) {
            self.thread_info_items_open = false;
            self.project_git.picker = false;
        }
    }

    fn has_open_approval(&self) -> bool {
        if self.new_thread.open {
            return false;
        }
        if self.displaying_web_plugin() { return false; }
        if self.displaying_hermes() { return self.hermes.approval().is_some(); }
        if self.remote_selected.is_some() {
            return self.remote_approvals().next().is_some();
        }
        self.local_approvals().next().is_some()
    }

    fn local_approval_thread(&self) -> Option<ThreadId> {
        self.list.selected_session().and_then(|session| self.live.find_thread(self.active_switch_thread_id(session)))
    }

    fn local_approvals(&self) -> impl Iterator<Item = &(ThreadId, ApprovalRequest)> {
        let thread = self.local_approval_thread();
        self.live.pending.iter().filter(move |(owner, request)| {
            Some(owner) == thread.as_ref() && !self.approval_hidden(&ThreadKey(owner.0.clone()), &request.id)
        })
    }

    fn decide_current_approval(&mut self, action: &str) -> Result<(), String> {
        let _span = ui_diagnostics::span("approval.answer");
        if self.displaying_web_plugin() {
            return Err("承認の要求がありません".into());
        }
        if action == "deny" && self.composer_secret() {
            self.clear_secret_input();
        }
        if self.displaying_hermes() {
            if matches!(self.hermes.approval().map(|request| &request.kind), Some(ApprovalKind::UserInput { .. })) {
                return if action == "deny" { self.respond_hermes(String::new()) } else { self.answer_user_input() };
            }
            return self.respond_hermes(if action == "allow" { "once" } else { action }.into());
        }
        let decision = match action {
            "allow" | "once" => ApprovalDecision::Accept,
            "always" => ApprovalDecision::AcceptForSession,
            _ => ApprovalDecision::Decline,
        };
        let accepted = matches!(decision, ApprovalDecision::Accept | ApprovalDecision::AcceptForSession);
        if let Some((remote, thread)) = self.selected_remote() {
            let approval = self.remote_approvals().next().ok_or("承認の要求がありません")?;
            if matches!(&approval.kind, ApprovalKind::UserInput { .. }) && action != "deny" {
                return self.answer_user_input();
            }
            let approval_id = approval.id.clone();
            let agent = remote.agent();
            let thread = thread.clone();
            let key = remote.key(&thread);
            let end_plan = (accepted && hisyocode_core::plan_doc::is_exit_plan(approval)).then(|| key.clone());
            return self.submit_approval(key, approval_id, None, end_plan, None, move |id| agent.approve(&thread, id, decision));
        }
        if !self.desktop_services {
            self.live.refresh();
        }
        let pending = self.local_approvals().next().cloned();
        if let Some((thread_id, request)) = pending {
            if matches!(&request.kind, hisyocode_core::agent::ApprovalKind::UserInput { .. })
                && action != "deny"
            {
                return self.answer_user_input();
            }
            let end_plan = if accepted && hisyocode_core::plan_doc::is_exit_plan(&request) {
                self.selected_key()
            } else { None };
            if self.desktop_services {
                let client = self.live.client();
                return self.submit_approval(ThreadKey(thread_id.0.clone()), request.id, None, end_plan, None, move |id| {
                    client.approve(&thread_id, id, decision)
                });
            }
            self.live.approve(&thread_id, &request.id, decision)?;
            if let Some(key) = end_plan {
                self.set_thread_plan_mode(&key, false)?;
            }
            return Ok(());
        }
        if self.list.selected.is_none() {
            return Err("未選択".into());
        }
        Err("承認の要求ではありません".into())
    }

    fn provisional_session(&self, meta: &hisyocode_core::event_replay::ThreadMeta) -> Session {
        let id = ThreadId(meta.thread_id.clone());
        let info = self.live.threads.iter().find(|thread| thread.thread_id == id);
        let events = self.live.events_since(&id, 0).ok();
        let mut session = hisyocode_core::event_replay::session_from_events(
            &id.0, Some(meta), events.as_ref().map_or(&[], |window| window.events.as_slice()),
        );
        session.id.0 = id.0;
        if let Some(info) = info {
            session.started_at = Some(info.started_at_ms);
            session.title = session.title.or_else(|| info.prompt_title.clone());
        }
        session
    }

    fn refresh_provisional_owned(&mut self) -> bool {
        let mut changed = false;
        for meta in self.provisional_owned.values() {
            let session = self.provisional_session(meta);
            let key = ThreadKey::of(&session);
            if self.fresh_launches.get(&key).is_some_and(|launch| !launch.sent() || !launch.history_ready(&session)) {
                continue;
            }
            changed |= self.list.upsert_provisional(&key, session);
        }
        for (key, launch) in &self.fresh_launches {
            if !launch.sent() || !self.list.index_of(key).is_some_and(|index| launch.history_ready(&self.list.sessions[index])) {
                changed |= self.list.upsert_provisional(key, launch.preview.clone());
            }
        }
        changed
    }

    fn reconcile_owned_list(&mut self) {
        self.fresh_launches.retain(|key, launch| {
            !launch.sent() || !self.list.index_of(key).is_some_and(|index| launch.history_ready(&self.list.sessions[index]))
        });
        self.provisional_owned.retain(|id, _| {
            !self.list.sessions.iter().any(|session| session.id.0 == *id)
                || self.fresh_launches.values().any(|launch| launch.preview.id.0 == *id)
        });
        self.refresh_provisional_owned();
    }

    /// The previous operation's transient notices do not follow the user to another conversation.
    fn dismiss_selection_notices(&mut self) {
        self.reset_github_fix_owner();
        self.hash_mention_dismissed = None;
        self.sidebar.dismiss_toast();
        self.fill.status = None;
        self.fill.announcement = None;
        self.last_error = None;
        self.live.last_error = None;
        self.expanded_error = None;
    }

    fn record_thread_history(&mut self, key: &ThreadKey) {
        const LIMIT: usize = 100;
        if self.thread_history.get(self.history_pos) == Some(key) {
            return;
        }
        if self.thread_history.is_empty() {
            if let Some(current) = self.displayed_key().filter(|current| current != key) {
                self.thread_history.push(current);
            }
        } else {
            self.thread_history.truncate(self.history_pos + 1);
        }
        self.thread_history.push(key.clone());
        if self.thread_history.len() > LIMIT {
            self.thread_history.remove(0);
        }
        self.history_pos = self.thread_history.len() - 1;
    }

    /// 見た順に戻る（-1）・進む（1）。消えたスレッドは飛ばす。
    fn step_thread_history(&mut self, delta: isize) {
        let mut index = self.history_pos as isize;
        loop {
            index += delta;
            let Some(key) = usize::try_from(index).ok().and_then(|index| self.thread_history.get(index)).cloned() else {
                return;
            };
            let exists = self.list.index_of(&key).is_some()
                || self.remotes.iter().any(|remote| remote.panel.threads.iter().any(|thread| remote.key(&thread.thread_id) == key));
            if exists {
                self.history_pos = index as usize;
                self.history_navigating = true;
                self.select_key(&key);
                self.history_navigating = false;
                return;
            }
        }
    }

    /// 一覧の表示順で n 番目（0 始まり）のスレッドを開く。フォーカスは動かさない。
    fn goto_thread(&mut self, n: usize) {
        if let Some(key) = self.visible_sidebar_keys().get(n).cloned() {
            self.select_key(&key);
            self.marked.clear();
        }
    }

    /// 表示順で前後のスレッドを開く。端では止まらず反対側へ回る。フォーカスは動かさない。
    fn step_thread(&mut self, delta: isize) {
        let keys = self.visible_sidebar_keys();
        if keys.is_empty() {
            return;
        }
        let len = keys.len() as isize;
        let current = self.displayed_key().and_then(|key| keys.iter().position(|row| row == &key));
        let next = match current {
            Some(index) => (index as isize + delta).rem_euclid(len),
            None if delta < 0 => len - 1,
            None => 0,
        };
        self.select_key(&keys[next as usize]);
        self.marked.clear();
    }

    fn next_attention(&mut self) {
        let mut candidates = Vec::<ThreadKey>::new();
        let mut seen = std::collections::BTreeSet::new();
        fn append_tree(key: &ThreadKey, children: &BTreeMap<ThreadKey, Vec<ThreadKey>>, ordered: &mut Vec<ThreadKey>) {
            ordered.push(key.clone());
            if let Some(kids) = children.get(key) {
                for child in kids { append_tree(child, children, ordered); }
            }
        }
        let index = self.compute_sidebar_index();
        let mut ordered = Vec::new();
        for (_, _, keys) in &index.layout.0 {
            for key in keys.iter().filter(|key| !index.layout.1.contains_key(*key)) {
                append_tree(key, &index.layout.2, &mut ordered);
            }
        }
        for key in ordered.iter().filter(|key| !key.0.starts_with('@')) {
            let meta = self.sidebar.store.threads.get(key);
            if threads::is_deleted(meta) || threads::is_archived(meta)
                || matches!(meta.map(|meta| meta.placement), Some(threads::Placement::Snoozed { until }) if until > self.sidebar.now_ms) { continue; }
            if self.sidebar_session(key).is_some_and(|session| matches!(self.local_row_status(session), RowStatus::Attention(_)))
                && seen.insert(key.clone()) { candidates.push(key.clone()); }
        }
        for remote in &self.remotes {
            for key in ordered.iter().filter(|key| key.0.starts_with(&format!("@{}:", remote.remote.id))) {
                let Some(thread) = remote.panel.threads.iter().find(|thread| remote.key(&thread.thread_id) == *key) else { continue };
                let meta = self.sidebar.store.threads.get(key);
                if threads::is_deleted(meta) || threads::is_archived(meta)
                    || matches!(meta.map(|meta| meta.placement), Some(threads::Placement::Snoozed { until }) if until > self.sidebar.now_ms) { continue; }
                if matches!(remote.thread_status(&thread.thread_id), RowStatus::Attention(_)) && seen.insert(key.clone()) {
                    candidates.push(key.clone());
                }
            }
        }
        candidates.extend(self.hermes.waiting_keys());
        if candidates.is_empty() {
            self.fill.note("要対応の会話はありません");
            return;
        }
        let current = self.displayed_key().and_then(|key| candidates.iter().position(|candidate| candidate == &key));
        let next = current.map_or(0, |index| (index + 1) % candidates.len());
        let key = candidates[next].clone();
        if self.settings.open { let _ = self.dispatch("settings.close"); }
        self.usage_page.open = false;
        self.palette.close();
        if self.file_preview_visible() { self.show_conversation(); }
        if let Some(id) = key.0.strip_prefix("hermes:") {
            let _ = self.select_hermes(id.to_owned(), None);
        } else {
            self.reveal_thread_in_sidebar(&key, true);
            self.select_key(&key);
            self.show_conversation();
        }
    }

    pub fn select_key(&mut self, key: &ThreadKey) {
        self.pending_deep_link = None;
        let anchor = self.provider_switch.store.resolve_anchor(key);
        let key = &anchor;
        self.close_transfer_on_selection(key);
        self.close_delegate_on_selection(key);
        if self.displayed_key().as_ref() != Some(key) && self.provider_switch.dialog.is_some() {
            self.close_provider_switch_dialog();
        }
        if self.rollback_dialog_thread.as_ref().is_some_and(|thread| thread != key) {
            self.close_rollback_dialog();
        }
        if self.fork_dialog.is_some() && self.fork_dialog_thread.as_ref().is_some_and(|thread| thread != key) {
            self.fork_dialog = None;
            self.fork_dialog_thread = None;
            if self.focus == Focus::ForkBranch { self.focus = Focus::List; }
        }
        if !self.history_navigating {
            self.record_thread_history(key);
        }
        if self.thread_rename.as_ref().is_some_and(|rename| &rename.key != key) {
            self.thread_rename = None;
            if self.focus == Focus::ThreadRename {
                self.focus = Focus::List;
            }
        }
        self.claim_thread_draft();
        self.leave_fullscreen_terminal();
        if self.displayed_key().as_ref() != Some(key) {
            self.reset_child_controls_input();
            self.close_diff_discard();
            self.selection_revision += 1;
            self.refresh.live_select = None;
            self.dismiss_selection_notices();
        }
        self.clear_readonly_selection();
        self.usage_page.open = false;
        if self.queue_key().as_ref() != Some(key) {
            self.cancel_queue_edit();
        }
        if self.new_thread.open {
            self.close_new_thread();
        }
        if let Some((remote_id, thread_id)) = self.remotes.iter().find_map(|remote| {
            let thread = remote.panel.threads.iter().find(|thread| remote.key(&thread.thread_id) == *key)?;
            Some((remote.remote.id.clone(), thread.thread_id.clone()))
        }) {
            self.select_remote(remote_id, thread_id);
            return;
        }
        if let Some(index) = self.list.index_of(key) {
            self.reopen_unread_item();
            self.leave_hermes();
            self.leave_plugin();
            self.reveal_sidebar_selection.set(true);
            self.remote_selected = None;
            self.list.select(index);
            self.load_thread_account_profile(key);
            self.reveal_thread_in_sidebar(key, self.list.sessions[index].parent.is_some());
            self.live.selected_thread = self.live.threads.iter()
                .position(|thread| thread.thread_id.0 == self.list.sessions[index].id.0);
            self.sync_thread_draft();
            self.restore_failed_fresh_draft(key);
        }
        if self.focus == Focus::Terminal && !self.project_terminal_open() {
            self.focus_composer();
        }
        self.refresh_find();
    }

    pub fn open_deep_link(&mut self, raw: &str) -> Result<(), String> {
        let link = deep_link::parse(raw)?;
        self.pending_open = None;
        self.pending_deep_link = None;
        if !self.apply_deep_link(&link)? {
            self.pending_deep_link = Some((link, Instant::now() + Duration::from_secs(15)));
        }
        Ok(())
    }

    // false means the data needed to resolve the link is still loading.
    fn apply_deep_link(&mut self, link: &DeepLink) -> Result<bool, String> {
        const NOT_FOUND: &str = "指定された会話が見つかりませんでした";
        match link {
            DeepLink::Thread(key) => {
                let key = self.provider_switch.store.resolve_anchor(key);
                if let Some(id) = key.0.strip_prefix("hermes:") {
                    if !self.hermes.keys().any(|candidate| candidate == key) {
                        return if self.hermes.enabled() { Ok(false) } else { Err(NOT_FOUND.into()) };
                    }
                    self.leave_fullscreen_terminal();
                    self.select_hermes(id.to_owned(), None)?;
                    self.usage_page.open = false;
                } else {
                    if threads::is_deleted(self.sidebar.store.threads.get(&key)) {
                        return Err(NOT_FOUND.into());
                    }
                    if let Some((remote_id, _)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
                        let remote = self.remotes.iter().find(|remote| remote.remote.id == remote_id)
                            .ok_or(NOT_FOUND)?;
                        if !remote.panel.threads.iter().any(|thread| remote.key(&thread.thread_id) == key) {
                            return if remote.has_history { Err(NOT_FOUND.into()) } else { Ok(false) };
                        }
                    } else if self.list.index_of(&key).is_none() {
                        return if self.refresh.revision == 0 { Ok(false) } else { Err(NOT_FOUND.into()) };
                    }
                    self.select_key(&key);
                }
                self.close_settings();
                self.palette.close();
                self.show_conversation();
            }
            DeepLink::NewDraft(draft) => {
                let remote = if let Some(name) = &draft.remote {
                    let mut named = self.remotes.iter().filter(|remote| remote.remote.name == *name);
                    let remote = self.remotes.iter().find(|remote| remote.remote.id == *name)
                        .or_else(|| named.next().filter(|_| named.next().is_none()))
                        .ok_or("指定された接続先 PC が見つかりませんでした")?;
                    if !remote.connected() {
                        return Ok(false);
                    }
                    Some(remote.remote.id.clone())
                } else {
                    None
                };
                if self.fresh_starting {
                    return Ok(false);
                }
                self.open_link_draft(draft, remote)?;
            }
        }
        Ok(true)
    }

    fn resolve_pending_deep_link(&mut self, cx: &mut Context<Self>) {
        let Some((link, deadline)) = self.pending_deep_link.take() else { return };
        let error = match self.apply_deep_link(&link) {
            Ok(true) => None,
            Ok(false) if Instant::now() < deadline => {
                self.pending_deep_link = Some((link, deadline));
                return;
            }
            Ok(false) => Some(match link {
                DeepLink::Thread(_) => "指定された会話が見つかりませんでした",
                DeepLink::NewDraft(draft) if draft.remote.is_some() => "指定された PC に接続できませんでした",
                DeepLink::NewDraft(_) => "指定された下書きを開けませんでした",
            }.to_owned()),
            Err(error) => Some(error),
        };
        self.report_deep_link_error(error);
        cx.notify();
    }

    fn report_deep_link_error(&mut self, error: Option<String>) {
        if let Some(error) = error.as_ref() {
            self.fill.announce(hisyocode_core::announce::error(error));
        }
        self.last_error = error;
    }

    fn on_window_key(&mut self, event: &KeyDownEvent, stroke: &str, cx: &mut Context<Self>) -> bool {
        if stroke == "escape" && self.thread_info_open {
            return self.handle_key(stroke).is_ok();
        }
        if self.workspace_editor_key(stroke) {
            return true;
        }
        if let Some(result) = self.terminal_search_key(stroke) {
            self.last_error = result.err();
            return true;
        }
        if self.usage_page.open && !self.settings.open && !self.palette.open {
            return self.handle_key(stroke).is_ok();
        }
        if self.focus == Focus::Terminal && self.terminal_input_focused() {
            match stroke {
                "ctrl-shift-c" | "cmd-c" => {
                    self.copy_project_terminal();
                    return true;
                }
                "ctrl-shift-v" | "cmd-v" => {
                    self.paste_terminal_clipboard(cx);
                    return true;
                }
                _ => {}
            }
        }
        if self.focus == Focus::LoginTerminal && self.terminal_input_focused()
            && matches!(stroke, "ctrl-v" | "cmd-v")
        {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.type_text(&text);
            }
            return true;
        }
        if self.composer_menu.is_some() && self.composer_menu_key(stroke) {
            return true;
        }
        if self.workspace_editor.is_some() {
            return false;
        }
        if self.terminal_input_focused() {
            return self.handle_key(stroke).is_ok()
                || event.keystroke.key_char.as_deref().is_some_and(|text| text.chars().any(char::is_control));
        }
        if self.settings.open && !self.palette.open && self.pending_confirm.is_none() {
            return self.handle_key(stroke).is_ok();
        }
        if let Some(result) = self.project_files_key(stroke) {
            self.last_error = result.err();
            return true;
        }
        if let Some(command) = self.lookup_key(stroke) {
            if command.starts_with("approval.") {
                if !self.desktop_services && self.remote_selected.is_none() && !self.displaying_hermes() && !self.displaying_web_plugin() {
                    self.live.refresh();
                }
                if !self.has_open_approval() {
                    return true;
                }
            }
            if self.handle_key(stroke).is_ok() && matches!(command.as_str(), "thread.copyRef" | "thread.copyLink") {
                self.write_thread_copy_to_clipboard(cx);
            }
            return true;
        }
        self.handle_key(stroke).is_ok()
            || event.keystroke.key_char.as_deref().is_some_and(|text| text.chars().any(char::is_control))
    }

    fn session_permission(&self, session: &Session) -> hisyocode_core::session::PermissionMode {
        use hisyocode_core::{mode_filter, session::PermissionMode};
        let provider = crate::session_list::runtime_name(&session.agent);
        let declared = mode_filter::declared_for(provider);
        let allowed = mode_filter::allowed(declared.as_deref());
        let key = ThreadKey::of(session);
        let raw = self.saved_thread_permission(&key).or_else(|| self
            .turn_options
            .get(&key)
            .and_then(|options| options.permission_mode.clone()))
            .or_else(|| {
                let id = ThreadId(session.id.0.clone());
                self.live
                    .supervisor_handle()
                    .and_then(|supervisor| supervisor.start_meta(&id))
                    .map(|(_, params, _)| params.permission_mode)
            })
            .or_else(|| {
                let previous = self.fill.prefs.new_thread.as_ref()?;
                (provider == "claude"
                    && previous.provider.as_ref().is_some_and(|id| id.as_str() == provider)
                    && previous.remote.is_none()
                    && session.location.as_ref().unwrap_or(&Location::Native) == &previous.location
                    && previous.permission == PermissionMode::Auto)
                    .then_some(PermissionMode::Auto)
            })
            .unwrap_or(PermissionMode::Supervised);
        allowed
            .into_iter()
            .find(|mode| *mode == raw)
            .unwrap_or(PermissionMode::Supervised)
    }

    fn restart_thread(&mut self) -> Result<(), String> {
        if let Some((remote, thread)) = self.selected_remote() {
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_thread_remote(self.displayed_key(), move || {
                agent.clear(&thread)?;
                Ok(Box::new(|_| Ok(())))
            });
        }
        if let Some(session) = self.list.selected.and_then(|index| self.list.sessions.get(index)) {
            let session = self.active_switch_session(session);
            let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            let permission = self.session_permission(session);
            let session = session.clone();
            if !self.desktop_services {
                return self.live.restart_session(&home, &session, permission);
            }
            let id = self.live.find_thread(&session.id.0).unwrap_or_else(|| ThreadId(session.id.0.clone()));
            let client = self.live.client();
            return self.manual_command("thread.restart",
                move || LivePanel::restart_session_in(client.as_ref(), &home, &session, permission, id),
                |_, ()| Ok(()));
        }
        self.select_local_control_target()?;
        if !self.desktop_services {
            return self.live.clear();
        }
        let id = self.live.selected_thread().ok_or("未選択")?.thread_id.clone();
        let client = self.live.client();
        self.manual_command("thread.restart", move || client.clear(&id), |_, ()| Ok(()))
    }

    fn select_local_control_target(&mut self) -> Result<(), String> {
        if let Some(session) = self.list.selected_session() {
            let id = self.live.find_thread(self.active_switch_thread_id(session)).ok_or("このスレッドはアプリから操作できません")?;
            self.live.selected_thread = self.live.threads.iter().position(|thread| thread.thread_id == id);
        }
        self.live.selected_thread().map(|_| ()).ok_or_else(|| "未選択".into())
    }

    fn edit_from_here(&mut self) -> Result<(), String> {
        let turn = self.list.selected_session().and_then(|session| session.turns.iter().map(|turn| turn.index).max())
            .ok_or("未選択")?;
        self.edit_from_turn(turn)
    }

    pub(crate) fn edit_from_turn(&mut self, turn: u32) -> Result<(), String> {
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return Err("このスレッドはここから編集できません".into());
        }
        let provider = self
            .list
            .selected_session()
            .map(|session| crate::session_list::runtime_name(&session.agent).to_string())
            .ok_or_else(|| "未選択".to_string())?;
        let caps = self
            .live
            .providers
            .iter()
            .find(|row| row.id.0 == provider)
            .map(|row| row.capabilities)
            .unwrap_or_else(Capabilities::none);
        let selected = self.list.selected_session().ok_or("未選択")?;
        // The edit can fall back to an earlier user turn and operates on the full transcript.
        let session = self.owned_history_for(selected).unwrap_or_else(|| selected.clone());
        let got = hisyocode_core::edit::from_turn(&session, turn, caps, &provider)?;
        self.composer.set_draft(got.text);
        self.focus = Focus::Composer;
        got.conversation?;
        self.rollback_local_session(session, provider, Some(got.turn), None, "この発言から巻き戻しました", None, None)
    }

    fn commit_message_draft(&mut self) -> Result<(), String> {
        let mut source = self.composer.draft.clone();
        if source.trim().is_empty() {
            let session = self.list.selected_session().ok_or_else(|| "未選択".to_string())?;
            let full = self.owned_history_for(session);
            let session = full.as_ref().unwrap_or(session);
            let turn = session.turns.last().map_or(0, |turn| turn.index);
            let (_, text) = hisyocode_core::edit::user_text(session, turn)?;
            source = text;
        }
        let text = hisyocode_core::generate::commit_message(&source).ok_or_else(|| "空".to_string())?;
        self.composer.set_draft(text);
        self.focus = Focus::Composer;
        Ok(())
    }

    fn delegate_thread(&mut self) -> Result<(), String> {
        if self.composer_secret() || self.composer_answers_question() {
            return self.open_delegate_dialog();
        }
        let draft = self.composer.draft.as_str();
        let provider_end = draft.find(char::is_whitespace).unwrap_or(draft.len());
        let provider = &draft[..provider_end];
        let provider_id = match provider { "claude"|"codex"|"opencode"|"grok"|"cursor"|"devin" => ProviderId(provider.into()), _ => return self.open_delegate_dialog() };
        let mut model = None;
        let mut branch = None;
        let mut use_worktree = false;
        let mut cursor = provider_end;
        let task_start = loop {
            while cursor < draft.len() && draft[cursor..].chars().next().is_some_and(char::is_whitespace) { cursor += draft[cursor..].chars().next().unwrap().len_utf8(); }
            if cursor == draft.len() { break None; }
            let end = draft[cursor..].find(char::is_whitespace).map(|offset| cursor + offset).unwrap_or(draft.len());
            let word = &draft[cursor..end];
            if let Some(value) = word.strip_prefix("model=") { model = Some(value.to_string()); cursor = end; }
            else if word == "wt" || word.starts_with("wt=") { use_worktree = true; branch = word.strip_prefix("wt=").map(str::to_string); cursor = end; }
            else { break Some(cursor); }
        };
        let task = task_start.map(|start| draft[start..].to_string()).unwrap_or_else(|| draft.to_string());
        self.start_typed_delegation(provider_id, task, model,
            use_worktree.then_some(delegate::WorktreeChoice { branch }))
    }

    fn child_worktree_project(&self, session: &Session) -> Option<ProjectDirectory> {
        let parent_id = session.parent.as_ref()?;
        let project = ProjectDirectory::new(session.cwd.as_ref()?, self.live.session_location(session)).ok()?;
        if !delegate::is_child_worktree_path(&project.cwd) {
            return None;
        }
        let inherits_parent_cwd = self.list.sessions.iter().find(|parent| parent.id == *parent_id)
            .and_then(|parent| ProjectDirectory::new(parent.cwd.as_ref()?, self.live.session_location(parent)).ok())
            .is_some_and(|parent| project == parent);
        (!inherits_parent_cwd).then_some(project)
    }

    fn child_worktree_in_use(supervisor: &hisyocode_core::agent::Supervisor, project: &ProjectDirectory) -> bool {
        supervisor.list().into_iter().any(|thread| {
            matches!(thread.status, SessionStatus::Running | SessionStatus::WaitingApproval)
                && supervisor.start_meta(&thread.thread_id).is_some_and(|(_, params, _)| {
                    ProjectDirectory::new(&params.cwd, params.location).is_ok_and(|working| {
                        working.location == project.location && working.cwd.starts_with(&project.cwd)
                    })
                })
        })
    }

    fn inspect_child_worktree(&mut self, project: ProjectDirectory) -> Result<(), String> {
        let supervisor = self.live.supervisor_handle().ok_or("worktree の状態を確認できません")?;
        self.manual_command("worktree.inspect", move || {
            let status = delegate::child_worktree_status(&project).map_err(|error| {
                hisyocode_core::dlog::err("delegate.worktree.inspect", &format!("{} {error}", project.cwd.display()));
            });
            let path = project.cwd.display();
            let (detail, can_remove) = match status {
                Ok(Some(status)) => {
                    let branch = status.branch.as_deref().unwrap_or("detached HEAD");
                    let changed = if status.dirty { "\n未コミットのファイルがあります" } else { "" };
                    let in_use = Self::child_worktree_in_use(&supervisor, &project);
                    let busy = if in_use { "\nエージェントが作業中" } else { "" };
                    (format!("{path}\nブランチ {branch}{changed}{busy}"), !status.dirty && !in_use)
                }
                Ok(None) => (format!("{path}\nフォルダが見つかりません"), false),
                Err(()) => (format!("{path}\n状態を確認できません"), false),
            };
            Ok((can_remove.then_some(project), detail))
        }, |root, (target, detail)| {
            root.pending_confirm = Some(PendingConfirm {
                command: if target.is_some() { "worktree.remove" } else { "worktree.inspect" }.into(),
                title: "worktree".into(),
                detail,
                thread_keys: Vec::new(),
            });
            root.pending_child_worktree = target;
            root.project_git.picker = false;
            root.palette.close();
            Ok(())
        })
    }

    fn answer_user_input(&mut self) -> Result<(), String> {
        let _span = ui_diagnostics::span("approval.input");
        if self.displaying_web_plugin() {
            return Err("入力の要求がありません".into());
        }
        if self.displaying_hermes() {
            let text = self.composer.draft.clone();
            if text.trim().is_empty() {
                return Err("空".into());
            }
            if !matches!(self.hermes.approval().map(|request| &request.kind), Some(ApprovalKind::UserInput { .. })) {
                return Err("入力の要求がありません".into());
            }
            return self.respond_hermes(text);
        }
        self.submit_input_answer(None)
    }

    /// 開いている質問。（スレッド, 依頼元, 依頼, 他PC）。
    fn pending_user_input(&mut self) -> Result<(ThreadKey, ThreadId, ApprovalRequest, Option<RemoteAgent>), String> {
        if self.displaying_web_plugin() || self.displaying_hermes() {
            return Err("入力の要求がありません".into());
        }
        if !self.desktop_services && self.remote_selected.is_none() { self.live.refresh(); }
        let (key, owner, request, remote) = if let Some((remote, thread)) = self.selected_remote() {
            let request = self.remote_approvals().next().ok_or("入力の要求がありません")?;
            (remote.key(thread), thread.clone(), request.clone(), Some(remote.agent()))
        } else {
            let (owner, request) = self.local_approvals().next().ok_or("入力の要求がありません")?;
            (ThreadKey(owner.0.clone()), owner.clone(), request.clone(), None)
        };
        if !matches!(request.kind, ApprovalKind::UserInput { .. }) { return Err("入力の要求がありません".into()); }
        Ok((key, owner, request, remote))
    }

    /// 質問の選択肢を押した。1 つだけ選ぶ質問はそのまま答え、複数選べる質問は選択を切り替える。
    fn choose_input_option(&mut self, approval_id: &str, question: usize, option: usize) -> Result<(), String> {
        let (key, _, request, _) = self.pending_user_input()?;
        let ApprovalKind::UserInput { questions, .. } = &request.kind else { return Err("入力の要求がありません".into()); };
        let target = (key, request.id.clone());
        let current = self.input_answers.get(&target).map_or(0, BTreeMap::len);
        if request.id != approval_id || current != question {
            return Err("質問が変わりました".into());
        }
        let item = questions.get(question).ok_or("質問がありません")?;
        let label = item.options.get(option).ok_or("選択肢がありません")?.label.clone();
        if !item.multi_select {
            return self.submit_input_answer(Some(vec![label]));
        }
        let choices = self.input_choices.entry(target).or_default();
        if choices.0 != question { *choices = (question, BTreeSet::new()); }
        if !choices.1.remove(&option) { choices.1.insert(option); }
        Ok(())
    }

    /// `picked` は押した選択肢。無ければ複数選択の選択と送信欄の文を答えにする。送信欄の添付はどちらにも付く。
    fn submit_input_answer(&mut self, picked: Option<Vec<String>>) -> Result<(), String> {
        let (key, owner, request, remote) = self.pending_user_input()?;
        let ApprovalKind::UserInput { questions, .. } = &request.kind else { return Err("入力の要求がありません".into()); };
        let target = (key.clone(), request.id.clone());
        let index = self.input_answers.get(&target).map_or(0, BTreeMap::len);
        let draft = self.composer.draft.clone();
        let attached = self.composer.attachment_text();
        let typed = picked.is_none() && (!draft.trim().is_empty() || !attached.is_empty());
        let attach_only = picked.is_some() && !attached.is_empty();
        let text = [draft.trim(), attached.as_str()].into_iter().filter(|part| !part.is_empty())
            .collect::<Vec<_>>().join("\n\n");
        let mut values = picked.unwrap_or_else(|| {
            let chosen = self.input_choices.get(&target).filter(|(question, _)| *question == index)
                .map(|(_, options)| options.clone()).unwrap_or_default();
            let options = questions.get(index).map_or(&[][..], |question| &question.options[..]);
            chosen.iter().filter_map(|option| options.get(*option)).map(|option| option.label.clone())
                .chain(typed.then(|| text.clone())).collect()
        });
        if attach_only {
            values.push(attached);
        }
        if values.is_empty() {
            return Err("空".into());
        }
        let secret = questions.get(index).is_some_and(|question| question.is_secret);
        let sent = (typed || attach_only).then(|| (draft, typed));
        let saved = self.input_answers.entry(target.clone()).or_default();
        let Some(answers) = collect_input_answer(saved, questions, values)? else {
            self.input_choices.remove(&target);
            if let Some((_, typed)) = sent { self.clear_answered_input(typed); }
            return Ok(());
        };
        if secret {
            self.clear_secret_input();
        }
        if let Some(agent) = remote {
            return self.submit_approval(key, request.id, sent, None, None, move |id| agent.answer_input(&owner, id, &answers));
        }
        if self.desktop_services {
            let client = self.live.client();
            return self.submit_approval(key, request.id, sent, None, None, move |id| client.answer_input(&owner, id, &answers));
        }
        self.live.answer_input(&owner, &request.id, &answers)?;
        self.input_answers.remove(&target);
        self.input_choices.remove(&target);
        if let Some((_, typed)) = sent { self.clear_answered_input(typed); }
        Ok(())
    }

    /// 答えに使った送信欄の文と添付を空にする。
    fn clear_answered_input(&mut self, typed: bool) {
        if typed {
            self.composer.set_draft("");
        }
        self.composer.attachments.clear();
        self.composer.attachment_epoch += 1;
    }

    fn export_diagnostics(&mut self) -> Result<(), String> {
        let _span = ui_diagnostics::span("diagnostics.export");
        let dest = match &self.export_dest {
            Some(path) => path.clone(),
            None => {
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                hisyocode_core::sys::home_dir()
                    .join(".hisyocode")
                    .join("exports")
                    .join(stamp.to_string())
            }
        };
        if self.desktop_services {
            self.local_jobs.push(("diagnostics.export", Box::new(move || {
                hisyocode_core::dlog::export(&dest)?;
                Ok(Box::new(move |root| {
                    root.last_export = Some(dest);
                    Ok(())
                }))
            })));
            return Ok(());
        }
        hisyocode_core::dlog::export(&dest)?;
        self.last_export = Some(dest);
        Ok(())
    }

    fn composer_has_prompt(&self) -> bool {
        !self.composer.draft.trim().is_empty() || !self.composer.attachments.is_empty()
    }

    fn app_slash_route(&self) -> Option<hisyocode_core::agent::prompt::AppSlashRoute<'_>> {
        use hisyocode_core::agent::prompt::{app_slash, AppSlashRoute};
        if self.displaying_hermes() || self.displaying_web_plugin() || self.composer_secret()
            || self.queue_editing.is_some() || !self.composer.draft.trim_start().starts_with('/')
        {
            return None;
        }
        let provider = self.composer_provider();
        let announced = self.composer_command_thread().and_then(|thread| thread.available_commands.as_deref());
        let route = app_slash(&self.composer.draft, provider.as_ref().map(ProviderId::as_str),
            announced.unwrap_or_default(), !self.new_composer());
        (route != AppSlashRoute::Provider).then_some(route)
    }

    fn try_app_slash(&mut self) -> Option<Result<(), String>> {
        use hisyocode_core::agent::prompt::{AppSlash, AppSlashRoute};
        let action = self.app_slash_route()?;
        let (action, args) = match action {
            AppSlashRoute::Provider => return None,
            AppSlashRoute::NeedsThread => return Some(Err("スレッドを選んでください".into())),
            AppSlashRoute::App(action, args) => (action, args.to_owned()),
        };
        if action == AppSlash::Side {
            if args.trim().is_empty() {
                self.composer.set_draft("");
                self.open_side_session();
                return Some(Ok(()));
            }
            return Some(self.send_question_to_side_session(&args));
        }
        Some(self.composer.take_sent().and_then(|_| {
            if self.empty_composer() && !matches!(action, AppSlash::New | AppSlash::Fork) {
                self.open_new_thread()?;
            }
            match action {
                AppSlash::Mcp => { self.show_panel_tab(PanelTab::Mcp); Ok(()) }
                AppSlash::Hooks => { self.show_panel_tab(PanelTab::Hooks); Ok(()) }
                AppSlash::Diff => { self.show_panel_tab(PanelTab::Diff); Ok(()) }
                AppSlash::DiffReview => {
                    let deep = matches!(args.as_str(), "deep" | "念入り");
                    self.open_diff_review(deep, deep.then_some(hisyocode_core::diff_review::ReviewDepth::Deep))
                }
                AppSlash::Side => unreachable!(),
                AppSlash::Plan => self.send_plan_slash(&args),
                AppSlash::Model => self.dispatch_inner("composer.modelPicker"),
                AppSlash::Fast => self.toggle_or_set_fast_speed(&args),
                AppSlash::Status => self.dispatch_inner("detail.info"),
                AppSlash::Permissions => {
                    self.focus_composer();
                    self.toggle_composer_menu(ComposerMenu::Approval);
                    Ok(())
                }
                AppSlash::Resume => self.dispatch_inner("palette.searchThreads"),
                AppSlash::New => self.dispatch_inner("thread.new"),
                AppSlash::Fork if args.is_empty() => self.open_fork_dialog(),
                AppSlash::Fork if args == "here" || args == "local" => self.fork_thread(),
                AppSlash::Fork if args == "worktree" => self.fork_thread_with_options(Some(thread_actions::ForkWorktreeOptions::default())),
                AppSlash::Fork if args.starts_with("worktree ") => self.fork_thread_with_options(Some(thread_actions::ForkWorktreeOptions { branch: Some(args[9..].trim().to_owned()).filter(|s| !s.is_empty()), base: None })),
                AppSlash::Fork => Err("「/fork」または「/fork worktree [ブランチ名]」を入力してください".into()),
                AppSlash::Rename if args.is_empty() && self.remote_selected.is_some() => {
                    self.dispatch_inner("palette.open")?;
                    self.palette.argument = crate::palette::argument_prompt("thread.rename");
                    Ok(())
                }
                AppSlash::Rename if args.is_empty() => self.dispatch_inner("thread.renameInline"),
                AppSlash::Rename => self.rename_selected(args),
                AppSlash::Exit => self.dispatch_inner("thread.stop"),
                AppSlash::Help => { self.focus_composer(); self.composer.set_draft("/"); Ok(()) }
                AppSlash::Usage => self.dispatch_inner("usage.open"),
            }
        }))
    }

    fn open_fork_dialog(&mut self) -> Result<(), String> {
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return Err("ローカルの会話を選んでください".into());
        }
        let session = self.list.selected_snapshot().ok_or("会話を選んでください")?;
        if session.id.0.starts_with('@') || session.id.0.starts_with("hermes:") {
            return Err("ローカルの会話を選んでください".into());
        }
        let cwd = session.cwd.as_deref().ok_or("作業フォルダがありません")?;
        let location = session.location.clone().unwrap_or_default();
        let project = hisyocode_core::terminal::ProjectDirectory::new(cwd, location)?;
        let branches = self.project_git.branches.as_ref().filter(|branches| branches.root == project.cwd)
            .map(|branches| (branches.has_head, branches.current.clone(), branches.local.clone()))
            .or_else(|| hisyocode_core::project_git::branches(&project).ok().flatten()
                .map(|branches| (branches.has_head, branches.current, branches.local)));
        let (git_available, current_branch, branch_names) = branches
            .unwrap_or_else(|| (false, None, Vec::new()));
        self.fork_dialog = Some(ForkDialog {
            use_worktree: git_available,
            branch: String::new(),
            git_available,
            base_branch: current_branch.clone(),
            current_branch,
            branches: branch_names,
        });
        self.fork_dialog_thread = self.displayed_key();
        self.focus = if git_available { Focus::ForkBranch } else { Focus::Composer };
        Ok(())
    }

    fn open_rollback_dialog(&mut self) -> Result<(), String> {
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return Err("ローカルの会話を選んでください".into());
        }
        let key = self.displayed_key().ok_or("会話を選んでください")?;
        let session = self.list.selected_snapshot().ok_or("会話を選んでください")?;
        if session.id.0.starts_with('@') || session.id.0.starts_with("hermes:") {
            return Err("ローカルの会話を選んでください".into());
        }
        let provider = crate::session_list::runtime_name(&session.agent).to_string();
        let caps = self.live.providers.iter().find(|row| row.id.0 == provider)
            .map(|row| row.capabilities).unwrap_or_else(Capabilities::none);
        let history_home = self.owned_history_target(&session).map(std::path::Path::to_owned);
        let supervisor = self.live.supervisor_handle();
        let folders = session.cwd.as_deref().map(|cwd| self.checkpoint_folders(Some(&key), cwd)).unwrap_or_default();
        self.close_rollback_dialog();
        self.rollback_dialog_thread = Some(key.clone());
        let generation = self.rollback_preview_generation;
        self.serial_command("rollback.history", move || {
            let mut session = history_home.as_deref()
                .and_then(|home| session_list::load_thread(home, &session.id.0, supervisor.as_ref()))
                .map(Arc::new).unwrap_or(session);
            hisyocode_core::checkpoint::load_turn_baselines(Arc::make_mut(&mut session));
            let repos = repo_targets(session.cwd.as_deref().map(|cwd|
                folders.load(cwd, &session.location.clone().unwrap_or_default())).unwrap_or_default());
            let mut entries = rollback_entries(&session);
            if repos.len() > 1 {
                let recorded = hisyocode_core::checkpoint::checkpoint_turns_for_repos(&session, &repos);
                for entry in &mut entries {
                    entry.has_checkpoint |= recorded.contains(&entry.turn);
                }
            }
            Ok((session, entries, repos))
        }, move |root, result| {
            if !root.rollback_target_is_current(&key, generation) {
                return Ok(());
            }
            let (session, entries, repos) = result?;
            let Some(selected) = entries.len().checked_sub(1) else {
                root.close_rollback_dialog();
                return Err("戻せる発言がありません".into());
            };
            let conversation_reason = hisyocode_core::rollback::conversation(caps, &provider).err();
            let scroll = gpui::ScrollHandle::new();
            scroll.scroll_to_item(selected);
            root.rollback_dialog = Some(RollbackDialog {
                session, repos, entries, selected, scope: None, user_chose_scope: false,
                can_conversation: conversation_reason.is_none(),
                conversation_reason, file_preview: RollbackFilePreview::Loading,
                fill_composer: false, provider, scroll,
            });
            root.focus = Focus::List;
            root.load_rollback_preview()
        })
    }

    fn close_rollback_dialog(&mut self) {
        if self.rollback_dialog_thread.take().is_some() {
            self.rollback_preview_generation += 1;
        }
        self.rollback_dialog = None;
    }

    fn rollback_target_is_current(&self, key: &ThreadKey, generation: u64) -> bool {
        self.rollback_preview_generation == generation
            && self.rollback_dialog_thread.as_ref() == Some(key)
            && self.displayed_key().as_ref() == Some(key)
    }

    fn select_rollback_entry(&mut self, selected: usize) -> Result<(), String> {
        let Some(dialog) = &mut self.rollback_dialog else { return Ok(()); };
        if selected == dialog.selected {
            return Ok(());
        }
        dialog.selected = selected;
        dialog.scroll.scroll_to_item(selected);
        self.load_rollback_preview()
    }

    fn load_rollback_preview(&mut self) -> Result<(), String> {
        let Some(dialog) = &mut self.rollback_dialog else { return Ok(()); };
        let Some(key) = self.rollback_dialog_thread.clone() else { return Ok(()); };
        let entry = &dialog.entries[dialog.selected];
        let turn = entry.turn;
        self.rollback_preview_generation += 1;
        let generation = self.rollback_preview_generation;
        if !entry.has_checkpoint && dialog.repos.len() < 2 {
            self.apply_rollback_preview(&key, generation, turn, RollbackFilePreview::Unavailable(
                "この発言にはファイルの記録がありません".into(),
            ));
            return Ok(());
        }
        dialog.file_preview = RollbackFilePreview::Loading;
        let session = dialog.session.clone();
        let repos = dialog.repos.clone();
        self.serial_command("rollback.preview", move || {
            Ok(RollbackFilePreview::Repos(hisyocode_core::checkpoint::preview_restore_repos(&session, &repos, turn)))
        }, move |root, result| {
            root.apply_rollback_preview(&key, generation, turn, result?);
            Ok(())
        })
    }

    fn apply_rollback_preview(&mut self, key: &ThreadKey, generation: u64, turn: u32, preview: RollbackFilePreview) {
        if !self.rollback_target_is_current(key, generation) {
            return;
        }
        let Some(dialog) = &mut self.rollback_dialog else { return; };
        if dialog.entries[dialog.selected].turn != turn {
            return;
        }
        dialog.file_preview = preview;
        let scopes = dialog.scopes();
        dialog.scope = if dialog.user_chose_scope {
            dialog.scope.filter(|scope| scopes.contains(scope))
        } else {
            scopes.first().copied()
        };
    }

    fn confirm_rollback_dialog(&mut self) -> Result<(), String> {
        if self.rollback_dialog_thread != self.displayed_key() {
            self.close_rollback_dialog();
            return Ok(());
        }
        let Some(dialog) = &self.rollback_dialog else { return Ok(()); };
        let Some(scope) = dialog.executable_scope() else { return Ok(()); };
        let entry = &dialog.entries[dialog.selected];
        let (session, provider, turn, draft) = (
            (*dialog.session).clone(), dialog.provider.clone(), entry.turn, dialog.fill_composer.then(|| entry.text.clone()),
        );
        let message = match scope {
            RollbackScope::ConversationAndFiles => "会話とファイルを戻しました",
            RollbackScope::ConversationOnly => "会話を戻しました",
            RollbackScope::FilesOnly => "ファイルを戻しました",
        };
        let repos = match &dialog.file_preview {
            RollbackFilePreview::Repos(previews) => Some(previews.clone()),
            _ => None,
        };
        self.close_rollback_dialog();
        self.rollback_local_session(session, provider, Some(turn), Some(scope), message, draft, repos)
    }

    fn confirm_fork_dialog(&mut self) -> Result<(), String> {
        let dialog = self.fork_dialog.take().ok_or("フォーク先を選んでください")?;
        self.focus_composer();
        let target = self.fork_dialog_thread.take();
        if target.as_ref().is_some_and(|thread| self.displayed_key().as_ref() != Some(thread)) { return Ok(()); }
        let options = Self::fork_worktree_options(&dialog);
        self.fork_thread_with_options(options)
    }

    fn fork_worktree_options(dialog: &ForkDialog) -> Option<thread_actions::ForkWorktreeOptions> {
        dialog.use_worktree.then(|| thread_actions::ForkWorktreeOptions {
            branch: (!dialog.branch.trim().is_empty()).then(|| dialog.branch.trim().to_owned()),
            base: dialog.base_branch.as_ref().map(|name| format!("refs/heads/{name}")),
        })
    }

    fn set_fork_location(&mut self, use_worktree: bool) {
        if let Some(dialog) = &mut self.fork_dialog {
            dialog.use_worktree = use_worktree && dialog.git_available;
        }
    }

    fn set_fork_base(&mut self, branch: String) {
        if let Some(dialog) = &mut self.fork_dialog {
            if dialog.branches.iter().any(|name| name == &branch) {
                dialog.base_branch = Some(branch);
            }
        }
    }

    fn send_composer(&mut self) -> Result<(), String> {
        if self.composer_secret() && self.composer_has_prompt() {
            return self.answer_user_input();
        }
        if self.queue_editing.is_some() {
            return self.queue_apply_edit();
        }
        if let Some(result) = self.try_app_slash() {
            return result;
        }
        // 空の入力欄では送るものがないので、エラーも出さずに何もしない。
        if !self.composer_has_prompt() {
            return Ok(());
        }
        if self.empty_composer() {
            self.composer.message()?;
            self.open_new_thread()?;
        }
        if self.new_thread.open {
            return self.send_fresh_thread(false);
        }
        if self.displaying_web_plugin() {
            return Err("プラグイン画面では送信できません".into());
        }
        if self.displaying_hermes() {
            if matches!(self.hermes.approval().map(|request| &request.kind), Some(ApprovalKind::UserInput { .. })) {
                return self.answer_user_input();
            }
            return self.send_hermes();
        }
        // 質問カードが出ている間は、入力欄の文をその質問の答えにする。
        if self.composer_answers_question() {
            return self.submit_input_answer(None);
        }
        if let Some(result) = self.try_mention_delegation(false) {
            return result;
        }
        if self.remote_selected.is_some() {
            return self.send_remote(false);
        }
        self.send_composer_inner(false)
    }

    /// 選んでいるスレッドで、入力欄が質問の答えを受け付けるか。
    pub(crate) fn composer_answers_question(&self) -> bool {
        let request = if self.displaying_web_plugin() {
            None
        } else if self.displaying_hermes() {
            self.hermes.approval()
        } else if self.remote_selected.is_some() {
            self.remote_approvals().next()
        } else {
            self.local_approvals().next().map(|(_, request)| request)
        };
        matches!(request.map(|request| &request.kind), Some(ApprovalKind::UserInput { .. }))
    }

    fn send_and_new(&mut self) -> Result<(), String> {
        if self.composer_secret() && self.composer_has_prompt() {
            return self.answer_user_input();
        }
        if self.queue_editing.is_some() {
            return self.queue_apply_edit();
        }
        if let Some(result) = self.try_app_slash() {
            return result;
        }
        // 空の入力欄では送るものがないので、エラーも出さずに何もしない。
        if !self.composer_has_prompt() {
            return Ok(());
        }
        if self.empty_composer() {
            self.composer.message()?;
            self.open_new_thread()?;
        }
        if self.new_thread.open {
            return self.send_fresh_thread(true);
        }
        if self.displaying_web_plugin() {
            return Err("プラグイン画面では送信できません".into());
        }
        if self.displaying_hermes() || self.composer_answers_question() { return self.send_composer(); }
        if let Some(result) = self.try_mention_delegation(true) {
            return result;
        }
        if self.remote_selected.is_some() {
            return self.send_remote(true);
        }
        self.send_composer_inner(true)
    }

    fn send_composer_inner(&mut self, open_new: bool) -> Result<(), String> {
        if self.showing_external_thread() {
            return Err("この会話には送信できません".into());
        }
        if let Some(key) = self.selected_key().filter(|key| self.fresh_launch_failed(key) && self.pending_provider_switch().is_none()) {
            return self.retry_local_fresh(key, open_new);
        }
        self.composer.message()?;
        let images = self.composer_images()?;
        let draft = self.composer.draft.clone();
        let switching = self.pending_provider_switch().is_some() && parse_slash(&draft).is_none();
        if let Some(action) = GoalAction::from_slash(&draft).filter(|_| self.goal_thread().is_some()) {
            return self.send_goal_action(action, open_new);
        }
        let text = if parse_slash(&draft).is_some() { draft } else { self.composer.prompt_text() };
        // 開始・再接続中に送った文はキューで預かる。
        let waiting = self.selected_key().is_some_and(|key| {
            self.refresh.reconnecting.contains_key(&key) || self.fresh_launch_waiting(&key)
        });
        let busy = self.is_selected_busy();
        if waiting || ((switching || self.composer.send_mode == "queue") && busy) {
            if !self.enqueue_draft(&text, images)? {
                return Ok(());
            }
        } else if switching {
            return self.schedule_local_send(text, images, false, None);
        } else if self.composer.send_mode == "steer" && busy {
            return self.steer_composer(text, images, open_new);
        } else if self.desktop_services {
            return self.schedule_local_send(text, images, open_new, None);
        } else {
            self.send_local_prompt(&text, &images, "composer_send", false)?;
            self.composer.take_sent()?;
        }
        if open_new {
            self.open_new_thread()?;
        }
        Ok(())
    }

    fn steer_composer(&mut self, text: String, images: Vec<std::path::PathBuf>, open_new: bool) -> Result<(), String> {
        let key = self.queue_key().ok_or("未選択")?;
        let thread = self.selected_owned_thread().ok_or("このスレッドはアプリから操作できません")?;
        let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
        let parts = LivePanel::prompt_parts(&text, &images);
        let draft = PromptStash { draft: self.composer.draft.clone(), attachments: self.composer.attachments.clone() };
        self.composer.take_sent()?;
        self.serial_command("composer.steer", move || {
            match supervisor.steer_prompt(&thread, &parts) {
                Ok(()) => Ok(true),
                Err(hisyocode_core::agent::AgentError::Unsupported { op }) if op == "steer" => Ok(false),
                Err(error) => Err(error.to_string()),
            }
        }, move |root, result| {
            let selected = root.displayed_key().as_ref() == Some(&key);
            match result {
                Ok(true) => {
                    root.show_pending_prompt(&key, &text, &images, false);
                    root.thread_errors.remove(&key);
                    root.recent_sent_prompts.insert(key, AcceptedPrompt { text, at: Instant::now() });
                }
                Ok(false) => {
                    let item = match root.queue.enqueue_prompt(key.clone(), &text, images, root.sidebar.now_ms) {
                        Ok(item) => item,
                        Err(error) => {
                            root.failed_send_drafts.insert(key, (draft, error.into()));
                            root.restore_failed_send_draft();
                            return Err(error.into());
                        }
                    };
                    if selected { root.queue_selected = Some(item.id.clone()); }
                    root.persist_queue();
                }
                Err(error) => {
                    root.failed_send_drafts.insert(key, (draft, error.clone()));
                    root.restore_failed_send_draft();
                    return Err(error);
                }
            }
            if selected && open_new && root.composer.draft.is_empty() && root.composer.attachments.is_empty() {
                root.open_new_thread()?;
            }
            Ok(())
        })
    }

    fn schedule_local_send(
        &mut self, text: String, images: Vec<std::path::PathBuf>, open_new: bool, diff_prompt: Option<DiffPromptBatch>,
    ) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let key = self.selected_key().ok_or("未選択")?;
        let target = self.local_send_target(&text)?;
        let session = self.list.selected_session().map(|session| self.active_switch_session(session));
        let cutoff = self.cache_compact_cutoff(session, &text);
        if self.thread_send_pending(&key) {
            return Err("送信中".into());
        }
        let client = self.live.client();
        let mut options = self.composer_turn_options();
        let draft = if diff_prompt.is_none() {
            let draft = PromptStash {
                draft: self.composer.draft.clone(),
                attachments: self.composer.attachments.clone(),
            };
            self.composer.take_sent()?;
            Some(draft)
        } else {
            None
        };
        let pending = self.show_pending_prompt(&key, &text, &images, false);
        options.send_id = self.track_pending_send(&key, pending);
        let send_key = key.clone();
        let job = refresh::ThreadJob::spawn("supervisor.send", move || {
            let started = Instant::now();
            let result = target.send(client.as_ref(), &text, &images, options, cutoff, "composer_send");
            let accepted_at = Instant::now();
            hisyocode_core::dlog::kv("operation.done", &[
                ("span", "supervisor.send"), ("ms", &(accepted_at - started).as_millis().to_string()),
                ("thread", &send_key.0), ("result", if result.is_ok() { "sent" } else { "failed" }),
            ]);
            result.map(|(_, compact_error)| (AcceptedPrompt { text, at: accepted_at }, compact_error))
        });
        let job = match job {
            Ok(job) => job,
            Err(error) => {
                self.remove_pending_prompt(&key, pending);
                if let Some(draft) = draft { self.restore_sent_draft(draft); }
                return Err(error);
            }
        };
        self.sending_threads.insert(key, ComposerSend { job, draft, pending, open_new, diff_prompt });
        Ok(())
    }

    fn finish_composer_send(
        &mut self, key: ThreadKey, send: ComposerSend, result: Result<(AcceptedPrompt, Option<String>), String>,
    ) {
        let selected = self.displayed_key().as_ref() == Some(&key);
        let (accepted, compact_error) = match result {
            Ok(accepted) => accepted,
            Err(error) => {
                self.remove_pending_prompt(&key, send.pending);
                if let Some(draft) = send.draft {
                    self.failed_send_drafts.insert(key, (draft, error));
                    self.restore_failed_send_draft();
                } else if let Some(batch) = send.diff_prompt {
                    batch.log_result("failed");
                    if let Err(error) = self.thread_failed(Some(key), error) {
                        self.last_error = Some(error);
                    }
                }
                return;
            }
        };
        let switched = self.finish_provider_switch(&key);
        // 送れたので、このスレッドの前の失敗は消す。
        self.thread_errors.remove(&key);
        self.recent_sent_prompts.insert(key, accepted);
        if let Some(batch) = send.diff_prompt {
            if let Err(error) = self.complete_diff_prompt_send(batch) {
                self.last_error = Some(error);
            }
            return;
        }
        if let Some(error) = compact_error.filter(|_| selected) {
            self.fill.note(error);
        }
        if selected && send.open_new && !switched && self.composer.draft.is_empty() && self.composer.attachments.is_empty() {
            if let Err(error) = self.open_new_thread() {
                self.fill.announce_error(&error);
                self.last_error = Some(error);
                return;
            }
        }
        if selected {
            self.fill.announce(hisyocode_core::announce::sent());
        }
    }

    fn send_local_prompt(
        &mut self, text: &str, images: &[std::path::PathBuf], reason: &str, reveal: bool,
    ) -> Result<(), String> {
        let _span = ui_diagnostics::span("supervisor.send");
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let mut options = self.composer_turn_options();
        let target = self.local_send_target(text)?;
        let session = self.list.selected_session().map(|session| self.active_switch_session(session));
        let cutoff = if self.is_selected_busy() { None } else { self.cache_compact_cutoff(session, text) };
        let key = self.selected_key();
        let pending = key.as_ref().and_then(|key| self.show_pending_prompt(key, text, images, reveal));
        options.send_id = key.as_ref().and_then(|key| self.track_pending_send(key, pending));
        let (thread, compact_error) = target.send(self.live.client().as_ref(), text, images, options, cutoff, reason)
            .inspect_err(|_| {
                if let Some(key) = key.as_ref() {
                    self.remove_pending_prompt(key, pending);
                }
            })?;
        if let Some(error) = compact_error {
            self.fill.note(error);
        }
        if let Some(key) = key {
            self.finish_provider_switch(&key);
            self.thread_errors.remove(&key);
            self.recent_sent_prompts.insert(key, AcceptedPrompt { text: text.into(), at: Instant::now() });
        }
        self.live.refresh();
        self.live.selected_thread = self.live.threads.iter().position(|info| info.thread_id == thread);
        Ok(())
    }

    fn cache_compact_cutoff(&self, session: Option<&Session>, text: &str) -> Option<u64> {
        if parse_slash(text).is_some() {
            return None;
        }
        let session = session?;
        let context = session.context.as_ref()?;
        let last_activity = session.turns.iter().rev().find_map(|turn| {
            let has_response = turn.usage.is_some() || turn.items.iter().any(|item| {
                matches!(item, TurnItem::AssistantMessage { .. } | TurnItem::Reasoning { .. })
                    || hisyocode_core::tool_view::is_tool(item)
            });
            turn.completed_at.filter(|_| has_response)
        })?;
        self.fill.prefs.cache_compact.expired_cache_cutoff(
            session_list::runtime_name(&session.agent), context.used, last_activity, crate::sidebar::now_ms(),
        )
    }

    fn local_send_target(&self, text: &str) -> Result<LocalSendTarget, String> {
        let session = self.list.selected_session();
        if let Some(session) = session {
            if threads::is_deleted(self.sidebar.store.threads.get(&ThreadKey::of(session))) {
                return Err("このスレッドは削除されています".into());
            }
        }
        if let Some(session) = session {
            if let Some(pending) = self.pending_provider_switch().filter(|_| parse_slash(text).is_none()) {
                return self.provider_switch_target(session, pending);
            }
        }
        if self.selected_key().is_some_and(|key| self.refresh.reconnecting.contains_key(&key)) {
            return Err("再接続中".into());
        }
        if let Some((thread, status)) = self.local_thread_state(session) {
            if !status.is_exited() {
                return Ok(self.active_send_target(&session.map_or_else(|| ThreadKey(thread.0.clone()), |session| self.active_switch_key(&ThreadKey::of(session)).clone()), thread));
            }
        }
        let session = session.ok_or("未選択")?;
        if parse_slash(text).is_some() {
            return Err("この操作は起動中のプロバイダーにだけ送れます".into());
        }
        Ok(self.saved_send_target(session))
    }

    fn active_send_target(&self, key: &ThreadKey, thread: ThreadId) -> LocalSendTarget {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let folders = self.list.index_of(key).and_then(|index| self.list.sessions[index].cwd.as_deref())
            .map(|cwd| self.checkpoint_folders(Some(key), cwd)).unwrap_or_default();
        LocalSendTarget::Active { thread, home, folders }
    }

    fn saved_send_target(&self, session: &Session) -> LocalSendTarget {
        let session = self.active_switch_session(session);
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let permission = self.session_permission(session);
        let folders = session.cwd.as_deref()
            .map(|cwd| self.checkpoint_folders(Some(&ThreadKey::of(session)), cwd)).unwrap_or_default();
        // The worker reloads the saved conversation; the fallback only needs its metadata.
        let session = session_list::session_metadata(session);
        LocalSendTarget::Saved { home, session: Box::new(session), permission, folders }
    }

    pub(crate) fn resume_owned_session(&mut self, session: &Session) -> Result<ThreadId, String> {
        let anchor = self.provider_switch.store.resolve_anchor(&ThreadKey::of(session));
        let session = self.active_switch_session(session).clone();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let permission = self.session_permission(&session);
        let options = self.thread_turn_options(&anchor);
        self.live.resume_session_with_options(&home, &session, &options, permission)
    }

    fn local_thread_state(&self, session: Option<&Session>) -> Option<(ThreadId, SessionStatus)> {
        let supervisor = self.live.supervisor_handle();
        if let (Some(supervisor), Some(session)) = (&supervisor, session) {
            let thread = ThreadId(self.active_switch_thread_id(session).to_owned());
            if let Some(status) = supervisor.status(&thread) {
                return Some((thread, status));
            }
        }
        let current = session.map_or_else(
            || self.live.selected_thread(),
            |session| self.live.thread_info(self.active_switch_thread_id(session)),
        )?;
        let status = match supervisor {
            Some(supervisor) => supervisor.status(&current.thread_id)?,
            None => current.status,
        };
        Some((current.thread_id.clone(), status))
    }

    fn is_selected_busy(&self) -> bool {
        if self.selected_key().is_some_and(|key| self.thread_send_pending(&key) || self.fresh_launch_waiting(&key)) {
            return true;
        }
        let session = self.list.selected_session();
        if let Some((_, status)) = self.local_thread_state(session) {
            return queue_thread_busy(status);
        }
        let Some(session) = session.map(|session| self.active_switch_session(session)) else {
            return false;
        };
        if !session.pending_approvals.is_empty() {
            return true;
        }
        matches!(
            session_list::last_turn_status(session),
            TurnStatus::Running | TurnStatus::WaitingApproval
        )
    }

    fn enqueue_draft(&mut self, text: &str, images: Vec<std::path::PathBuf>) -> Result<bool, String> {
        let _span = ui_diagnostics::span("queue.enqueue");
        let key = self.queue_key().ok_or_else(|| "未選択".to_string())?;
        if !text.trim().is_empty() && self.recent_sent_prompts.get(&key).is_some_and(|sent| {
            sent.at.elapsed() < DUPLICATE_QUEUE_WINDOW && sent.text.trim() == text.trim()
        }) {
            hisyocode_core::dlog::kv("queue.enqueue.skip", &[
                ("thread", &key.0), ("reason", "recent_send"),
            ]);
            return Ok(false);
        }
        let now = self.sidebar.now_ms;
        let item = self
            .queue
            .enqueue_prompt(key, text, images, now)
            .map_err(|err| err.to_string())?;
        self.composer.take_sent()?;
        self.queue_selected = Some(item.id.clone());
        self.persist_queue();
        Ok(true)
    }

    fn persist_queue(&self) {
        let _span = ui_diagnostics::span("queue.save");
        if let Some(writer) = &self.state_writer {
            writer.save_queue(&self.queue);
        }
    }

    pub(super) fn cancel_auto_resume(&mut self, key: &ThreadKey, completed_at_ms: u64) -> bool {
        let Some(reservation) = self.queue.auto_resume.get_mut(key)
            .filter(|reservation| reservation.completed_at_ms == completed_at_ms && !reservation.cancelled)
        else { return false };
        reservation.cancelled = true;
        hisyocode_core::dlog::kv("queue.auto_resume", &[
            ("thread", &key.0), ("completed_at_ms", &completed_at_ms.to_string()), ("result", "cancelled"),
        ]);
        self.persist_queue();
        true
    }

    fn queue_key(&self) -> Option<ThreadKey> {
        if self.new_thread.open || self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return None;
        }
        self.selected_key()
    }

    fn auto_resume_banner(&self, key: &ThreadKey, session: &Session) -> Option<&AutoResume> {
        if self.remote_selected.is_some() {
            return None;
        }
        self.queue.auto_resume.get(key).filter(|entry| {
            session_list::usage_limit_completed_at(session) == Some(entry.completed_at_ms)
        })
    }

    fn queue_items(&self) -> &[hisyocode_core::queue::QueueItem] {
        self.queue_key().and_then(|key| self.queue.threads.get(&key))
            .map_or(&[], |queue| queue.items.as_slice())
    }

    fn selected_queue_item(&self) -> Result<&QueueItem, &'static str> {
        let items = self.queue_items();
        let item = self.queue_selected.as_ref().and_then(|id| items.iter().find(|item| &item.id == id))
            .or_else(|| items.first()).ok_or("キューに項目がありません")?;
        if self.refresh.queue_sending_id() == Some(item.id.as_str()) {
            return Err("送信中");
        }
        Ok(item)
    }

    fn selected_queue_id(&self) -> Result<String, String> {
        Ok(self.selected_queue_item()?.id.clone())
    }

    fn queue_hold(&mut self, held: bool) -> Result<(), String> {
        let key = self.queue_key().ok_or_else(|| "未選択".to_string())?;
        self.queue_send_now_item.remove(&key);
        if held {
            self.queue.hold(&key);
        } else {
            self.queue.resume(&key);
        }
        self.persist_queue();
        if !held && !self.desktop_services {
            self.flush_queue();
        }
        Ok(())
    }

    fn queue_remove(&mut self) -> Result<(), String> {
        let id = self.selected_queue_id()?;
        self.remove_queue_item(&id)?;
        self.queue_selected = None;
        Ok(())
    }

    fn remove_queue_item(&mut self, id: &str) -> Result<(), String> {
        let item = self.queue.remove(id).map_err(str::to_owned)?;
        if self.queue_send_now_item.get(&item.thread).is_some_and(|selected| selected == id) {
            self.queue_send_now_item.remove(&item.thread);
        }
        if self.auto_resume_queue_head.get(&item.thread).is_some_and(|head| head == id) {
            self.auto_resume_queue_head.remove(&item.thread);
        }
        if self.queue_editing.as_ref().is_some_and(|edit| edit.id == id) {
            self.cancel_queue_edit();
        }
        if self.queue_selected.as_deref() == Some(id) {
            self.queue_selected = None;
        }
        self.persist_queue();
        Ok(())
    }

    fn queue_move(&mut self, delta: i32) -> Result<(), String> {
        let id = self.selected_queue_id()?;
        if delta < 0 {
            self.queue.move_up(&id).map_err(|err| err.to_string())?;
        } else {
            self.queue.move_down(&id).map_err(|err| err.to_string())?;
        }
        self.persist_queue();
        Ok(())
    }

    fn queue_edit(&mut self) -> Result<(), String> {
        let id = self.selected_queue_id()?;
        let item = self
            .queue_items()
            .iter()
            .find(|item| item.id == id)
            .cloned()
            .ok_or_else(|| "キューに項目がありません".to_string())?;
        if self.queue_editing.as_ref().is_some_and(|edit| edit.id == id) {
            self.focus_composer();
            return Ok(());
        }
        self.cancel_queue_edit();
        let previous = PromptStash {
            draft: std::mem::take(&mut self.composer.draft),
            attachments: std::mem::take(&mut self.composer.attachments),
        };
        self.composer.set_draft(item.text);
        self.composer.attachments = item.images.into_iter().map(|path| {
            let meta = path.metadata().ok();
            let is_dir = meta.as_ref().is_some_and(|meta| meta.is_dir());
            Attachment { path, bytes: if is_dir { 0 } else { meta.map_or(0, |meta| meta.len()) }, is_dir }
        }).collect();
        self.queue_editing = Some(QueueEdit { key: item.thread, id, previous });
        self.focus_composer();
        Ok(())
    }

    fn cancel_queue_edit(&mut self) {
        if let Some(edit) = self.queue_editing.take() {
            self.composer.set_draft(edit.previous.draft);
            self.composer.attachments = edit.previous.attachments;
            if self.displayed_key().as_ref() == Some(&edit.key) {
                self.restore_failed_fresh_draft(&edit.key);
            }
        }
    }

    fn queue_apply_edit(&mut self) -> Result<(), String> {
        let edit = self.queue_editing.as_ref().ok_or("編集中の項目がありません")?;
        if self.queue_key().as_ref() != Some(&edit.key) {
            self.cancel_queue_edit();
            return Err("編集中のスレッドを選んでください".into());
        }
        let id = edit.id.clone();
        let text = self.composer.prompt_text();
        self.queue
            .edit_prompt(&id, &text, self.composer.image_paths())
            .map_err(|err| err.to_string())?;
        self.cancel_queue_edit();
        self.queue_selected = Some(id);
        self.persist_queue();
        Ok(())
    }

    fn queue_send_plan(&self, item: &QueueItem) -> Result<(QueueSendAction, Option<ThreadId>), &'static str> {
        let key = &item.thread;
        let waiting = self.thread_send_pending(key) || self.refresh.reconnecting.contains_key(key)
            || self.fresh_launch_waiting(key);
        if waiting {
            return Ok((QueueSendAction::Wait, None));
        }
        if !self.is_selected_busy() {
            return Ok((QueueSendAction::Send, None));
        }
        if self.pending_provider_switch_for(key).is_some() && parse_slash(&item.text).is_none() {
            return Ok((QueueSendAction::Wait, None));
        }
        let thread = self.selected_owned_thread().ok_or("このスレッドはアプリから操作できません")?;
        if item.text.starts_with('/') {
            return Err("作業中はこの操作をすぐ送れません");
        }
        let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
        let action = QueueSendAction::for_busy(&supervisor, &thread)?;
        Ok((action, Some(thread)))
    }

    fn queue_send_now(&mut self, shown: Option<QueueSendAction>) -> Result<(), String> {
        let _span = ui_diagnostics::span("queue.send_now");
        let selected = self.selected_queue_item()?;
        let plan = self.queue_send_plan(selected);
        if let Some(shown) = shown {
            let (action, _) = plan.as_ref().map_err(|error| *error)?;
            if action.acts_on_running_turn() && *action != shown {
                return Err("作業の状態が変わった。もう一度押して".into());
            }
        }
        let (id, key) = (selected.id.clone(), selected.thread.clone());
        self.queue.send_now(&id).map_err(|err| err.to_string())?;
        self.queue_selected = Some(id.clone());
        let result = (|| {
            let (action, thread) = plan?;
            if self.queue_editing.as_ref().is_some_and(|edit| edit.key == key) {
                self.cancel_queue_edit();
            }
            if self.desktop_services {
                if action == QueueSendAction::Wait {
                    self.queue.defer_send_now(&id);
                }
                self.queue_send_now_item.insert(key.clone(), id.clone());
                return self.try_start_queue_send(&key).map(|_| ());
            }
            if let Some(thread) = thread {
                let item = self.queue_items().first().cloned().ok_or("キューに項目がありません")?;
                let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
                if queue_mid_turn_prompt(&supervisor, &thread) {
                    let item = self.queue.remove(&id).map_err(str::to_owned)?;
                    return self.send_queued_prompt(item);
                }
                let delivered = force_queued_prompt(&supervisor, &thread, &item, action);
                if matches!(delivered, Ok(QueueDelivery::Steered)) {
                    self.show_pending_prompt(&key, &item.text, &item.images, true);
                }
                if matches!(delivered, Ok(QueueDelivery::Interrupted | QueueDelivery::Ready))
                    && self.queue_is_held()
                {
                    self.queue_send_now_item.insert(key.clone(), id.clone());
                }
                let error = delivered.as_ref().err().cloned();
                self.finish_queue_delivery(item, delivered);
                if let Some(error) = error {
                    return Err(error);
                }
                return Ok(());
            }
            if action == QueueSendAction::Wait {
                self.queue.defer_send_now(&id);
                if self.queue_is_held() {
                    self.queue_send_now_item.insert(key.clone(), id.clone());
                }
                return Ok(());
            }
            let item = self.queue.remove(&id).map_err(str::to_owned)?;
            self.send_queued_prompt(item)
        })();
        if result.is_err() {
            if self.queue_send_now_item.get(&key) == Some(&id) {
                self.queue_send_now_item.remove(&key);
            }
            self.queue.defer_send_now(&id);
        }
        self.persist_queue();
        result
    }

    fn next_queued_prompt(&self, key: &ThreadKey, state: ThreadState) -> Option<hisyocode_core::queue::QueueItem> {
        if self.child_queue_resume_pending(key) {
            return None;
        }
        if self.queue_editing.as_ref().is_some_and(|edit| &edit.key == key) {
            return None;
        }
        let queue = self.queue.threads.get(key)?;
        if queue.held {
            let item = queue.items.first()?;
            return (self.queue_send_now_item.get(key) == Some(&item.id)
                && (state == ThreadState::Idle || (item.front && !item.text.starts_with('/'))))
                .then(|| item.clone());
        }
        self.queue.next_to_send(key, state)
    }

    fn flush_queue(&mut self) {
        if self.refresh.queue_sending.is_some() || self.is_selected_busy() {
            return;
        }
        let Some(key) = self.queue_key() else {
            return;
        };
        let Some(item) = self.next_queued_prompt(&key, ThreadState::Idle) else { return };
        self.queue_send_now_item.remove(&key);
        let Ok(item) = self.queue.remove(&item.id) else { return };
        if let Err(error) = self.send_queued_prompt(item) {
            self.thread_errors.insert(key, error);
        }
    }

    fn send_queued_prompt(&mut self, item: hisyocode_core::queue::QueueItem) -> Result<(), String> {
        let result = self.send_local_prompt(&item.text, &item.images, "queue_send", item.front);
        log_queue_send(&item, if result.is_ok() { "sent" } else { "failed" });
        if result.is_err() {
            self.queue.requeue_front(item);
        }
        self.persist_queue();
        result
    }

    fn selected_owned_thread(&self) -> Option<ThreadId> {
        self.list.selected_session().and_then(|session| self.local_thread_state(Some(session)))
            .filter(|(_, status)| !status.is_exited())
            .map(|(thread, _)| thread)
    }

    fn finish_queue_delivery(
        &mut self, item: QueueItem, result: Result<QueueDelivery, String>,
    ) {
        self.finish_queue_delivery_for(item, result, None);
    }

    fn finish_queue_delivery_for(
        &mut self, item: QueueItem, result: Result<QueueDelivery, String>, error_key: Option<ThreadKey>,
    ) {
        log_queue_send(&item, match &result {
            Ok(QueueDelivery::Sent(_)) => "sent",
            Ok(QueueDelivery::Steered) => "steered",
            Ok(QueueDelivery::Interrupted) => "interrupted",
            Ok(QueueDelivery::Ready) => "idle",
            Err(_) => "failed",
        });
        if !matches!(result, Ok(QueueDelivery::Interrupted | QueueDelivery::Ready)) {
            if self.queue_send_now_item.get(&item.thread) == Some(&item.id) {
                self.queue_send_now_item.remove(&item.thread);
            }
            if self.auto_resume_queue_head.get(&item.thread) == Some(&item.id) {
                self.auto_resume_queue_head.remove(&item.thread);
            }
        }
        match result {
            Ok(delivery @ (QueueDelivery::Sent(_) | QueueDelivery::Steered)) => {
                self.finish_provider_switch(&item.thread);
                self.thread_errors.remove(&item.thread);
                self.recent_sent_prompts.insert(item.thread, AcceptedPrompt { text: item.text, at: Instant::now() });
                if let QueueDelivery::Sent(Some(error)) = delivery {
                    self.fill.note(error);
                }
                let _ = self.queue.remove(&item.id);
            }
            Ok(QueueDelivery::Interrupted | QueueDelivery::Ready) => self.queue.defer_send_now(&item.id),
            Err(error) => {
                let key = error_key.unwrap_or_else(|| item.thread.clone());
                self.queue.requeue_front(item);
                let _ = self.thread_failed(Some(key), error);
            }
        }
        self.persist_queue();
    }

    fn cite_current(&mut self) -> Result<(), String> {
        let selected = self.list.selected_session().ok_or("未選択")?;
        let full = self.owned_history_for(selected);
        let session = full.as_ref().unwrap_or(selected);
        if let Some(hit) = self.find.current() {
            if let Some(text) = session.turns.iter().find(|turn| turn.index == hit.turn)
                .and_then(|turn| turn.items.get(hit.item)).and_then(session_list::item_text)
            {
                self.composer.cite(&text);
                self.focus = Focus::Composer;
                return Ok(());
            }
        }
        let text = session
            .turns
            .iter()
            .rev()
            .flat_map(|turn| turn.items.iter().rev())
            .find_map(|item| match item {
                hisyocode_core::session::TurnItem::UserMessage { text }
                | hisyocode_core::session::TurnItem::AssistantMessage { text } => Some(text.clone()),
                _ => None,
            })
            .ok_or_else(|| "引用する発言がありません".to_string())?;
        self.composer.cite(&text);
        self.focus = Focus::Composer;
        Ok(())
    }

    pub(crate) fn open_new_thread_from_message(&mut self, text: &str) -> Result<(), String> {
        let (provider, location) = self.thread_provider_location().ok_or("スレッドがありません")?;
        let remote = self.selected_remote().map(|(remote, _)| remote.remote.id.clone());
        let cwd = self.selected_remote().and_then(|(remote, id)| remote.session(id))
            .and_then(|session| session.cwd.as_ref())
            .or_else(|| self.list.selected_session().and_then(|session| session.cwd.as_ref()))
            .map(|cwd| cwd.display().to_string()).ok_or("フォルダがありません")?;
        let cwd = if hisyocode_core::worktrees::is_scratch_path_str(&cwd) {
            String::new()
        } else {
            cwd
        };
        let workspace = self.current_workspace().cloned();
        let model = self.current_model_id();
        let effort = self.chosen_effort();
        let speed = self.chosen_speed();
        let permission = self.current_permission();

        self.open_new_thread()?;
        self.set_fresh_location(remote.clone(), location.clone());
        self.set_fresh_folder(cwd.clone());
        self.new_thread.provider = Some(provider);
        self.new_thread.waiting_default_permission = false;
        self.composer.set_model(model);
        self.composer.effort = effort.map(composer_controls::parse_reasoning_effort);
        self.composer.service_tier = speed;
        self.composer.permission = permission;
        if let Some(workspace) = workspace.filter(|workspace| {
            workspace.location == location && workspace.remote == remote
        }) {
            self.new_thread.workspace = Some(workspace.id);
        }
        self.composer.cite(&hisyocode_core::scan::decode_message_entities(text));
        self.focus = Focus::Composer;
        Ok(())
    }

    fn copy_thread_ref(&mut self) -> Result<(), String> {
        let session = self.list.selected_session().ok_or_else(|| "未選択".to_string())?;
        let key = ThreadKey::of(session);
        let mention = hisyocode_core::thread_ref::format_mention(&key.0);
        self.last_copied = Some(key.0.clone());
        self.fill.clipboard = Some(mention);
        self.fill.note("スレッド参照をコピーしました");
        Ok(())
    }

    fn queue_is_held(&self) -> bool {
        let Some(key) = self.queue_key() else {
            return false;
        };
        self.queue
            .threads
            .get(&key)
            .map(|queue| queue.held)
            .unwrap_or(false)
    }

    pub(crate) fn confirm_palette_click(&mut self, cx: &mut Context<Self>) {
        let copy_thread = self.palette.selected_item().is_some_and(|item| matches!(item.id.as_str(), "thread.copyRef" | "thread.copyLink"));
        if self.dispatch("confirm").is_ok() {
            if copy_thread {
                self.write_thread_copy_to_clipboard(cx);
            }
            if self.settings.open && !self.palette.open {
                self.refresh_frame(cx);
            }
        }
        cx.notify();
    }

    fn write_thread_copy_to_clipboard(&self, cx: &mut Context<Self>) {
        if let Some(text) = self.fill.clipboard.clone() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    fn submit_palette(&mut self) -> Result<(), String> {
        let Some(item) = self.palette.selected_item().cloned() else {
            return Ok(());
        };
        if let Some(key) = item.thread_key {
            self.close_settings();
            self.select_key(&key);
            self.palette.close();
            self.focus = Focus::List;
            return Ok(());
        }
        let Some(command) = item.command else { return Ok(()); };
        if command == "palette.searchThreads" {
            return self.dispatch_inner(&command);
        }
        if let Some((id, _)) = self.palette.argument {
            if self.palette.query.trim().is_empty() {
                return Ok(());
            }
            let value = self.palette_query();
            match id {
                "link.open" => self.open_deep_link(value.trim())?,
                "remote.link" => self.link_remote(&value)?,
                "remote.unlink" => self.unlink_remote_named(&value)?,
                "provider.login" => {
                    self.dispatch(id)?;
                    if let Some(pending) = &mut self.pending_login {
                        pending.palette_query = Some(value);
                    }
                    return Ok(());
                }
                "file.open" => return self.dispatch(id),
                _ => self.dispatch(id)?,
            }
            self.palette.close();
            self.clear_diff_comment_target();
            if matches!(id, "repo.clone" | "repo.init") {
                self.close_settings();
            } else if self.focus == Focus::Palette {
                self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
                self.settings.focus_nav = self.settings.open;
            }
            return Ok(());
        } else if let Some(prompt) = crate::palette::argument_prompt(&command) {
            self.palette.argument = Some(prompt);
            self.palette.edit_query(String::new());
            self.palette_scroll.set_offset(gpui::point(px(0.), px(0.)));
            return Ok(());
        }
        let queue_send_action = self.palette.queue_send_action;
        self.palette.close();
        if command.starts_with("language.set:") {
            self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
            self.settings.focus_nav = self.settings.open;
            return self.dispatch_inner(&command);
        }
        if matches!(command.as_str(), "settings.open" | "usage.open" | "terminal.fullscreen") {
            return self.dispatch_inner(&command);
        }
        self.close_settings();
        if let Some(value) = command.strip_prefix("remote.link:") {
            return self.link_remote(value);
        }
        if let Some(name) = command.strip_prefix("remote.unlink:") {
            return self.unlink_remote_named(name);
        }
        if command == "thread.select" {
            return Ok(());
        }
        if command == "queue.sendNow" {
            return self.queue_send_now(queue_send_action);
        }
        self.dispatch_inner(&command)
    }

    fn link_remote(&mut self, value: &str) -> Result<(), String> {
        let (origin, code) = links::parse_link_url(value)?;
        self.queue_remote(move || {
            let local_name: String = hisyocode_core::sys::computer_name().chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .take(64).collect();
            let local_name = if local_name.is_empty() { "この PC" } else { &local_name };
            let token = RemoteAgent::pair(&origin, &code, local_name)?;
            let (name, _) = RemoteAgent::new(&origin, &token).host_and_locations()?;
            links::add_remote(Remote { id: origin.clone(), name, origin, token })?;
            let remotes = links::remotes()?;
            Ok(Box::new(move |root| {
                root.set_remotes(remotes);
                Ok(())
            }))
        })
    }

    fn unlink_remote_named(&mut self, name: &str) -> Result<(), String> {
        let id = self.remotes.iter().find(|remote| remote.remote.name == name)
            .ok_or("つないだ PC が見つかりません")?.remote.id.clone();
        self.unlink_remote(id)
    }

    pub(crate) fn unlink_remote(&mut self, id: String) -> Result<(), String> {
        self.queue_remote(move || {
            links::remove_remote(&id)?;
            let remotes = links::remotes()?;
            Ok(Box::new(move |root| {
                root.set_remotes(remotes);
                Ok(())
            }))
        })
    }

    fn set_remotes(&mut self, remotes: Vec<Remote>) {
        let mut previous = std::mem::take(&mut self.remotes);
        self.remotes = remotes.into_iter().map(|remote| {
            match previous.iter().position(|panel| panel.remote == remote) {
                Some(index) => previous.swap_remove(index),
                None => RemotePanel::new(remote),
            }
        }).collect();
        for panel in previous {
            self.cancel_watches_for_remote(&panel.remote.id);
            self.remote_stop_connection_changed(&panel.remote.id);
        }
        self.clear_pending_stops_for_removed_remotes();
        if self.selected_remote().is_none() {
            self.remote_selected = None;
        }
    }

    fn select_remote(&mut self, remote_id: String, thread: ThreadId) {
        let key = ThreadKey(format!("@{remote_id}:{}", thread.0));
        self.close_transfer_on_selection(&key);
        self.close_delegate_on_selection(&key);
        self.close_rollback_dialog();
        self.fork_dialog = None;
        self.fork_dialog_thread = None;
        if self.focus == Focus::ForkBranch { self.focus = Focus::List; }
        self.claim_thread_draft();
        self.reopen_unread_item();
        if self.remote_selected.as_ref().is_none_or(|(id, selected)| *id != remote_id || *selected != thread) {
            self.reset_child_controls_input();
            self.close_diff_discard();
            self.selection_revision += 1;
            self.refresh.live_select = None;
            self.dismiss_selection_notices();
        }
        self.cancel_queue_edit();
        self.leave_hermes();
        self.leave_plugin();
        if self.new_thread.open {
            self.close_new_thread();
        }
        self.reveal_sidebar_selection.set(true);
        self.remote_selected = Some((remote_id, thread));
        if let Some((remote, thread)) = self.selected_remote() {
            self.reveal_thread_in_sidebar(&remote.key(thread), false);
        }
        self.list.selected = None;
        self.live.selected_thread = None;
        self.marked.clear();
        self.find.close();
        self.reset_tool_expansion_for_thread();
        self.sync_thread_draft();
    }

    pub(super) fn selected_remote(&self) -> Option<(&RemotePanel, &ThreadId)> {
        let (remote_id, thread) = self.remote_selected.as_ref()?;
        let remote = self.remotes.iter().find(|remote| remote.remote.id == *remote_id)?;
        Some((remote, thread))
    }

    pub(super) fn displayed_turn(&self) -> Option<(&str, RowStatus)> {
        if self.new_thread.open || self.displaying_web_plugin() {
            return None;
        }
        if let Some(id) = self.hermes.selected.as_deref() {
            return self.hermes.turn_status(id).map(|status| (self.hermes.title(id), status));
        }
        if let Some((remote, id)) = self.selected_remote() {
            let title = remote.session(id).map(|session| self.presented_title(session))
                .or_else(|| remote.panel.thread_info(&id.0).and_then(|info| info.prompt_title.as_deref()))
                .unwrap_or(&id.0);
            return Some((title, remote.thread_status(id)));
        }
        self.list.selected_session().map(|session| (self.presented_title(session), self.local_row_status(session)))
    }

    fn window_title_parts(&self) -> (Option<String>, Option<RowStatus>) {
        let turn = self.displayed_turn();
        let title = self.active_plugin_title()
            .or_else(|| turn.map(|(title, _)| title))
            .or_else(|| self.hermes.selected.as_deref().filter(|_| self.displaying_hermes()).map(|id| self.hermes.title(id)))
            .map(str::to_owned);
        (title, turn.map(|(_, status)| status))
    }

    fn set_window_title(&mut self, window: &mut Window, title: Option<&str>, status: Option<RowStatus>) {
        let unread_count = self.cached_sidebar_layout().unread(&self.unread).total
            + self.unread.hermes_total + self.unread.web_total;
        let title = self.apply_unread_app_badge(window_title_with_status(title, status), unread_count);
        if window.window_title() != title {
            window.set_window_title(&title);
        }
    }

    fn sync_window_title(&mut self, window: &mut Window) {
        let (title, status) = self.window_title_parts();
        self.set_window_title(window, title.as_deref(), status);
    }

    /// 入力欄の上に出すエラー。表示中のスレッドのものを先に、なければ全体のものを返す。
    pub fn shown_error(&self) -> Option<&String> {
        self.displayed_key().and_then(|key| self.thread_errors.get(&key)).or(self.last_error.as_ref())
    }

    fn dismiss_shown_error(&mut self) {
        if self.displayed_key().and_then(|key| self.thread_errors.remove(&key)).is_none() {
            self.last_error = None;
        }
    }

    /// スレッドの操作の失敗を、そのスレッドを開いている間だけ出す。対象がなければ全体のエラーとして返す。
    pub(crate) fn thread_failed(&mut self, key: Option<ThreadKey>, error: String) -> Result<(), String> {
        let Some(key) = key else { return Err(error) };
        if self.displayed_key().as_ref() == Some(&key) {
            self.fill.announce_error(&error);
        }
        self.thread_errors.insert(key, error);
        Ok(())
    }

    pub(crate) fn displayed_key(&self) -> Option<ThreadKey> {
        if self.new_thread.open || self.displaying_web_plugin() {
            return None;
        }
        if let Some(id) = &self.hermes.selected {
            return Some(hermes::hermes_key(id));
        }
        self.selected_remote().map(|(remote, thread)| remote.key(thread)).or_else(|| self.selected_key())
    }

    fn remote_approvals(&self) -> impl Iterator<Item = &ApprovalRequest> {
        self.selected_remote().into_iter().flat_map(move |(remote, selected)| {
            let key = remote.key(selected);
            remote.panel.pending.iter().filter_map(move |(thread, request)| {
                (thread == selected && !self.approval_hidden(&key, &request.id)).then_some(request)
            })
        })
    }

    /// 答えを待っている今の質問。（スレッド, 依頼, 質問の番号）も返す。
    fn current_input_position(&self) -> Option<(ThreadKey, String, usize, &hisyocode_core::agent::InputQuestion)> {
        if self.displaying_hermes() || self.displaying_web_plugin() {
            return None;
        }
        let (key, request) = if let Some((remote, thread)) = self.selected_remote() {
            (remote.key(thread), self.remote_approvals().next()?)
        } else {
            let (owner, request) = self.local_approvals().next()?;
            (ThreadKey(owner.0.clone()), request)
        };
        let ApprovalKind::UserInput { questions, .. } = &request.kind else { return None };
        let index = self.input_answers.get(&(key.clone(), request.id.clone())).map_or(0, BTreeMap::len);
        Some((key, request.id.clone(), index, questions.get(index)?))
    }

    fn current_input_question(&self) -> Option<&hisyocode_core::agent::InputQuestion> {
        self.current_input_position().map(|(_, _, _, question)| question)
    }

    /// 秘密の質問が答え以外の形で閉じたら、入力欄に残った値を消す。
    fn drop_closed_secret_input(&mut self) {
        let now = self.current_input_position()
            .filter(|(_, _, _, question)| question.is_secret)
            .map(|(key, id, index, _)| (key, id, index));
        let previous = std::mem::replace(&mut self.secret_question, now.clone());
        if let Some(previous) = previous {
            if now.as_ref() != Some(&previous) && self.displayed_key().as_ref() == Some(&previous.0) {
                self.clear_secret_input();
            }
        }
    }

    fn clear_secret_input(&mut self) {
        self.composer.set_draft("");
        self.composer.attachments.clear();
        self.composer.attachment_epoch += 1;
    }

    /// 秘密の値を聞かれている間は、送信欄を伏せ字にして下書きに残さない。
    pub(crate) fn composer_secret(&self) -> bool {
        !self.new_thread.open && self.current_input_question().is_some_and(|question| question.is_secret)
    }

    fn send_remote(&mut self, open_new: bool) -> Result<(), String> {
        if let Some(action) = GoalAction::from_slash(&self.composer.draft).filter(|_| self.goal_thread().is_some()) {
            return self.send_goal_action(action, open_new);
        }
        let (remote, thread) = self.selected_remote().ok_or("未選択")?;
        let agent = remote.agent();
        let thread = thread.clone();
        let draft = self.composer.draft.clone();
        let attachments = self.composer.attachments.clone();
        let images = self.composer_images()?;
        let text = self.composer.prompt_text();
        self.composer.message()?;
        let slash = parse_slash(&draft);
        let compact = matches!(&slash, Some(SlashOp::Compact));
        let options = self.composer_turn_options();
        let input = if slash.is_some() { &draft } else { &text };
        let selected = self.displayed_key();
        let cutoff = self.cache_compact_cutoff(remote.session(&thread), input);
        self.queue_thread_remote(selected.clone(), move || {
            let input = if slash.is_some() { &draft } else { &text };
            let compact_error = LivePanel::send_existing_input(&agent, &thread, input, &images, &options, cutoff, None)?;
            Ok(Box::new(move |root| {
                if let Some(key) = &selected {
                    root.thread_errors.remove(key);
                }
                let still_selected = root.displayed_key() == selected;
                root.finish_remote_composer(selected, &draft, &attachments, open_new)?;
                if still_selected {
                    if compact { root.last_compact = Some("圧縮しました".into()); }
                    if let Some(error) = compact_error {
                        root.fill.note(error);
                    }
                    root.fill.announce(hisyocode_core::announce::sent());
                }
                Ok(())
            }))
        })
    }

    fn finish_remote_composer(
        &mut self, selected: Option<ThreadKey>, draft: &str, attachments: &[Attachment], open_new: bool,
    ) -> Result<(), String> {
        if self.displayed_key() == selected {
            if self.composer.draft == draft && self.composer.attachments == attachments {
                self.composer.take_sent()?;
            }
            if open_new && self.composer.draft.is_empty() && self.composer.attachments.is_empty() {
                self.open_new_thread()?;
            }
        }
        Ok(())
    }

    fn control_thread(&mut self, stop: bool) -> Result<(), String> {
        self.control_thread_with_children(stop)
    }

    fn control_thread_only(&mut self, stop: bool) -> Result<(), String> {
        let _span = ui_diagnostics::span("supervisor.control");
        if self.displaying_web_plugin() {
            return Err("この画面では停止できません".into());
        }
        if self.displaying_hermes() { return self.interrupt_hermes(); }
        let (key, thread, client): (_, _, std::sync::Arc<dyn AgentClient>) = if let Some((remote, thread)) = self.selected_remote() {
            (remote.key(thread).0, thread.clone(), std::sync::Arc::new(remote.agent()))
        } else {
            self.select_local_control_target()?;
            let thread = self.live.selected_thread().ok_or("未選択")?.thread_id.clone();
            (thread.0.clone(), thread, self.live.client())
        };
        self.start_thread_control(key, thread, client, stop, None)
    }

    fn start_thread_control(
        &mut self, key: String, thread: ThreadId, client: std::sync::Arc<dyn AgentClient>,
        stop: bool, notify_key: Option<ThreadKey>,
    ) -> Result<(), String> {
        let key = (key, stop);
        if self.thread_controls.contains_key(&key) {
            return Ok(());
        }
        let (done, result) = std::sync::mpsc::channel();
        let action = if stop { "stop" } else { "interrupt" };
        std::thread::Builder::new().name(format!("thread-{action}")).spawn(move || {
            let started = std::time::Instant::now();
            let outcome = if stop { client.stop(&thread) } else { client.interrupt(&thread) };
            hisyocode_core::dlog::kv("thread.control", &[
                ("thread", &thread.0), ("action", action),
                ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ("result", outcome.as_ref().map_or_else(|error| error.as_str(), |_| "ok")),
            ]);
            let _ = done.send(outcome);
        }).map_err(|error| error.to_string())?;
        self.thread_controls.insert(key, (notify_key, result));
        Ok(())
    }

    fn finish_thread_controls(&mut self) -> bool {
        let mut failures = Vec::new();
        self.thread_controls.retain(|_, (notify_key, result)| match result.try_recv() {
            Ok(Ok(())) => false,
            Ok(Err(message)) => {
                failures.push((notify_key.clone(), message));
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                failures.push((notify_key.clone(), "操作結果を受け取れません".into()));
                false
            }
        });
        let changed = !failures.is_empty();
        for (notify_key, message) in failures {
            let message = match notify_key {
                Some(_) => format!("子スレッドを停止できませんでした\n{message}"),
                None => message,
            };
            if let Err(error) = self.thread_failed(notify_key, message) {
                self.fill.announce_error(&error);
                self.last_error = Some(error);
            }
        }
        changed
    }

    fn approval_hidden(&self, key: &ThreadKey, id: &str) -> bool {
        self.approval_answers.contains_key(&(key.clone(), id.to_owned()))
    }

    fn submit_approval(
        &mut self, key: ThreadKey, id: String, sent: Option<(String, bool)>,
        end_plan: Option<ThreadKey>, notify_key: Option<ThreadKey>,
        answer: impl FnOnce(&str) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let selected = self.displayed_key();
        let approval = (key, id);
        self.approval_answers.insert(approval.clone(), false);
        self.local_jobs.push(("approval.submit", Box::new(move || {
            let result = answer(&approval.1);
            Ok(Box::new(move |root| {
                if let Err(error) = result {
                    root.approval_answers.remove(&approval);
                    return root.thread_failed(notify_key.or(Some(approval.0)), error);
                }
                root.input_answers.remove(&approval);
                root.input_choices.remove(&approval);
                root.approval_answers.insert(approval, true);
                if let Some((draft, typed)) = sent {
                    if root.displayed_key() == selected && root.composer.draft == draft {
                        root.clear_answered_input(typed);
                    }
                }
                if let Some(key) = end_plan {
                    if let Err(error) = root.set_thread_plan_mode(&key, false) {
                        return root.thread_failed(notify_key.or(Some(key)), error);
                    }
                }
                Ok(())
            }))
        })));
        Ok(())
    }

    fn prune_approval_answers(&mut self) {
        let mut answers = std::mem::take(&mut self.input_answers);
        let mut choices = std::mem::take(&mut self.input_choices);
        let open = |(key, id): &(ThreadKey, String)| {
            self.live.pending.iter().any(|(thread, request)| thread.0 == key.0 && request.id == *id)
                || self.remotes.iter().any(|remote| remote.panel.pending.iter()
                    .any(|(thread, request)| remote.key(thread) == *key && request.id == *id))
        };
        answers.retain(|target, _| open(target));
        choices.retain(|target, _| open(target));
        self.input_answers = answers;
        self.input_choices = choices;
        self.approval_answers.retain(|(key, id), completed| {
            !*completed || self.live.pending.iter().any(|(thread, request)| thread.0 == key.0 && request.id == *id)
                || self.remotes.iter().any(|remote| remote.panel.pending.iter()
                    .any(|(thread, request)| remote.key(thread) == *key && request.id == *id))
        });
    }

    pub(crate) fn manual_command<T: Send + 'static>(
        &mut self, name: &'static str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        apply: impl FnOnce(&mut Self, T) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let key = self.displayed_key();
        let cwd = self.active_cwd();
        let generation = self.selection_revision;
        let palette = (self.palette.open, self.palette.argument, self.palette.query.clone());
        self.serial_command(name, work, move |root, result| {
            if root.selection_revision == generation && root.displayed_key() == key && root.active_cwd() == cwd
                && (!root.palette.open || (root.palette.open, root.palette.argument, &root.palette.query)
                    == (palette.0, palette.1, &palette.2))
            {
                apply(root, result?)?;
            }
            Ok(())
        })
    }

    pub(crate) fn serial_command<T: Send + 'static>(
        &mut self, name: &'static str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        complete: impl FnOnce(&mut Self, Result<T, String>) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.desktop_services {
            let owner = thread_scoped_command(name).then(|| self.displayed_key()).flatten();
            self.manual_jobs.push_back((name, Box::new(move || {
                let result = work();
                Ok(Box::new(move |root| complete(root, result).or_else(|error| root.thread_failed(owner, error))))
            })));
            Ok(())
        } else {
            complete(self, work())
        }
    }

    fn drive_manual_jobs(&mut self, cx: &mut Context<Self>) {
        if self.manual_job_busy {
            return;
        }
        let Some((name, job)) = self.manual_jobs.pop_front() else { return };
        self.manual_job_busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move {
                let _span = hisyocode_core::dlog::slow(name);
                job()
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.manual_job_busy = false;
                if let Err(error) = result.and_then(|apply| apply(root)) {
                    root.fill.announce_error(&error);
                    root.last_error = Some(error);
                }
                if matches!(name, "worktree.showArchivedDiff" | "worktree.restore") {
                    root.notify_right_panel(cx);
                }
                if name.starts_with("thread.") || name == "events.rollback" {
                    root.refresh_live(cx);
                }
                cx.notify();
                root.drive_manual_jobs(cx);
            });
        }).detach();
    }

    fn drive_local_jobs(&mut self, cx: &mut Context<Self>) {
        for (name, job) in std::mem::take(&mut self.local_jobs) {
            cx.spawn(async move |this, cx| {
                let result = cx.background_executor().spawn(async move {
                    let started = std::time::Instant::now();
                    let result = job();
                    hisyocode_core::dlog::kv("operation.done", &[
                        ("span", name), ("ms", &started.elapsed().as_millis().to_string()),
                    ]);
                    result
                }).await;
                let _ = this.update(cx, |root, cx| {
                    let _span = ui_diagnostics::span("operation.apply");
                    if let Err(error) = result.and_then(|finish| finish(root)) {
                        root.fill.announce_error(&error);
                        root.last_error = Some(error);
                    }
                    root.refresh_live(cx);
                    cx.notify();
                });
            }).detach();
        }
    }

    fn queue_remote(&mut self, job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static) -> Result<(), String> {
        if self.remote_busy {
            return Err("他の PC と通信中".into());
        }
        self.remote_busy = true;
        self.remote_job = Some(Box::new(job));
        Ok(())
    }

    /// スレッドへの操作を他の PC に頼む。失敗はそのスレッドだけに出す。
    fn queue_thread_remote(
        &mut self, key: Option<ThreadKey>,
        job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static,
    ) -> Result<(), String> {
        self.queue_remote(move || Ok(match job() {
            Ok(finish) => Box::new(move |root: &mut Self| finish(root).or_else(|error| root.thread_failed(key, error))),
            Err(error) => Box::new(move |root: &mut Self| root.thread_failed(key, error)),
        }))
    }

    fn drive_remotes(&mut self, started: std::time::Instant, cx: &mut Context<Self>) {
        if let Some(job) = self.remote_job.take() {
            cx.spawn(async move |this, cx| {
                let result = cx.background_executor().spawn(async move { job() }).await;
                let _ = this.update(cx, |root, cx| {
                    root.remote_busy = false;
                    root.fresh_starting = false;
                    root.last_error = result.and_then(|finish| finish(root)).err();
                    if let Some(error) = root.last_error.as_ref() {
                        root.fill.announce_error(error);
                    }
                    cx.notify();
                });
            }).detach();
        }
        let now = cx.background_executor().now().duration_since(started).as_millis() as u64;
        let model_remote = self.composer_model_remote_id()
            .or_else(|| self.fanout_model_remote_id()).map(str::to_string);
        let delegate_models: Vec<_> = self.remotes.iter().map(|panel| self.delegate_models_needed(&panel.remote.id)).collect();
        for (panel, delegate_models) in self.remotes.iter_mut().zip(delegate_models) {
            let models_needed = delegate_models || model_remote.as_deref() == Some(panel.remote.id.as_str());
            if let Some(poll) = panel.begin_poll(now, models_needed) {
                let id = poll.remote_id.clone();
                let generation = poll.generation;
                cx.spawn(async move |this, cx| {
                    let mut result = cx.background_executor().spawn(async move { poll.fetch() }).await;
                    let now = cx.background_executor().now().duration_since(started).as_millis() as u64;
                    let _ = this.update(cx, |root, cx| {
                        let notify = root.refresh.frame.features.notify;
                        if let Some(panel) = root.remotes.iter_mut().find(|panel| panel.remote.id == id) {
                            let initial = !panel.has_history;
                            let activity = result.as_ref().map(|snapshot| panel.unread_activity(snapshot)).unwrap_or_default();
                            let notices = result.as_mut().map(RemotePanel::take_turn_notices).unwrap_or_default();
                            let finished = panel.finish_poll(generation, result, now, notify);
                            let update_error = panel.update_error.take();
                            if update_error.is_some() {
                                root.last_error = update_error;
                            }
                            if finished {
                                root.apply_resolved_exit_plans();
                                root.observe_thread_activity(activity, initial, cx);
                                root.sync_turn_announcements(notices);
                                root.resolve_pending_deep_link(cx);
                                cx.notify();
                            }
                        }
                    });
                }).detach();
            }
        }
    }

    fn with_selected_key(
        &mut self,
        op: impl FnOnce(&mut Self, ThreadKey) -> Result<(), String>,
    ) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        op(self, key)
    }

    fn visible_sidebar_keys(&self) -> Vec<ThreadKey> {
        let snapshot;
        let index = if let Some(index) = self.sidebar_layout_cache.as_deref().filter(|index| {
            index.owned_revision == (self.refresh.revision, self.list.sidebar_revision)
        }) {
            index
        } else {
            snapshot = self.compute_sidebar_index();
            &snapshot
        };
        let (sections, parents, children) = index.view();
        sections.iter().flat_map(|(name, _, keys)| {
            self.section_rows(name, keys, parents, children, &index.statuses).into_iter().map(|(_, key, _, _, _)| key)
        }).collect()
    }

    fn move_selection(&mut self, delta: i32) {
        let keys = self.visible_sidebar_keys();
        if keys.is_empty() {
            return;
        }
        let current = self.displayed_key().and_then(|key| keys.iter().position(|row| row == &key));
        let next = current.map_or(if delta < 0 { keys.len() - 1 } else { 0 }, |index| {
            index.saturating_add_signed(delta as isize).min(keys.len() - 1)
        });
        self.select_key(&keys[next]);
        self.marked.clear();
        self.focus = Focus::List;
        self.keyboard_navigation = true;
    }

    fn reset_slash_highlight(&mut self) {
        self.slash_highlight = 0;
        self.slash_scroll.set_offset(gpui::point(px(0.), px(0.)));
    }

    fn update_slash_draft(&mut self) {
        if self.slash_draft != self.composer.draft {
            self.slash_draft.clone_from(&self.composer.draft);
            self.reset_slash_highlight();
        }
    }

    fn composer_command_thread(&self) -> Option<&ThreadInfo> {
        if self.new_composer() {
            return None;
        }
        if let Some((remote, id)) = self.selected_remote() {
            return remote.panel.thread_info(id.as_str());
        }
        match self.list.selected_session() {
            Some(session) => self.live.thread_info(self.active_switch_thread_id(session)),
            None => self.live.selected_thread(),
        }
    }

    fn claude_command_source(&self, provider: &ProviderId) -> Option<ClaudeCommandSource> {
        if provider.as_str() != "claude" || self.composer_remote().is_some() {
            return None;
        }
        let cwd = if self.new_composer() {
            let cwd = self.new_thread.cwd.trim();
            (!cwd.is_empty()).then(|| cwd.into())
        } else {
            self.active_cwd()
        };
        let additional_folders = if self.new_composer() {
            self.composer_additional_folders(provider, &self.new_thread.cwd)
        } else {
            Vec::new()
        };
        Some(ClaudeCommandSource { location: self.composer_location(), cwd, additional_folders })
    }

    fn refresh_discovered_slash(&mut self, cx: &mut Context<Self>) {
        let source = self.composer.slash_query().and_then(|_| {
            if self.composer_command_thread().is_some_and(|thread| thread.available_commands.is_some()) {
                return None;
            }
            self.composer_provider().and_then(|provider| self.claude_command_source(&provider))
        });
        let Some(source) = source else {
            self.discovered_slash = None;
            return;
        };
        if self.discovered_slash.as_ref().is_some_and(|(current, _)| current == &source) {
            return;
        }
        self.discovered_slash = Some((source.clone(), Vec::new()));
        cx.spawn(async move |view, cx| {
            let discover = source.clone();
            let commands = cx.background_executor().spawn(async move {
                hisyocode_core::agent::claude::discover_commands(
                    &discover.location, discover.cwd.as_deref(), &discover.additional_folders,
                )
            }).await;
            let _ = view.update(cx, |root, cx| {
                if let Some((current, items)) = &mut root.discovered_slash {
                    if current == &source {
                        *items = commands;
                        cx.notify();
                    }
                }
            });
        }).detach();
    }

    fn slash_commands(&self) -> Vec<SlashCommand> {
        if self.composer.slash_query().is_none() {
            return Vec::new();
        }
        use hisyocode_core::agent::prompt::{app_slash, AppSlashRoute, APP_SLASH_COMMANDS};
        let announced = self.composer_command_thread().and_then(|thread| thread.available_commands.as_deref());
        let provider_id = self.composer_provider();
        let provider = provider_id.as_ref().map(ProviderId::as_str);
        let base = announced.unwrap_or_else(|| match provider.unwrap_or_default() {
            "claude" => self.discovered_slash.as_ref()
                .filter(|(source, _)| provider_id.as_ref().and_then(|id| self.claude_command_source(id)).as_ref() == Some(source))
                .filter(|(_, commands)| !commands.is_empty())
                .map_or_else(|| hisyocode_core::agent::claude::builtin_commands(), |(_, commands)| commands.as_slice()),
            "codex" => {
                static COMMANDS: std::sync::LazyLock<[SlashCommand; 3]> = std::sync::LazyLock::new(|| {
                    [("goal", "目標を書く"), ("compact", "会話を圧縮する"), ("clear", "同じスレッドで新しいセッション")]
                        .map(|(name, description)| SlashCommand { name: name.into(), description: description.into() })
                });
                COMMANDS.as_slice()
            }
            _ => &[],
        });
        let mut commands = base.to_vec();
        if provider == Some("codex") || self.goal_thread().is_some() {
            for (name, description) in [
                ("goal pause", "目標を一時停止"),
                ("goal resume", "目標を再開"),
                ("goal clear", "目標を解除"),
            ] {
                if !commands.iter().any(|command| command.name.trim_start_matches('/') == name) {
                    commands.push(SlashCommand { name: name.into(), description: description.into() });
                }
            }
        }
        for &(name, description, _) in APP_SLASH_COMMANDS {
            if matches!(app_slash(&format!("/{name}"), provider, announced.unwrap_or_default(), !self.new_composer()), AppSlashRoute::Provider) {
                continue;
            }
            if let Some(command) = commands.iter_mut().find(|command| command.name.trim_start_matches('/') == name) {
                command.description = description.into();
            } else {
                commands.push(SlashCommand { name: name.into(), description: description.into() });
            }
        }
        commands
    }

    fn slash_keys_active(&self) -> bool {
        self.focus == Focus::Composer && !self.displaying_hermes() && !self.displaying_web_plugin()
            && !self.palette.open && !self.settings.open && !self.usage_page.open
            && self.pending_confirm.is_none() && self.composer_menu.is_none()
    }

    fn move_slash_highlight(&mut self, delta: i32) -> bool {
        if !self.slash_keys_active() {
            return false;
        }
        let count = self.completion_items().len();
        if count == 0 {
            return false;
        }
        self.update_slash_draft();
        self.slash_highlight = self.slash_highlight.min(count - 1)
            .saturating_add_signed(delta as isize).min(count - 1);
        self.slash_scroll.scroll_to_item(self.slash_highlight);
        true
    }

    fn apply_highlighted_completion(&mut self) -> bool {
        if !self.slash_keys_active() {
            return false;
        }
        let items = self.completion_items();
        if items.is_empty() {
            return false;
        }
        self.update_slash_draft();
        self.apply_completion(&items[self.slash_highlight.min(items.len() - 1)].0);
        true
    }

    /// キャレットにある参照の候補か、先頭のスラッシュコマンドの候補を返す。
    fn completion_items(&self) -> Vec<(String, String)> {
        if self.mention_query().is_some() {
            return self.mention_items();
        }
        if self.hash_mention_query().is_some() {
            return self.hash_mention_items();
        }
        self.composer.slash_completions(&self.slash_commands()).collect()
    }

    fn apply_completion(&mut self, command: &str) {
        if command.starts_with(['@', '#']) {
            self.apply_mention(command);
        } else {
            self.composer.apply_slash(command);
        }
        self.slash_draft.clear();
        self.reset_slash_highlight();
    }

    fn extend_selection(&mut self, delta: i32) {
        let mut marked = self.marked.clone();
        if marked.is_empty() {
            marked.extend(self.selected_key());
        }
        self.move_selection(delta);
        if let Some(key) = self.selected_key() {
            if !marked.contains(&key) {
                marked.push(key);
            }
            self.marked = marked;
        }
    }

    fn action_keys(&self) -> Vec<ThreadKey> {
        let Some(selected) = self.selected_key() else {
            return self.marked.clone();
        };
        if self.marked.iter().any(|key| *key == selected) {
            self.marked.clone()
        } else {
            vec![selected]
        }
    }

}


fn collect_input_answer(
    saved: &mut BTreeMap<String, Vec<String>>, questions: &[hisyocode_core::agent::InputQuestion], values: Vec<String>,
) -> Result<Option<BTreeMap<String, Vec<String>>>, String> {
    let question = questions.get(saved.len()).ok_or("質問がありません")?;
    if saved.len() + 1 < questions.len() {
        saved.insert(question.id.clone(), values);
        return Ok(None);
    }
    // The final reply can be retried without losing the earlier replies.
    let mut complete = saved.clone();
    complete.insert(question.id.clone(), values);
    Ok(Some(complete))
}

fn action_summary(out: &hisyocode_core::project_actions::ActionOutput) -> String {
    let first = out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let state = if out.status == 0 { "成功" } else { "失敗" };
    if first.is_empty() {
        format!("アクション {}: {state}（終了 {}）", out.id, out.status)
    } else {
        format!("アクション {}: {state}（終了 {}） {first}", out.id, out.status)
    }
}

fn keystroke_label(keystroke: &Keystroke) -> String {
    let mut parts = Vec::new();
    if keystroke.modifiers.control {
        parts.push("ctrl");
    }
    if keystroke.modifiers.alt {
        parts.push("alt");
    }
    if keystroke.modifiers.shift {
        parts.push("shift");
    }
    if keystroke.modifiers.platform {
        parts.push("cmd");
    }
    parts.push(keystroke.key.as_str());
    keys::normalize(&parts.join("-"))
}

fn list_loading_dot(theme: Theme) -> gpui::Div {
    div().size(px(4.)).rounded_full().bg(rgb(theme.fg[2]))
}

fn list_loading_indicator(theme: Theme) -> impl IntoElement {
    div()
        .id("list-loading")
        .debug_selector(|| "list-loading".into())
        .flex().items_center().flex_shrink_0().gap_1().whitespace_nowrap()
        .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2]))
        .child(list_loading_dot(theme))
        .child("読み込み中…")
}

impl RootView {
    pub(super) fn restore_composer_stash(&mut self, index: usize) -> Result<(), String> {
        if self.composer_secret() {
            self.composer_menu = None;
            return Err("秘密の入力中は退避を使えません".into());
        }
        self.composer.restore_stash_at(index)?;
        self.reset_composer_input();
        self.persist_thread_drafts();
        self.focus_composer();
        Ok(())
    }

    pub(super) fn remove_composer_stash(&mut self, index: usize) {
        if self.composer_secret() {
            self.composer_menu = None;
            return;
        }
        if self.composer.remove_stash_at(index) {
            self.persist_thread_drafts();
            if self.composer.prompt_stashes().is_empty() {
                self.focus_composer();
            }
        }
    }

    pub(crate) fn ensure_focus(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.focus_handle
            .get_or_insert_with(|| cx.focus_handle())
            .clone()
    }

    pub(crate) fn drag_sidebar(&mut self, event: &gpui::MouseMoveEvent) -> bool {
        let Some((start, width)) = self.sidebar_drag else { return false };
        if !event.dragging() {
            self.finish_sidebar_drag();
            return false;
        }
        let next = (width as f32 + f32::from(event.position.x - start)).round() as u32;
        self.fill.sidebar.width = hisyocode_core::sidebar_layout::clamp_width(next);
        true
    }

    pub(crate) fn finish_sidebar_drag(&mut self) {
        if let Some((_, original)) = self.sidebar_drag.take() {
            if original != self.fill.sidebar.width {
                self.last_error = self.save_sidebar_width().err();
            }
        }
    }

    pub(crate) fn save_sidebar_width(&mut self) -> Result<(), String> {
        let _span = ui_diagnostics::span("preferences.sidebar");
        self.fill.sidebar.collapsed = self.sidebar.collapsed;
        self.save_sidebar_layout()
    }

    fn sidebar_width(&self, available: f32) -> f32 {
        if self.sidebar.collapsed {
            48.
        } else if self.panel_tab().is_some() {
            (self.fill.sidebar.width as f32).min(available - project_files::MIN_WIDTH - 220.)
        } else {
            self.fill.sidebar.width as f32
        }
    }

    fn render_list(
        &self,
        width: f32,
        row_heights: [gpui::Pixels; 2],
        animate: bool,
        index: &SidebarIndex,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        if self.sidebar.collapsed {
            return self.render_rail(index, cx).into_any_element();
        }
        let (section_list, parents, children) = index.view();
        let unread = index.unread(&self.unread);
        let statuses = &index.statuses;
        let sidebar = div()
            .id("sidebar")
            .flex()
            .flex_col()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(theme.bg[0]))
            .border_r_1()
            .border_color(rgb(theme.line))
            .text_color(rgb(theme.fg[0]))
            .can_drop(|value, _, _| value.downcast_ref::<ExternalPaths>().is_some())
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let _ = this.open_dropped_paths(paths.paths());
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(crate::theme::TOPBAR_H)
                    .flex_shrink_0()
                    .px(crate::theme::SP_3)
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(div().flex().items_center().flex_shrink_0().gap(crate::theme::SP_1)
                        .child(gpui::img(crate::theme::logo()).size(crate::theme::SP_4))
                        .when(width >= 240., |logo| logo.child(div().text_size(crate::theme::TEXT_XS)
                            .font_weight(gpui::FontWeight::MEDIUM).child(hisyocode_core::app_name()))))
                    .child(
                        dispatch_icon_button(cx, "new-thread", Icon::Plus, self.label("新規スレッド"), "thread.new", theme)
                            .size(crate::theme::CONTROL_H),
                    )
                    .child(dispatch_icon_button(cx, "sidebar-import-terminal", Icon::Terminal,
                        terminal_history_ui::LABEL, terminal_history_ui::COMMAND, theme)
                        .size(crate::theme::CONTROL_H))
                    .child(
                        crate::ui::button_shell("search", ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "sidebar-search".into())
                            .flex_1().justify_between()
                            .gap(crate::theme::SP_1)
                            .h(crate::theme::CONTROL_H)
                            .px(crate::theme::SP_2)
                            .tooltip(crate::theme::tooltip(self.label("スレッドとコマンドを検索")))
                            .min_w_0().overflow_hidden().whitespace_nowrap()
                            .child(div().flex().flex_1().items_center().gap_1().min_w_0().overflow_hidden()
                                .child(crate::ui::icon(crate::ui::Icon::Search, px(13.), theme.fg[1]).flex_shrink_0())
                                // 狭いときは文字を出さず、虫眼鏡だけにする（文字を縦に折り返さない）。
                                .when(width >= 200., |label| label.child(crate::theme::single_line(self.label("検索")).text_size(crate::theme::TEXT_XS)
                                    .debug_selector(|| "sidebar-search-label".into()))))
                            .when(width >= 240., |button| {
                                button.child(crate::ui::kbd_badge(
                                    if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl+K" },
                                    theme,
                                ))
                            })
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("palette.open");
                                cx.notify();
                            })),
                    )
            );
        let mut list = div()
            .id("sidebar-list")
            .tab_index(1)
            .tab_stop(false)
            .tab_group()
            .flex()
            .flex_col()
            .gap(crate::theme::SP_HALF)
            .px(crate::theme::SP_2)
            .pb(crate::theme::SP_3)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll);
        let blocks = self.sidebar_blocks();
        let workspace_at = blocks.iter().position(|block| *block == SidebarBlock::Workspaces).unwrap();
        let (before, after) = (&blocks[..workspace_at], &blocks[workspace_at + 1..]);
        for (i, &block) in before.iter().enumerate() {
            list = list.child(
                div()
                    .flex_shrink_0()
                    .when(i + 1 == before.len(), |block| block
                        .pb_1().mb_1().border_b_1().border_color(rgb(theme.line)))
                    .child(self.render_sidebar_plugin_block(block, theme, cx)),
            );
        }
        let mut group_summaries = BTreeMap::<&str, (usize, bool)>::new();
        for (name, _, keys) in section_list {
            if let Some(group) = workspaces::sidebar_group(name) {
                let (count, attention) = group_summaries.entry(group).or_default();
                *count += keys.len();
                *attention |= !self.sidebar_group_open(group)
                    && Self::section_has_pending(keys, parents, statuses);
            }
        }
        let workspace_summary = self.workspace_grouped().then(|| {
            group_summaries.iter().filter(|(name, _)| name.starts_with("workspace:"))
                .fold((0, false), |(count, attention), (_, (next_count, next_attention))| {
                    (count + next_count, attention || (self.workspaces.all_collapsed && *next_attention))
                })
        }).filter(|_| !self.workspaces.workspaces.is_empty());
        list = list.child(self.workspace_sidebar_heading(workspace_summary, unread.workspaces, theme, cx));
        let reveal = self.reveal_sidebar_selection.replace(false);
        let reveal_archive = self.reveal_sidebar_archive.replace(false);
        let mut item_index = 1 + before.len();
        let mut bottom_spacer_inserted = false;
        let mut list_loading = self.initial_list_pending();
        let now = cx.background_executor().now();
        let mut folds = self.sidebar_folds.borrow_mut();
        if folds.len() > section_list.len() {
            let sections: BTreeSet<_> = section_list.iter().map(|(name, _, _)| name.as_str()).collect();
            folds.retain(|name, _| sections.contains(name.as_str()));
        }
        let mut previous_rows = self.sidebar_rows_seen.borrow_mut();
        let mut current_rows = BTreeMap::new();
        if !section_list.is_empty() || list_loading {
            let selected_key = self.displayed_key();
            let selected_workspace = self.current_workspace().map(|workspace| workspace.id);
            for (name, label, keys) in section_list {
                let archived = name == ARCHIVE_SECTION;
                let bottom_section = name == DONE_SECTION || archived;
                if name == DONE_SECTION && keys.is_empty() {
                    continue;
                }
                if archived && keys.is_empty() {
                    continue;
                }
                if archived {
                    if std::mem::take(&mut list_loading) {
                        list = list.child(div().px(crate::theme::SP_2).pt(crate::theme::SP_3)
                            .child(list_loading_indicator(theme)));
                        item_index += 1;
                    }
                }
                if bottom_section && !bottom_spacer_inserted {
                    list = list.child(div().flex_1().flex_shrink_0());
                    item_index += 1;
                    bottom_spacer_inserted = true;
                    if archived && reveal_archive {
                        self.sidebar_scroll.scroll_to_top_of_item(item_index);
                    }
                }
                let group = workspaces::sidebar_group(name);
                let visible = self.sidebar_section_visible(name);
                let open_section = visible && self.section_open(name);
                let fold = folds.entry(name.clone()).or_insert(SidebarFold {
                    open: open_section, started: now, from: if open_section { 1. } else { 0. },
                });
                if fold.open != open_section {
                    *fold = SidebarFold { open: open_section, started: now, from: fold.progress(now).0 };
                }
                if !animate || reveal || reveal_archive {
                    fold.from = if fold.open { 1. } else { 0. };
                }
                let (portion, moving) = fold.progress(now);
                let moving = animate && moving && fold.from != if fold.open { 1. } else { 0. };
                if !visible && !moving {
                    continue;
                }
                if group == Some(name.as_str()) {
                    let summary = group_summaries[name.as_str()];
                    item_index += 1;
                    list = list.child(self.sidebar_group_header(name.clone(), label.clone(), (summary.0, summary.1, unread.groups.get(name).copied().unwrap_or(0)), selected_workspace, index.project_pins.contains(name), theme, cx));
                    continue;
                }
                let remote = self.remotes.iter().find(|remote| &remote.section() == name);
                let is_remote = remote.is_some();
                let count = keys.iter().filter(|key| !parents.contains_key(*key)).count();
                if count == 0 && !is_remote && !archived {
                    continue;
                }
                let toggle_section = name.clone();
                let menu_section = name.clone();
                if visible && self.sidebar_section_heading(name, open_section) {
                    item_index += 1;
                    list = list.child(
                        workspaces::disclosure_header(
                            SharedString::from(format!("section-{name}")), theme, self.keyboard_navigation, cx,
                            move |this| this.toggle_sidebar_section(&toggle_section),
                        )
                            .debug_selector(|| format!("section-{name}"))
                            .flex().justify_between().gap_1()
                            .px(crate::theme::SP_2)
                            .when(group.is_some(), |header| header.ml(crate::theme::SP_3))
                            .when(group.is_none(), |header| header.mt_1())
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .items_center()
                            .child(disclosure_icon(open_section, theme))
                            .child(crate::theme::single_line(remote.map_or_else(|| {
                                let caption = Sidebar::section_label(name);
                                if label != caption {
                                    label.clone()
                                } else {
                                    self.label(caption).to_owned()
                                }
                            }, |remote| remote.remote.name.clone())).flex_1())
                            .when(std::mem::take(&mut list_loading), |header| {
                                header.child(list_loading_indicator(theme))
                            })
                            .when_some(remote, |header, remote| header.child(div().flex_shrink_0().whitespace_nowrap()
                                .child(remote.connection_label())))
                            .when(!open_section && Self::section_has_pending(keys, parents, statuses), |header| {
                                header.child(workspaces::attention_dot(name, theme))
                            })
                            .when(!open_section, |header| header.children(
                                crate::ui::unread_badge(unread.sections.get(name).copied().unwrap_or(0), theme)
                            ))
                            .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                root.open_section_read_menu(Some(&menu_section), event.position);
                                cx.notify();
                            }))
                            .when(count > 0, |header| header.child(
                                workspaces::sidebar_count(count, theme)
                                    .debug_selector(|| format!("section-count-{name}-{count}"))
                            )),
                    );
                }
                let rows = self.expanded_section_rows(keys, parents, children, statuses, open_section || moving);
                for (_, key, depth, kid_count, open) in &rows {
                    let selected = selected_key.as_ref() == Some(key);
                    if selected && reveal && !reveal_archive {
                        self.sidebar_scroll.scroll_to_item(item_index);
                    }
                    item_index += 1;
                    let status = self.sidebar_filter.switch_status(key).unwrap_or_else(|| statuses.get(key));
                    let subtitle = self.sidebar_thread_subtitle(self.active_switch_key(key), self.sidebar_session(self.active_switch_key(key)), status);
                    let row_height = row_heights[usize::from(!subtitle.is_empty())];
                    let spec = SidebarThreadRow {
                        key: key.clone(), depth: *depth, kid_count: *kid_count, open: *open,
                        unread_children: unread.children.get(key).copied().unwrap_or(0),
                        selected, archived, status, subtitle,
                    };
                    let indent = crate::theme::SP_3 * (1 + (*depth).min(3)) as f32;
                    let started = previous_rows.as_ref().map_or(now - crate::theme::MOTION_BASE, |rows| {
                        rows.get(key).copied().unwrap_or(now)
                    });
                    if open_section {
                        current_rows.insert(key.clone(), started);
                    }
                    let row_entrance = animate && !reveal && open_section && !moving
                        && now.saturating_duration_since(started) < crate::theme::MOTION_BASE;
                    let portion = if row_entrance {
                        SidebarFold { open: true, started, from: 0. }.progress(now).0
                    } else { portion };
                    list = list.child(Self::visible_sidebar_row(
                        cx, row_height, portion, moving || row_entrance, move |root, cx| {
                            root.render_sidebar_thread(&spec, theme, row_height, portion, cx)
                        },
                    ).ml(indent));

                }
            }
        }
        if !self.initial_list_pending() || !current_rows.is_empty() {
            *previous_rows = Some(current_rows);
        }
        if list_loading {
            list = list.child(div().px(crate::theme::SP_2).pt(crate::theme::SP_3)
                .child(list_loading_indicator(theme)));
        }
        sidebar
            .relative()
            .child(self.render_sidebar_toolbar(theme, cx))
            .child(list)
            .when(!after.is_empty(), |sidebar| {
                sidebar.child(
                    div()
                        .id("plugins-bottom-dock")
                        .flex_shrink_0()
                        .flex().flex_col().gap(crate::theme::SP_HALF)
                        .max_h(px(300.))
                        .overflow_y_scroll()
                        .track_scroll(&self.plugins.bottom_scroll)
                        .px(crate::theme::SP_2)
                        .py_1()
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .children(after.iter().map(|&block| self.render_sidebar_plugin_block(block, theme, cx))),
                )
            })
            .child(self.sidebar_footer(false, width, theme, cx))
            .child(div().id("sidebar-resize").debug_selector(|| "sidebar-resize".into())
                .absolute().top_0().bottom_0().right_0().w(px(5.))
                .cursor(gpui::CursorStyle::ResizeLeftRight)
                .hover(|edge| edge.bg(rgb(theme.line_strong)))
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                    if event.click_count == 2 {
                        root.sidebar_drag = None;
                        root.fill.sidebar.width = hisyocode_core::sidebar_layout::DEFAULT_WIDTH;
                        root.last_error = root.save_sidebar_width().err();
                    } else {
                        root.sidebar_drag = Some((event.position.x, width.round() as u32));
                    }
                    cx.notify();
                })))
            .into_any_element()
    }

    fn visible_sidebar_row(
        cx: &Context<Self>,
        height: gpui::Pixels,
        portion: f32,
        moving: bool,
        render: impl FnOnce(&Self, &mut Context<Self>) -> gpui::AnyElement + 'static,
    ) -> impl IntoElement + Styled {
        let root = cx.weak_entity();
        gpui::canvas(move |bounds, window, cx| {
            let natural = Bounds::new(bounds.origin, size(bounds.size.width, height));
            if !window.content_mask().bounds.intersects(&natural) {
                return None;
            }
            if moving {
                window.request_animation_frame();
            }
            if portion == 0. {
                return None;
            }
            let mask = (portion < 1.).then_some(gpui::ContentMask { bounds });
            let mut row = root.update(cx, |root, cx| render(root, cx)).ok()?;
            window.with_content_mask(mask.clone(), |window| row.prepaint_as_root(bounds.origin, size(
                gpui::AvailableSpace::Definite(bounds.size.width), gpui::AvailableSpace::MinContent,
            ), window, cx));
            Some((row, mask))
        }, |_, row, window, cx| {
            if let Some((mut row, mask)) = row {
                window.with_content_mask(mask, |window| row.paint(window, cx));
            }
        }).h(height * portion).flex_shrink_0()
    }

    fn sidebar_section_visible(&self, name: &str) -> bool {
        !(name.starts_with("workspace:") && self.workspaces.all_collapsed)
            && workspaces::sidebar_group(name).is_none_or(|group| group == name || self.sidebar_group_open(group))
    }

    fn sidebar_section_heading(&self, name: &str, open: bool) -> bool {
        let status = name.rsplit_once('/').map_or(name, |(_, status)| status);
        name.starts_with("workspace:") || status != "working" || self.fill.prefs.show_working || !open
    }

    fn sidebar_thread_subtitle(
        &self, key: &ThreadKey, session: Option<&Session>, status: RowStatus,
    ) -> String {
        let base = self.sidebar_thread_status_line(key, session, status);
        let labels = self.sidebar.store.threads.get(key).map_or_else(String::new, |meta| {
            meta.labels.iter().map(|label| format!("#{label}")).collect::<Vec<_>>().join(" ")
        });
        match (base.is_empty(), labels.is_empty()) {
            (_, true) => base,
            (true, false) => labels,
            (false, false) => format!("{base}  {labels}"),
        }
    }

    fn sidebar_thread_status_line(
        &self, key: &ThreadKey, session: Option<&Session>, status: RowStatus,
    ) -> String {
        if let Some(reason) = status.reason() {
            return reason;
        }
        let Some(session) = session else { return String::new() };
        if status == RowStatus::Running {
            if let Some(text) = session.turns.last().and_then(hisyocode_core::tool_view::turn_activity_status) {
                return text.to_owned();
            }
            if let Some(activity) = session_list::session_activity(session) {
                return activity.text;
            }
        }
        let Some(id) = session.model.model.as_deref().filter(|id| !id.trim().is_empty()) else {
            return String::new();
        };
        let provider = session_list::runtime_name(&session.agent);
        let remote = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':'))
            .and_then(|(remote, _)| self.remotes.iter().find(|panel| panel.remote.id == remote));
        let (catalog, location, configured) = if let Some(remote) = remote {
            (&remote.models, session.location.clone().unwrap_or_default(), None)
        } else {
            (&self.models, self.live.session_location(session), self.frame_data().defaults.provider(provider, &self.models).model)
        };
        let models = catalog.get(provider, &location).map(|list| list.models.as_slice()).unwrap_or_default();
        let current = models.iter().find(|model| model.matches_id(id));
        let differs = if let Some(default) = configured.as_deref().filter(|id| !id.trim().is_empty()) {
            id != default && !current.is_some_and(|model| model.matches_id(default))
        } else {
            models.iter().find(|model| model.is_default).is_some_and(|model| !model.matches_id(id))
        };
        if differs { catalog.display_name(provider, &location, id).to_owned() } else { String::new() }
    }

    fn render_sidebar_thread(&self, spec: &SidebarThreadRow, theme: Theme, height: gpui::Pixels, opacity: f32, cx: &mut Context<Self>) -> gpui::AnyElement {
        let SidebarThreadRow { key, depth, kid_count, unread_children, open, selected, archived,
            status, subtitle } = spec;
        let (selected, archived, status) = (*selected, *archived, self.sidebar_filter.switch_status(key).unwrap_or(*status));
        let session = self.sidebar_session(key);
        let active = session.map(|session| self.active_switch_session(session));
        let unread = self.unread.thread(key);
        let pinned = self.sidebar.store.threads.get(key).is_some_and(|meta| meta.pin.is_some());
        let title = session.map(|session| self.presented_title(session)).unwrap_or_else(|| {
            key.0.rsplit(':').next().unwrap_or(&key.0)
        }).to_owned();
        let drag_label = title.clone();
        let row_key = key.clone();
        let menu_key = key.clone();
        let marked = self.marked.contains(key);
        let rename_input = self.sidebar_rename_row(key, cx);
        let row_id = SharedString::from(format!("thread-{}", key.0));
        let row = div()
            .id(row_id.clone())
            .group(row_id.clone())
            .debug_selector(|| format!("thread-{}", key.0))
            .flex()
            .items_center()
            .gap_2()
            .h(height)
            .relative()
            .px(crate::theme::SP_2)
            .py(if subtitle.is_empty() { crate::theme::SP_HALF } else { crate::theme::SP_1 })
            .rounded(crate::theme::R_SM)
            .cursor_pointer()
            .border_1()
            .border_color(gpui::transparent_black())
            .transition_colors(crate::theme::MOTION_FAST, crate::theme::ease_out,
                |cx| !crate::theme::reduce_motion(cx))
            .when(selected || marked, |row| row.bg(rgb(theme.bg[2])))
            .when(marked && !selected, |row| row.border_color(rgb(theme.line_strong)))
            .when(selected && self.focus == Focus::List && self.keyboard_navigation && !self.list_stop_focused,
                |row| row.border_color(rgb(theme.ring)))
            .when(!selected, |row| row.hover(|style| style.bg(rgb(theme.bg[2]))))
            .when(*depth > 0, |row| row.child(
                div().absolute().top_0().bottom_0().left(-crate::theme::SP_2)
                    .w(px(1.)).bg(rgb(theme.line))
                    .debug_selector(|| format!("thread-guide-{}", key.0)),
            ))
            .text_color(rgb(theme.fg[0]))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_thread_row(&row_key, event, window, cx);
                cx.notify();
            }))
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                this.show_thread_context(menu_key.clone(), event.position);
                cx.notify();
            }));
        let trailing = match status {
            RowStatus::Running => {
                let shimmer = opacity == 1. && self.can_paint_over_main_view() && !crate::theme::reduce_motion(cx);
                let elapsed = active.and_then(session_list::active_turn_start).map(|at| {
                    live_duration::label_with_highlight(
                        self.visible_live_durations().filter(|_| opacity == 1.), at, live_duration::Format::Clock,
                        Some((theme.fg[1], theme.fg[0])),
                    )
                });
                let label = elapsed.unwrap_or_else(|| {
                    self.turn_spinner.as_ref().filter(|_| shimmer).map_or_else(
                        || crate::theme::single_line(status.label()),
                        |spinner| spinner.sidebar_shimmer(key.0.clone(), status.label(), theme.fg[1], theme.fg[0]),
                    )
                });
                Some(div().id("status-badge").tooltip(crate::theme::tooltip(status.label()))
                    .child(label).into_any_element())
            }
            RowStatus::Attention(_) => Some(session_list::sidebar_attention(status, theme).into_any_element()),
            RowStatus::Completed => active.and_then(session_list::sidebar_completed_at).map(|at|
                crate::theme::single_line(hisyocode_core::session::relative_time(at, self.sidebar.now_ms))
                    .text_color(rgb(theme.fg[2]))
                    .debug_selector(|| format!("thread-completed-{}", key.0))
                    .into_any_element()),
        };
        let toggle = (*kid_count > 0).then(|| {
            let toggle_key = key.clone();
            let next = !*open;
            div()
                    .id(SharedString::from(format!("children-{}", key.0)))
                    .tooltip(crate::theme::tooltip(if *open { "子スレッドを閉じる" } else { "子スレッドを開く" }))
                    .flex().items_center().flex_shrink_0().gap_1().px_1()
                    .h(px(24.)).rounded(crate::theme::R_SM)
                    .cursor_pointer().text_color(rgb(theme.fg[1]))
                    .hover(|style| style.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0])))
                    .child(disclosure_icon(*open, theme))
                    .when(!*open, |toggle| toggle.children(crate::ui::unread_badge(*unread_children, theme)))
                    .child(div().px_1().rounded_full().bg(rgb(theme.bg[2]))
                        .text_size(crate::theme::TEXT_MICRO).child(kid_count.to_string()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_children.insert(toggle_key.clone(), next);
                        cx.notify();
                    }))
        });
        let mut row = row.child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(div().flex().items_center().gap(crate::theme::SP_1).min_w_0()
                    .child(div().size(crate::theme::SP_1_5).flex_shrink_0()
                        .when(unread, |slot| slot.child(crate::theme::dot(theme.accent)
                            .debug_selector(|| format!("thread-unread-{}", key.0)))))
                    .child(div().size(px(14.)).flex_shrink_0()
                        .debug_selector(|| format!("thread-provider-logo-{}", key.0))
                        .children(self.sidebar_filter.switch_provider(key)
                            .or_else(|| session.map(|session| session.agent.runtime_name()))
                            .and_then(|provider| crate::ui::provider_logo(provider, px(14.)))))
                    .child(match rename_input {
                        Some(input) => input,
                        None => crate::theme::single_line(title.clone()).flex_1()
                            .id(SharedString::from(format!("thread-title-{}", key.0)))
                            .tooltip(crate::theme::tooltip(title))
                            .debug_selector(|| format!("thread-title-{}", key.0))
                            .text_size(crate::theme::TEXT_SM)
                            .font_weight(if unread { gpui::FontWeight::SEMIBOLD }
                                else if selected { gpui::FontWeight::MEDIUM }
                                else { gpui::FontWeight::NORMAL })
                            .into_any_element(),
                    })
                    .when(pinned, |line| line.child(div().id("thread-pinned").flex_shrink_0()
                        .debug_selector(|| format!("thread-pinned-{}", key.0))
                        .tooltip(crate::theme::tooltip("ピン留め"))
                        .child(crate::ui::favorite_icon(true, px(12.), theme.warn))))
                    .children(toggle)
                    .when_some(trailing, |line, trailing| line.child(div().flex_shrink_0().whitespace_nowrap()
                        .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[1])).child(trailing))))
                .when(!subtitle.is_empty(), |column| column.child(crate::theme::single_line(subtitle.clone())
                    .ml(px(14.) + crate::theme::SP_1_5 + crate::theme::SP_1 * 2.)
                    .debug_selector(|| format!("thread-subtitle-{}", key.0))
                    .text_size(crate::theme::TEXT_MICRO)
                    .text_color(rgb(theme.fg[1])))),
        );
        if archived {
            row = row.child(
                div().flex().items_center().gap_1().flex_shrink_0()
                    .children([
                        ("thread.unarchive", Icon::ArrowUp, "アーカイブ解除"),
                        ("thread.delete", Icon::EyeOff, "一覧から外す"),
                    ].into_iter().map(|(command, glyph, label)| {
                        let key = key.clone();
                        crate::ui::reveal_on_hover(
                            icon_button(command, glyph, label, ButtonVariant::Ghost, false, true, theme),
                            row_id.clone(), theme,
                        )
                            .size(px(22.))
                            .debug_selector(|| format!("{command}-{}", key.0))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.last_error = this.run_thread_menu_action(&key, command).err();
                                cx.notify();
                            }))
                    })),
            );
        }
        if *depth == 0 && !archived && !key.0.starts_with('@') {
            let item = sidebar_reorder::SidebarItem::Thread(key.clone());
            row = sidebar_reorder::reorder_target(
                sidebar_reorder::drag_handle(row, item.clone(), drag_label, theme).cursor_pointer(),
                item, theme, cx,
            );
        }
        row.w_full().opacity(opacity).into_any_element()
    }

    /// 畳んだサイドバー。文字を詰め込まず、頭文字の小さな札と状態の帯だけを並べる。
    fn render_rail(
        &self,
        index: &SidebarIndex,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let selected_key = self.displayed_key();
        let mut top_rail_plugins = Vec::new();
        let mut bottom_rail_plugins = Vec::new();
        let mut plugins = &mut top_rail_plugins;
        for block in self.sidebar_blocks() {
            if block == SidebarBlock::Workspaces {
                plugins = &mut bottom_rail_plugins;
            } else {
                plugins.extend(self.render_plugins_rail_items(block, cx));
            }
        }
        let top_rail_count = top_rail_plugins.len();
        let mut rail = div()
            .id("sidebar-rail-list")
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .py(crate::theme::SP_2)
            .child(div().flex().flex_col().items_center()
                .child(dispatch_icon_button(cx, "sidebar.toggle", Icon::ChevronRight, self.label("サイドバーを開く"), "sidebar.toggle", theme))
                .children(crate::ui::unread_badge(index.unread(&self.unread).total
                    + self.unread.hermes_total + self.unread.web_total, theme)))
            .child(
                dispatch_icon_button(cx, "new-thread", Icon::Plus, self.label("新規スレッド"), "thread.new", theme)
                    .size(crate::theme::CONTROL_H)
                    .mb(crate::theme::SP_2),
            )
            .child(dispatch_icon_button(cx, "rail-import-terminal", Icon::Terminal,
                terminal_history_ui::LABEL, terminal_history_ui::COMMAND, theme)
                .size(crate::theme::CONTROL_H));
        rail = rail.children(top_rail_plugins).when(self.initial_list_pending(), |rail| {
            rail.child(div().id("rail-loading").p_1().child(list_loading_dot(theme))
                .tooltip(crate::theme::tooltip("読み込み中…")))
        });
        let reveal = self.reveal_sidebar_selection.replace(false);
        let mut item_index = 2 + usize::from(self.initial_list_pending()) + top_rail_count;
        let (sections, parents, children) = index.view();
        for (name, _, keys) in sections {
            for (_, key, _, _, _) in self.section_rows(name, keys, parents, children, &index.statuses) {
                let key = &key;
                let selected = selected_key.as_ref() == Some(key);
                if selected && reveal {
                    self.sidebar_scroll.scroll_to_item(item_index);
                }
                item_index += 1;
                let tone = index.statuses.get(key).tone();
                let key = key.clone();
                rail = rail.child(Self::visible_sidebar_row(cx, crate::theme::SP_8, 1., false, move |root, cx| {
                    let initial = root.sidebar_session(&key).map(|session| root.presented_title(session)).unwrap_or_else(|| {
                        key.0.rsplit(':').next().unwrap_or(&key.0)
                    }).chars().take(1).collect::<String>();
                    let row_key = key.clone();
                    let menu_key = key.clone();
                    let mut tile = div()
                        .id(SharedString::from(format!("rail-{}", key.0)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(crate::theme::SP_8)
                        .h(crate::theme::SP_8)
                        .rounded(crate::theme::R_MD)
                        .bg(rgb(if selected { theme.bg[2] } else { theme.card }))
                        .text_size(crate::theme::TEXT_XS)
                        .child(SharedString::from(initial))
                        .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.show_thread_context(menu_key.clone(), event.position);
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.select_key(&row_key);
                            cx.notify();
                        }));
                    tile = tile.relative()
                        .child(crate::theme::dot(theme.status_bar(tone)).absolute().top(px(3.)).right(px(3.)))
                        .when(root.unread.thread(&key), |tile| tile
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(crate::theme::dot(theme.accent).absolute().top(px(3.)).left(px(3.))));
                    tile.into_any_element()
                }).w(crate::theme::SP_8));

            }
        }
        div().id("sidebar").flex().flex_col().flex_shrink_0()
            .w(crate::theme::SP_12).h_full().bg(rgb(theme.bg[0]))
            .border_r_1().border_color(rgb(theme.line)).text_color(rgb(theme.fg[0]))
            .child(rail)
            .when(!bottom_rail_plugins.is_empty(), |box_| {
                box_.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .py(crate::theme::SP_2)
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .children(bottom_rail_plugins),
                )
            })
            .child(self.sidebar_footer(true, 0., theme, cx))
    }


    pub fn current_project(&self) -> String {
        if self.new_thread.open {
            return project_label_path(&self.new_thread.cwd);
        }
        if let Some((remote, thread)) = self.selected_remote() {
            return remote.session(thread).map(threads::project_label).unwrap_or_default();
        }
        if let Some(session) = self.list.selected_session() {
            return threads::project_label(session);
        }
        String::new()
    }

    pub fn provider_ids(&self) -> Vec<String> {
        let ids: Vec<String> = self
            .live
            .providers
            .iter()
            .map(|row| row.id.0.clone())
            .collect();
        if ids.is_empty() {
            vec![
                "codex".into(),
                "claude".into(),
                "opencode".into(),
                "agy".into(),
                "grok".into(),
            ]
        } else {
            ids
        }
    }

    pub fn toggle_provider(&mut self, id: &str) {
        let project = self.current_project();
        if project.is_empty() || project == "その他" && self.list.selected_session().is_none() {
            return;
        }
        let on = !self.providers.is_enabled(&project, id);
        self.providers.set(&project, id, on);
        if let Some(dir) = self.providers_dir.clone() {
            let id = id.to_owned();
            if let Err(error) = self.save_state_file("preferences.project-providers.save", move || {
                use hisyocode_core::settings_catalog;
                settings_catalog::update(|| settings_catalog::set_project_provider(&dir, &project, &id, on))
            }) {
                hisyocode_core::dlog::err("preferences.project-providers.save", &error);
            }
        }
    }

    fn toggle_feature(&mut self, which: &str) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let cwd = if which == "compact" {
            self.settings_project_path().or_else(|| self.active_cwd())
        } else {
            self.active_cwd()
        };
        let which = which.to_owned();
        self.save_state_file("preferences.feature.save", move || {
            hisyocode_core::settings_catalog::update(|| {
                hisyocode_core::settings_layers::toggle(&home, cwd.as_deref(), &which).map(|_| ())
            })
        })
    }

    pub(crate) fn settings_cwd(&self) -> Option<&std::path::Path> {
        if self.new_thread.open {
            let cwd = self.new_thread.cwd.trim();
            return (!cwd.is_empty()).then(|| std::path::Path::new(cwd));
        }
        if let Some((remote, thread)) = self.selected_remote() {
            return remote.session(thread)?.cwd.as_deref().filter(|cwd| !cwd.as_os_str().is_empty());
        }
        self.list.selected_session()?.cwd.as_deref().filter(|cwd| !cwd.as_os_str().is_empty())
    }

    pub(crate) fn settings_project_path(&self) -> Option<std::path::PathBuf> {
        let _span = ui_diagnostics::span("wsl.path.settings");
        let path = self.settings_cwd()?;
        if self.composer_remote().is_some() {
            return None;
        }
        Self::local_settings_path(path, &self.composer_location())
    }

    fn local_settings_path(path: &std::path::Path, location: &Location) -> Option<std::path::PathBuf> {
        if cfg!(windows) {
            if let Location::Wsl { distro } = location {
                let raw = path.to_string_lossy();
                if raw.starts_with('/') && !raw.starts_with("//") {
                    return hisyocode_core::agent::location::windows_view(&raw, distro)
                        .ok().map(Into::into);
                }
            }
        }
        Some(path.to_path_buf())
    }

    pub fn active_cwd(&self) -> Option<std::path::PathBuf> {
        let raw = if self.new_thread.open {
            Some(self.new_thread.cwd.trim().to_string())
        } else if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            None
        } else if let Some(session) = self.list.selected_session() {
            session.cwd.as_ref().map(|path| path.display().to_string())
        } else if !self.live.cwd.trim().is_empty() {
            Some(self.live.cwd.trim().to_string())
        } else {
            None
        };
        raw.filter(|value| !value.is_empty()).map(std::path::PathBuf::from)
    }

    pub fn feature_chip_labels(&self) -> Vec<String> {
        let resolved = hisyocode_core::settings_layers::resolve(self.active_cwd().as_deref());
        vec![
            resolved.auto_worktree.label("自動 worktree"),
            resolved.auto_title.label("自動タイトル"),
            resolved.auto_pr_link.label("自動 PR リンク"),
            resolved.suggest_prompts.label("次の提案"),
            resolved.auto_settle.label("自動完了"),
            resolved.auto_compact.label("自動圧縮"),
            resolved.auto_archive.label("自動アーカイブ"),
        ]
    }

    pub fn usage_banner(&self) -> Option<&'static str> {
        (self.list.selected_session().is_some_and(usage_limited)
            || self.history_stubs().is_some_and(|stubs| stubs.values().any(|turn| turn.usage_limited)))
            .then_some("要対応 · 利用上限")
    }

    pub(crate) fn frame_data(&self) -> &refresh::FrameData {
        &self.refresh.frame
    }

    pub fn resolved_features(&self) -> hisyocode_core::extra::Features {
        if self.desktop_services {
            return self.refresh.frame.features.clone();
        }
        let mut features = hisyocode_core::extra::get();
        hisyocode_core::settings_layers::resolve(self.active_cwd().as_deref()).apply_to(&mut features);
        features
    }

    pub(crate) fn palette_query(&self) -> String {
        self.palette.query.trim().to_string()
    }

    pub(crate) fn require_cwd(&self) -> Result<std::path::PathBuf, String> {
        self.active_cwd()
            .filter(|path| path.is_dir())
            .ok_or_else(|| "フォルダがありません".to_string())
    }

    fn open_file_from_palette(&mut self) -> Result<(), String> {
        let raw = self.palette_query();
        if raw.is_empty() {
            return Err("パスを入力してください".into());
        }
        let path = std::path::Path::new(&raw);
        if self.palette.open && self.palette.argument.is_some_and(|(id, _)| id == "file.open") {
            return self.load_file_view_from_palette(path);
        }
        self.load_file_view(path)?;
        self.palette.close();
        Ok(())
    }

    fn set_model_price(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        self.manual_command("preferences.models.price", move || {
            let mut parts = query.split_whitespace();
            let model = parts.next().unwrap_or("");
            let input = parts.next().unwrap_or("");
            let output = parts.next().unwrap_or("");
            let cache_read = parts.next();
            let cache_write = parts.next();
            model_prefs::set_price(&hisyocode_core::sys::home_dir(), model, input, output, cache_read, cache_write)
        }, |root, _| {
            root.settings.data_generation += 1;
            root.palette.close();
            Ok(())
        })
    }

    fn clear_model_price(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        self.manual_command("preferences.models.clear-price", move || {
            model_prefs::clear_price(&hisyocode_core::sys::home_dir(), &query)
        }, |root, _| {
            root.settings.data_generation += 1;
            root.palette.close();
            Ok(())
        })
    }

    pub(crate) fn set_model_visibility(&mut self, model: &str, visible: bool) -> Result<(), String> {
        let model = model.to_owned();
        self.manual_command("preferences.models.visibility", move || {
            let home = hisyocode_core::sys::home_dir();
            if visible { model_prefs::show(&home, &model) } else { model_prefs::hide(&home, &model) }
        }, |root, prefs| {
            root.settings.data_generation += 1;
            if root.composer.model.as_deref().is_some_and(|current| prefs.is_hidden(current)) {
                root.composer.set_model(None);
            }
            Ok(())
        })
    }

    pub(crate) fn set_group_model_visibility(
        &mut self, targets: &[model_prefs::FavoriteModel], visible: bool,
    ) -> Result<(), String> {
        let targets = targets.to_vec();
        self.manual_command("preferences.models.group-visibility", move || {
            model_prefs::set_group_visibility(&hisyocode_core::sys::home_dir(), &targets, visible)
        }, |root, prefs| {
            root.settings.data_generation += 1;
            if let Some((model, provider)) = root.current_model().zip(root.composer_provider()) {
                if prefs.is_catalog_model_hidden(model, |id| root.scoped_model(&provider, id)) {
                    root.composer.set_model(None);
                }
            }
            Ok(())
        })
    }

    fn hide_model(&mut self) -> Result<(), String> {
        self.set_model_visibility(&self.palette_query(), false)?;
        self.palette.close();
        Ok(())
    }

    fn show_model(&mut self) -> Result<(), String> {
        self.set_model_visibility(&self.palette_query(), true)?;
        self.palette.close();
        Ok(())
    }

    fn clone_repo(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        let (url, dest) = match query.split_once(char::is_whitespace) {
            Some((url, dest)) => (url.to_string(), dest.trim().to_string()),
            None => (query, String::new()),
        };
        if url.is_empty() {
            return Err("URLを入力してください".into());
        }
        let cwd = self.active_cwd();
        self.manual_command("git.clone", move || {
            let dest = if dest.is_empty() {
                let name = url.trim_end_matches('/').trim_end_matches(".git")
                    .rsplit('/').next().unwrap_or("repo");
                let base = hisyocode_core::plugins::load_config(&hisyocode_core::sys::home_dir())
                    .clone_path.filter(|value| !value.trim().is_empty()).map(std::path::PathBuf::from)
                    .or(cwd).ok_or("複製先を入力してください")?;
                base.join(name)
            } else {
                std::path::PathBuf::from(dest)
            };
            hisyocode_core::git_ops::clone(&url, &dest)
        }, |root, path| {
            root.open_fresh_local_folder(path.display().to_string())?;
            root.report_repo(format!("複製しました: {}", path.display()));
            root.palette.close();
            Ok(())
        })
    }

    /// clone / 新規作成 / push の結果。新規スレッドのシートの中と、結果の行の両方に出す。
    fn report_repo(&mut self, text: String) {
        self.fill.note(text.clone());
        self.repo_message = Some(text);
    }

    fn init_repo(&mut self) -> Result<(), String> {
        let raw = self.palette_query();
        let path = if raw.is_empty() { self.require_cwd()? } else { raw.into() };
        self.manual_command("git.init", move || hisyocode_core::git_ops::init(&path), |root, path| {
            root.open_fresh_local_folder(path.display().to_string())?;
            root.report_repo(format!("リポジトリを作りました: {}", path.display()));
            root.palette.close();
            Ok(())
        })
    }

    fn publish_repo(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let url = self.palette_query();
        self.manual_command("git.publish", move || hisyocode_core::git_ops::publish(&cwd, &url), |root, out| {
            root.report_repo(if out.is_empty() { "公開しました".into() } else { out });
            root.palette.close();
            Ok(())
        })
    }

    fn add_project_repo(&mut self) -> Result<(), String> {
        let cwd = self.project_repo_config_path().ok_or("フォルダがありません")?;
        let query = self.palette_query();
        self.save_state_file("preferences.repos.add", move || hisyocode_core::project_repos::add_root(&cwd, &query).map(|_| ()))?;
        self.refresh.frame.repo_roots = None;
        self.palette.close();
        Ok(())
    }

    fn remove_project_repo(&mut self) -> Result<(), String> {
        let cwd = self.project_repo_config_path().ok_or("フォルダがありません")?;
        let query = self.palette_query();
        self.save_state_file("preferences.repos.remove", move || hisyocode_core::project_repos::remove_root(&cwd, &query).map(|_| ()))?;
        self.refresh.frame.repo_roots = None;
        self.palette.close();
        Ok(())
    }

    fn add_project_exclude(&mut self) -> Result<(), String> {
        let cwd = self.project_repo_config_path().ok_or("フォルダがありません")?;
        let query = self.palette_query();
        self.save_state_file("preferences.repos.exclude", move || hisyocode_core::project_repos::add_exclude(&cwd, &query).map(|_| ()))?;
        self.refresh.frame.repo_roots = None;
        self.palette.close();
        Ok(())
    }

    pub fn project_repo_lines(&self) -> Vec<String> {
        let Some(cwd) = self.project_repo_config_path() else {
            return Vec::new();
        };
        repo_lines(&cwd)
    }

    fn diff_comment_cwd(&self) -> Result<std::path::PathBuf, String> {
        let project = self.terminal_project()?;
        hisyocode_core::project_files::filesystem_root(&project)
    }

    fn cached_diff_comments(&self) -> &[hisyocode_core::diff_comments::DiffComment] {
        let frame = self.frame_data();
        if self.diff_comment_cwd().ok().as_ref() == frame.comment_cwd.as_ref() {
            &frame.comments
        } else {
            &[]
        }
    }

    fn update_diff_comments(
        &mut self, name: &'static str, cwd: std::path::PathBuf,
        update: impl FnOnce(&std::path::Path, &std::path::Path) -> Result<(), String> + Send + 'static,
        notice: Option<String>,
    ) -> Result<(), String> {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.serial_command(name, move || {
            update(&home, &cwd)?;
            let comments = hisyocode_core::diff_comments::list(&home, &cwd);
            Ok((cwd, comments))
        }, move |root, result| {
            let (cwd, comments) = result?;
            root.project_git.comments_revision += 1;
            root.settings.data_generation += 1;
            if root.diff_comment_cwd().as_ref() == Ok(&cwd) {
                root.refresh.frame.comment_cwd = Some(cwd);
                root.refresh.frame.comments = comments;
            }
            if let Some(notice) = notice {
                root.fill.note(notice);
            }
            Ok(())
        })
    }

    fn add_diff_comment(&mut self) -> Result<(), String> {
        use hisyocode_core::diff_comments;
        let raw = self.palette_query();
        let cwd = self.diff_comment_cwd()?;
        let (file, line, end, side, excerpt, body) = if let Some(target) = self.diff_comment_target() {
            if self.terminal_project().as_ref() != Ok(&target.project) {
                return Err("作業場所が変わりました".into());
            }
            (hisyocode_core::project_files::relative_label(&target.path), target.start_line,
                target.end_line, target.side, target.excerpt.clone(), raw)
        } else {
            let (spec, body) = raw.split_once(char::is_whitespace).ok_or("本文を入力してください")?;
            let (file, range) = spec.rsplit_once(':').ok_or("行番号を確認してください")?;
            let (line, end) = diff_comments::parse_line_range(range).map_err(|_| "行番号を確認してください")?;
            (file.to_owned(), line, end, None, None, body.trim().to_owned())
        };
        if body.trim().is_empty() {
            return Err("本文を入力してください".into());
        }
        if file.trim().is_empty() {
            return Err("ファイルを入力してください".into());
        }
        self.update_diff_comments("diff.comment.add", cwd, move |home, cwd| {
            diff_comments::add_range(home, cwd, &file, line, end, side, excerpt.as_deref(), &body).map(|_| ())
        }, None)?;
        self.clear_diff_comment_target();
        self.palette.close();
        Ok(())
    }

    fn delete_diff_comment(&mut self) -> Result<(), String> {
        let cwd = self.diff_comment_cwd()?;
        let id = self.palette_query();
        self.update_diff_comments("diff.comment.remove", cwd, move |home, cwd| {
            hisyocode_core::diff_comments::remove(home, cwd, &id)
        }, None)?;
        self.palette.close();
        Ok(())
    }

    fn clear_diff_comments(&mut self) -> Result<(), String> {
        let cwd = self.diff_comment_cwd()?;
        self.update_diff_comments("diff.comment.clear", cwd, |home, cwd| {
            hisyocode_core::diff_comments::clear(home, cwd).map(|_| ())
        }, None)?;
        self.palette.close();
        Ok(())
    }

    fn project_diff_comments(&self, cwd: &std::path::Path) -> Vec<hisyocode_core::diff_comments::DiffComment> {
        if self.desktop_services {
            self.cached_diff_comments().to_vec()
        } else {
            let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            hisyocode_core::diff_comments::list(&home, cwd)
        }
    }

    pub fn diff_comment_lines(&self) -> Vec<String> {
        let Ok(cwd) = self.diff_comment_cwd() else { return Vec::new() };
        self.project_diff_comments(&cwd).iter().map(|item| {
            format!("{} {} {}", item.id, hisyocode_core::diff_comments::location_label(item), item.body)
        }).collect()
    }

    fn diff_comment_batch(&self) -> Result<(DiffCommentBatch, String), String> {
        let cwd = self.diff_comment_cwd()?;
        let comments = self.project_diff_comments(&cwd);
        let prompt = hisyocode_core::diff_comments::format_batch_prompt(&comments).ok_or("コメントがありません")?;
        Ok((DiffCommentBatch { cwd, comments, started: Instant::now() }, prompt))
    }

    fn insert_diff_comments(&mut self) -> Result<(), String> {
        let (_, text) = self.diff_comment_batch()?;
        self.insert_diff_prompt(text, "コメントを入力欄へまとめました");
        Ok(())
    }

    fn insert_diff_prompt(&mut self, text: String, notice: &str) {
        let draft = if self.composer.draft.is_empty() {
            text
        } else {
            format!("{}\n\n{text}", self.composer.draft)
        };
        self.composer.set_draft(draft);
        self.reset_composer_input();
        self.palette.close();
        self.show_conversation();
        self.focus_composer();
        self.fill.note(notice);
    }

    fn send_diff_comments(&mut self) -> Result<(), String> {
        let (batch, text) = self.diff_comment_batch()?;
        self.send_diff_prompt(DiffPromptBatch::Comments(batch), text)
    }

    fn send_diff_prompt(&mut self, batch: DiffPromptBatch, text: String) -> Result<(), String> {
        if !self.new_thread.open && (self.displaying_web_plugin() || self.displaying_hermes()
            || self.showing_external_thread() || self.composer_answers_question())
        {
            return Err("この会話には送信できません".into());
        }
        batch.log_result("started");
        self.palette.close();
        if self.new_thread.open {
            return self.send_fresh_diff_prompt(batch, text);
        }
        let key = self.selected_key().ok_or("送信先がありません")?;
        if self.fresh_launch_waiting(&key) {
            return Err("この会話にはまだ送信できません".into());
        }
        if self.desktop_services {
            self.schedule_local_send(text, Vec::new(), false, Some(batch))
        } else {
            self.send_local_prompt(&text, &[], "composer_send", false)
                .inspect_err(|_| batch.log_result("failed"))?;
            self.complete_diff_prompt_send(batch)
        }
    }

    fn complete_diff_prompt_send(&mut self, batch: DiffPromptBatch) -> Result<(), String> {
        match batch {
            DiffPromptBatch::Comments(batch) => self.complete_diff_comment_send(batch),
            DiffPromptBatch::Review(batch) => { self.complete_diff_review_send(batch); Ok(()) }
            DiffPromptBatch::GithubFix(batch) => { self.complete_github_fix_send(batch); Ok(()) }
        }
    }

    fn complete_diff_comment_send(&mut self, batch: DiffCommentBatch) -> Result<(), String> {
        batch.log_result("sent");
        let DiffCommentBatch { cwd, comments, .. } = batch;
        let notice = format!("コメント {} 件を送信しました", comments.len());
        if self.refresh.frame.comment_cwd.as_ref() == Some(&cwd) {
            self.refresh.frame.comments.retain(|comment| !comments.contains(comment));
            self.project_git.comments_revision += 1;
        }
        self.update_diff_comments("diff.comment.sent", cwd, move |home, cwd| {
            hisyocode_core::diff_comments::remove_sent(home, cwd, &comments)
        }, Some(notice))
    }

    fn action_project(&self) -> Result<ProjectDirectory, String> {
        if self.composer_remote().is_some() { return Err("この PC のフォルダを選んでください".into()); }
        ProjectDirectory::new(&self.active_cwd().ok_or("フォルダがありません")?, self.composer_location())
    }

    fn ask_action_permission(&mut self, project: ProjectDirectory, start: Option<ActionStart>) {
        self.palette.close();
        self.pending_confirm = Some(PendingConfirm {
            command: "action.trust".into(),
            title: "このフォルダのアクションと予定を動かす？".into(),
            detail: project_actions::config_root(&project).unwrap_or_else(|_| project.cwd.clone()).display().to_string(),
            thread_keys: Vec::new(),
        });
        self.pending_action_project = Some((project, start));
    }

    fn record_action_permission(&mut self, allow: bool) -> Result<(), String> {
        let (project, start) = self.pending_action_project.take().ok_or("フォルダを選んでください")?;
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        project_actions::set_permission(&home, &project, allow)?;
        self.settings.data_generation += 1;
        match start.filter(|_| allow) {
            Some(ActionStart::Resident(id)) => self.launch_resident_action(&project, &id)?,
            Some(ActionStart::TerminalTab(id)) => self.start_terminal_action(project, &id)?,
            Some(ActionStart::TerminalPresets) => self.open_preset_tabs(project)?,
            None => {}
        }
        Ok(())
    }

    pub(crate) fn allow_project_actions(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        self.ask_action_permission(project, None);
        Ok(())
    }

    pub(crate) fn revoke_project_actions(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        self.save_state_file("preferences.action.permission", move || {
            project_actions::set_permission(&home, &project, false)
        })
    }

    fn add_project_action(&mut self) -> Result<(), String> {
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let query = self.palette_query();
        self.save_state_file("preferences.action.add", move || {
            let mut parts = query.split_whitespace();
            let label = parts.next().unwrap_or("");
            let program = parts.next().unwrap_or("");
            let args = parts.map(str::to_owned).collect();
            hisyocode_core::project_actions::add(&cwd, label, program, args).map(|_| ())
        })?;
        self.palette.close();
        Ok(())
    }

    fn run_project_action(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        let id = self.palette_query();
        self.manual_command("project.action.run", move || project_actions::run(&project, &id), |root, out| {
            root.fill.note(action_summary(&out));
            root.last_action = Some(out);
            root.palette.close();
            Ok(())
        })
    }

    fn stop_project_action(&mut self) -> Result<(), String> {
        let id = self.palette_query();
        let key = (self.settings_project_path(), id.clone());
        let mut child = self.running_actions.remove(&key)
            .or_else(|| self.running_actions.remove(&(None, id))).ok_or("アクションがありません")?;
        self.manual_command("project.action.stop", move || {
            let _ = child.kill();
            let _ = child.wait();
            Ok(())
        }, |root, ()| { root.palette.close(); Ok(()) })
    }

    fn remove_project_action(&mut self) -> Result<(), String> {
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let id = self.palette_query();
        self.save_state_file("preferences.action.remove", move || hisyocode_core::project_actions::remove(&cwd, &id).map(|_| ()))?;
        self.palette.close();
        Ok(())
    }

    fn report_pr(&mut self, text: String) -> Result<(), String> {
        self.fill.note(text.clone());
        self.last_pr = Some(text);
        self.palette.close();
        Ok(())
    }

    fn create_pull_request(&mut self) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let project = self.thread_project()?;
        let title = self.palette_query();
        let draft = self.composer.draft.clone();
        self.manual_command("gh.pr.create",
            move || hisyocode_core::pr_open::create_in(&project, &title, &draft, &Default::default()), Self::report_pr)
    }

    fn list_pr_stack(&mut self) -> Result<(), String> {
        let project = self.thread_project()?;
        self.manual_command("gh.pr.stack", move || {
            hisyocode_core::pr_open::list_stack_in(&project).map(|stacks| hisyocode_core::pr_open::format_stack(&stacks))
        }, Self::report_pr)
    }

    fn show_pr_status(&mut self) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let project = self.thread_project()?;
        self.manual_command("gh.pr.status",
            move || hisyocode_core::pr_open::status_in(&project, None).map(|status| status.summary()),
            Self::report_pr)
    }

    fn show_pr_logs(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.logs", move || hisyocode_core::pr_open::failed_logs(&cwd, None, 80), Self::report_pr)
    }

    fn rerun_pr_checks(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.rerun", move || hisyocode_core::pr_open::rerun_failed(&cwd, None), Self::report_pr)
    }

    fn watch_pr(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.watch", move || {
            let number = hisyocode_core::pr_open::status(&cwd, None)?.number;
            Ok((cwd, number))
        }, |root, key| {
            if root.pr_watches.contains_key(&key) {
                return Err("この PR は見張り中".into());
            }
            root.pr_watch_generation += 1;
            let (cwd, number) = key.clone();
            root.pr_watches.insert(key, refresh::WatchedPull::new(cwd, number, root.pr_watch_generation));
            root.report_pr(format!("PR #{number} を見張る"))
        })
    }

    fn unwatch_pr(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.unwatch", move || {
            let number = hisyocode_core::pr_open::status(&cwd, None)?.number;
            Ok((cwd, number))
        }, |root, key| {
            if root.pr_watches.remove(&key).is_none() {
                return Err("見張り中の PR がありません".into());
            }
            root.finish_review_comment(format!("PR #{} の見張りをやめました", key.1))
        })
    }

    fn list_review_threads(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.review.threads", move || {
            let status = hisyocode_core::pr_open::status(&cwd, None)?;
            let threads = hisyocode_core::pr_open::review_threads(&cwd, status.number)?;
            let text = if threads.is_empty() { "未解決の指摘がありません".into() } else {
                threads.iter().enumerate().map(|(i, thread)| {
                    let line = thread.line.map(|n| n.to_string()).unwrap_or_default();
                    let comment = thread.comments.last().map(|(author, body)| format!("@{author}: {body}")).unwrap_or_default();
                    format!("{}. {}:{line}\n{comment}", i + 1, thread.path)
                }).collect::<Vec<_>>().join("\n\n")
            };
            Ok((cwd, threads, text))
        }, |root, (cwd, threads, text)| {
            root.last_review_threads = threads;
            root.last_review_threads_cwd = Some(cwd);
            root.report_pr(text)
        })
    }

    fn review_thread_input(&self) -> Result<(usize, String), String> {
        let raw = self.palette_query();
        let (index, body) = raw.split_once(char::is_whitespace).ok_or_else(|| "指摘番号を入力".to_string())?;
        let index = index.parse::<usize>().map_err(|_| "その番号の指摘がありません".to_string())?;
        if index == 0 || index > self.last_review_threads.len() { return Err("その番号の指摘がありません".into()); }
        Ok((index - 1, body.trim().to_string()))
    }

    fn reply_review_thread(&mut self) -> Result<(), String> {
        let (index, body) = self.review_thread_input()?;
        if body.is_empty() { return Err("返信を入力してください".into()); }
        let cwd = self.review_threads_cwd()?;
        let id = self.last_review_threads[index].id.clone();
        self.manual_command("gh.review.reply", move || {
            if !cwd.is_dir() { return Err("先にレビュー指摘を表示してください".into()); }
            hisyocode_core::pr_open::reply_thread(&cwd, &id, &body)
        }, Self::finish_review_comment)
    }

    fn resolve_review_thread(&mut self) -> Result<(), String> {
        let index = self.palette_query().parse::<usize>().map_err(|_| "その番号の指摘がありません".to_string())?;
        if index == 0 || index > self.last_review_threads.len() { return Err("その番号の指摘がありません".into()); }
        let cwd = self.review_threads_cwd()?;
        let id = self.last_review_threads[index - 1].id.clone();
        self.manual_command("gh.review.resolve", move || {
            if !cwd.is_dir() { return Err("先にレビュー指摘を表示してください".into()); }
            hisyocode_core::pr_open::resolve_thread(&cwd, &id)
        }, Self::finish_review_comment)
    }

    fn finish_review_comment(&mut self, text: String) -> Result<(), String> {
        self.fill.note(text);
        self.palette.close();
        Ok(())
    }

    fn review_threads_cwd(&self) -> Result<std::path::PathBuf, String> {
        self.last_review_threads_cwd.clone().ok_or_else(|| "先にレビュー指摘を表示してください".into())
    }

    fn retitle_thread(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_owned())?;
        self.request_thread_title(&key)?;
        self.palette.close();
        Ok(())
    }

    fn rename_thread(&mut self) -> Result<(), String> {
        let title = self.palette_query();
        self.rename_selected(title)
    }

    fn rename_selected(&mut self, title: String) -> Result<(), String> {
        if title.trim().is_empty() {
            return Err("タイトルを入力してください".into());
        }
        if let Some((remote, thread)) = self.selected_remote() {
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_remote(move || {
                agent.set_name(&thread, &title)?;
                Ok(Box::new(|root| { root.palette.close(); Ok(()) }))
            });
        }
        let session = self.list.selected_session().ok_or_else(|| "未選択".to_string())?.clone();
        let key = hisyocode_core::threads::ThreadKey::of(&session);
        let now = self.sidebar.now_ms.max(1);
        let undo = self.sidebar.store.set_title(key, &title, now);
        self.sidebar.persist_title_change(undo);
        if let Some(thread_id) = self.live.find_thread(&session.id.0) {
            if let Err(err) = self.live.set_thread_name(&thread_id, &title) {
                // Codex 以外は公式の改名が無いので、ローカルの題だけ残す
                if !err.contains("Unsupported") && !err.contains("set_name") && !err.contains("unsupported") {
                    return Err(err);
                }
            }
        }
        if let Some(session) = self.list.selected_session_mut() {
            session.title = Some(title);
        }
        self.palette.close();
        Ok(())
    }

    fn set_title_instructions(&mut self) -> Result<(), String> {
        let instructions = self.palette_query();
        self.save_state_file("preferences.title.save", move || {
            hisyocode_core::titles::save_instructions(&hisyocode_core::sys::home_dir(), &instructions)
        })?;
        self.palette.close();
        Ok(())
    }

    fn set_branch_prefix(&mut self) -> Result<(), String> {
        let prefix = self.palette_query();
        self.save_state_file("preferences.branch.prefix", move || {
            hisyocode_core::generate::save_branch_prefix(&hisyocode_core::sys::home_dir(), &prefix)
        })?;
        self.palette.close();
        Ok(())
    }

    fn set_branch_instructions(&mut self) -> Result<(), String> {
        let instructions = self.palette_query();
        self.save_state_file("preferences.branch.instructions", move || {
            hisyocode_core::generate::save_branch_instructions(&hisyocode_core::sys::home_dir(), &instructions)
        })?;
        self.palette.close();
        Ok(())
    }

    fn login_git_host(&mut self) -> Result<(), String> {
        use hisyocode_core::githost;
        let named = githost::host_from_name(&self.palette_query());
        let cwd = self.active_cwd();
        self.start_login_worker(move || {
            let host = if let Some(named) = named {
                named
            } else if let Some(cwd) = &cwd {
                let remotes = githost::remotes(cwd)?;
                remotes.iter().find(|item| item.name == "origin")
                    .or_else(|| remotes.first())
                    .map(|item| item.host.clone())
                    .ok_or("リモートがありません")?
            } else {
                return Err("フォルダがありません".into());
            };
            let cmd = githost::login_cmd(&host)?;
            if !githost::login_available(&cmd) {
                let name = match host {
                    githost::GitHost::GitHub => "gh",
                    githost::GitHost::GitLab => "glab",
                    _ => cmd.program.rsplit('/').next().unwrap_or(cmd.program.as_str()),
                };
                return Err(format!("{name} がありません"));
            }
            let key = format!("git-login:{}", githost::host_label(&host));
            let launch = hisyocode_core::agent::location::LaunchSpec {
                program: cmd.program, args: cmd.args, cwd, env: Vec::new(),
            };
            Self::open_login_terminal(key, &cmd.label, launch, &[], true, true)
        })
    }

    fn review_pull_request(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let action = hisyocode_core::pr_open::ReviewAction::parse(&self.palette_query())?;
        let body = self.composer.draft.clone();
        self.manual_command("gh.pr.review", move || {
            if !hisyocode_core::pr_open::available() {
                return Err("gh がありません".into());
            }
            hisyocode_core::pr_open::review(&cwd, action, &body)
        }, Self::report_pr)
    }

    fn request_merge_pull_request(&mut self) -> Result<(), String> {
        let project = self.thread_project()?;
        let method = self.palette_query();
        self.manual_command("gh.pr.merge.prepare", move || {
            hisyocode_core::pr_open::status_in(&project, None).map(|status| (project, status))
        }, move |root, (project, view)| {
            root.pending_merge_project = Some(project);
            root.pending_confirm = Some(PendingConfirm {
                command: format!("merge:{method}:{}", view.head_sha),
                title: "PR をマージ".into(),
                detail: format!("PR #{}「{}」を {} へマージ\nHEAD {}", view.number, view.title, view.base_ref, &view.head_sha[..view.head_sha.len().min(7)]),
                thread_keys: Vec::new(),
            });
            root.palette.close();
            Ok(())
        })
    }

    pub fn confirm_pending(&mut self) -> Result<(), String> {
        let Some(pending) = self.pending_confirm.take() else {
            return Err("確認するものがありません".into());
        };
        let worktree = self.pending_child_worktree.take();
        if pending.command == project_git::DISCARD_CONFIRM { return self.confirm_diff_discard(); }
        if pending.command == "worktree.inspect" {
            return Ok(());
        }
        if pending.command == "worktree.remove" {
            let project = worktree.ok_or("worktree が見つかりません")?;
            let supervisor = self.live.supervisor_handle().ok_or("worktree を削除できません")?;
            return self.serial_command("worktree.remove", move || {
                if Self::child_worktree_in_use(&supervisor, &project) {
                    return Err("エージェントが作業中".into());
                }
                delegate::remove_child_worktree(&project)
            }, |root, result| {
                result?;
                root.fill.note("worktree を削除しました");
                Ok(())
            });
        }
        if pending.command == "action.trust" { return self.record_action_permission(true); }
        if pending.command == "resource.stop" { return self.confirm_resource_stop(); }
        if pending.command == "github.rerun" {
            return self.confirm_github_rerun();
        }
        if pending.command == github_panel::AUTO_MERGE_CONFIRM {
            return self.confirm_github_auto_merge();
        }
        if matches!(pending.command.as_str(), github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM) {
            return self.confirm_github_stack();
        }
        if pending.command == "github.merge" {
            return self.confirm_github_merge();
        }
        if pending.command == "thread.rollback" {
            let key = pending.thread_keys.first().ok_or("未選択")?;
            if self.displayed_key().as_ref() != Some(key) {
                self.select_key(key);
            }
            if self.displayed_key().as_ref() != Some(key) { return Err("スレッドが見つかりません".into()); }
            return self.rollback_thread();
        }
        if pending.command == "provider.account.delete" {
            self.focus = Focus::Settings;
            self.settings.focus_nav = true;
            return self.confirm_account_delete();
        }
        if pending.command == "storage.cleanup" {
            let plan = self.pending_storage_plan.take().ok_or("整理対象がありません")?;
            let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            return self.manual_command("storage.cleanup", move || {
                plan.execute(&home)
            }, |root, result| {
                root.storage_freed = Some(result.bytes);
                root.settings.data_generation = root.settings.data_generation.wrapping_add(1);
                root.fill.announce(format!("{} を整理しました", format_storage_bytes(result.bytes)));
                Ok(())
            });
        }
        if pending.command == "folder.remove" {
            self.sidebar.delete_many(&pending.thread_keys);
            return Ok(());
        }
        if let Some(value) = pending.command.strip_prefix("merge:") {
            let (method, expected_head) = value.split_once(':').ok_or_else(|| "マージ対象がありません".to_string())?;
            let project = self.pending_merge_project.take().ok_or("マージ対象がありません")?;
            let method = hisyocode_core::pr_open::MergeMethod::parse(method)?;
            let expected_head = expected_head.to_owned();
            let strip_ai = self.fill.prefs.strip_ai_coauthors;
            return self.manual_command("gh.pr.merge", move || {
                hisyocode_core::pr_open::merge_in(&project, method, &expected_head, strip_ai)
            }, Self::report_pr);
        }
        Err("確認するものがありません".into())
    }

    pub(crate) fn request_storage_cleanup(&mut self, plan: Arc<hisyocode_core::storage::CleanupPlan>) {
        if plan.items.is_empty() {
            self.fill.announce("整理するデータはありません");
            return;
        }
        let mut detail = plan.items.iter().map(|item| format!("{} · {}", item.label, format_storage_bytes(item.bytes))).collect::<Vec<_>>().join("\n");
        detail.push_str(&format!("\n\n合計 {} · {} 件", format_storage_bytes(plan.bytes), plan.items.len()));
        self.pending_confirm = Some(PendingConfirm {
            command: "storage.cleanup".into(),
            title: format!("{}のストレージを整理", plan.location_label()),
            detail,
            thread_keys: Vec::new(),
        });
        self.pending_storage_plan = Some(plan);
    }

    fn reset_tool_expansion_for_thread(&mut self) {
        let thread = self.displayed_key();
        if thread != self.tool_expansion_thread {
            self.tool_expansion_thread = thread;
            self.message_jump = None;
            self.thread_actions_open = false;
            self.close_thread_info();
            self.thread_info_chip_open = false;
            self.context_gauge_hovered = false;
            self.expanded_tools.clear();
            self.expanded_reasoning.clear();
        }
    }

    pub(crate) fn set_transcript_detail(&mut self, mode: TranscriptDetail) -> Result<(), String> {
        if self.fill.prefs.transcript_detail != mode {
            self.fill.prefs.transcript_detail = mode;
            self.reset_transcript_expansions();
            self.save_ui_preferences()?;
        }
        Ok(())
    }

    fn reset_transcript_expansions(&mut self) {
        self.reset_tool_expansion_for_thread();
        self.work_logs.clear();
        self.expanded_tools.clear();
        self.expanded_reasoning.clear();
        self.detail_follow.keep_offset();
    }

    fn jump_to_message(&mut self, backwards: bool) {
        use session_list::TranscriptRow;
        let Some(thread) = self.displayed_key() else { return };
        let Some(session) = self.transcript_session() else { return };
        let Some((_, rows)) = self.presented_transcript.as_ref().filter(|(key, _)| *key == thread) else { return };
        let previous = self.message_jump.as_ref().filter(|jump| jump.thread == thread);
        if previous.is_some_and(|jump| matches!(jump.target, TranscriptRow::History(_))) {
            return;
        }
        let previous_index = previous.and_then(|jump| rows.iter().position(|row| *row == jump.target));
        let (at_bottom, visible_index) = if self.detail_list_key.as_ref() == Some(&thread) {
            let top = self.detail_list.logical_scroll_top().item_ix;
            // The list has a header at index zero and a bottom sentinel after the rows.
            (top >= self.detail_list.item_count(), top.checked_sub(1))
        } else {
            let offset = self.detail_scroll.offset().y;
            let visible = self.detail_row_tops.partition_point(|&top| top <= -offset);
            (offset + self.detail_scroll.max_offset().height <= px(1.), visible.checked_sub(1))
        };
        let origin = previous_index.or_else(|| if at_bottom { Some(rows.len()) } else { visible_index });
        let target = if backwards {
            rows[..origin.unwrap_or(0).min(rows.len())].iter().rfind(|row| row.is_navigation_anchor(session))
        } else {
            let start = origin.map_or(0, |index| index + 1);
            rows[start.min(rows.len())..].iter().find(|row| row.is_navigation_anchor(session))
        };
        if let Some(target) = target {
            self.message_jump = Some(MessageJump { thread, target: target.clone(), backwards, needs_reveal: true });
            self.detail_follow.keep_offset();
        } else if !backwards {
            self.follow_latest_message();
        }
    }

    fn follow_latest_message(&mut self) {
        self.message_jump = None;
        self.detail_follow.keep_offset.set(false);
        if self.detail_list_key.is_some() {
            self.detail_list.scroll_to(gpui::ListOffset { item_ix: self.detail_list.item_count(), offset_in_item: px(0.) });
        } else {
            self.detail_scroll.scroll_to_bottom();
        }
    }

    fn resolve_message_jump(&mut self, rows: &[session_list::TranscriptRow]) -> Option<usize> {
        use session_list::TranscriptRow;
        let jump = self.message_jump.as_ref()?;
        let session = self.transcript_session()?;
        let target = match jump.target {
            TranscriptRow::History(turn) if !rows.contains(&jump.target) => {
                let candidates = rows.iter().enumerate().filter(|(_, row)| row.is_navigation_anchor(session));
                if jump.backwards {
                    candidates.rev().find(|(_, row)| row.turn_pos() <= turn)
                } else {
                    candidates.into_iter().find(|(_, row)| row.turn_pos() >= turn)
                }
            }
            _ => rows.iter().enumerate().find(|(_, row)| **row == jump.target),
        };
        let Some((index, row)) = target else {
            self.message_jump = None;
            return None;
        };
        let jump = self.message_jump.as_mut().unwrap();
        let needs_reveal = std::mem::take(&mut jump.needs_reveal) || jump.target != *row;
        jump.target = row.clone();
        needs_reveal.then_some(index)
    }

    pub fn toggle_tool(&mut self, turn: u32, item_index: usize) {
        self.reset_tool_expansion_for_thread();
        let key = (turn, item_index);
        if !self.expanded_tools.remove(&key) {
            self.expanded_tools.insert(key);
        }
        self.detail_follow.keep_offset();
    }

    fn selected_work_logs(&self) -> Option<&session_list::WorkLogs> {
        self.work_logs.get(&self.displayed_key()?)
    }

    pub(crate) fn toggle_work_log(&mut self, key: session_list::WorkLogKey, open: bool) {
        self.reset_tool_expansion_for_thread();
        let Some(thread) = self.displayed_key() else { return };
        let last_block = |rows: &[session_list::TranscriptRow]| {
            matches!(rows.last(), Some(session_list::TranscriptRow::WorkLog { key: last, .. }) if *last == key)
        };
        let virtualized = self.detail_list_key.as_ref() == Some(&thread);
        self.follow_work_log = if virtualized {
            let count = self.detail_list.item_count();
            let at_bottom = self.detail_list.logical_scroll_top().item_ix == count;
            at_bottom || (last_block(&self.detail_rows) && self.detail_list.bounds_for_item(count - 1)
                    .is_some_and(|row| {
                        let viewport = self.detail_list.viewport_bounds();
                        row.top() >= viewport.top() && row.bottom() <= viewport.bottom()
                    }))
        } else {
            let remaining = self.detail_scroll.offset().y + self.detail_scroll.max_offset().height;
            remaining <= px(1.) || (remaining <= crate::theme::SP_4
                && self.transcript_session().is_some_and(|session| {
                    let rows = session_list::transcript_rows(session, self.fill.prefs.transcript_detail,
                        self.transcript_hit(), self.selected_work_logs());
                    last_block(&rows)
                }))
        };
        self.work_logs.entry(thread).or_default().choices.entry(key).or_default().open = Some(!open);
        if !self.follow_work_log {
            self.detail_follow.keep_offset();
        }
    }

    pub(crate) fn show_all_work_log_entries(&mut self, key: session_list::WorkLogKey) {
        self.reset_tool_expansion_for_thread();
        if let Some(thread) = self.displayed_key() {
            self.work_logs.entry(thread).or_default().choices.entry(key).or_default().show_all = true;
        }
        self.detail_follow.keep_offset();
    }

    pub(crate) fn toggle_reasoning(&mut self, key: (u32, usize, bool)) {
        self.reset_tool_expansion_for_thread();
        if !self.expanded_reasoning.remove(&key) {
            self.expanded_reasoning.insert(key);
        }
        self.detail_follow.keep_offset();
    }

    fn event_thread_id(session: &Session) -> String {
        session.id.0.clone()
    }

    fn rollback_thread(&mut self) -> Result<(), String> {
        if let Some((remote, thread)) = self.selected_remote() {
            let before = remote.latest_turn_id(thread).ok_or("巻き戻すターンがありません")?;
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_thread_remote(self.displayed_key(), move || {
                agent.revert(&thread, &before)?;
                Ok(Box::new(|root| { root.palette.close(); Ok(()) }))
            });
        }
        let index = self.list.selected.ok_or_else(|| "未選択".to_string())?;
        let provider = crate::session_list::runtime_name(&self.list.sessions[index].agent).to_string();
        let caps = self
            .live
            .providers
            .iter()
            .find(|row| row.id.0 == provider)
            .map(|row| row.capabilities)
            .unwrap_or_else(Capabilities::none);
        hisyocode_core::rollback::conversation(caps, &provider)?;
        self.rollback_local_session(self.list.sessions[index].clone(), provider, None, Some(RollbackScope::ConversationOnly), "最後のターンを巻き戻しました", None, None)
    }

    fn rollback_local_session(
        &mut self, session: Session, provider: String, turn: Option<u32>, scope: Option<RollbackScope>,
        message: &'static str, draft: Option<String>, previews: Option<Vec<RepoRestorePreview>>,
    ) -> Result<(), String> {
        use hisyocode_core::checkpoint;
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let session_id = Self::event_thread_id(&session);
        let permission = self.session_permission(&session);
        let key = ThreadKey::of(&session);
        let folders = session.cwd.as_deref().map(|cwd| self.checkpoint_folders(Some(&key), cwd)).unwrap_or_default();
        let client = self.live.client();
        self.manual_command("events.rollback", move || {
            let configured_repos = || repo_targets(session.cwd.as_deref().map(|cwd|
                folders.load(cwd, &session.location.clone().unwrap_or_default())).unwrap_or_default());
            let mut previews = previews;
            let scope = match scope {
                Some(scope) => scope,
                None => {
                    let index = turn.ok_or("戻せる発言がありません")?;
                    let repos = previews.get_or_insert_with(||
                        checkpoint::preview_restore_repos(&session, &configured_repos(), index));
                    if repos.iter().any(|repo| repo.blocking || matches!(repo.status, RepoRestoreStatus::Ready { .. })) {
                        RollbackScope::ConversationAndFiles
                    } else {
                        RollbackScope::ConversationOnly
                    }
                }
            };
            let files_requested = scope != RollbackScope::ConversationOnly;
            let conversation = if scope == RollbackScope::FilesOnly {
                None
            } else {
                let events = hisyocode_core::events::load(&home, &session_id)?;
                let ids = hisyocode_core::event_replay::visible_turn_ids(&events, provider == "claude");
                let before = match turn {
                    Some(index) => hisyocode_core::edit::provider_turn(&session, index, &events),
                    None => ids.last().cloned(),
                }.ok_or("巻き戻すターンがありません")?;
                let pos = ids.iter().rposition(|id| id == &before).ok_or("巻き戻すターンがありません")?;
                Some((events, ids, pos))
            };
            let mut restored = Ok(message.to_owned());
            if files_requested {
                let index = turn.ok_or("戻せる発言がありません")?;
                let previews = previews.get_or_insert_with(||
                    checkpoint::preview_restore_repos(&session, &configured_repos(), index));
                let started = Instant::now();
                let outcomes = checkpoint::restore_previewed_repos(&session, previews, scope == RollbackScope::ConversationAndFiles);
                let mut succeeded = Vec::new();
                let mut failed = Vec::new();
                let mut files = 0;
                if outcomes.is_empty() {
                    failed.push("ファイルの記録がありません".to_owned());
                }
                for outcome in outcomes {
                    match outcome.result {
                        Ok(stats) => {
                            files += stats.len();
                            succeeded.push(outcome.label);
                        }
                        Err(error) => {
                            hisyocode_core::dlog::err("checkpoint.restore", &format!("thread={} turn={index} repo={} {error}",
                                session.id.0, outcome.repo.display()));
                            failed.push(format!("{}（{error}）", outcome.label));
                        }
                    }
                }
                hisyocode_core::dlog::kv("checkpoint.restore.repos", &[
                    ("thread", &session.id.0), ("turn", &index.to_string()), ("restored", &succeeded.len().to_string()),
                    ("files", &files.to_string()), ("failed", &failed.len().to_string()),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ]);
                if !failed.is_empty() {
                    let failure = format!("{} を戻せませんでした", failed.join("、"));
                    let error = if succeeded.is_empty() { failure } else {
                        format!("{} を戻しました（{files} ファイル）。{failure}", succeeded.join("、"))
                    };
                    return Ok((None, Err(error), files_requested));
                }
                if previews.len() > 1 {
                    restored = Ok(format!("{message}（{} リポジトリ、{files} ファイル）", succeeded.len()));
                }
            }
            let detail = if let Some((events, ids, pos)) = conversation {
                let repos = match previews {
                    Some(previews) => previews.into_iter().filter(|repo| !repo.repo_root.as_os_str().is_empty())
                        .map(|repo| RepoTarget { repo: repo.repo_root, label: repo.label }).collect(),
                    None => configured_repos(),
                };
                // 実行順が来た時点のプロセスを使う。
                let thread_id = (|| {
                    let threads = client.list()?;
                    match threads.iter().rev().find(|info| info.thread_id.0 == session_id
                        || info.native_session_id.as_deref() == Some(&session_id))
                    {
                        Some(info) if provider == "claude" || !info.status.is_exited() => Ok(info.thread_id.clone()),
                        _ => LivePanel::resume_session_in(client.as_ref(), &home, &session, &Default::default(), permission),
                    }
                })();
                let conversation_error = |error| {
                    if files_requested {
                        Ok((None, Err(format!("ファイルは戻しましたが、会話を戻せませんでした: {error}")), true))
                    } else {
                        Err(error)
                    }
                };
                let thread_id = match thread_id {
                    Ok(id) => id,
                    Err(error) => return conversation_error(error),
                };
                let mut removed = pos;
                if provider == "claude" {
                    // Claude は最後のターンから 1 件ずつ巻き戻す。
                    removed = ids.len();
                    for index in (pos..ids.len()).rev() {
                        if let Err(error) = client.revert(&thread_id, &ids[index]) {
                            let done = ids.len() - removed;
                            if done == 0 { return conversation_error(error); }
                            let failure = format!("{done} ターン巻き戻したところで止まりました: {error}");
                            restored = Err(if files_requested { format!("ファイルは戻しました。会話は {failure}") } else { failure });
                            break;
                        }
                        removed = index;
                    }
                } else if let Err(error) = client.revert(&thread_id, &ids[pos]) {
                    return conversation_error(error);
                }
                let from = turn.filter(|_| removed == pos).or_else(|| session.turns.iter().rev().find(|entry|
                    hisyocode_core::edit::provider_turn(&session, entry.index, &events).as_ref() == Some(&ids[removed]))
                    .map(|entry| entry.index)).unwrap_or(removed as u32);
                if let Err(error) = checkpoint::discard_turn_checkpoints_in(&home, &session, &repos, from) {
                    hisyocode_core::dlog::err("checkpoint.rollback.discard", &format!("thread={} turn={from} {error}", session.id.0));
                    let failure = format!("ファイルの記録を削除できませんでした（{error}）");
                    restored = Err(match restored {
                        Ok(message) => format!("{message}。{failure}"),
                        Err(error) => format!("{error}。{failure}"),
                    });
                }
                match session_list::load_thread(&home, &session_id, client.supervisor_handle().as_ref()) {
                    Some(detail) => Some(detail),
                    None => return Ok((None, Err("会話を巻き戻しました。履歴を読み直せません".into()), files_requested)),
                }
            } else {
                None
            };
            Ok((detail, restored, files_requested))
        }, move |root, (detail, restored, files_requested)| {
            if let Some((detail, index)) = detail.zip(root.list.index_of(&key)) {
                root.list.sessions[index] = detail.clone();
                root.list.set_detail(detail);
            }
            if files_requested {
                root.project_git.dirty = true;
            }
            let message = restored?;
            if let Some(text) = draft {
                root.composer.set_draft(text);
                root.focus_composer();
            }
            root.last_rollback = Some(message.clone());
            root.fill.note(message);
            root.palette.close();
            if !root.desktop_services {
                root.live.refresh();
            }
            Ok(())
        })
    }

    fn goal_thread(&self) -> Option<&ThreadInfo> {
        self.displayed_key()?;
        let thread = self.composer_command_thread()?;
        let (running, providers) = if let Some((remote, _)) = self.selected_remote() {
            (remote.connected() && !thread.status.is_exited(), &remote.panel.providers)
        } else {
            let running = self.local_thread_state(self.list.selected_session()).is_some_and(|(_, status)| !status.is_exited());
            (running, &self.live.providers)
        };
        (running && providers.iter().any(|provider| provider.id == thread.provider && provider.capabilities.goal_pause))
            .then_some(thread)
    }

    fn change_thread_goal(&mut self, action: GoalAction, composer: Option<(String, Vec<Attachment>, bool)>) -> Result<(), String> {
        let thread = self.goal_thread().ok_or_else(|| action.error("起動中の対応スレッドを選んでください"))?.thread_id.clone();
        let key = self.displayed_key();
        let complete = move |root: &mut Self| {
            if let Some(key) = &key {
                root.thread_errors.remove(key);
            }
            if root.displayed_key() == key {
                root.last_error = None;
                root.fill.note(action.notice());
                if let Some((draft, attachments, open_new)) = composer {
                    root.finish_remote_composer(key, &draft, &attachments, open_new)?;
                } else {
                    root.palette.close();
                }
            }
            Ok(())
        };
        if let Some((remote, _)) = self.selected_remote() {
            let client = remote.agent();
            return self.queue_remote(move || {
                action.run(&client, &thread)?;
                Ok(Box::new(complete))
            });
        }
        let client = self.live.client();
        self.serial_command(action.command(), move || action.run(client.as_ref(), &thread), move |root, result| {
            match result {
                Ok(()) => complete(root),
                Err(error) => {
                    root.fill.announce_error(&error);
                    root.last_error = Some(error);
                    Ok(())
                }
            }
        })
    }

    fn send_goal_action(&mut self, action: GoalAction, open_new: bool) -> Result<(), String> {
        if !self.composer_images()?.is_empty() {
            return Err("スラッシュ操作に画像は付けられません".into());
        }
        self.change_thread_goal(action, Some((self.composer.draft.clone(), self.composer.attachments.clone(), open_new)))
    }

    fn compact_thread(&mut self) -> Result<(), String> {
        if let Some((remote, thread)) = self.selected_remote() {
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_thread_remote(self.displayed_key(), move || {
                agent.compact(&thread)?;
                Ok(Box::new(|root| { root.last_compact = Some("圧縮しました".into()); root.palette.close(); Ok(()) }))
            });
        }
        let session = self.list.selected_session().ok_or_else(|| "未選択".to_string())?;
        let session_id = self.active_switch_thread_id(session).to_owned();
        let Some(thread_id) = self.live.find_thread(&session_id) else {
            return Err("起動中のセッションだけで圧縮できます".into());
        };
        let client = self.live.client();
        self.manual_command("thread.compact", move || client.compact(&thread_id), |root, ()| {
            if !root.desktop_services {
                root.live.refresh();
            }
            root.last_compact = Some("圧縮しました".into());
            root.fill.note("圧縮しました");
            root.palette.close();
            Ok(())
        })
    }

    fn auto_compact_project(session: &Session, thread: &ThreadInfo) -> Option<std::path::PathBuf> {
        session.cwd.as_deref().filter(|cwd| !cwd.as_os_str().is_empty())
            .and_then(|cwd| Self::local_settings_path(cwd, &thread.location))
    }

    fn auto_compact_targets(
        &mut self,
        projects: &BTreeMap<Option<std::path::PathBuf>, bool>,
        threshold: u8,
    ) -> Vec<(ThreadId, f64)> {
        let mut targets = Vec::new();
        for session in &self.list.sessions {
            let Some(context) = &session.context else { continue };
            let Some(thread) = self.live.thread_info(&session.id.0) else { continue };
            let Some(&enabled) = projects.get(&Self::auto_compact_project(session, thread)) else {
                continue;
            };
            if !hisyocode_core::extra::should_auto_compact(enabled, threshold, context.used, context.max, false) {
                self.auto_compacted.remove(&thread.thread_id.0);
            } else if thread.status == SessionStatus::Idle
                && !self.auto_compacted.contains(&thread.thread_id.0)
                && !self.thread_send_pending(&ThreadKey::of(session))
            {
                if let Some(percent) = hisyocode_core::usage::used_percentage(context.used, context.max) {
                    targets.push((thread.thread_id.clone(), percent));
                }
            }
        }
        targets
    }

    fn did_auto_compact(&mut self) {
        let text = "自動圧縮を開始しました".to_string();
        self.last_compact = Some(text.clone());
        self.fill.note(text);
    }

    fn set_compact_threshold(&mut self) -> Result<(), String> {
        let raw = self.palette_query();
        let value: u8 = raw.parse().map_err(|_| "使用率を数字で入力".to_string())?;
        self.save_compact_threshold(value)?;
        self.palette.close();
        Ok(())
    }

    pub(crate) fn save_compact_threshold(&mut self, value: u8) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let threshold = hisyocode_core::extra::clamp_compact_threshold(value);
        self.save_state_file("preferences.compact.save", move || hisyocode_core::settings_catalog::update(|| {
            let mut features = hisyocode_core::extra::get_in(&home);
            features.auto_compact_threshold = threshold;
            hisyocode_core::extra::save_in(&home, features).map(|_| ())
        }))?;
        self.refresh.frame.features.auto_compact_threshold = threshold;
        Ok(())
    }

    /// 自動圧縮を、ユーザー層とプロジェクト層の両方でオフ・既定の使用率へ戻す。
    pub(crate) fn reset_compaction_features(&mut self) -> Result<(), String> {
        let home = self.refresh_home();
        let mut dirs: Vec<std::path::PathBuf> = self.active_cwd().into_iter().collect();
        if let Some(path) = self.settings_project_path().filter(|path| !dirs.contains(path)) {
            dirs.push(path);
        }
        self.save_state_file("preferences.compact.reset", move || {
            hisyocode_core::settings_catalog::update(|| crate::settings::reset_compaction_features_in(&home, &dirs))
        })?;
        let frame = &mut self.refresh.frame;
        frame.features.auto_compact = false;
        frame.features.auto_compact_threshold = hisyocode_core::extra::compact_threshold();
        if let Some(resolved) = frame.resolved.as_mut() {
            resolved.auto_compact = hisyocode_core::settings_layers::ResolvedFlag {
                value: false,
                source: hisyocode_core::settings_layers::Layer::Default,
                mixed: false,
            };
        }
        Ok(())
    }

    fn set_archive_after(&mut self) -> Result<(), String> {
        let hours = hisyocode_core::extra::parse_archive_after(&self.palette_query())
            .ok_or_else(|| "「3日」「12時間」のように入力".to_string())?;
        self.save_archive_after(hours)?;
        self.palette.close();
        Ok(())
    }

    fn save_archive_after(&mut self, hours: u32) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let hours = hisyocode_core::extra::clamp_archive_hours(hours);
        self.save_state_file("preferences.archive.save", move || hisyocode_core::settings_catalog::update(|| {
            let mut features = hisyocode_core::extra::get_in(&home);
            features.auto_archive_hours = hours;
            hisyocode_core::extra::save_in(&home, features).map(|_| ())
        }))?;
        self.refresh.frame.features.auto_archive_hours = hours;
        self.sidebar.auto_archive.idle_hours = hours;
        Ok(())
    }

    fn reset_project_settings(&mut self) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let cwd = self.active_cwd();
        self.save_state_file("preferences.project.reset", move || {
            hisyocode_core::settings_catalog::update(|| {
                hisyocode_core::settings_layers::reset_layer(&home, cwd.as_deref(), hisyocode_core::settings_layers::Layer::Project)
            })
        })
    }

    fn settle_selected(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        self.settle_keys(&[key])
    }

    pub(super) fn archive_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        let result = if keys.len() == 1 {
            self.sidebar.archive(&self.list.sessions, &keys[0])
        } else {
            self.sidebar.archive_many(&self.list.sessions, keys)
        };
        self.marked.clear();
        result?;
        self.archive_thread_worktrees(keys)
    }

    fn auto_archive_threads(&mut self) {
        let keys = self.sidebar.auto_archive(&self.list.sessions);
        if let Err(error) = self.archive_thread_worktrees(&keys) {
            self.last_error = Some(error);
        }
    }

    fn is_archived_thread(&self, key: &ThreadKey) -> bool {
        self.sidebar.store.threads.get(key).is_some_and(|meta| matches!(meta.placement, threads::Placement::Archived { .. }))
    }

    fn archive_thread_worktrees(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        if !self.fill.prefs.worktree_cleanup.archive_on_thread_archive { return Ok(()); }
        let keys: Vec<_> = keys.iter().filter(|key| self.is_archived_thread(key)).cloned().collect();
        if keys.is_empty() { return Ok(()); }
        if let Some(key) = self.displayed_key().filter(|key| keys.contains(key)) {
            let root = self.worktree_home().join(".hisyocode/worktrees");
            if self.sidebar_session(&key).and_then(|session| session.cwd.as_ref())
                .is_some_and(|path| hisyocode_core::checkpoint::strip_verbatim(path.clone()).starts_with(&root))
            {
                self.deferred_worktree_archives.insert(key);
            }
        }
        self.queue_worktree_archive(Some(keys), false)
    }

    fn update_worktree_cleanup(&mut self, command: &str) -> Result<(), String> {
        fn next(current: u32, values: &[u32]) -> u32 {
            values.iter().position(|value| *value == current)
                .map_or(values[0], |index| values[(index + 1) % values.len()])
        }
        let mut prefs = self.fill.prefs.worktree_cleanup;
        match command {
            "worktree.cleanup.toggle" => prefs.archive_on_thread_archive = !prefs.archive_on_thread_archive,
            "worktree.cleanup.count" => prefs.max_kept = next(prefs.max_kept, &[5, 10, 20, 0]),
            _ => prefs.max_age_days = next(prefs.max_age_days, &[3, 7, 14, 30, 0]),
        }
        let home = self.worktree_home();
        self.save_state_file("worktree.cleanup.preferences", move || hisyocode_core::ui_prefs::set_worktree_cleanup(&home, prefs))?;
        self.fill.prefs.worktree_cleanup = prefs;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_worktree_test_home(&mut self, home: &std::path::Path) {
        self.term_base = Some(home.to_owned());
    }

    fn worktree_home(&self) -> std::path::PathBuf {
        self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    fn reload_archived_worktrees(&mut self, records: Vec<ArchivedWorktree>) {
        self.archived_worktrees = records.into_iter().map(|record| (record.thread_id.clone(), record)).collect();
    }

    pub(super) fn archived_worktree_for_key(&self, key: &ThreadKey) -> Option<&ArchivedWorktree> {
        self.archived_worktrees.get(&key.0).or_else(|| {
            self.archived_worktrees.values().filter(|record| record.shared_thread_ids.contains(&key.0))
                .max_by_key(|record| (record.archived_at_ms, &record.thread_id))
        })
    }

    fn worktree_session_busy(&self, session: &Session, key: &ThreadKey) -> bool {
        self.thread_send_pending(key) || self.fresh_launch_waiting(key)
            || !session.pending_approvals.is_empty()
            || matches!(self.local_row_status(session), RowStatus::Running | RowStatus::Attention(session_list::AttentionReason::Pending { .. }))
            || self.local_thread_state(Some(session)).is_some_and(|(_, status)| queue_thread_busy(status))
    }

    fn supervisor_worktree_id(&self, session: &Session) -> ThreadId {
        self.live.thread_info(&session.id.0).map_or_else(|| ThreadId(session.id.0.clone()), |thread| thread.thread_id.clone())
    }

    fn managed_worktrees_in_use(
        base: &std::path::Path, supervisor: &hisyocode_core::agent::Supervisor, protected: &HashSet<ThreadId>,
    ) -> BTreeSet<std::path::PathBuf> {
        let mut paths = BTreeSet::new();
        for thread in supervisor.list().into_iter().filter(|thread| queue_thread_busy(thread.status) || protected.contains(&thread.thread_id)) {
            let Some((_, params, _)) = supervisor.start_meta(&thread.thread_id) else { continue };
            let folders = std::iter::once(params.cwd.as_path())
                .chain(params.additional_folders.iter().map(std::path::Path::new));
            paths.extend(folders.filter_map(|path| worktrees::managed_worktree_root(base, path, &params.location)));
        }
        paths
    }

    fn saved_worktree_folders(&self, session: &Session, key: &ThreadKey) -> impl Iterator<Item = (std::path::PathBuf, Location)> + '_ {
        self.workspaces.threads.get(key).and_then(|id| self.workspaces.get(*id))
            .filter(|workspace| workspace.remote.is_none()
                && hisyocode_core::workspaces::supports_additional_folders(session.agent.runtime_name()))
            .into_iter().flat_map(|workspace| workspace.folders().map(|folder| (folder.into(), workspace.location.clone())))
    }

    fn worktree_candidates(&self, manual: Option<&ThreadKey>) -> WorktreeCandidates {
        let selected = self.displayed_key();
        let mut protected_threads = HashSet::new();
        let mut protected_folders = Vec::new();
        let primary = self.list.sessions.iter().filter_map(|session| {
            let key = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&key);
            let placement = threads::resolved(session, meta, self.sidebar.now_ms);
            let eligible = manual == Some(&key) || matches!(placement, threads::Placement::Archived { .. } | threads::Placement::Settled { .. });
            let protected = self.worktree_session_busy(session, &key) || meta.is_some_and(|meta| meta.pin.is_some())
                || (selected.as_ref() == Some(&key) && manual != Some(&key));
            if protected || !eligible {
                protected_threads.insert(self.supervisor_worktree_id(session));
                protected_folders.extend(self.saved_worktree_folders(session, &key));
            }
            Some(WorktreeCandidate {
                worktree_path: session.cwd.clone()?,
                location: self.live.session_location(session),
                last_activity_ms: session.updated_at.or(session.started_at)
                    .or(meta.map(|meta| meta.changed_at)).unwrap_or(self.sidebar.now_ms),
                eligible, protected, thread_id: key.0,
            })
        }).collect();
        WorktreeCandidates { primary, protected_threads, protected_folders }
    }

    fn worktrees_in_use_for_restore(&self, key: &ThreadKey) -> (WorktreePaths, HashSet<ThreadId>) {
        let mut threads_in_use = HashSet::new();
        let mut paths = Vec::new();
        for session in &self.list.sessions {
            let other = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&other);
            let other_active = &other != key
                && (matches!(threads::resolved(session, meta, self.sidebar.now_ms), threads::Placement::Active | threads::Placement::Snoozed { .. })
                    || meta.is_some_and(|meta| meta.pin.is_some()));
            if !other_active && !self.worktree_session_busy(session, &other) { continue; }
            threads_in_use.insert(self.supervisor_worktree_id(session));
            paths.extend(self.saved_worktree_folders(session, &other));
            if let Some(cwd) = &session.cwd {
                paths.push((cwd.clone(), self.live.session_location(session)));
            }
        }
        (paths, threads_in_use)
    }

    fn drive_worktree_checks(&mut self) {
        if !self.deferred_worktree_archives.is_empty() {
            let selected = self.displayed_key();
            let due: Vec<_> = self.deferred_worktree_archives.iter()
                .filter(|key| selected.as_ref() != Some(key)).cloned().collect();
            self.deferred_worktree_archives.retain(|key| selected.as_ref() == Some(key));
            if let Err(error) = self.archive_thread_worktrees(&due) {
                self.last_error = Some(error);
            }
        }
        for check in self.worktree_checks.1.try_iter() {
            match check {
                WorktreeCheck::Archive { manual, archived, reply } => {
                    let candidates = archived.as_ref().is_none_or(|key| self.is_archived_thread(key)
                        && self.fill.prefs.worktree_cleanup.archive_on_thread_archive)
                        .then(|| self.worktree_candidates(manual.as_ref()));
                    let _ = reply.send(candidates);
                }
                WorktreeCheck::Restore { key, reply } => {
                    let _ = reply.send(self.worktrees_in_use_for_restore(&key));
                }
            }
        }
    }

    fn queue_worktree_archive(&mut self, keys: Option<Vec<ThreadKey>>, manual: bool) -> Result<(), String> {
        let home = self.worktree_home();
        let base = home.join(".hisyocode");
        let manual_key = if manual { keys.as_ref().and_then(|keys| keys.first()).cloned() } else { None };
        let mut candidates = self.worktree_candidates(manual_key.as_ref());
        if let Some(keys) = &keys {
            let has_target = candidates.primary.iter().any(|c| c.eligible && !c.protected
                && keys.iter().any(|key| key.0 == c.thread_id));
            if !has_target {
                return if manual { Err("保管できる worktree はありません".into()) } else { Ok(()) };
            }
        }
        let prefs = self.fill.prefs.worktree_cleanup;
        let now = self.sidebar.now_ms;
        let cleanup = keys.is_none();
        let checks = self.desktop_services.then(|| self.worktree_checks.0.clone());
        let supervisor = self.live.supervisor_handle();
        let command = if cleanup { "worktree.cleanup" } else { "worktree.archive" };
        self.serial_command(command, move || {
            let resolve_paths = |candidates: &mut WorktreeCandidates| {
                // 起動直後で会話一覧にまだないスレッドも、作業先から保護する。
                let mut in_use = supervisor.as_ref().map_or_else(BTreeSet::new, |supervisor| {
                    Self::managed_worktrees_in_use(&base, supervisor, &candidates.protected_threads)
                });
                in_use.extend(candidates.protected_folders.iter().filter_map(|(folder, location)| {
                    worktrees::managed_worktree_root(&base, folder, location)
                }));
                candidates.primary.retain_mut(|candidate| {
                    let Some(path) = worktrees::managed_worktree_root(&base, &candidate.worktree_path, &candidate.location) else { return false };
                    candidate.protected |= in_use.contains(&path);
                    candidate.worktree_path = path;
                    candidate.worktree_path.is_dir()
                });
            };
            resolve_paths(&mut candidates);
            let candidates = candidates.primary;
            let targets = if let Some(keys) = keys {
                let blocked: BTreeSet<_> = candidates.iter().filter(|c| c.protected || !c.eligible)
                    .map(|c| &c.worktree_path).collect();
                let mut handled = BTreeSet::new();
                keys.iter().filter_map(|key| {
                    let c = candidates.iter().find(|c| c.thread_id == key.0 && c.eligible && !c.protected)?;
                    (!blocked.contains(&c.worktree_path) && handled.insert(&c.worktree_path)).then(|| c.clone())
                }).collect()
            } else {
                worktrees::select_worktrees_to_archive(&candidates, prefs, now, &base)
            };
            let results = targets.iter().filter_map(|c| {
                let shared = candidates.iter().filter(|item| item.worktree_path == c.worktree_path && item.thread_id != c.thread_id)
                    .map(|item| item.thread_id.clone()).collect();
                worktrees::archive_worktree_for_threads_if(&home, &c.thread_id, &c.worktree_path, &c.location, now, shared, || {
                    // スナップショットの作成中に会話を開いたり作業を再開した場合も保護する。
                    let mut latest;
                    let current = if let Some(checks) = &checks {
                        let (reply, result) = mpsc::channel();
                        let archived = (!cleanup && !manual).then(|| ThreadKey(c.thread_id.clone()));
                        if checks.send(WorktreeCheck::Archive { manual: manual_key.clone(), archived, reply }).is_err() { return false; }
                        let Ok(Some(value)) = result.recv() else { return false };
                        latest = value;
                        resolve_paths(&mut latest);
                        &latest.primary
                    } else {
                        &candidates
                    };
                    let mut owner_present = false;
                    for item in current.iter().filter(|item| item.worktree_path == c.worktree_path) {
                        if item.protected || !item.eligible { return false; }
                        if item.thread_id == c.thread_id {
                            owner_present = true;
                        }
                    }
                    owner_present
                }).transpose()
            }).collect::<Vec<_>>();
            Ok((results, worktrees::list_archived_worktrees(&home)))
        }, move |root, result| {
            let (results, records) = result?;
            root.reload_archived_worktrees(records);
            let count = results.iter().filter(|result| result.is_ok()).count();
            if cleanup || count != 0 {
                root.fill.note(format!("worktree を {count} 件保管して片づけました"));
            }
            let mut errors = results.into_iter().filter_map(Result::err);
            if let Some(error) = errors.next() {
                return Err(format!("worktree を {} 件保管できませんでした\n{error}", errors.count() + 1));
            }
            if manual && count == 0 { return Err("保管できる worktree はありません".into()); }
            Ok(())
        })
    }

    fn archive_selected_worktree(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("会話が選ばれていません")?;
        self.queue_worktree_archive(Some(vec![key]), true)
    }

    fn show_archived_worktree_diff(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("保管した worktree はありません")?;
        let thread_id = self.archived_worktree_for_key(&key).ok_or("保管した worktree はありません")?.thread_id.clone();
        let home = self.worktree_home();
        self.manual_command("worktree.showArchivedDiff",
            move || {
                let record = worktrees::load_archived_worktree(&home, &thread_id).ok_or("保管した worktree はありません")?;
                worktrees::write_archived_worktree_diff(&home, &record)
            },
            move |root, path| {
                root.load_file_view(&path)?;
                root.archived_worktree_previews.insert(key, path);
                root.show_panel_tab(right_panel::PanelTab::Diff);
                Ok(())
            })
    }

    fn restore_selected_worktree(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("保管した worktree はありません")?;
        let record = self.archived_worktree_for_key(&key).ok_or("保管した worktree はありません")?.clone();
        let home = self.worktree_home();
        let base = home.join(".hisyocode");
        let checks = self.desktop_services.then(|| self.worktree_checks.0.clone());
        let in_use = checks.is_none().then(|| self.worktrees_in_use_for_restore(&key));
        let supervisor = self.live.supervisor_handle();
        self.serial_command("worktree.restore", move || {
            let (paths, protected_threads) = if let Some(checks) = checks {
                let (reply, result) = mpsc::channel();
                let error = "worktree を使用中の会話を確認できませんでした";
                checks.send(WorktreeCheck::Restore { key, reply }).map_err(|_| error)?;
                result.recv().map_err(|_| error)?
            } else {
                in_use.unwrap()
            };
            if paths.iter().any(|(cwd, location)| worktrees::managed_worktree_root(&base, cwd, location).as_ref() == Some(&record.worktree_path))
                || supervisor.as_ref().is_some_and(|supervisor| {
                    Self::managed_worktrees_in_use(&base, supervisor, &protected_threads).contains(&record.worktree_path)
                })
            {
                return Err("worktree を使用中の会話があります".into());
            }
            let restored = worktrees::restore_archived_worktree(&home, &record.thread_id)
                .map_err(|error| format!("worktree を復元できませんでした\n{error}"))?;
            let diff_path = worktrees::archived_worktree_diff_path(&home, &record.thread_id);
            Ok((restored, diff_path, worktrees::list_archived_worktrees(&home)))
        }, |root, result| {
            let (restored, diff_path, records) = result?;
            root.reload_archived_worktrees(records);
            root.close_archived_worktree_preview(&diff_path);
            root.fill.note(if restored.detached_at_archived_head {
                "元のブランチが進んでいたため、保管時のコミットで worktree を復元しました"
            } else {
                "worktree を復元しました"
            });
            Ok(())
        })
    }

    pub(super) fn snooze_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        let result = if keys.len() == 1 {
            self.sidebar.snooze(&self.list.sessions, &keys[0])
        } else {
            self.sidebar.snooze_many(&self.list.sessions, keys)
        };
        self.marked.clear();
        result
    }

    pub(super) fn delete_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        for key in keys {
            if self.sidebar_session(key).is_none() && !key.0.starts_with('@') {
                return Err("スレッドが見つかりません".into());
            }
        }
        self.sidebar.delete_many(keys);
        self.marked.clear();
        Ok(())
    }

    fn settle_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        if keys.len() == 1 {
            self.sidebar.settle(&self.list.sessions, &keys[0])?;
        } else {
            self.sidebar.settle_range(&self.list.sessions, keys)?;
        }
        let projects: BTreeMap<_, _> = keys.iter().filter_map(|key| {
            let session = self.sidebar_session(key)?;
            let project = ProjectDirectory::new(session.cwd.as_deref()?, self.live.session_location(session)).ok()?;
            Some((project.key(), project))
        }).collect();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.serial_command("project.action.settle", move || {
            let mut results = Vec::new();
            for project in projects.into_values() {
                if project_actions::permission(&home, &project)? != Some(true) { continue; }
                let list = project_actions::load(&project_actions::config_root(&project)?);
                for action in hisyocode_core::project_actions::for_when(&list, "settle") {
                    results.push(hisyocode_core::project_actions::run(&project, &action.id));
                }
            }
            Ok(results)
        }, |root, results| {
            for result in results? {
                match result {
                    Ok(out) => {
                        root.fill.note(format!("完了時の{}", action_summary(&out)));
                        root.last_action = Some(out);
                    }
                    Err(error) => root.fill.note(error),
                }
            }
            Ok(())
        })
    }

    fn mention_selected(&mut self) -> Result<(), String> {
        let session = self
            .list
            .selected_session()
            .ok_or_else(|| "未選択".to_string())?;
        let key = ThreadKey::of(session);
        self.insert_chip(&format!("@{}", key.0));
        self.palette.close();
        Ok(())
    }

    fn add_to_chat(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        let key = if !query.is_empty() {
            query
        } else {
            let current = self
                .list
                .selected_session()
                .ok_or_else(|| "未選択".to_string())?;
            let cwd = current.cwd.clone();
            let other = self.list.sessions.iter().find(|session| {
                session.id != current.id && session.cwd == cwd
            });
            let session = other.ok_or_else(|| "関連スレッドがありません".to_string())?;
            ThreadKey::of(session).0
        };
        self.insert_chip(&format!("@{key}"));
        self.palette.close();
        Ok(())
    }

    fn move_selected_pin(&mut self, delta: i32) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        self.sidebar.move_pin(&self.list.sessions, &key, delta)
    }

    fn set_selected_never_settle(&mut self, never: bool) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        self.sidebar
            .set_never_settle(&self.list.sessions, &key, never)
    }

    fn snooze_selected_for(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        let hours: u32 = self
            .palette_query()
            .parse()
            .map_err(|_| "時間を確認".to_string())?;
        self.sidebar
            .snooze_for(&self.list.sessions, &key, hours)?;
        self.palette.close();
        Ok(())
    }

    fn last_assistant_text(&self) -> Option<String> {
        let session = self.list.selected_session()?;
        for turn in session.turns.iter().rev() {
            for item in turn.items.iter().rev() {
                if let TurnItem::AssistantMessage { text } = item {
                    if !text.trim().is_empty() {
                        return Some(text.clone());
                    }
                }
            }
        }
        None
    }

    pub fn refresh_suggestions(&mut self) {
        let enabled = self.resolved_features().suggest_prompts;
        self.update_suggestions(enabled);
    }

    fn update_suggestions(&mut self, enabled: bool) {
        if !enabled {
            self.suggestions.clear();
            return;
        }
        self.suggestions = self
            .last_assistant_text()
            .map(|text| hisyocode_core::prompt_suggest::from_text(&text))
            .unwrap_or_default();
    }

    fn use_suggestion(&mut self) -> Result<(), String> {
        self.refresh_suggestions();
        let index = match self.palette_query().parse::<usize>() {
            Ok(value) if value > 0 => value - 1,
            _ => 0,
        };
        let text = self
            .suggestions
            .get(index)
            .cloned()
            .ok_or_else(|| "提案がありません".to_string())?;
        self.insert_chip(&text);
        self.palette.close();
        Ok(())
    }

    pub(super) fn suggestion_keys_active(&self) -> bool {
        self.slash_keys_active() && !self.new_thread.open && !self.is_composing()
            && self.composer.draft.is_empty() && !self.suggestions.is_empty()
            && self.completion_items().is_empty()
    }

    pub(super) fn apply_next_suggestion(&mut self) -> bool {
        if !self.suggestion_keys_active() {
            return false;
        }
        let text = self.suggestions[0].clone();
        let len = text.len();
        self.commit_input(InputField::Composer, text, len);
        true
    }

    fn report_issues(&mut self, (cwd, text): (std::path::PathBuf, String)) -> Result<(), String> {
        self.fill.note(text.clone());
        self.last_issues = Some((cwd, text));
        self.palette.close();
        Ok(())
    }

    fn list_issues(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.issue.list",
            move || hisyocode_core::issues::list(&cwd).map(|text| (cwd, text)), Self::report_issues)
    }

    fn create_issue(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let title = self.palette_query();
        let body = self.composer.draft.clone();
        self.manual_command("gh.issue.create",
            move || hisyocode_core::issues::create(&cwd, &title, &body).map(|text| (cwd, text)), Self::report_issues)
    }

    pub(crate) fn project_issues(&self) -> Option<&str> {
        let (cwd, text) = self.last_issues.as_ref()?;
        (text != "完了" && self.settings_project_path().as_deref() == Some(cwd.as_path())).then_some(text)
    }

    fn probe_providers(&mut self) -> Result<(), String> {
        self.manual_command("providers.probe", || Ok(hisyocode_core::provider_probe::probe_all()), |root, probes| {
            let summary = hisyocode_core::provider_probe::summary(&probes);
            root.fill.note(format!("プロバイダーのバージョン: {summary}"));
            root.last_probes = Some(summary);
            root.palette.close();
            Ok(())
        })
    }

    fn start_project_action(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let id = self.palette_query();
        match project_actions::permission(&home, &project)? {
            Some(true) => self.launch_resident_action(&project, &id),
            None => { self.ask_action_permission(project, Some(ActionStart::Resident(id))); Ok(()) }
            Some(false) => Err("設定の「プロジェクト」でこのフォルダを許可して".into()),
        }
    }

    fn launch_resident_action(&mut self, project: &ProjectDirectory, id: &str) -> Result<(), String> {
        let cwd = project_actions::config_root(project)?;
        let list = project_actions::load(&cwd);
        let action = project_actions::find(&list, id).ok_or("アクションがありません")?;
        let key = (Some(cwd), action.id.clone());
        if let Some(child) = self.running_actions.get_mut(&key) {
            if child.try_wait().map_err(|err| err.to_string())?.is_none() {
                return Err("すでに動いています".into());
            }
        }
        let child = project_actions::spawn(project, action)?;
        self.running_actions.insert(key, child);
        self.palette.close();
        Ok(())
    }

    pub fn running_server_ids(&self) -> Vec<String> {
        let Some(cwd) = self.settings_project_path() else { return Vec::new(); };
        self.running_actions.keys().filter_map(|(project, id)| {
            (project.as_deref() == Some(cwd.as_path())).then(|| id.clone())
        }).collect()
    }

    fn set_action_when(&mut self) -> Result<(), String> {
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let query = self.palette_query();
        self.save_state_file("preferences.action.when", move || {
            let mut parts = query.split_whitespace();
            let id = parts.next().unwrap_or("");
            let when = parts.next();
            hisyocode_core::project_actions::set_when(&cwd, id, when).map(|_| ())
        })?;
        self.palette.close();
        Ok(())
    }

    fn add_worktree_include(&mut self) -> Result<(), String> {
        let repo = project_actions::config_root(&self.action_project()?)?;
        let pattern = self.palette_query();
        let saved_repo = repo.clone(); let saved_pattern = pattern.clone();
        self.save_state_file("worktree.include.add", move || hisyocode_core::worktrees::add_worktree_include(&saved_repo, &saved_pattern).map(|_| ()))?;
        self.settings.data_generation += 1;
        self.palette.close();
        Ok(())
    }

    fn remove_worktree_include(&mut self) -> Result<(), String> {
        let repo = project_actions::config_root(&self.action_project()?)?;
        let pattern = self.palette_query();
        let saved_repo = repo.clone(); let saved_pattern = pattern.clone();
        self.save_state_file("worktree.include.remove", move || hisyocode_core::worktrees::remove_worktree_include(&saved_repo, &saved_pattern).map(|_| ()))?;
        self.settings.data_generation += 1;
        self.palette.close();
        Ok(())
    }

    pub(crate) fn open_worktree_setup_failure(&mut self, failure: &hisyocode_core::worktrees::WorktreeSetupFailure) -> Result<(), String> {
        if let Some(path) = failure.log_path.as_ref().filter(|path| path.exists()) { self.load_file_view(path) }
        else { Err(failure.detail.clone()) }
    }

    fn open_last_worktree_setup_failure(&mut self) -> Result<(), String> {
        let Some(failure) = self.last_worktree_setup_failure.clone() else { return Err("worktree 準備の失敗はありません".into()); };
        let result = self.open_worktree_setup_failure(&failure); self.palette.close(); result
    }

    fn open_worktree_include(&mut self) -> Result<(), String> {
        let repo = project_actions::config_root(&self.action_project()?)?;
        let path = hisyocode_core::worktrees::worktree_include_path(&repo);
        self.load_file_view(&path)?;
        self.palette.close();
        Ok(())
    }

    fn add_schedule(&mut self) -> Result<(), String> {
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let query = self.palette_query();
        let mut parts = query.split_whitespace();
        let action_id = parts.next().unwrap_or("");
        let mins: u32 = parts
            .next()
            .unwrap_or("")
            .parse()
            .map_err(|_| "間隔を確認".to_string())?;
        let action_id = action_id.to_owned();
        let now = self.sidebar.now_ms;
        self.manual_command("preferences.schedule.add", move || hisyocode_core::schedule::add(&cwd, &action_id, mins, now),
            |root, job| {
                root.fill.note(format!("予定を足しました: {} を {} 分ごと", job.action_id, job.every_mins));
                root.last_schedule = Some(format!("{} {} {}分後", job.id, job.action_id, job.every_mins));
                root.palette.close();
                Ok(())
            })
    }

    fn remove_schedule(&mut self) -> Result<(), String> {
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let id = self.palette_query();
        self.manual_command("preferences.schedule.remove", move || hisyocode_core::schedule::remove(&cwd, &id),
            |root, _| { root.palette.close(); Ok(()) })
    }

    pub fn poll_schedule(&mut self) {
        let Ok(project) = self.action_project() else { return };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let result = refresh::run_schedule(&home, &project, self.sidebar.now_ms);
        self.apply_schedule(project, result);
    }

    fn apply_schedule(&mut self, project: ProjectDirectory, result: Result<refresh::SchedulePoll, String>) -> bool {
        match result {
            Ok(refresh::SchedulePoll::Ask) if self.pending_confirm.is_none() && !self.palette.open => self.ask_action_permission(project, None),
            Ok(refresh::SchedulePoll::Ran(out, label)) => {
                self.last_action = Some(out);
                self.last_schedule = Some(label);
            }
            Err(error) if self.last_error.as_ref() != Some(&error) => self.last_error = Some(error),
            _ => return false,
        }
        true
    }

    fn set_project_name(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let name = self.palette_query();
        self.manual_command("preferences.project.name", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project_meta::set_name(&hisyocode_core::sys::home_dir(), &cwd, &name))
        }, Self::apply_project_meta)
    }

    fn set_project_icon(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let icon = self.palette_query();
        self.manual_command("preferences.project.icon", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project_meta::set_icon(&hisyocode_core::sys::home_dir(), &cwd, &icon))
        }, Self::apply_project_meta)
    }

    fn set_project_pin(&mut self, pin: bool) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("preferences.project.pin", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project_meta::set_pin(&hisyocode_core::sys::home_dir(), &cwd, pin))
        }, Self::apply_project_meta)
    }

    fn set_project_archived(&mut self, archived: bool) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("preferences.project.archive", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project_meta::set_archived(&hisyocode_core::sys::home_dir(), &cwd, archived))
        }, Self::apply_project_meta)
    }

    fn apply_project_meta(&mut self, meta: hisyocode_core::project_meta::ProjectMeta) -> Result<(), String> {
        self.refresh.update_project(meta);
        self.palette.close();
        Ok(())
    }

    pub fn sidebar_sections(&self) -> Vec<(String, String, Vec<ThreadKey>)> {
        self.sidebar_layout().0
    }

    fn sidebar_layout(&self) -> SidebarLayout {
        let mut layout = self.sidebar_layout_cache.as_ref().filter(|_| self.desktop_services)
            .map_or_else(|| self.compute_sidebar_index().layout, |index| index.layout.clone());
        self.sidebar_filter.hide_provider_segments(&mut layout);
        layout
    }

    fn section_open(&self, name: &str) -> bool {
        if name == ARCHIVE_SECTION {
            return self.workspaces.archive_expanded;
        }
        workspaces::sidebar_group(name).is_none_or(|group| self.sidebar_group_open(group))
            && !self.workspaces.collapsed_sections.contains(name)
    }

    fn reveal_thread_in_sidebar(&mut self, key: &ThreadKey, has_parent: bool) {
        if !has_parent && !self.workspaces.all_collapsed
            && self.workspaces.collapsed.is_empty() && self.workspaces.collapsed_sections.is_empty()
            && (self.workspaces.archive_expanded || !threads::is_archived(self.sidebar.store.threads.get(key)))
        {
            return;
        }
        let (sections, parents, _) = self.sidebar_layout();
        let mut row = key;
        while let Some(parent) = parents.get(row) {
            self.open_children.insert(parent.clone(), true);
            row = parent;
        }
        let Some((section, _, _)) = sections.iter().find(|(_, _, keys)| keys.contains(row)) else {
            return;
        };
        if let Err(error) = self.reveal_sidebar_section(section) {
            hisyocode_core::dlog::err("sidebar_reveal_section", &error);
        }
    }

    fn section_rows(
        &self,
        name: &str,
        keys: &[ThreadKey],
        parents: &BTreeMap<ThreadKey, ThreadKey>,
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        statuses: &SidebarStatuses,
    ) -> Vec<(usize, ThreadKey, usize, usize, bool)> {
        self.expanded_section_rows(keys, parents, children, statuses, self.section_open(name))
    }

    fn expanded_section_rows(
        &self,
        keys: &[ThreadKey],
        parents: &BTreeMap<ThreadKey, ThreadKey>,
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        statuses: &SidebarStatuses,
        open: bool,
    ) -> Vec<(usize, ThreadKey, usize, usize, bool)> {
        let mut rows = Vec::new();
        if open {
            for (index, key) in keys.iter().enumerate().filter(|(_, key)| !parents.contains_key(*key)) {
                if self.sidebar.collapsed {
                    rows.push((index, key.clone(), 0, 0, false));
                } else {
                    self.sidebar_rows(key.clone(), index, 0, children, statuses, &mut rows);
                }
            }
        }
        rows
    }

    fn sidebar_rows(
        &self,
        key: ThreadKey,
        index: usize,
        depth: usize,
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        statuses: &SidebarStatuses,
        rows: &mut Vec<(usize, ThreadKey, usize, usize, bool)>,
    ) {
        let kids = children.get(&key).map_or(&[][..], Vec::as_slice);
        let open = self.open_children.get(&key).copied().unwrap_or_else(|| {
            kids.iter().any(|child| matches!(statuses.get(child), RowStatus::Attention(_)))
        });
        rows.push((index, key, depth, kids.len(), open));
        if open {
            for child in kids {
                self.sidebar_rows(child.clone(), index, depth + 1, children, statuses, rows);
            }
        }
    }

    fn section_has_pending(
        keys: &[ThreadKey],
        parents: &BTreeMap<ThreadKey, ThreadKey>,
        statuses: &SidebarStatuses,
    ) -> bool {
        keys.iter().any(|key| !parents.contains_key(key) && statuses.pending(key))
    }

    #[cfg(test)]
    fn tree_row_status(&self, key: &ThreadKey, children: &BTreeMap<ThreadKey, Vec<ThreadKey>>) -> RowStatus {
        session_list::rollup_status(key, children, &|key| self.sidebar_row_status(key))
    }

    #[cfg(test)]
    fn sidebar_row_status(&self, key: &ThreadKey) -> RowStatus {
        if let Some((remote_id, thread_id)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
            if let Some(remote) = self.remotes.iter().find(|remote| remote.remote.id == remote_id) {
                return remote.thread_status(&ThreadId(thread_id.to_owned()));
            }
        }
        self.sidebar_session(key).map_or(RowStatus::Completed, |session| self.local_row_status(session))
    }

    pub(super) fn thread_anchor(&self, key: &ThreadKey) -> ThreadKey {
        self.provider_switch.store.resolve_anchor(key)
    }

    pub(super) fn is_thread_anchor(&self, key: &ThreadKey) -> bool {
        self.thread_anchor(key) == *key
    }

    pub(super) fn local_pending_ids(&self, session: &Session) -> BTreeSet<String> {
        let id = self.active_switch_thread_id(session);
        if let Some(thread) = self.live.thread_info(id) {
            return self.live.pending.iter()
                .filter(|(id, _)| *id == thread.thread_id && !thread.status.is_exited()
                    && thread.pending_approvals_count > 0)
                .map(|(_, request)| request.id.clone()).collect();
        }
        self.active_switch_session(session).pending_approvals.iter()
            .map(|request| request.call_id.clone()).collect()
    }

    pub(crate) fn local_row_status(&self, session: &Session) -> RowStatus {
        let active = self.active_switch_session(session);
        let stored = session_list::row_status(active);
        let id = self.active_switch_thread_id(session);
        use hisyocode_core::agent::SessionStatus;
        let thread = match self.live.thread_info(id) {
            Some(thread) if !thread.status.is_exited() => thread,
            _ if self.resources.stopped.contains_key(id) =>
                return RowStatus::Attention(session_list::AttentionReason::Stopped),
            _ => return stored,
        };
        if thread.status == SessionStatus::Idle
            && matches!(session_list::last_turn_status(active), TurnStatus::Failed(_))
        {
            stored
        } else {
            self.live.thread_status(thread)
        }
    }

    pub(super) fn presented_title<'a>(&'a self, session: &'a Session) -> &'a str {
        let key = ThreadKey::of(session);
        let meta = self.sidebar.store.threads.get(&key);
        let named_summary = self.list.index_of(&key).and_then(|index| self.list.sessions.get(index))
            .filter(|session| session.title_from_provider);
        if let Some(title) = hisyocode_core::titles::preferred(named_summary.unwrap_or(session), meta).filter(|title| !title.trim().is_empty()) {
            return title;
        }
        self.live.thread_info(&session.id.0).and_then(|info| info.prompt_title.as_deref())
            .unwrap_or_else(|| session_list::display_title(session))
    }

    pub(super) fn sidebar_session(&self, key: &ThreadKey) -> Option<&Session> {
        if key.0.starts_with('@') {
            let (remote_id, thread_id) = key.0[1..].rsplit_once(':')?;
            let remote = self.remotes.iter().find(|remote| remote.remote.id == remote_id)?;
            return remote.session(&ThreadId(thread_id.to_string()));
        }
        self.list.index_of(key).and_then(|index| self.list.sessions.get(index))
    }

    /// プロジェクトごとの見出し。名前・アイコン・ピン・アーカイブを反映する。
    pub fn project_sections(&self) -> Vec<(String, String, Vec<ThreadKey>)> {
        sidebar_index::project_sections(&self.list.sessions, &self.sidebar.store, &self.refresh.frame.projects, self.fill.sidebar.sort)
    }

    pub fn project_label(&self) -> String {
        let fallback = self.current_project();
        let Some(cwd) = self.active_cwd() else {
            return fallback;
        };
        let store = hisyocode_core::project_meta::load(&hisyocode_core::sys::home_dir());
        hisyocode_core::project_meta::label(hisyocode_core::project_meta::get(&store, &cwd), &fallback)
    }

    fn bind_key(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        let mut parts = query.split_whitespace();
        let keys = parts.next().unwrap_or("");
        let command = parts.next().unwrap_or("");
        crate::keys::bind(&hisyocode_core::sys::home_dir(), keys, command)?;
        self.settings.data_generation += 1;
        self.fill.note(format!("キーを割り当てました: {keys} → {command}"));
        self.palette.close();
        Ok(())
    }

    fn replace_settings_key(&mut self) -> Result<(), String> {
        let (previous, command) = self
            .settings
            .key_edit
            .as_ref()
            .ok_or("変更するキーを選んでください")?;
        crate::keys::bind_replacing(
            &hisyocode_core::sys::home_dir(),
            &self.palette_query(),
            command,
            Some(previous),
        )?;
        self.settings.key_edit = None;
        self.settings.data_generation += 1;
        self.fill.note("キーを変更しました");
        Ok(())
    }

    fn unassign_key(&mut self) -> Result<(), String> {
        let keys = self.palette_query();
        crate::keys::unassign(&hisyocode_core::sys::home_dir(), &keys)?;
        self.settings.data_generation += 1;
        self.fill.note(format!("割り当てを外しました: {keys}"));
        self.palette.close();
        Ok(())
    }

    /// 割り当ての一覧を出す。
    fn list_keys(&mut self) -> Result<(), String> {
        let lines = crate::keys::display_lines(&hisyocode_core::sys::home_dir(), usize::MAX);
        self.fill.note(format!("キー割り当て\n{}", lines.join("\n")));
        self.palette.close();
        Ok(())
    }

    fn reset_keys(&mut self) -> Result<(), String> {
        crate::keys::reset(&hisyocode_core::sys::home_dir())?;
        self.settings.data_generation += 1;
        self.fill.note("キー割り当てを既定に戻しました");
        self.palette.close();
        Ok(())
    }


    fn service_spec(&self) -> Result<hisyocode_core::resident::Spec, String> {
        let program = crate::settings::find_server_bin()
            .ok_or_else(|| "hisyocode-server が見つかりません".to_string())?;
        Ok(hisyocode_core::resident::Spec::new(
            program,
            hisyocode_core::resident::DEFAULT_BIND.to_string(),
            crate::settings::default_pairing_file(),
        ))
    }

    fn install_service(&mut self) -> Result<(), String> {
        let spec = self.service_spec()?;
        let status = hisyocode_core::resident::install(&hisyocode_core::sys::home_dir(), &spec)?;
        if !self.settings.open || self.settings.page() != crate::settings::Page::Connection {
            self.fill.note(status.message.clone());
        }
        self.last_service = Some(status);
        self.palette.close();
        Ok(())
    }

    fn remove_service(&mut self) -> Result<(), String> {
        let status = hisyocode_core::resident::remove(&hisyocode_core::sys::home_dir())?;
        if !self.settings.open || self.settings.page() != crate::settings::Page::Connection {
            self.fill.note(format!("常駐: {}", status.message));
        }
        self.last_service = Some(status);
        self.palette.close();
        Ok(())
    }

    fn refresh_service(&mut self) -> Result<(), String> {
        let status = hisyocode_core::resident::status(&hisyocode_core::sys::home_dir());
        self.fill.note(format!("常駐: {}", status.message));
        self.last_service = Some(status);
        self.palette.close();
        Ok(())
    }

    pub fn service_label(&self) -> String {
        self.last_service.as_ref().map_or_else(
            || hisyocode_core::resident::status(&hisyocode_core::sys::home_dir()).label(),
            |status| status.message.clone(),
        )
    }

    fn prune_storage(&mut self) -> Result<(), String> {
        let dropped = hisyocode_core::events::prune(
            &hisyocode_core::sys::home_dir(),
            self.sidebar.now_ms.max(1),
            hisyocode_core::events::Retention::default(),
        )
        .map_err(|e| e.to_string())?;
        self.fill.note(format!("古い記録を消しました: {dropped} 件"));
        self.last_prune = Some(dropped);
        self.palette.close();
        Ok(())
    }


    fn open_folder_from_palette(&mut self) -> Result<(), String> {
        let raw = self.palette.query.trim().to_string();
        if raw.is_empty() {
            return self.open_new_thread();
        }
        self.open_folder_path(std::path::Path::new(&raw))
    }

    pub fn open_folder_path(&mut self, path: &std::path::Path) -> Result<(), String> {
        let folder = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        if !folder.exists() {
            return Err("フォルダがありません".into());
        }
        self.open_fresh_local_folder(folder.display().to_string())
    }

    fn open_fresh_local_folder(&mut self, cwd: String) -> Result<(), String> {
        self.open_new_thread()?;
        self.set_fresh_location(None, self.live.selected_location());
        self.set_fresh_folder(cwd);
        Ok(())
    }

    pub fn open_dropped_paths(&mut self, paths: &[std::path::PathBuf]) -> Result<(), String> {
        let Some(first) = paths.first() else {
            return Err("パスがありません".into());
        };
        self.open_folder_path(first)
    }

    pub(crate) fn refresh_git_status(&mut self) {
        let Some(session) = self.list.selected_session() else {
            self.git_status = None;
            self.git_status_cwd = None;
            return;
        };
        let Some(cwd) = session.cwd.clone() else {
            self.git_status = None;
            self.git_status_cwd = None;
            return;
        };
        let now = self.sidebar.now_ms;
        if self.git_status_cwd.as_ref() == Some(&cwd) && now.saturating_sub(self.git_status_at) < 3_000 {
            return;
        }
        self.git_status = Some(refresh::git_status(&cwd));
        self.git_status_cwd = Some(cwd);
        self.git_status_at = now;
    }

    fn insert_chip(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.composer.insert_text(text);
        self.focus = Focus::Composer;
    }

    fn transcript_session(&self) -> Option<&Session> {
        if self.displaying_web_plugin() {
            return None;
        }
        if self.displaying_hermes() {
            return self.hermes.transcript();
        }
        if let Some((remote, thread)) = self.selected_remote() {
            return remote.session(thread);
        }
        self.provider_switch_transcript().map(|(session, _)| session.as_ref()).or_else(|| self.list.selected_session())
    }

    pub(crate) fn transcript_target(&self) -> Option<(ThreadKey, TranscriptRevision)> {
        let key = self.displayed_key()?;
        let revision = if self.displaying_hermes() {
            self.hermes.transcript()?;
            TranscriptRevision::Hermes(self.hermes.transcript_revision)
        } else if let Some((remote, thread)) = self.selected_remote() {
            TranscriptRevision::Snapshot(Arc::downgrade(&remote.session_ref(thread)?))
        } else if let Some((session, _)) = self.provider_switch_transcript() {
            TranscriptRevision::Snapshot(Arc::downgrade(session))
        } else {
            self.list.selected_session()?;
            self.list.selected_detail().map_or(
                TranscriptRevision::Local(self.refresh.revision, self.list.detail_revision),
                |session| TranscriptRevision::Snapshot(Arc::downgrade(session)),
            )
        };
        Some((key, revision))
    }

    pub(crate) fn transcript_snapshot(&self) -> Option<Arc<Session>> {
        if self.displaying_hermes() {
            self.hermes.transcript().map(|session| Arc::new(session.clone()))
        } else if let Some((remote, thread)) = self.selected_remote() {
            remote.session_ref(thread)
        } else {
            self.provider_switch_transcript().map(|(session, _)| session.clone()).or_else(|| self.list.selected_snapshot())
        }
    }

    fn transcript_hit(&self) -> Option<(u32, usize)> {
        if !self.find.open {
            return None;
        }
        self.find.current().map(|hit| (hit.turn, hit.item))
    }

    fn transcript_plan(&self, session: &Session) -> Option<&session_list::TranscriptPlan> {
        if self.displaying_hermes() {
            self.hermes.transcript_plan.as_ref()
        } else if let Some((remote, thread)) = self.selected_remote() {
            remote.transcript_plan(thread)
        } else {
            self.owned_transcript_plan(session)
        }
    }

    fn render_transcript_rows(
        &self,
        rows: &[session_list::TranscriptRow],
        find_scroll: Option<gpui::ScrollHandle>,
        message_scroll: Option<gpui::ScrollHandle>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let _span = ui_diagnostics::span("render.transcript.rows");
        if let [session_list::TranscriptRow::History(pos)] = rows {
            let stub = self.history_stubs().and_then(|stubs| stubs.get(pos));
            let theme = Theme::current();
            return div().min_h(px(56.)).text_color(rgb(theme.fg[2]))
                .child(SharedString::from(stub.and_then(|stub| stub.title.clone()).unwrap_or_default()))
                .into_any_element();
        }
        let Some(session) = self.transcript_session() else {
            return div().into_any_element();
        };
        let local = self.remote_selected.is_none();
        let hit = self.transcript_hit();
        let query = (self.find.open && !self.find.query.trim().is_empty())
            .then_some(self.find.query.as_str());
        let key = self.displayed_key().unwrap_or_else(|| ThreadKey::of(session));
        let pending = local.then(|| self.pending_prompts.get(&key))
            .flatten().map_or(&[][..], Vec::as_slice);
        let auto_resume = self.auto_resume_banner(&key, session).map(|entry| (entry, self.sidebar.now_ms));
        let content = session_list::render_rows(
            session, self.fill.prefs.language, rows, local, self.fill.prefs.transcript_detail, hit, query,
            &self.expanded_tools, &self.expanded_reasoning, &self.markdown_cache, pending, self.visible_live_durations(),
            self.transcript_plan(session), Some((&self.transcript_entrances, self.detail_list_key.is_some())), find_scroll, auto_resume, self.provider_switch_transcript().map(|(_, attributions)| attributions),
            self.message_jump.as_ref().filter(|jump| jump.thread == key).map(|jump| &jump.target),
            message_scroll, cx,
        );
        if self.detail_list_key.is_some() {
            return content.into_any_element();
        }
        let root = cx.entity();
        content.on_children_prepainted(move |bounds, _, cx| {
            root.update(cx, |root, _| {
                let origin = root.detail_scroll.bounds().top() + root.detail_scroll.offset().y;
                root.detail_row_tops.clear();
                root.detail_row_tops.extend(bounds.iter().map(|row| row.top() - origin));
            });
        }).into_any_element()
    }

    /// 仮想リスト各行の高さに関わる状態だけを軽量にハッシュ化する。
    fn detail_row_stamps(
        &self,
        rows: &[session_list::TranscriptRow],
        hit: Option<(u32, usize)>,
    ) -> Vec<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let Some(session) = self.transcript_session() else {
            return Vec::new();
        };
        let thread_key = self.displayed_key().unwrap_or_else(|| ThreadKey::of(session));
        let auto_resume = self.auto_resume_banner(&thread_key, session);
        let cache = self.markdown_cache.borrow();
        let stubs = self.history_stubs();
        let attributions = self.provider_switch_transcript().map(|(_, attributions)| attributions);
        let finding =
            self.find.open && !self.find.query.trim().is_empty();
        rows.iter()
            .map(|row| {
                let mut hasher = DefaultHasher::new();
                match row {
                    session_list::TranscriptRow::History(pos) => {
                        pos.hash(&mut hasher);
                        stubs.and_then(|stubs| stubs.get(pos))
                            .and_then(|stub| stub.title.as_ref()).hash(&mut hasher);
                    }
                    session_list::TranscriptRow::Item(turn_index, item_index) => {
                        let turn = &session.turns[*turn_index];
                        let key = (turn.index, *item_index);
                        0u8.hash(&mut hasher);
                        (hit == Some(key)).hash(&mut hasher);
                        finding.hash(&mut hasher);
                        self.expanded_tools.contains(&key).hash(&mut hasher);
                        if let Some(attribution) = attributions.and_then(|turns| turns.get(*turn_index))
                            .filter(|_| session_list::first_assistant_message(turn, *item_index))
                        {
                            (&attribution.provider, &attribution.model).hash(&mut hasher);
                        }
                        match &turn.items[*item_index] {
                            TurnItem::UserMessage { text }
                            | TurnItem::AssistantMessage { text } => {
                                let mine = matches!(
                                    &turn.items[*item_index],
                                    TurnItem::UserMessage { .. }
                                );
                                (
                                    0u8,
                                    mine,
                                    text.len(),
                                    cache.row_versions(&thread_key, key),
                                )
                                    .hash(&mut hasher);
                            }
                            TurnItem::Error { class, message } => {
                                (1u8, message.len()).hash(&mut hasher);
                                if *class == ErrorClass::UsageLimit && *turn_index + 1 == session.turns.len() {
                                    auto_resume.map(|entry| {
                                        (entry.reset_at_ms, entry.cancelled,
                                            entry.reset_at_ms.saturating_sub(self.sidebar.now_ms).div_ceil(60_000))
                                    }).hash(&mut hasher);
                                }
                            }
                            TurnItem::Command {
                                command, output, ..
                            } => {
                                (2u8, command.len(), output.as_deref().map(str::len))
                                    .hash(&mut hasher);
                            }
                            other => {
                                (
                                    3u8,
                                    std::mem::discriminant(other),
                                    session_list::item_text(other).map(|text| text.len()),
                                )
                                    .hash(&mut hasher);
                            }
                        }
                    }
                    session_list::TranscriptRow::Attachments { turn, range } => {
                        (4u8, range.len(), cache.row_versions(&thread_key, (session.turns[*turn].index, range.start)))
                            .hash(&mut hasher);
                    }
                    session_list::TranscriptRow::Pending(id) =>
                        (5u8, id, cache.row_versions(&thread_key, (u32::MAX, *id))).hash(&mut hasher),
                    session_list::TranscriptRow::WorkLog { open, .. } => {
                        (1u8, *open).hash(&mut hasher);
                    }
                    session_list::TranscriptRow::WorkImages { range, .. } => {
                        (6u8, range.start, range.end).hash(&mut hasher);
                    }
                    session_list::TranscriptRow::WorkMore { hidden, .. } => {
                        (2u8, *hidden).hash(&mut hasher);
                    }
                    session_list::TranscriptRow::WorkItem(turn_index, item_index, _) => {
                        let turn = &session.turns[*turn_index];
                        let key = (turn.index, *item_index);
                        let active = turn.status.is_active();
                        3u8.hash(&mut hasher);
                        (hit == Some(key)).hash(&mut hasher);
                        finding.hash(&mut hasher);
                        match &turn.items[*item_index] {
                            TurnItem::Reasoning { text } => {
                                let open = hit == Some(key)
                                    || ((self.fill.prefs.transcript_detail != TranscriptDetail::Replies)
                                        ^ self.expanded_reasoning
                                            .contains(&(turn.index, *item_index, active)));
                                (0u8, open, open.then_some(text.len())).hash(&mut hasher);
                            }
                            TurnItem::Command {
                                command, output, ..
                            } => {
                                let open = hit == Some(key)
                                    || ((self.fill.prefs.transcript_detail == TranscriptDetail::Tools) ^ self.expanded_tools.contains(&key));
                                (
                                    1u8,
                                    open,
                                    open.then(|| (command.len(), output.as_deref().map(str::len))),
                                )
                                    .hash(&mut hasher);
                            }
                            other => {
                                let open = hit == Some(key)
                                    || ((self.fill.prefs.transcript_detail == TranscriptDetail::Tools) ^ self.expanded_tools.contains(&key));
                                (
                                    2u8,
                                    open,
                                    open.then(|| {
                                        session_list::item_text(other).map(|text| text.len())
                                    }),
                                )
                                    .hash(&mut hasher);
                            }
                        }
                    }
                }
                hasher.finish()
            })
            .collect()
    }

    /// 仮想リストの 1 行だけを再計測対象へ戻し、同じ行を読みかけの位置は保ったままにする。
    fn invalidate_detail_list_row(list: &gpui::ListState, item_ix: usize) {
        let count = list.item_count();
        let top = list.logical_scroll_top();
        let restore = (top.item_ix < count && top.item_ix == item_ix).then_some(top);
        list.splice(item_ix..item_ix + 1, 1);
        if let Some(top) = restore {
            list.scroll_to(top);
        }
    }

    fn prefetch_detail_history(&mut self, hit: Option<(u32, usize)>, drawn: Option<usize>, cx: &mut Context<Self>) {
        let Some(stubs) = self.history_stubs() else { return };
        if let Some((turn, _)) = hit.filter(|hit| Some(*hit) != self.detail_list_hit) {
            let pos = turn as usize;
            if stubs.contains_key(&pos) {
                self.request_history_window(pos.saturating_sub(2)..pos.saturating_add(3), cx);
                return;
            }
        }
        let top = self.detail_list.logical_scroll_top().item_ix;
        let follow_tail = top >= self.detail_list.item_count();
        let (first, last) = if follow_tail {
            // 下端に追従中は、前の描画で並べた行がある場合だけ範囲を見直す。
            let Some(first) = drawn.filter(|_| !self.detail_rows.is_empty()) else {
                self.request_tail_history_window(0..0, cx);
                return;
            };
            let last = self.detail_rows.len() - 1;
            (first.saturating_sub(1).min(last), last)
        } else {
            let first = top.saturating_sub(1);
            if first >= self.detail_rows.len() { return; }
            let bottom = self.detail_list.viewport_bounds().bottom();
            let last = (first..self.detail_rows.len()).take_while(|&ix|
                ix == first || self.detail_list.bounds_for_item(ix + 1).is_some_and(|bounds| bounds.top() < bottom)
            ).last().unwrap_or(first);
            (first, last)
        };
        let mut turns = self.detail_rows[first..=last].iter()
            .map(session_list::TranscriptRow::turn_pos)
            .filter(|&pos| pos != usize::MAX);
        let window = turns.next().map_or(0..0, |first| {
            first.saturating_sub(2)..turns.next_back().unwrap_or(first).saturating_add(3)
        });
        if follow_tail {
            self.request_tail_history_window(window, cx);
        } else {
            self.request_history_window(window, cx);
        }
    }

    fn render_detail(&mut self, content_width: gpui::Pixels, cx: &mut Context<Self>) -> gpui::AnyElement {
        let _span = ui_diagnostics::span("render.transcript");
        let key = self.displayed_key();
        let hit = self.transcript_hit();
        if let Some(key) = &key {
            let opened = if let Some(session) = self.transcript_session() {
                session_list::unobserved_work_logs(session, self.transcript_plan(session), self.work_logs.get(key))
            } else if let Some(session) = self.hermes.transcript() {
                session_list::unobserved_work_logs(session, self.hermes.transcript_plan.as_ref(), self.work_logs.get(key))
            } else {
                Vec::new()
            };
            if !opened.is_empty() {
                let logs = self.work_logs.entry(key.clone()).or_default();
                for group in opened {
                    logs.choices.entry(group).or_default().open.get_or_insert(self.fill.prefs.transcript_detail == TranscriptDetail::Tools);
                    logs.auto_open.insert(group);
                }
            }
        }
        let mut rows = self.transcript_session().map_or_else(Arc::default, |session| {
            let plan = self.transcript_plan(session);
            let logs = self.selected_work_logs();
            plan.and_then(|plan| plan.default_rows(session, self.fill.prefs.transcript_detail, hit, logs)).unwrap_or_else(|| {
                Arc::new(session_list::windowed_rows(session, self.fill.prefs.transcript_detail, hit, logs, self.provider_switch_transcript().is_none().then(|| self.history_stubs()).flatten(), plan))
            })
        });
        let composed = self.provider_switch_transcript().map(|(session, _)| session.clone());
        if let Some((session, prompts)) = self.list.selected_session()
            .filter(|session| self.remote_selected.is_none() && key.as_ref() == Some(&ThreadKey::of(session)))
            .map(|session| composed.as_deref().unwrap_or(session))
            .and_then(|session| self.pending_prompts.get_mut(key.as_ref()?).map(|prompts| (session, prompts)))
        {
            let focused_prompt = self.message_jump.as_ref().and_then(|jump| match jump.target {
                session_list::TranscriptRow::Pending(id) => Some(id),
                _ => None,
            });
            let echo = pending_prompt::reconcile_prompts(session, prompts, Arc::make_mut(&mut rows), focused_prompt);
            if let Some(echo) = echo {
                self.message_jump.as_mut().unwrap().target = echo;
            }
            if prompts.is_empty() {
                self.pending_prompts.remove(key.as_ref().unwrap());
            }
        }
        let message_reveal = self.resolve_message_jump(&rows);
        let now = cx.background_executor().now();
        self.transcript_entrances.retain(|_, started| now.saturating_duration_since(*started) < crate::theme::MOTION_BASE);
        if let Some(key) = key.as_ref() {
            match &self.presented_transcript {
                Some((previous_key, previous_rows)) if previous_key == key => {
                    if !Arc::ptr_eq(previous_rows, &rows) && previous_rows != &rows {
                        let prefix = previous_rows.iter().zip(rows.iter()).take_while(|(a, b)| a == b).count();
                        let existing: BTreeSet<_> = previous_rows[prefix..].iter()
                            .filter_map(session_list::TranscriptRow::appearance_key).collect();
                        for item in rows[prefix..].iter().filter_map(session_list::TranscriptRow::appearance_key) {
                            if !existing.contains(&item) {
                                self.transcript_entrances.insert(item, now);
                            }
                        }
                    }
                }
                _ => {
                    self.transcript_entrances.clear();
                    self.transcript_switch = Some(now);
                }
            }
            self.presented_transcript = Some((key.clone(), rows.clone()));
        }
        let reveal_sent = self.reveal_pending_prompt.take().is_some_and(|(thread, _)| key.as_ref() == Some(&thread));
        let mut detail = div().id("detail").debug_selector(|| "detail".into())
            .tab_group()
            .capture_any_mouse_down(cx.listener(|root, _, _, cx| {
                if root.message_jump.take().is_some() { cx.notify(); }
            }))
            .flex().flex_col().flex_1().items_center().relative()
            .size_full().min_w_0().min_h_0();

        // Keep the same scroll container for this thread once it has grown into a list.
        let offset: f32 = self.detail_scroll.offset().y.into();
        let max: f32 = self.detail_scroll.max_offset().height.into();
        let windowed = self.history_stubs().is_some();
        let virtualized = rows.len() > 32 || (key.is_some() && self.detail_list_key == key)
            || self.history_stubs().is_some_and(|stubs| !stubs.is_empty());
        let follow_work_log = std::mem::take(&mut self.follow_work_log);
        let stamps = if virtualized {
            self.detail_row_stamps(&rows, hit)
        } else {
            Vec::new()
        };
        let away;
        detail = detail.when(self.find.open, |detail| detail.child(self.render_find_bar(content_width, cx)));
        if virtualized {
            let rows_changed = rows != self.detail_rows;
            let stamps_changed = stamps != self.detail_row_stamps;
            if self.detail_list_key != key {
                self.detail_list_key = key.clone();
                self.detail_list.reset(rows.len() + 1);
                self.detail_list_hit = None;
                let previous = self.detail_follow.last_key.borrow_mut().take();
                if key.as_ref().map(|key| &key.0) == previous.as_ref() && max > 0.0 && offset + max > 1.0 {
                    // The old viewport stored pixels. Keep the reader near that position
                    // when the transcript first crosses the virtualization threshold.
                    let previous_count = 32.0;
                    let item_ix = (previous_count * (-offset / max)).floor() as usize;
                    self.detail_list.scroll_to(gpui::ListOffset { item_ix, offset_in_item: px(0.) });
                }
            } else if rows_changed {
                let old = &self.detail_rows;
                let top = self.detail_list.logical_scroll_top();
                let restore = (windowed || self.detail_follow.keep_offset.get()).then(|| {
                    let previous = old.get(top.item_ix.checked_sub(1)?)?;
                    let pos = previous.turn_pos();
                    if pos == usize::MAX {
                        return None;
                    }
                    let first = rows.iter().position(|row| row.turn_pos() == pos)?;
                    let same = rows[first..].iter()
                        .take_while(|row| matches!(row.turn_pos(), candidate if candidate == pos || candidate == usize::MAX))
                        .position(|row| row.same_slot(previous));
                    let keep_offset = same.is_some() || matches!(previous, session_list::TranscriptRow::History(_));
                    Some(gpui::ListOffset {
                        item_ix: first + same.unwrap_or(0) + 1,
                        offset_in_item: if keep_offset { top.offset_in_item } else { px(0.) },
                    })
                }).flatten();
                let prefix = old.iter().zip(rows.iter()).take_while(|(a, b)| a.same_slot(b)).count();
                let suffix = if prefix < old.len() || prefix < rows.len() {
                    let suffix = old[prefix..].iter().rev().zip(rows[prefix..].iter().rev())
                        .take_while(|(a, b)| a.same_slot(b)).count();
                    let range = prefix + 1..old.len() - suffix + 1;
                    let top = self.detail_list.logical_scroll_top();
                    let replace_pending = old.get(top.item_ix.saturating_sub(1)).is_some_and(|row|
                        matches!(row, session_list::TranscriptRow::Pending(_)))
                        && rows.get(top.item_ix.saturating_sub(1)).is_some_and(|row|
                            matches!(row, session_list::TranscriptRow::Item(..) | session_list::TranscriptRow::Attachments { .. }));
                    self.detail_list.splice(range.clone(), rows.len() - prefix - suffix);
                    if replace_pending && range.contains(&top.item_ix) {
                        self.detail_list.scroll_to(top);
                    }
                    suffix
                } else {
                    0
                };
                if let Some(top) = restore {
                    self.detail_list.scroll_to(top);
                }
                for index in 0..prefix {
                    if self.detail_row_stamps.get(index) != stamps.get(index) {
                        Self::invalidate_detail_list_row(&self.detail_list, index + 1);
                    }
                }
                for suffix_offset in 0..suffix {
                    let old_index = old.len() - suffix + suffix_offset;
                    let new_index = rows.len() - suffix + suffix_offset;
                    if self.detail_row_stamps.get(old_index) != stamps.get(new_index) {
                        Self::invalidate_detail_list_row(&self.detail_list, new_index + 1);
                    }
                }
            } else if stamps_changed {
                for (index, stamp) in stamps.iter().enumerate() {
                    if self.detail_row_stamps.get(index) != Some(stamp) {
                        Self::invalidate_detail_list_row(&self.detail_list, index + 1);
                    }
                }
            }
            if rows_changed {
                self.detail_rows = rows;
            }
            if stamps_changed {
                self.detail_row_stamps = stamps;
            }
            if follow_work_log {
                self.detail_list.scroll_to(gpui::ListOffset {
                    item_ix: self.detail_list.item_count(), offset_in_item: px(0.),
                });
            }
            if hit != self.detail_list_hit {
                if let Some(hit) = hit {
                    if let Some(index) = self.transcript_session().and_then(|session|
                        self.detail_rows.iter().position(|row| row.matches(session, hit)))
                    {
                        self.detail_list.scroll_to(gpui::ListOffset { item_ix: index + 1, offset_in_item: px(0.) });
                        self.detail_list_hit = Some(hit);
                    }
                } else {
                    self.detail_list_hit = None;
                }
            }
            let drawn = self.detail_list_drawn.take();
            if let Some(index) = message_reveal {
                let list_index = index + 1; // The list starts with a transcript header.
                let measured = self.detail_list.bounds_for_item(list_index).is_some();
                self.detail_list.scroll_to_reveal_item(list_index);
                if !measured {
                    self.detail_list.scroll_to(gpui::ListOffset { item_ix: list_index, offset_in_item: px(0.) });
                }
            }
            if windowed {
                if let Some(session_list::TranscriptRow::History(turn)) = self.message_jump.as_ref().map(|jump| &jump.target) {
                    self.request_history_window(turn.saturating_sub(2)..turn.saturating_add(3), cx);
                    if !self.refresh.detail_busy {
                        self.message_jump = None;
                    }
                } else {
                    self.prefetch_detail_history(hit, drawn, cx);
                }
            }
            self.detail_follow.keep_offset.set(false);
            if reveal_sent {
                self.detail_list.scroll_to(gpui::ListOffset { item_ix: self.detail_list.item_count(), offset_in_item: px(0.) });
            }
            away = self.detail_list.logical_scroll_top().item_ix < self.detail_list.item_count();
            let rows = self.detail_rows.clone();
            let root = cx.entity();
            let measure_root = root.clone();
            let scroll_root = root.downgrade();
            let has_message_focus = self.message_jump.is_some();
            detail = detail.child(
                // Run before the list's prepaint, using the laid-out width even when
                // the transcript column is already capped at its maximum width.
                gpui::canvas(move |bounds, _, cx| {
                    measure_root.update(cx, |root, _| {
                        let width = bounds.size.width;
                        let previous = root.detail_list_widths.replace((width, content_width));
                        if let Some((old_width, old_content_width)) = previous {
                            let list = &root.detail_list;
                            if old_width == width && old_content_width != content_width {
                                crate::theme::remeasure_text_rows(list, 1.);
                            }
                        }
                    });
                }, move |bounds, (), window, _| {
                    window.on_mouse_event(move |event: &gpui::ScrollWheelEvent, phase, _, cx| {
                        let delta = event.delta.pixel_delta(px(20.)).y;
                        if phase != gpui::DispatchPhase::Capture
                            || (!has_message_focus && delta <= TRANSCRIPT_OVERDRAW)
                            || !bounds.contains(&event.position)
                        {
                            return;
                        }
                        let _ = scroll_root.update(cx, |root, cx| {
                            if root.message_jump.take().is_some() { cx.notify(); }
                            if delta <= TRANSCRIPT_OVERDRAW { return; }
                            let list = &root.detail_list;
                            let top = list.logical_scroll_top();
                            let known_offset = if top.item_ix == list.item_count() {
                                list.max_offset_for_scrollbar().height
                            } else {
                                -list.scroll_px_offset_for_scrollbar().y
                            };
                            if delta <= known_offset {
                                return;
                            }
                            // GPUI's pixel offset ignores unmeasured rows. Continue beyond
                            // the measured prefix using the nominal height of a history row.
                            list.scroll_by(-delta - list.viewport_bounds().size.height);
                            let start = list.logical_scroll_top().item_ix;
                            let remaining = f32::from(delta - known_offset);
                            let advance = (remaining / 56.).ceil() as usize;
                            list.scroll_to(gpui::ListOffset {
                                item_ix: start.saturating_sub(advance), offset_in_item: px(0.),
                            });
                            cx.stop_propagation();
                            cx.notify();
                        });
                    });
                }).absolute().inset_0(),
            ).child(
                gpui::list(self.detail_list.clone(), move |index, _, cx| {
                    root.update(cx, |root, cx| {
                        // Browsing history can paint a much earlier row; don't reuse
                        // that row as a live-edge viewport after a jump to the end.
                        if !away {
                            root.detail_list_drawn = Some(root.detail_list_drawn.map_or(index, |drawn| drawn.min(index)));
                        }
                        // リストの内在幅の計測でも、吹き出しの割合は会話の幅を基準にする。
                        div().w_full().px(crate::theme::SP_4)
                            .child(div().w(content_width).mx_auto()
                                .pt(if index == 0 { crate::theme::SP_3 } else { rows[index - 1].gap_before(index.checked_sub(2).and_then(|previous| rows.get(previous))) })
                                .child(if index == 0 {
                                    root.render_transcript_header(cx).into_any_element()
                                } else {
                                    root.render_transcript_rows(&rows[index - 1..index], None, None, cx)
                                }))
                            .into_any_element()
                    })
                }).flex_1().w_full().min_h_0().pb(crate::theme::SP_4)
            );
        } else {
            self.detail_list_key = None;
            self.detail_row_tops.clear();
            self.detail_list_drawn = None;
            self.detail_row_stamps.clear();
            let find_scroll = if hit != self.detail_list_hit {
                self.detail_list_hit = hit;
                hit.map(|_| self.detail_scroll.clone())
            } else {
                None
            };
            let follow = self.detail_follow.step(key.map(|key| key.0), offset, max)
                || follow_work_log || reveal_sent;
            away = !follow && offset + max > 1.;
            if follow && find_scroll.is_none() && message_reveal.is_none() {
                self.detail_scroll.scroll_to_bottom();
            }
            let mut viewport = div().id("transcript-scroll")
                .flex().flex_col().flex_1().items_center()
                .w_full().min_w_0().min_h_0().overflow_x_hidden().overflow_y_scroll()
                .track_scroll(&self.detail_scroll).px(crate::theme::SP_4)
                .on_scroll_wheel(cx.listener(|root, _, _, cx| {
                    root.message_jump = None;
                    cx.notify();
                }));
            let message_scroll = message_reveal.map(|_| self.detail_scroll.clone());
            viewport.style().restrict_scroll_to_axis = Some(true);
            // A definite width keeps the flex basis and final markdown layout at the same width.
            detail = detail.child(viewport.child(
                div().flex().flex_col().flex_shrink_0().w(content_width).min_w_0()
                    .min_h_full().pt_3().pb_4()
                    .child(self.render_transcript_header(cx))
                    .when(!rows.is_empty(), |content| content.child(self.render_transcript_rows(&rows, find_scroll, message_scroll, cx))),
            ));
        }
        let theme = Theme::current();
        let detail = detail.when(away, |detail| detail.child(
            div().absolute().bottom(crate::theme::SP_2).left_0().right_0()
                .flex().justify_center()
                .child(crate::ui::surface_motion("transcript-latest-motion",
                    icon_button("transcript-latest", Icon::ArrowDown, "最新へ", ButtonVariant::Secondary,
                        false, true, theme)
                        .debug_selector(|| "transcript-latest".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            if root.detail_list_key.is_some() {
                                root.detail_list.scroll_to(gpui::ListOffset {
                                    item_ix: root.detail_list.item_count(), offset_in_item: px(0.),
                                });
                            } else {
                                root.detail_scroll.scroll_to_bottom();
                            }
                            cx.notify();
                        })),
                    crate::theme::MOTION_POP, crate::theme::MOTION_SHIFT,
                )),
        ));
        if let Some(started) = self.transcript_switch.filter(|started|
            now.saturating_duration_since(*started) < crate::theme::MOTION_FAST)
        {
            crate::ui::timed_appearance(detail, started, crate::theme::MOTION_FAST, px(0.)).into_any_element()
        } else {
            detail.into_any_element()
        }
    }

    fn load_thread_account_profile(&mut self, key: &ThreadKey) {
        let Some(session) = self.sidebar_session(key) else { return };
        if !hisyocode_core::account_profiles::supported(session_list::runtime_name(&session.agent))
            || self.live.thread_info(&session.id.0).is_some()
        {
            return;
        }
        let account = self.saved_account_profile(&session.id.0);
        self.thread_accounts.insert(key.clone(), account);
    }

    /// 保存済みのメタに残るアカウント。選んでいない会話でも読める。
    fn saved_account_profile(&self, session_id: &str) -> Option<String> {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        hisyocode_core::event_replay::load_meta(&home, session_id)
            .or_else(|| hisyocode_core::event_replay::thread_id_for(&home, session_id)
                .and_then(|id| hisyocode_core::event_replay::load_meta(&home, &id)))
            .and_then(|meta| meta.account_profile)
    }

    fn thread_account_profile(&self, session: &Session) -> Option<&str> {
        self.live.thread_info(&session.id.0).map_or_else(
            || self.thread_accounts.get(&ThreadKey::of(session)).and_then(|account| account.as_deref()),
            |info| info.account_profile.as_deref(),
        )
    }

    pub(crate) fn local_thread_limit(&self, session: &Session) -> Option<usage_view::ThreadLimit<'_>> {
        let location = self.live.session_location(session);
        let provider = session_list::runtime_name(&session.agent);
        // OpenCode の利用枠は Go だけ。Go 以外のモデルのスレッドには出さない。
        if provider == "opencode" && session.model.provider.as_deref() != Some("opencode-go") {
            return None;
        }
        self.usage_page.thread_limit(None, &self.live, &location, provider, self.thread_account_profile(session))
    }

    fn thread_header_data(&self) -> ThreadHeaderData<'_> {
        let remote = self.selected_remote();
        let session = self.transcript_session();
        let remote_info = remote.and_then(|(remote, thread)| {
            remote.panel.threads.iter().find(|info| &info.thread_id == thread)
        });
        let live = match remote {
            Some((remote, _)) => remote_info.filter(|_| remote.connected()),
            None => session.and_then(|session| self.live.thread_info(&session.id.0)),
        };
        let agent = session.map(|session| {
            (session_list::runtime_name(&session.agent), session_list::agent_label(&session.agent))
        }).or_else(|| live.map(|info| {
            let id = info.provider.as_str();
            (id, crate::live::provider_label(id).to_owned())
        }));
        let limits = match remote {
            Some((remote, _)) => remote_info.and_then(|info| {
                self.usage_page.thread_limit(
                    Some(&remote.remote.id), &remote.panel, &info.location,
                    info.provider.as_str(), info.account_profile.as_deref(),
                )
            }),
            None => session.and_then(|session| self.local_thread_limit(session)),
        };
        let usage = session.map(|session| self.thread_header_usage(session, remote, limits.as_ref().map(|limit| limit.snapshot)));
        ThreadHeaderData { session, remote, live, agent, limits, usage }
    }

    fn render_thread_goal(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        use crate::theme::{R_CHIP, SP_1, SP_2, SP_3, SP_4, SP_8, TEXT_XS};
        use hisyocode_core::session::{duration_text, GoalStatus::*};
        use hisyocode_core::usage::{format_context_tokens, used_percentage};
        let goal = self.transcript_session()?.goal.as_ref()?;
        let theme = Theme::current();
        let (label, color, action) = match goal.status {
            Active => ("目標を追跡中", theme.success, Some(GoalAction::Pause)),
            Paused => ("一時停止中", theme.warn, Some(GoalAction::Resume)),
            Blocked => ("停止中", theme.warn, Some(GoalAction::Resume)),
            UsageLimited => ("利用枠で停止中", theme.warn, Some(GoalAction::Resume)),
            BudgetLimited => ("上限で停止中", theme.warn, Some(GoalAction::Resume)),
            Complete => ("目標を達成", theme.success, None),
        };
        let tokens = |value| format_context_tokens(Some(value));
        let progress = used_percentage(goal.tokens_used, goal.token_budget);
        let usage = if let Some(budget) = goal.token_budget {
            let used_and_budget = format!("{} / {}", tokens(goal.tokens_used), tokens(budget));
            Some(progress.map_or_else(|| used_and_budget.clone(), |percent| format!("{used_and_budget} ({percent:.0}%)")))
        } else {
            (goal.tokens_used > 0).then(|| format!("{} トークン", tokens(goal.tokens_used)))
        };
        let actions = self.goal_thread().is_some().then_some(action.into_iter().chain([GoalAction::Clear]));
        let text = |id, value: String| {
            crate::theme::single_line(value.clone()).flex_shrink_0().debug_selector(move || format!("{id}-{value}"))
        };
        Some(div().id("thread-goal-banner").debug_selector(|| "thread-goal-banner".into())
            .flex().flex_wrap().items_center().gap(SP_2).px(SP_4).py(SP_1)
            .flex_shrink_0().text_size(TEXT_XS).text_color(rgb(theme.fg[1])).bg(rgb(theme.bg[1]))
            .child(text("thread-goal-status", label.into()).px(SP_2).rounded(R_CHIP)
                .text_color(rgb(color)).bg(rgb(theme.bg[2])))
            .child(div().id("thread-goal-objective").debug_selector(|| "thread-goal-objective".into())
                .flex_1().min_w(SP_3).overflow_hidden()
                .tooltip(crate::theme::tooltip(goal.objective.clone())).child(crate::theme::single_line(goal.objective.clone())))
            .children(usage.map(|value| text("thread-goal-tokens", value)))
            .children(progress.map(|percent| div().id("thread-goal-progress").debug_selector(|| "thread-goal-progress".into())
                .flex_shrink_0().w(SP_8).h(px(3.)).rounded_full().bg(rgb(theme.line))
                .child(div().h_full().w(gpui::relative((percent / 100.) as f32)).rounded_full().bg(rgb(color)))))
            .children((goal.time_used_seconds > 0)
                .then(|| text("thread-goal-time", duration_text(goal.time_used_seconds.saturating_mul(1000)))))
            .children(actions.into_iter().flatten().map(|action| {
                crate::ui::compact_button(action.command(), action.label(), crate::ui::ButtonVariant::Secondary, false, true, theme)
                    .flex_shrink_0().debug_selector(move || action.command().into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch(action.command()).err();
                        cx.notify();
                    }))
            })))
    }

    fn render_transcript_detail_button(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        crate::ui::compact_button("transcript-detail", self.label(self.fill.prefs.transcript_detail.label()),
            ButtonVariant::Secondary, false, true, theme)
            .flex_shrink_0()
            .tooltip(crate::theme::tooltip(self.label("会話の表示段階を切り替える")))
            .debug_selector(|| "transcript-detail".into())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.last_error = root.dispatch("detail.cycleTools").err();
                cx.notify();
            }))
    }

    fn render_thread_header(
        &self,
        statuses: &SidebarStatuses,
        content_width: gpui::Pixels,
        data: &ThreadHeaderData<'_>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if self.displaying_web_plugin() { return self.render_web_plugin_header(cx); }
        if self.displaying_hermes() { return self.render_hermes_header(cx); }
        let theme = Theme::current();
        let ThreadHeaderData { session, remote, live, limits, usage, .. } = data;
        let Some(title) = session.map(|session| self.presented_title(session)).or_else(|| remote.map(|(_, thread)| thread.0.as_str())) else {
            return div().into_any_element();
        };
        let status = remote.map_or_else(
            || statuses.get(&ThreadKey::of(session.expect("selected thread"))),
            |(remote, thread)| remote.thread_status(thread),
        );
        let can_interrupt = (self.file_view().is_some() || self.progress_turn().is_none())
            && live.is_some_and(|info| info.status == hisyocode_core::agent::SessionStatus::Running);
        let can_stop = live.is_some_and(|info| !info.status.is_exited());
        let worktree = if remote.is_none() { session.and_then(|session| self.child_worktree_project(session)) } else { None };
        div()
            .id("detail-header")
            .debug_selector(|| "detail-header".into())
            .flex().items_center().justify_center().flex_shrink_0()
            .w_full().min_w_0().px(crate::theme::SP_4)
            .h(crate::theme::TOPBAR_H)
            .border_b_1().border_color(rgb(theme.line))
            .child(
                div().flex().items_center().gap_2().w(content_width).min_w_0().max_w_full()
                    .child(crate::theme::single_line(title.to_owned()).flex_1().min_w(crate::theme::SP_6)
                        .font_weight(gpui::FontWeight::MEDIUM))
                    .child(session_list::status_badge_label(status, self.label(status.label()), theme))
                    .when(content_width >= px(480.), |header| {
                        header.children(usage.as_ref().and_then(|usage| {
                            Self::render_context_usage_bar(usage.context?, theme).map(|bar| {
                                div().id("thread-header-context-usage").relative().flex().items_center().h(px(20.)).flex_shrink_0()
                                    .debug_selector(|| "thread-header-context-usage".into())
                                    .cursor_pointer()
                                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                        root.toggle_thread_info(window, cx);
                                    }))
                                    .on_hover(cx.listener(|root, hovered: &bool, _, cx| {
                                        root.context_gauge_hovered = *hovered;
                                        if *hovered {
                                            root.sync_session_prompts(cx);
                                        }
                                        cx.notify();
                                    }))
                                    .child(bar)
                                    .when(self.context_gauge_hovered && !self.thread_info_open
                                        && crate::theme::hover_tooltips_visible(cx), |gauge| {
                                        gauge.child(context_gauge_hover(usage.lines.clone()))
                                    })
                            })
                        }))
                    })
                    .when(limits.as_ref().is_some_and(|limits| limits.snapshot.windows.iter().any(thread_rate_limit_warning)), |header| {
                        header.child(div().id("thread-rate-limit").debug_selector(|| "thread-rate-limit".into())
                            .flex_shrink_0().text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.warn))
                            .tooltip(crate::theme::tooltip(self.label("利用枠が 80% 以上")))
                            .child(self.label("上限")))
                    })
                    .child(div().id("thread-header-controls").flex().items_center().gap_1().min_w_0()
                        .overflow_x_scroll()
                        .when(session.is_some(), |controls| controls.child(self.render_find_button(cx)))
                        .when_some(worktree, |controls, project| controls.child(
                            icon_button("child-worktree", Icon::Folder, "worktree", ButtonVariant::Ghost, false, true, theme)
                                .debug_selector(|| "child-worktree".into())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.inspect_child_worktree(project.clone()).err();
                                    cx.notify();
                                }))))
                        .child(self.render_terminal_toggle(cx))
                        .child(self.render_right_panel_toggle(cx))
                        .when(can_interrupt || can_stop, |controls| controls.child(
                            div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(rgb(theme.line))))
                        .when(can_interrupt, |controls| controls.child(
                            dispatch_icon_button(cx, "thread-interrupt", Icon::Square, self.label("中断"), "thread.interrupt", theme)))
                        .when(can_stop, |controls| controls.child(
                            dispatch_icon_button(cx, "thread-stop", Icon::CircleStop, self.label("停止"), "thread.stop", theme))))
                    .when(session.is_some(), |header| header.child(self.render_transcript_detail_button(theme, cx)))
                    .child(div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(rgb(theme.line)))
                    .child(div().relative().flex_shrink_0()
                        .child(icon_button("thread-actions", Icon::Ellipsis, self.label("スレッドの操作"),
                            ButtonVariant::Ghost, self.thread_actions_open, true, theme)
                            .debug_selector(|| "thread-actions".into())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let _ = this.dispatch("detail.actions");
                                this.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))
                        .when(self.thread_actions_open, |actions| {
                            actions.child(gpui::deferred(crate::ui::surface_motion("thread-actions-motion",
                                self.render_thread_actions(theme, cx), crate::theme::MOTION_POP, -crate::theme::MOTION_SHIFT))
                                .with_priority(crate::theme::Z_FLOAT))
                        }))
                    .child(div().relative().flex_shrink_0()
                        .child(crate::ui::trigger_icon_button("thread-info", Icon::Info, self.label("スレッド情報"),
                            self.thread_info_open, theme)
                            .debug_selector(|| "thread-info".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.toggle_thread_info(window, cx);
                            })))
                        .when(self.thread_info_open, |info| {
                            info.child(gpui::deferred(
                                div().absolute().right(px(0.)).top(crate::theme::CONTROL_H)
                                    .child(gpui::anchored().anchor(gpui::Corner::TopRight)
                                        .snap_to_window_with_margin(crate::theme::SP_2)
                                        .child(crate::ui::surface_motion("thread-info-motion", self.render_thread_info_popover(data, window, theme, cx),
                                            crate::theme::MOTION_POP, -crate::theme::MOTION_SHIFT))),
                            ).with_priority(crate::theme::Z_FLOAT))
                        })),
            )
            .into_any_element()
    }

    fn toggle_thread_info(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.dispatch("detail.info");
        if self.thread_info_open {
            self.sync_session_prompts(cx);
        }
        self.ensure_focus(cx).focus(window);
        cx.notify();
    }

    fn render_thread_info_popover(
        &self,
        data: &ThreadHeaderData<'_>,
        window: &Window,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let prefs = &self.fill.prefs.thread_info;
        let viewport = window.viewport_size();
        let margin = (crate::theme::SP_2 + window.client_inset().unwrap_or_default()) * 2.;
        let header_height = crate::theme::TOPBAR_H.to_pixels(window.rem_size());
        crate::ui::popover_surface(theme).id("thread-info-popover")
            .debug_selector(|| "thread-info-popover".into())
            .w(px(THREAD_INFO_WIDTH).min((viewport.width - margin).max(px(0.))))
            .max_h((viewport.height - header_height * 2. - margin).max(px(0.)))
            .overflow_y_scroll().p(crate::theme::SP_3).flex().flex_col().gap_2()
            .text_size(crate::theme::TEXT_XS)
            .child(self.render_thread_info(data, true, cx))
            .child(div().flex().flex_col().flex_shrink_0().gap_2()
                .border_t_1().border_color(rgb(theme.line)).pt_2()
                .child(self.render_thread_info_toggle("visible", "フロートを表示", None, prefs.visible, theme, cx))
                .when(prefs.visible, |controls| {
                    controls.child(div().flex().child(
                        crate::ui::compact_button("thread-info-items", "フロートの項目",
                            ButtonVariant::Ghost, self.thread_info_items_open, true, theme)
                            .debug_selector(|| "thread-info-items".into())
                            .px_0()
                            .child(disclosure_icon(self.thread_info_items_open, theme))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.thread_info_items_open = !root.thread_info_items_open;
                                cx.notify();
                            }))
                    ))
                    .when(self.thread_info_items_open, |controls| {
                        controls.children(THREAD_INFO_ITEMS.iter().map(|&(id, label, item)| {
                            self.render_thread_info_toggle(id, label, Some(item), !prefs.hidden.contains(&item), theme, cx)
                        }))
                    })
                }))
    }

    fn render_thread_info_toggle(
        &self,
        id: &'static str,
        label: &'static str,
        item: Option<ThreadInfoItem>,
        enabled: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div().flex().items_center().justify_between().gap_2().child(label)
            .child(crate::ui::toggle_switch(format!("thread-info-toggle-{id}"), label, enabled, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let prefs = &mut root.fill.prefs.thread_info;
                    if let Some(item) = item {
                        if !prefs.hidden.remove(&item) {
                            prefs.hidden.insert(item);
                        }
                    } else {
                        prefs.visible = !prefs.visible;
                        if prefs.visible {
                            root.thread_info_chip_open = true;
                        } else {
                            root.thread_info_items_open = false;
                        }
                    }
                    if root.state_writer.is_some() || root.desktop_services {
                        root.last_error = root.save_ui_preferences().err();
                    }
                    cx.notify();
                })))
    }

    fn show_thread_info_card(&self, has_limits: bool) -> bool {
        let prefs = &self.fill.prefs.thread_info;
        prefs.visible && THREAD_INFO_ITEMS.iter().any(|(_, _, item)| {
            !prefs.hidden.contains(item) && (*item != ThreadInfoItem::Usage || has_limits)
        })
            && self.displayed_key().is_some() && self.file_view().is_none()
            && !self.displaying_hermes() && !self.displaying_web_plugin()
    }

    fn thread_limits_can_appear(&self) -> bool {
        !self.settings.open && !self.usage_page.open && !self.new_thread.open
            && (self.thread_info_open || (self.thread_info_card_wide || self.thread_info_chip_open)
                && self.show_thread_info_card(true))
    }

    fn show_thread_info_cost(&self) -> bool {
        self.thread_info_open
            || (self.thread_info_card_wide || self.thread_info_chip_open)
                && self.show_thread_info_card(false)
                && !self.fill.prefs.thread_info.hidden.contains(&ThreadInfoItem::Cost)
    }

    fn render_thread_info_card(
        &self,
        data: &ThreadHeaderData<'_>,
        window: &Window,
        auto_collapsed: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let collapsed = !self.fill.prefs.thread_info.expanded
            && (self.fill.prefs.thread_info.collapsed || auto_collapsed);
        let view_height = window.viewport_size().height;
        let shell = div().id("thread-info-card-shell")
            .debug_selector(|| "thread-info-card-shell".into())
            .flex().flex_col().min_w_0().overflow_hidden()
            .child(if collapsed {
                self.render_thread_info_pill(data, cx).into_any_element()
            } else {
                crate::ui::thread_info_float_surface(theme).id("thread-info-card")
                    .debug_selector(|| "thread-info-float-card".into())
                    .w(px(THREAD_INFO_WIDTH)).max_w_full().min_h_0().max_h_full()
                    .overflow_y_scroll().p(crate::theme::SP_3).text_size(crate::theme::TEXT_XS)
                    .child(div().flex().justify_end().pb_1()
                        .child(icon_button("thread-info-collapse", Icon::Minimize2, "縮小",
                            ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "thread-info-collapse".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.fill.prefs.thread_info.collapsed = true;
                                root.fill.prefs.thread_info.expanded = false;
                                root.thread_info_animation_started = Some(Instant::now());
                                root.thread_info_animation_revision = root.thread_info_animation_revision.wrapping_add(1);
                                if root.state_writer.is_some() || root.desktop_services {
                                    root.last_error = root.save_ui_preferences().err();
                                }
                                cx.notify();
                            }))))
                    .child(self.render_thread_info(data, false, cx))
                    .into_any_element()
            });
        let animate = self.thread_info_animation_started.is_some_and(|started| {
            started.elapsed() < crate::theme::MOTION_BASE
                && (!self.desktop_services || window.is_window_active())
                && (!self.desktop_services || !crate::theme::reduce_motion(cx))
        });
        if animate {
            shell.with_animation(("thread-info-animation", self.thread_info_animation_revision), Animation::new(crate::theme::MOTION_BASE)
                .with_easing(crate::theme::ease_out), move |shell, progress| {
                let from_width = if collapsed { THREAD_INFO_WIDTH } else { THREAD_INFO_PILL_WIDTH };
                let to_width = if collapsed { THREAD_INFO_PILL_WIDTH } else { THREAD_INFO_WIDTH };
                let from_height = if collapsed { view_height * 0.35 } else { px(36.) };
                let to_height = if collapsed { px(36.) } else { view_height * 0.35 };
                shell.w(px(from_width + (to_width - from_width) * progress))
                    .max_h(from_height + (to_height - from_height) * progress)
                    .opacity(0.7 + progress * 0.3)
            })
            .into_any_element()
        } else {
            if collapsed {
                shell.w(px(THREAD_INFO_PILL_WIDTH)).h(px(36.)).max_h(px(36.)).into_any_element()
            } else {
                shell.w(px(THREAD_INFO_WIDTH)).into_any_element()
            }
        }
    }

    fn render_thread_info_pill(
        &self,
        data: &ThreadHeaderData<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let logo = data.agent.as_ref().and_then(|(id, _)| crate::ui::provider_logo(id, px(15.)));
        let model = self.current_model_label().unwrap_or_else(|| self.label("スレッド情報").into());
        let context = data.usage.as_ref().and_then(|usage| {
            let context = usage.context?;
            hisyocode_core::usage::used_percentage(context.used, context.max)
                .map(|percent| format!("{percent:.0}%"))
        });
        let rate = data.limits.as_ref().and_then(|limits| {
            limits.snapshot.windows.iter()
                .find(|window| window.window_minutes == Some(300))
                .or_else(|| limits.snapshot.windows.first())
                .map(|window| format!("{} {:.0}%", hisyocode_core::usage::window_label(window), window.used_percent))
        });
        let cost = data.usage.as_ref().and_then(|usage| {
            usage.breakdown.as_ref().and_then(|usage| Self::thread_cost_label(&usage.total))
        });
        let summary = [Some(model), context, rate, cost]
            .into_iter().flatten().collect::<Vec<_>>().join(" · ");
        crate::ui::popover_surface(theme).id("thread-info-pill")
            .debug_selector(|| "thread-info-pill".into())
            .w(px(THREAD_INFO_PILL_WIDTH)).max_w_full().h(px(36.))
            .px_2().flex().items_center().gap_2().overflow_hidden()
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.fill.prefs.thread_info.collapsed = false;
                root.fill.prefs.thread_info.expanded = true;
                root.thread_info_animation_started = Some(Instant::now());
                root.thread_info_animation_revision = root.thread_info_animation_revision.wrapping_add(1);
                if root.state_writer.is_some() || root.desktop_services {
                    root.last_error = root.save_ui_preferences().err();
                }
                cx.notify();
            }))
            .children(logo)
            .child(crate::theme::single_line(summary).flex_1().min_w_0().text_size(crate::theme::TEXT_MICRO))
            .child(icon_button("thread-info-expand", Icon::Maximize2, "拡大",
                ButtonVariant::Ghost, false, true, theme)
                .debug_selector(|| "thread-info-expand".into()))
    }

    fn render_thread_info(
        &self,
        data: &ThreadHeaderData<'_>,
        popover: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ThreadHeaderData { session, remote, live, agent, limits, usage } = data;
        let visible = |item| popover || !self.fill.prefs.thread_info.hidden.contains(&item);
        let picker_open = self.project_git.picker && popover == self.thread_info_open;
        let theme = Theme::current();
        let location = live.map(|info| &info.location).or_else(|| session.and_then(|session| session.location.as_ref()));
        let location_name = match remote {
            Some((remote, _)) => location.map_or_else(|| remote.remote.name.clone(), |loc| remote.location_label(loc)),
            None => crate::live::location_label(location.unwrap_or(&Location::Native)),
        };
        let identity = match &agent {
            Some((_, agent)) => session_list::join_meta([agent.as_str(), &location_name]),
            None => location_name,
        };
        let account = agent.as_ref()
            .filter(|(id, _)| visible(ThreadInfoItem::Account) && hisyocode_core::account_profiles::supported(id))
            .and_then(|(id, _)| match remote {
                // Labels live on the other PC, so a remote thread shows the folder name.
                Some(_) => live.map(|info| hisyocode_core::account_profiles::display_name(
                    &Default::default(), info.account_profile.as_deref())),
                None => session.map(|session| self.account_label(id, self.thread_account_profile(session))),
            });
        let cwd = session.and_then(|session| session.cwd.as_ref());
        let branches = self.project_git.branches.as_ref();
        let branch = match (branches, session) {
            (Some(branches), _) => Some(branches.current.as_deref().unwrap_or("detached HEAD")),
            (None, Some(session)) => self.git_status.as_ref()
                .filter(|_| remote.is_none() && session.cwd == self.git_status_cwd)
                .and_then(|git| git.branch.as_deref())
                .or_else(|| session.git.as_ref().and_then(|git| git.branch.as_deref())),
            _ => None,
        };
        let editor_path = cwd.filter(|_| remote.is_none() && visible(ThreadInfoItem::Editor)).and_then(|cwd| {
            let project = Self::local_project(cwd, self.composer_location()).ok()?;
            hisyocode_core::project_files::filesystem_root(&project).ok()
        });
        let folder_visible = visible(ThreadInfoItem::Folder) && cwd.is_some_and(|cwd| !cwd.as_os_str().is_empty());
        let mut editor = editor_path.map(|path| {
            icon_button("thread-info-editor", Icon::ExternalLink, "エディタで開く",
                ButtonVariant::Ghost, false, true, theme)
                .debug_selector(|| "thread-info-editor".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.close_thread_info();
                    root.last_error = root.command_with_value("file.openEditor", &path.to_string_lossy()).err();
                    cx.notify();
                }))
        });
        div().flex().flex_col().flex_shrink_0().gap_2().min_w_0()
            .when(visible(ThreadInfoItem::Identity), |panel| panel.child(div()
                .debug_selector(|| "thread-info-identity".into()).flex().items_center().gap_1().min_w_0().flex_shrink_0()
                .children(agent.as_ref().and_then(|(id, _)| crate::ui::provider_logo(id, px(14.))))
                .child(thread_info_value(cx, "thread-identity", &identity, crate::theme::single_line(identity.clone())))))
            .when_some(account, |panel, account| panel.child(div()
                .debug_selector(|| "thread-info-account".into()).flex().items_center().gap_2().min_w_0()
                .child(div().flex_shrink_0().text_color(rgb(theme.fg[1])).child("アカウント"))
                .child(thread_info_value(cx, "thread-account", &account, crate::theme::single_line(account.clone())))))
            .when_some(cwd.filter(|_| folder_visible), |panel, cwd| {
                let path = cwd.to_string_lossy().into_owned();
                let folder = if hisyocode_core::worktrees::is_scratch_path_str(&cwd.to_string_lossy()) {
                    "一時作業".to_owned()
                } else {
                    cwd.file_name().map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| display_path(cwd))
                };
                panel.child(div().flex().min_w_0().items_center().justify_between()
                    .gap(crate::theme::SP_2)
                    .child(thread_header_context(cx, "chip-cwd", "フォルダ", folder, path, theme))
                    .children(editor.take()))

            })
            .when_some(branch.filter(|branch| visible(ThreadInfoItem::Branch) && !branch.trim().is_empty()), |panel, branch| {
                panel.child(div().flex().items_center().justify_between().gap(crate::theme::SP_2).min_w_0()
                    .child(thread_header_context(cx, "chip-branch", "ブランチ", branch.to_owned(), branch.to_owned(), theme))
                    .when(branches.is_some(), |row| {
                        let switching = self.project_git.switching;
                        row.child(icon_button("composer-branch", Icon::GitBranch,
                            if switching { "切り替え中…" } else { "ブランチを選ぶ" },
                            ButtonVariant::Ghost, picker_open, !switching, theme)
                            .debug_selector(|| "composer-branch".into())
                            .when(!switching, |button| button.on_click(
                                cx.listener(|root, _: &ClickEvent, window, cx| {
                                    root.project_git.picker = !root.project_git.picker;
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }))))
                    }))
            })
            .when_some(branches.zip(branch).filter(|_| picker_open && visible(ThreadInfoItem::Branch)), |panel, (branches, branch)| {
                panel.child(self.render_branch_picker(branches, branch, cx))
            })
            .when(remote.is_none(), |panel| {
                let changes = visible(ThreadInfoItem::Changes);
                let pr = changes.then(|| self.render_github_pr_status(theme, cx)).flatten();
                let links = if changes { self.render_thread_links(theme, cx) } else { Vec::new() };
                let branches = branches.filter(|_| changes);
                if pr.is_none() && links.is_empty() && branches.is_none() && editor.is_none() {
                    return panel;
                }
                panel.child(div().flex().flex_wrap().gap_1().children(pr).children(links)
                    .when_some(branches, |row, branches| {
                        let label = if branches.changed == 0 { "差分".into() } else { format!("変更 {} 件", branches.changed) };
                        row.child(toolbar_button("thread-info-diff", &label, "差分を開く", theme)
                            .debug_selector(|| "thread-info-diff".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.close_thread_info();
                                root.project_git.picker = false;
                                root.show_panel_tab(right_panel::PanelTab::Diff);
                                cx.notify();
                            })))
                    })
                    .children(editor))
            })
            .when(visible(ThreadInfoItem::Model), |panel| {
                let has_model_table = visible(ThreadInfoItem::Cost)
                    && usage.as_ref().and_then(|usage| usage.breakdown.as_ref())
                        .is_some_and(|usage| !usage.models.is_empty());
                panel.children(usage.as_ref().and_then(|usage| self.render_header_usage(usage, theme, cx)))
                    .children(self.thread_context_breakdown().map(|data| render_thread_context_breakdown(data, theme)))
                    .when(!has_model_table, |panel| panel.children(self.current_model_label().map(|model| {
                        div().flex().flex_col().gap(crate::theme::SP_1)
                            .child(crate::ui::section_heading("モデル", theme))
                            .child(thread_cost_row(&model, Default::default(), [false; 5], false))
                    })))
            })
            .when(visible(ThreadInfoItem::Usage), |panel| {
                panel.children(limits.as_ref().map(|limit| limit.render(self.sidebar.now_ms, theme)))
            })
            .when(visible(ThreadInfoItem::Cost), |panel| panel
                .children(usage.as_ref().map(|usage| self.render_thread_cost(usage, data, theme))))
    }

    fn thread_header_usage(
        &self,
        session: &Session,
        remote: Option<(&RemotePanel, &ThreadId)>,
        limits: Option<&hisyocode_core::agent::RateLimitSnapshot>,
    ) -> ThreadHeaderUsage {
        use hisyocode_core::usage::used_percentage;
        let key = remote.map_or_else(|| ThreadKey::of(session), |(remote, thread)| remote.key(thread));
        let provider = session_list::runtime_name(&session.agent);
        let breakdown = match remote {
            Some(_) => self.refresh.remote_usage.as_ref().filter(|(loaded, _)| *loaded == key).map(|(_, usage)| usage),
            None => self.refresh.usage_for(&key),
        }.cloned().or_else(|| (!self.desktop_services).then(|| Arc::new(
            ThreadBreakdown::from_session(session, provider, &ModelPrefs::default(), None)
        )));
        let compact_off = remote.is_none() && session.agent == AgentKind::Claude && !self.fill.prefs.claude_auto_compact;
        let context = session.context.as_ref().map(|context| {
            let max = crate::live::context_window_max(Some(context), session.model.model.as_deref())
                .filter(|max| *max > 0);
            let threshold = (session.agent == AgentKind::Claude && !compact_off).then(|| {
                context.auto_compact_threshold.or_else(|| self.refresh.compact_threshold_for(&key))
                    .filter(|threshold| *threshold > 0)
            }).flatten();
            HeaderContextUsage { used: context.used, max, threshold }
        });
        let mut lines = Vec::new();
        if let Some(context) = context {
            let short = |tokens| hisyocode_core::usage::format_context_tokens(Some(tokens));
            let used = short(context.used);
            lines.push(match context.max.zip(used_percentage(context.used, context.max)) {
                Some((max, percent)) => format!("コンテキスト {used} / {} トークン ({percent:.1}%)", short(max)),
                None => format!("コンテキスト {used} トークン"),
            });
            if let Some(threshold) = context.threshold {
                lines.push(format!("自動圧縮 {} トークン", short(threshold)));
            }
            if compact_off {
                lines.push("自動圧縮 オフ".into());
            }
        }
        if let Some(data) = self.thread_context_breakdown() {
            let mut categories: Vec<_> = data.categories.iter().collect();
            categories.sort_by_key(|category| std::cmp::Reverse(category.tokens));
            let summary = categories.into_iter().take(3).map(|category| {
                let tokens = hisyocode_core::usage::format_context_tokens(Some(category.tokens));
                format!("{} {tokens}", category.label)
            }).collect::<Vec<_>>().join(" · ");
            lines.push(format!("{}: {summary}", thread_context_breakdown_title(data)));
        }
        if let Some(totals) = breakdown.as_ref().map(|usage| &usage.total) {
            if let Some(cost) = Self::thread_cost_label(totals) {
                lines.push(totals.tier_note().map_or_else(
                    || format!("スレッドの費用 {cost}"),
                    |note| format!("スレッドの費用 {cost}（{note}）"),
                ));
            }
        }
        let tokens = session_list::token_usage_text(breakdown.as_ref().filter(|usage| !usage.models.is_empty())
            .map_or(&session.usage, |usage| &usage.total.tokens));
        if !tokens.is_empty() {
            lines.push(tokens);
        }
        if let Some(snapshot) = limits {
            if let Some(plan) = snapshot.plan.as_deref().and_then(hisyocode_core::usage::plan_label) {
                lines.push(format!("{} {plan}", session_list::agent_label(&session.agent)));
            }
            for limit in &snapshot.windows {
                lines.push(hisyocode_core::usage::window_summary(limit, self.sidebar.now_ms));
            }
        }
        let agy_tokens = breakdown.as_ref().filter(|usage| {
            hisyocode_core::usage_history::is_agy(provider) && !usage.models.is_empty()
        }).map(|usage| usage.total.token_count());
        ThreadHeaderUsage { context, agy_tokens, breakdown, turns: session.turns.len(), lines }
    }

    fn render_header_usage(&self, data: &ThreadHeaderUsage, theme: Theme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        use hisyocode_core::usage::format_context_tokens;
        let mut row = div().flex().items_center().gap_1().min_w_0();
        if let Some(context) = data.context {
            let used = format_context_tokens(Some(context.used));
            let context_label = context.max.map_or(used.clone(), |max| format!("{used} / {}", format_context_tokens(Some(max))));
            row = row.child(thread_info_value(cx, "thread-context-usage", &context_label,
                div().flex_shrink_0().child(context_label.clone())))
                .children(Self::render_context_usage_bar(context, theme));
        } else if let Some(total) = data.agy_tokens {
            use hisyocode_core::usage::format_tokens;
            let value = format!("{} トークン", format_tokens(total));
            row = row.child(thread_info_value(cx, "thread-context-usage", &value,
                div().flex_shrink_0().child(value.clone())));
        }
        let has_tokens = data.context.is_some() || data.agy_tokens.is_some();
        has_tokens.then(|| div().id("header-usage").flex().flex_col().gap(crate::theme::SP_1)
            .text_color(rgb(theme.fg[1])).child(row)
            .when(!data.lines.is_empty(), |usage| usage.tooltip(crate::theme::tooltip(data.lines.join("\n")))))
    }

    fn thread_cost_label(totals: &Totals) -> Option<String> {
        totals.cost.map(|_| usage_view::amount(totals, false))
    }

    fn render_thread_cost(&self, data: &ThreadHeaderUsage, header: &ThreadHeaderData<'_>, theme: Theme) -> gpui::Div {
        let table = data.breakdown.as_ref().filter(|usage| !usage.models.is_empty());
        let today = self.today_usage().and_then(Self::thread_cost_label);
        div().debug_selector(|| "thread-cost".into()).flex().flex_col().gap(crate::theme::SP_1)
            .when(table.is_some() || today.is_some() || data.turns > 0, |panel| {
                panel.border_t_1().border_color(rgb(theme.line)).pt(crate::theme::SP_2)
            })
            .when_some(table, |panel, usage| {
                let columns = thread_cost_values(&usage.total).map(|value| !value.is_empty());
                panel.child(thread_cost_row("モデル", ["入力", "出力", "読込", "書込", "費用"].map(str::to_owned), columns, false))
                    .children(usage.models.iter().map(|(model, total)| {
                        let id = model.as_deref().unwrap_or_default();
                        let label = header.agent.as_ref().zip(header.session).map_or_else(|| id.to_owned(), |((provider, _), session)| {
                            let location = self.live.session_location(session);
                            header.remote.map_or_else(|| self.models.display_name(provider, &location, id),
                                |(remote, _)| remote.models.display_name(provider, &location, id)).to_owned()
                        });
                        thread_cost_row(&label, thread_cost_values(total), columns, true)
                    }))
                    .child(thread_cost_row("合計", thread_cost_values(&usage.total), columns, true)
                        .border_t_1().border_color(rgb(theme.line)).pt(crate::theme::SP_1))
            })
            .when(data.turns > 0, |panel| panel.child(div().flex().justify_between().text_color(rgb(theme.fg[1]))
                .child(format!("{} ターン", data.turns))
                .when(table.is_some_and(|usage| usage.total.unpriced && usage.total.cost.is_some()),
                    |row| row.child("価格判明分"))))
            .when_some(today, |panel, today| panel.child(
                div().debug_selector(|| "thread-cost-today".into()).child(format!("今日 {today}"))
            ))
    }

    fn render_context_usage_bar(
        context: HeaderContextUsage,
        theme: Theme,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        use hisyocode_core::usage::{auto_compact_tick, used_percentage};
        let percent = used_percentage(context.used, context.max)?;
        let tick = auto_compact_tick(context.threshold, context.max);
        let fill = if percent >= 90.0 { theme.danger } else if percent >= 80.0 { theme.warn } else { theme.fg[1] };
        Some(div().id("context-usage-bar").debug_selector(|| "context-usage-bar".into())
            .relative().flex_shrink_0().w(px(36.)).h(px(4.))
            .rounded_full().bg(rgb(theme.line))
            .child(div().h_full().w(gpui::relative((percent / 100.0) as f32)).rounded_full().bg(rgb(fill)))
            .when_some(tick, |bar, tick| bar.child(div().absolute().left(gpui::relative(tick))
                .top(px(0.)).bottom(px(0.)).w(px(1.)).bg(rgb(theme.fg[0])))))
    }

    fn progress_turn(&self) -> Option<&hisyocode_core::session::Turn> {
        self.transcript_session()?.turns.last().filter(|turn| turn.status.is_active())
    }

    fn visible_live_durations(&self) -> Option<&live_duration::LiveDurations> {
        self.live_durations.as_ref().filter(|_| self.can_paint_over_main_view())
    }

    pub(super) fn shimmer_label(&self, id: &str, text: impl Into<SharedString>, theme: Theme) -> gpui::AnyElement {
        if self.can_paint_over_main_view() {
            if let Some(spinner) = &self.turn_spinner {
                return spinner.shimmer_text(id, text, theme.fg[1], theme.fg[0]).into_any_element();
            }
        }
        self.clear_shimmer_label(id);
        div().whitespace_nowrap().text_color(rgb(theme.fg[1])).child(text.into()).into_any_element()
    }

    pub(super) fn clear_shimmer_label(&self, id: &str) {
        if let Some(spinner) = &self.turn_spinner {
            spinner.clear_shimmer(id);
        }
    }

    fn elapsed_label(&self, start: u64, format: live_duration::Format) -> gpui::Div {
        live_duration::label(self.visible_live_durations(), start, format)
    }

    fn render_turn_progress(&self) -> Option<gpui::Stateful<gpui::Div>> {
        let Some(turn) = self.progress_turn() else {
            self.clear_shimmer_label("turn-progress-activity");
            return None;
        };
        let theme = Theme::current();
        let TurnProgress { files, commands, activity, activity_monospace } = self.displaying_hermes().then(|| self.hermes.progress()).flatten()
            .or_else(|| self.selected_remote()
                .and_then(|(remote, thread)| remote.progress(thread)))
            .or_else(|| self.displayed_key().and_then(|key| self.refresh.progress_for(&key)))
            .unwrap_or_else(|| self.turn_progress_cache.get_or_init(|| TurnProgress::from_turn(turn)));
        let status = hisyocode_core::tool_view::turn_activity_status(turn);
        Some(div().id("turn-progress").debug_selector(|| "turn-progress".into())
            .flex().items_center().gap_2().w_full().min_w_0().flex_shrink_0().py_1()
            .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
            .child(self.turn_spinner_icon(theme.accent))
            .when_some(turn.started_at, |row, at| row.child(self.elapsed_label(at, live_duration::Format::Clock)))
            .child(div().flex_1().min_w_0().overflow_hidden()
                .when(*activity_monospace && status.is_none(), |label| label.font_family(crate::theme::font_mono()))
                .child(self.shimmer_label("turn-progress-activity", status.map_or_else(|| activity.clone(), Into::into), theme)))
            .when(*files > 0, |row| row.child(progress_count("turn-files", Icon::FileDiff, *files, "編集ファイル", theme)))
            .when(*commands > 0, |row| row.child(progress_count("turn-commands", Icon::Terminal, *commands, "コマンド", theme))))
    }

    fn render_acp_reconnect(&self) -> Option<gpui::Stateful<gpui::Div>> {
        if !self.desktop_services || self.displaying_hermes() || self.displaying_web_plugin() || self.remote_selected.is_some() {
            return None;
        }
        let key = self.selected_key()?;
        let reconnecting = self.refresh.reconnecting.contains_key(&key);
        if !reconnecting && !self.can_reconnect_acp(&key) {
            return None;
        }
        let theme = Theme::current();
        let row = div().id("acp-reconnect-row").flex().items_center().py_1()
            .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]));
        if reconnecting {
            Some(row.child(self.shimmer_label("acp-reconnect", "再接続中…", theme)))
        } else {
            self.clear_shimmer_label("acp-reconnect");
            None
        }
    }

    fn render_find_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        crate::ui::command_icon_button("find.open", Icon::Search, self.label("検索"), "find.open", ButtonVariant::Ghost,
            self.find.open, true, Theme::current())
            .debug_selector(|| "find.open".into())
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.activate_from_button("find.open", window, cx);
            }))
    }

    fn render_find_bar(&self, width: gpui::Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let mut body = div().w(width).min_w_0().flex_shrink_0();
        if self.find.open {
            body = body.child(
                div()
                    .id("find-bar")
                    .flex()
                    .items_center()
                    .gap_2()
                    .mb_2()
                    .w_full()
                    .min_w(px(0.))
                    .mt(crate::theme::SP_3)
                    .h(crate::theme::CONTROL_H)
                    .px(crate::theme::SP_2_5)
                    .rounded(crate::theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.bg[2]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(
                        div()
                            .id("find-query")
                            .flex_1()
                            .min_w(px(0.))
                            .px_2()
                            .py(px(2.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(if self.focus == Focus::Find {
                                theme.ring
                            } else {
                                theme.line_strong
                            }))
                            .bg(rgb(theme.card))
                            .cursor_text()
                            .child(input_field(&self.text_input, InputField::Find, &self.find.query, self.label("検索…"), cx))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.ensure_focus(cx).focus(window);
                                this.focus = Focus::Find;
                                cx.notify();
                            })),
                    )
                    .child(SharedString::from(self.find.status()))
                    .child(
                        div()
                            .id("find-prev")
                            .debug_selector(|| "find-prev".into())
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme.card)))
                            .child(SharedString::from("前へ"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("find.prev");
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("find-next")
                            .debug_selector(|| "find-next".into())
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme.card)))
                            .child(SharedString::from("次へ"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("find.next");
                                cx.notify();
                            })),
                    )
                    .child(
                        crate::ui::icon_close_button("find-close", "検索を閉じる", theme)
                            .debug_selector(|| "find-close".into())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.find.close();
                                if this.focus == Focus::Find {
                                    this.focus = Focus::List;
                                }
                                cx.notify();
                            })),
                    ),
            );
            if let Some(hit) = self.find.current() {
                let snippet = hit.snippet.replace('\n', " ");
                body = body.child(
                    div()
                        .id("find-snippet")
                        .mb_2()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .text_color(rgb(theme.fg[1]))
                        .child(crate::session_list::prose_line(
                            &snippet,
                            theme,
                            Some(self.find.query.as_str()),
                        )),
                );
            }
        }
        body
    }

    fn render_transcript_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let _span = ui_diagnostics::span("render.transcript.header");
        let theme = Theme::current();
        let mut body = div().flex().flex_col().flex_1().min_w_0().w_full();
        if self.displaying_web_plugin() { return body.child(self.render_web_plugin_body(cx)); }
        if self.displaying_hermes() { return body.child(self.render_hermes_transcript(cx)); }
        if let Some((remote, thread)) = self.selected_remote() {
            return body.when_some(remote.session(thread), |body, session| {
                body.child(session_list::session_detail_header(session, &[], cx))
            });
        }
        if let Some(session) = self.list.selected_session() {
            if let Some(git) = self.git_status.as_ref().filter(|_| session.cwd == self.git_status_cwd) {
                let mut lines = Vec::new();
                if let Some((behind, ahead)) = git.ahead_behind {
                    if behind > 0 || ahead > 0 {
                        lines.push(format!("遅れ {behind} / 進み {ahead}"));
                    }
                }
                if !git.changes.is_empty() {
                    lines.push(format!("未コミット {} 件", git.changes.len()));
                    for change in git.changes.iter().take(6) {
                        lines.push(format!("{} {}", change.status, display_path_with_style(std::path::Path::new(&change.path), session.cwd.as_deref().is_some_and(is_linux_path))));
                    }
                    if git.changes.len() > 6 {
                        lines.push(format!("ほか {} 件", git.changes.len() - 6));
                    }
                }
                if !lines.is_empty() {
                    body = body.child(
                        div()
                            .id("git-status")
                            .mb(crate::theme::SP_3)
                            .flex()
                            .flex_col()
                            .gap_1()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .children(lines.into_iter().map(|line| {
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .whitespace_normal()
                                    .child(SharedString::from(line))
                            })),
                    );
                }
            }
            let comments = self.diff_comment_lines();
            if !comments.is_empty() {
                body = body.child(
                    div()
                        .id("diff-comments")
                        .mb_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .w_full()
                        .min_w(px(0.))
                        .text_color(rgb(theme.fg[1]))
                        .children(comments.into_iter().map(|line| {
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .whitespace_normal()
                                .child(SharedString::from(line))
                        })),
                );
            }
            body = body.child(session_list::session_detail_header(session, &self.list.sessions, cx));
        } else if self.active_login_terminal_ref().is_none() && !self.initial_list_pending() {
            body = body.child(self.empty_conversation(theme, cx));
        }
        body.when(self.active_login_terminal_ref().is_some(), |body| {
            body.child(self.render_login_terminal(cx))
        })
    }

    fn empty_conversation(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let no_workspaces = self.workspaces.workspaces.is_empty();
        let no_threads = self.list.sessions.is_empty() && self.remotes.is_empty();
        let (glyph, title, action) = if no_workspaces {
            (Icon::Folder, "ワークスペースがありません", "フォルダを追加")
        } else if !no_threads {
            (Icon::MessageSquare, self.label("スレッドを開いていません"), self.label("新規スレッド"))
        } else {
            (Icon::MessageSquare, self.label("スレッドがありません"), self.label("新規スレッド"))
        };
        crate::ui::empty_page(glyph, title, theme)
            .child(crate::ui::compact_button("empty-conversation-action", action, ButtonVariant::Primary,
                false, true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    if no_workspaces {
                        root.edit_workspace(None);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    } else {
                        root.activate_from_button("thread.new", window, cx);
                    }
                })))
    }

    fn close_provider_terminal(&mut self) {
        let pending = self.pending_login.take();
        if let Some(key) = self.active_login_terminal.take() {
            if pending.is_none() && !key.starts_with("update:") {
                self.login_terminals.remove(&key);
            }
        }
        self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
        self.settings.focus_nav = self.settings.open;
    }

    pub(crate) fn render_login_terminal(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = Theme::current();
        if let Some(terminal) = self.active_login_terminal_ref() {
            let id = terminal.id;
            let title = self.active_login_terminal.as_ref().filter(|_| self.pending_login.is_none())
                .and_then(|key| self.settings.provider_status.iter().find_map(|(name, place, _)| {
                    (provider_updates::terminal_key(name, place) == *key)
                        .then(|| format!("{name} · {} · 更新", crate::live::location_label(place)))
                })).unwrap_or_else(|| "端末".into());
            return div().id("login-terminal-pane").mt_4().px(crate::theme::SP_3).py(crate::theme::SP_2).rounded(crate::theme::R_SM).bg(rgb(theme.log)).text_color(rgb(theme.fg[0])).font_family(crate::theme::font_mono()).text_size(crate::theme::TEXT_XS).w_full().min_w(px(0.))
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, _, window, cx| {
                    if this.active_login_terminal_ref().is_some_and(|terminal| terminal.id == id) {
                        this.focus = Focus::LoginTerminal;
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    }
                }))
                .child(div().flex().justify_between().child(SharedString::from(title))
                    .child(div().id("login-terminal-close").child(SharedString::from("閉じる")).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if this.active_login_terminal_ref().is_some_and(|terminal| terminal.id == id) {
                            this.close_provider_terminal();
                            cx.notify();
                        }
                    }))))
                .children(terminal.lines.iter().cloned()
                    .map(|line| div().w_full().min_w(px(0.)).whitespace_normal().child(line)))
                .when(self.focus == Focus::LoginTerminal, |pane| {
                    pane.child(
                        div()
                            .when(self.is_composing(), |overlay| {
                                overlay
                                    .px_1()
                                    .rounded(px(4.))
                                    .bg(rgb(theme.card))
                                    .border_1()
                                    .border_color(rgb(theme.ring))
                            })
                            .child(text_input::terminal_input_field(&self.text_input, "login", cx)),
                    )
                }).into_any_element();
        }
        div().into_any_element()
    }

    fn render_approval_dock(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let (request, count) = if self.displaying_hermes() {
            (self.hermes.approval(), self.hermes.prompt_count())
        } else if self.remote_selected.is_some() {
            (self.remote_approvals().next(), self.remote_approvals().count())
        } else {
            (self.local_approvals().next().map(|(_, request)| request), self.local_approvals().count())
        };
        let full_command = request.and_then(|request| match &request.kind {
            ApprovalKind::Command { command, .. } => Some(command.as_str()),
            _ => None,
        });
        // 今の質問の選択肢。（依頼 ID, 質問の番号, 複数選択, 選んだ番号, 選択肢）。
        let mut question_options = None;
        let live = request.map(|request| {
            let kind = match &request.kind {
                hisyocode_core::agent::ApprovalKind::Command { command, .. } => {
                    format!("コマンド  {}", approval_command_label(command))
                },
                hisyocode_core::agent::ApprovalKind::FileChange { summary, .. } => format!("ファイル  {summary}"),
                hisyocode_core::agent::ApprovalKind::Permissions { summary } => format!("権限  {summary}"),
                ApprovalKind::UserInput { prompt, .. } if self.displaying_hermes() => format!("入力  {prompt}"),
                ApprovalKind::UserInput { questions, prompt } => {
                    let key = self.selected_remote().map(|(remote, thread)| remote.key(thread))
                        .or_else(|| self.local_approvals().next().map(|(owner, _)| ThreadKey(owner.0.clone())));
                    let target = key.map(|key| (key, request.id.clone()));
                    let index = target.as_ref().and_then(|target| self.input_answers.get(target)).map_or(0, BTreeMap::len);
                    if let Some(question) = questions.get(index) {
                        let chosen = target.as_ref().and_then(|target| self.input_choices.get(target))
                            .filter(|(at, _)| *at == index).map(|(_, chosen)| chosen.clone()).unwrap_or_default();
                        question_options = (!question.options.is_empty()).then(|| (
                            request.id.clone(), index, question.multi_select, chosen, &question.options[..],
                        ));
                        let progress = if questions.len() > 1 { format!("{}/{}  ", index + 1, questions.len()) } else { String::new() };
                        format!("{progress}{}  {}", question.header, question.question)
                    } else { prompt.clone() }
                }
                hisyocode_core::agent::ApprovalKind::Other { summary } => summary.clone(),
            };
            (kind, matches!(request.kind, ApprovalKind::UserInput { .. }), count)
        });
        let Some((body, is_input, total)) = live else {
            return div().id("approval-dock-empty").into_any();
        };
        let rest = total.saturating_sub(1);
        let mut dock = div()
            .id("approval-dock")
            .debug_selector(|| "approval-dock".into())
            .mb_2()
            .flex()
            .flex_col()
            .gap_2()
            .w_full().min_w_0().flex_shrink_0()
            .px(crate::theme::SP_3)
            .py(crate::theme::SP_3)
            .rounded(crate::theme::R_LG)
            .bg(rgb(theme.card))
            .border_1()
            .border_color(rgb(theme.warn))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(rgb(theme.fg[0]))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(icon(Icon::ShieldAlert, crate::theme::SP_4, theme.warn))
                    .child(if is_input { "質問".to_owned() } else if rest > 0 {
                        format!("承認 · あと {rest} 件")
                    } else { "承認".to_owned() }),
            )
            .child(
                div().id("approval-body").min_w_0().w_full().max_h(px(88.))
                    .overflow_y_scroll().px_3().py_2().rounded(crate::theme::R_SM)
                    .border_1().border_color(rgb(theme.line))
                    .bg(rgb(theme.log))
                    .font_family(crate::theme::font_mono())
                    .text_size(crate::theme::TEXT_XS)
                    .when_some(full_command, |body, command| body.tooltip(crate::theme::tooltip(command.to_owned())))
                    .child(session_list::stacked_text(&body, theme, None)),
            );
        let reason = request.and_then(|request| request.reason.as_deref());
        let diff = request.and_then(|request| request.diff.as_deref());
        if let Some(reason) = reason {
            dock = dock.child(div().id("approval-reason").min_w_0().w_full().px_1()
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .child(SharedString::from(reason.to_owned())));
        }
        if let Some(diff) = diff {
            dock = dock.child(div().id("approval-diff").debug_selector(|| "approval-diff".into())
                .min_w_0().w_full().max_h(px(220.)).overflow_y_scroll().rounded(crate::theme::R_SM)
                .border_1().border_color(rgb(theme.line)).bg(rgb(theme.log))
                .font_family(crate::theme::font_mono()).text_size(crate::theme::TEXT_XS)
                .children(diff.lines().map(|line| {
                    let mark = line.chars().next();
                    div().px_2().whitespace_nowrap().min_w_full()
                        .when(mark == Some('+'), |row| row.bg(Theme::mix(theme.success, theme.card, 13)))
                        .when(mark == Some('-'), |row| row.bg(Theme::mix(theme.danger, theme.card, 13)))
                        .when(line.starts_with("@@"), |row| row.text_color(rgb(theme.fg[1])))
                        .child(SharedString::from(line.to_owned()))
                })));
        }
        if let Some((approval_id, question, _, chosen, options)) = question_options {
            dock = dock.child(div().flex().flex_col()
                .children(options.iter().enumerate().map(|(index, option)| {
                    let approval_id = approval_id.clone();
                    crate::ui::choice_row(("question-option", index), option.label.clone(), option.description.clone(),
                        chosen.contains(&index), theme)
                        .debug_selector(move || format!("question-option-{index}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.choose_input_option(&approval_id, question, index).err();
                            cx.notify();
                        }))
                })));
        }
        let actions = div().flex().flex_wrap().flex_shrink_0().justify_end().gap_1();
        let hermes_choices = self.displaying_hermes().then(|| self.hermes.prompt_choices()).flatten();
        let choice = |name: &str| hermes_choices.is_none_or(|choices| choices.iter().any(|choice| choice == name));
        dock = dock.child(if self.displaying_hermes() && self.hermes.approval_answer_pending {
            actions
        } else if is_input {
            actions
                .child(button(cx, "approval-skip", "スキップ", 0, theme.danger, "approval.deny"))
                .child(button(cx, "approval-send", "送信", theme.accent, theme.on_accent, "approval.answer"))
        } else {
            let always_label = if self.displaying_hermes() && choice("session") {
                "常に許可".to_string()
            } else {
                keys::approval_always_label()
            };
            actions
                .when(choice("deny"), |actions| actions.child(button(cx, "approval-deny", &keys::approval_deny_label(), 0, theme.danger, "approval.deny")))
                .when(self.displaying_hermes() && choice("session"), |actions| actions.child(
                    button(cx, "hermes-approval-session", "このセッションで許可", 0, theme.fg[0], "hermes.approvalSession")))
                .when(choice("always"), |actions| actions.child(button(cx, "approval-always",
                    &always_label, 0, theme.fg[0], "approval.always")))
                .when(choice("once"), |actions| actions.child(button(cx, "approval-allow",
                    &keys::approval_allow_label(), theme.accent, theme.on_accent, "approval.allow")))
        });
        crate::ui::surface_motion("approval-dock-motion", dock,
            crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT).into_any_element()
    }

    fn one_line(text: &str, max: usize) -> String {
        let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let chars: Vec<char> = flat.chars().collect();
        if chars.len() <= max {
            return flat;
        }
        let mut out: String = chars[..max].iter().collect();
        out.push('…');
        out
    }

    fn render_composer_notices(&self, width: gpui::Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        crate::ui::animated_height("composer-notice-height", width, div().flex().flex_col().min_w_0()
            .children(self.provider_switch_banner(theme, cx))
            .children(self.delegation_mention_notice().map(|notice| {
                crate::ui::toast("delegate-mention", theme).child(notice)
            }))
            .when_some(self.sidebar.visible_toast(), |parent, toast| {
                let revision = toast.revision;
                let body = crate::ui::toast("undo-toast", theme)
                    .on_hover(cx.listener(move |root, hovered: &bool, _, _| {
                        root.sidebar.set_toast_hovered(revision, *hovered);
                    }))
                    .debug_selector(|| "undo-toast".into())
                    .child(SharedString::from(toast.message.clone()))
                    .when(toast.undoable && !self.sidebar.last_undos.is_empty(), |body| {
                        body.child(command_button(cx, "thread.undo", "取り消す", theme))
                    });
                parent.child(div().w_full().flex().justify_center().py_1().child(
                    gpui::deferred(crate::ui::surface_motion(("undo-toast-motion", revision), body,
                        crate::theme::MOTION_POP, crate::theme::MOTION_SHIFT)).with_priority(crate::theme::Z_TOAST),
                ))
            })
            .children(self.resources.strained.iter().map(|(kind, text)| {
                let (command, label, id) = match kind {
                    hisyocode_core::resources::Strain::Memory => ("settings.resources", "リソース", "strain-memory"),
                    hisyocode_core::resources::Strain::Disk => ("settings.data", "データ", "strain-disk"),
                };
                let kind = *kind;
                div().py(crate::theme::SP_2).min_w_0().child(
                    crate::ui::error_banner_shell(theme)
                        .id(id)
                        .child(div().flex_1().min_w_0().child(text.clone()))
                        .child(command_button(cx, command, label, theme))
                        .child(crate::ui::icon_close_button((id, 1usize), "閉じる", theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.dismiss_strain(kind);
                                cx.notify();
                            }))))
            }))
            .when_some(self.shown_error(), |parent, error| {
                let translated = i18n::format_error(self.fill.prefs.language, error);
                let (message, detail) = translated.split_once('\n').unwrap_or((&translated, &translated));
                let has_detail = message != detail;
                let expanded = self.expanded_error.as_ref() == Some(error);
                let error_key = error.clone();
                let caption = div().flex_1().min_w_0().child(message.to_owned());
                #[cfg(test)]
                let caption = crate::theme::hover_test::measure_label(caption, message.to_owned().into());
                let summary = crate::ui::error_banner_shell(theme)
                    .id("conversation-error")
                    .child(caption.id("conversation-error-text"))
                    .when(has_detail, |banner| banner.child(
                        crate::ui::compact_button("conversation-error-details", self.label("詳細"), crate::ui::ButtonVariant::Ghost, expanded, true, theme)
                            .debug_selector(|| "conversation-error-details".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.expanded_error = (!expanded).then(|| error_key.clone());
                                cx.notify();
                            })),
                    ))
                    .child(crate::ui::icon_close_button("conversation-error-close", self.label("エラーを閉じる"), theme)
                        .debug_selector(|| "conversation-error-close".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.dismiss_shown_error();
                            root.expanded_error = None;
                            cx.notify();
                        })));
                let detail = detail.to_owned();
                let notice_top = self.composer.notice_top.clone();
                parent.child(crate::ui::surface_motion("conversation-error-motion",
                    div().py(crate::theme::SP_2).min_w_0()
                        .on_children_prepainted(move |bounds, _, _| notice_top.set(bounds.first().map(|b| b.top())))
                        .child(summary)
                        .when(has_detail && expanded, |banner| banner.child(crate::ui::error_banner_details(detail, theme))),
                    crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT))
            }), crate::theme::MOTION_BASE)
    }

    fn render_context_chips(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let Some(session) = self.list.selected_session() else {
            return div().id("context-chips-empty").into_any();
        };
        let mut chips: Vec<(String, String, String)> = Vec::new();
        let key = ThreadKey::of(session);
        for (index, link) in self.sidebar.store.threads.get(&key).map(|meta| meta.links.as_slice()).unwrap_or_default().iter().enumerate() {
            let kind = if link.kind == hisyocode_core::prlink::LinkKind::Issue { "Issue" } else { "PR" };
            let label = format!("{kind} #{}", link.number);
            let value = if link.url.is_empty() { label.clone() } else { link.url.clone() };
            chips.push((format!("chip-pr-{index}"), label, value));
        }
        if let Some(file) = self.file_view() {
            let name = file
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| file.path.display().to_string());
            chips.push(("chip-file".into(), format!("ファイル {name}"), file.path.display().to_string()));
        }
        if session.cwd == self.refresh.frame.comment_cwd {
            for (index, comment) in self.refresh.frame.comments.iter()
                .take(3)
                .enumerate()
            {
                chips.push((
                    format!("chip-comment-{index}"),
                    format!("コメント {}", hisyocode_core::diff_comments::location_label(comment)),
                    comment.body.clone(),
                ));
            }
        }
        div()
            .id("context-chips")
            .flex()
            .flex_wrap()
            .gap_2()
            .px(crate::theme::SP_4)
            .pb(crate::theme::SP_1)
            .w_full()
            .min_w(px(0.))
            .children(chips.into_iter().map(|(id, label, value)| {
                div()
                    .id(SharedString::from(id))
                    .px_2()
                    .rounded(crate::theme::R_SM)
                    .bg(rgb(theme.bg[2]))
                    .text_color(rgb(theme.fg[1]))
                    .child(SharedString::from(label))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.insert_chip(&value);
                        cx.notify();
                    }))
            }))
            .into_any()
    }

    /// 直前の操作の結果と、選択中スレッドのカードを、出す順に返す（id と本文）。
    pub fn fill_panel_items(&self) -> Vec<(&'static str, String)> {
        let selected = self.displayed_key().map(|key| key.0);
        let cards_here = self.fill.cards_for.is_some() && self.fill.cards_for == selected;
        let status = self.fill.status.clone();
        let mut items = Vec::new();
        if let Some(text) = status {
            items.push(("fill-status", text));
        }
        // 計画は本文に出さないので、選択中スレッドにあればカードに出す。
        if let Some(session) = self.list.selected_session() {
            let steps = crate::fill::selected_plan_steps(session);
            if !steps.is_empty() {
                items.push(("plan-card", hisyocode_core::plan_card::format(&steps)));
            }
        }
        if let Some(text) = self.fill.detail_cards.clone().filter(|_| cards_here) {
            items.push(("detail-cards", text));
        }
        items
    }

    /// 直前の操作の結果と、選択中スレッドのカード。送信欄の行とは分けて縦に積む。
    fn render_fill_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let items = self.fill_panel_cache.get_or_init(|| self.fill_panel_items());
        if items.is_empty() {
            return div().id("fill-panel-empty").into_any();
        }
        div()
            .id("fill-panel")
            .flex()
            .flex_col()
            .gap_1()
            .px(crate::theme::SP_4)
            .pb(crate::theme::SP_1)
            .w_full()
            .min_w(px(0.))
            .max_h(px(220.))
            .overflow_y_scroll()
            .text_sm()
            .children(items.iter().map(|(id, text)| {
                let id = *id;
                let card = id == "plan-card" || id == "detail-cards";
                let row = div().id(id).min_w_0().child(session_list::stacked_text(text, theme, None));
                let row = row.when(id == "plan-card", |row| {
                    row.child(crate::ui::compact_button("plan-card-edit", "計画を編集", crate::ui::ButtonVariant::Secondary, false, true, theme)
                        .debug_selector(|| "plan-card-edit".into())
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, window, cx| {
                            root.activate_from_button("panel.plan", window, cx);
                        })))
                });
                if card {
                    row.p_2()
                        .rounded(crate::theme::R_SM)
                        .bg(rgb(theme.bg[2]))
                        .text_color(rgb(theme.fg[1]))
                } else {
                    row.text_color(rgb(theme.fg[1]))
                }
            }))
            .into_any()
    }

    fn render_suggestions(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.suggestions.is_empty() {
            return None;
        }
        let theme = Theme::current();
        Some(div()
            .id("prompt-suggestions")
            .debug_selector(|| "prompt-suggestions".into())
            .flex()
            .flex_wrap()
            .flex_shrink_0()
            .gap_2()
            .px(crate::theme::SP_4)
            .pb(crate::theme::SP_1)
            .children(self.suggestions.clone().into_iter().enumerate().map(|(index, text)| {
                let command_index = index + 1;
                let mut chip = div()
                    .id(SharedString::from(format!("suggest-{index}")))
                    .occlude()
                    .px_2()
                    .rounded(crate::theme::R_SM)
                    .bg(rgb(theme.bg[2]))
                    .text_color(rgb(theme.fg[1]));
                chip = if index == 0 && self.suggestion_keys_active() {
                    chip.child(div().flex().items_center().gap(crate::theme::SP_1)
                        .child(SharedString::from(text)).child(crate::ui::kbd_badge("Tab", theme)))
                } else {
                    chip.child(SharedString::from(text))
                };
                chip
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.palette.query = command_index.to_string();
                        let _ = this.dispatch("prompt.use");
                        cx.notify();
                    }))
            }))
            .into_any())
    }

    fn render_slash(
        &mut self,
        max_height: gpui::Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        self.refresh_discovered_slash(cx);
        self.refresh_mention_index(cx);
        if self.hash_mention_dismissed.as_ref().is_some_and(|(draft, caret)| {
            draft != &self.composer.draft || *caret != self.composer_caret()
        }) {
            self.hash_mention_dismissed = None;
        }
        let items = self.completion_items();
        if items.is_empty() {
            if !self.slash_draft.is_empty() {
                self.slash_draft.clear();
                self.reset_slash_highlight();
            }
            return None;
        }
        self.update_slash_draft();
        let theme = Theme::current();
        let highlight = self.slash_highlight.min(items.len() - 1);
        let row_height = crate::theme::CONTROL_H.to_pixels(window.rem_size());
        let list = div()
            .id("slash-completion-rows")
            .max_h((row_height * 10.).min(max_height))
            .overflow_y_scroll()
            .track_scroll(&self.slash_scroll)
            .debug_selector(|| "slash-completion-list".into())
            .children(
                items.into_iter()
                    .enumerate()
                    .map(|(index, (command, description))| {
                        let apply_command = command.clone();
                        let command_label = SharedString::from(command);
                        div()
                            .id(("slash-item", index))
                            .debug_selector(move || format!("slash-item-{index}"))
                            .flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .h(crate::theme::CONTROL_H)
                            .px(crate::theme::SP_2_5)
                            .rounded(crate::theme::R_SM)
                            .bg(rgb(if index == highlight {
                                theme.bg[2]
                            } else {
                                theme.card
                            }))
                            .hover(|style| style.bg(rgb(theme.bg[2])))
                            .cursor_pointer()
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.apply_completion(&apply_command);
                                root.focus = Focus::Composer;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .font_family(crate::theme::font_mono())
                                    .text_size(crate::theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[0]))
                                    .id(("slash-command", index))
                                    .debug_selector(|| format!("slash-command-{command_label}"))
                                    .child(command_label),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(crate::theme::TEXT_XS)
                                            .text_color(rgb(theme.fg[1]))
                                            .child(SharedString::from(description)),
                                    )
                                    .when(index == highlight, |row| {
                                        row.child(crate::ui::kbd_badge("Tab", theme))
                                    }),
                            )
                    }),
            );
        Some(crate::ui::popover_surface(theme)
            .id("slash-completions")
            .debug_selector(|| "slash-completions-popup".into())
            .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w_full()
            .max_w(px(self.window_widths(window).content))
            .p_1()
            .gap_0p5()
            .child(list)
            .into_any())
    }

    fn render_composer_popups(
        &mut self,
        width: gpui::Pixels,
        viewport_height: gpui::Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let slash = self.render_slash(viewport_height * 0.5, window, cx);
        let suggestions = (!self.new_thread.open).then(|| self.render_suggestions(cx)).flatten();
        if slash.is_none() && suggestions.is_none() {
            return None;
        }
        Some(div().absolute().top_0().left(crate::theme::SP_4).child(
            gpui::deferred(gpui::anchored()
                .anchor(gpui::Corner::BottomLeft)
                .snap_to_window_with_margin(crate::theme::SP_2)
                .child(
                    div()
                        .id("composer-popups")
                        .flex()
                        .flex_col()
                        .w(width)
                        .children(slash)
                        .when_some(suggestions, |popup, suggestions| {
                            popup.child(div().id("composer-suggestions").max_h(viewport_height * 0.18)
                                .overflow_y_scroll().child(suggestions))
                        }),
                ))
                .with_priority(crate::theme::Z_FLOAT),
        ).into_any())
    }

}

fn toolbar_button_tooltip<'a>(label: &str, tooltip: &'a str) -> Option<&'a str> {
    (!tooltip.is_empty() && tooltip != label).then_some(tooltip)
}

pub(crate) fn toolbar_button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    tooltip: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    toolbar_button_shell(id, label, tooltip, theme).child(toolbar_button_label(label.to_owned()))
}

fn toolbar_button_label(label: impl Into<SharedString>) -> gpui::Div {
    // GPUI replaces the shell's text refinement when the hover color applies.
    crate::theme::single_line(label).text_size(crate::theme::TEXT_XS)
}

fn toolbar_button_shell(
    id: impl Into<gpui::ElementId>,
    label: &str,
    tooltip: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::ui::button_shell(id, crate::ui::ButtonVariant::Ghost, false, true, theme)
        .when_some(toolbar_button_tooltip(label, tooltip), |button, tip| {
            button.tooltip(crate::theme::tooltip(tip.to_owned()))
        })
        .flex_shrink_0().min_w(crate::theme::CONTROL_SM_H).h(crate::theme::CONTROL_SM_H).px_2()
}

fn thread_context_breakdown_title(data: &hisyocode_core::session_prompts::ContextBreakdown) -> &'static str {
    use hisyocode_core::session_prompts::ContextBreakdownSource;

    match data.source {
        ContextBreakdownSource::Reported => "コンテキスト内訳",
        ContextBreakdownSource::Transcript => "コンテキスト内訳（概算）",
    }
}

fn render_thread_context_breakdown(
    data: &hisyocode_core::session_prompts::ContextBreakdown,
    theme: Theme,
) -> gpui::Div {
    use crate::theme::{SP_1, SP_1_5, SP_2};
    use hisyocode_core::{session_prompts::ContextBreakdownSource, usage::format_context_tokens};

    let sum: f64 = data.categories.iter().map(|category| category.tokens as f64).sum();
    let denominator = match data.source {
        ContextBreakdownSource::Reported => data.window_tokens.filter(|window| *window > 0)
            .map_or(sum, |window| window as f64),
        ContextBreakdownSource::Transcript => sum,
    }.max(1.);
    let colors = [theme.accent, theme.info, theme.warn, theme.success, theme.fg[1], theme.idle, theme.done, theme.fg[2]];
    let mut bar = div().flex().w_full().h(SP_1).rounded_full().overflow_hidden().bg(rgb(theme.line));
    let mut rows = Vec::with_capacity(data.categories.len());
    for (index, category) in data.categories.iter().enumerate() {
        let fraction = category.tokens as f64 / denominator;
        let color = rgb(colors[index % colors.len()]);
        bar = bar.child(div().h_full().flex_shrink_0().w(gpui::relative(fraction.min(1.) as f32)).bg(color));
        let value = format!("{} · {:.1}%", format_context_tokens(Some(category.tokens)), fraction * 100.);
        rows.push(div().flex().items_center().gap(SP_2).min_w_0()
            .child(div().w(SP_1_5).h(SP_1_5).flex_shrink_0().rounded_full().bg(color))
            .child(crate::theme::single_line(category.label.clone()).flex_1().min_w_0())
            .child(div().flex_shrink_0().text_color(rgb(theme.fg[1]))
                .debug_selector({
                    let label = format!("{} {value}", category.label);
                    move || label.clone()
                })
                .child(value)));
    }
    div().debug_selector(|| "thread-context-breakdown".into())
        .flex().flex_col().gap(SP_1)
        .child(crate::ui::section_heading(thread_context_breakdown_title(data), theme))
        .child(bar)
        .children(rows)
}

fn context_gauge_hover(lines: Vec<String>) -> impl IntoElement {
    gpui::canvas(move |anchor, window, cx| {
        let viewport = window.content_mask().bounds;
        if !anchor.intersect(&viewport).contains(&window.mouse_position()) {
            return;
        }
        let margin = crate::theme::SP_2;
        let max_width = (viewport.size.width - margin * 2.).min(px(360.));
        let mut panel = crate::theme::tooltip_panel().max_w(max_width)
            .debug_selector(|| "context-gauge-hover".into())
            .flex().flex_col().gap_1()
            .children(lines.into_iter().map(|label| {
                div().child(label.clone()).debug_selector(move || label.clone())
            })).into_any_element();
        let panel_size = panel.layout_as_root(
            size(gpui::AvailableSpace::Definite(max_width), gpui::AvailableSpace::MaxContent),
            window, cx,
        );
        let x = anchor.left().min(viewport.right() - panel_size.width - margin).max(viewport.left() + margin);
        let y = anchor.bottom().min(viewport.bottom() - panel_size.height - margin).max(viewport.top() + margin);
        window.defer_draw(panel, gpui::point(x, y), crate::theme::Z_FLOAT);
    }, |_, (), _, _| {}).absolute().inset_0()
}

fn thread_cost_values(totals: &Totals) -> [String; 5] {
    let tokens = &totals.tokens;
    let [input, output, read, write] = [tokens.input, tokens.output, tokens.cached_input, tokens.cache_write]
        .map(|count| if count == 0 { String::new() } else {
            hisyocode_core::usage::format_tokens(count).replace('K', "k")
        });
    let cost = totals.cost.map(|_| usage_view::amount(totals, false)).unwrap_or_default();
    [input, output, read, write, cost]
}

fn thread_cost_row(model: &str, values: [String; 5], columns: [bool; 5], numeric: bool) -> gpui::Div {
    let selector = format!("thread-cost-row-{model}");
    div().debug_selector(move || selector.clone()).flex().items_center().min_w_0().gap_1()
        .child(crate::theme::single_line(model.to_owned()).flex_1().min_w_0())
        .children(values.into_iter().zip(columns).enumerate().filter(|(_, (_, show))| *show).map(|(index, (value, _))| {
            div().w(if index == 4 { crate::theme::THREAD_INFO_COST_W } else { crate::theme::SP_8 }).flex_shrink_0().text_right().whitespace_nowrap()
                .when(numeric, |cell| cell.font_family(crate::theme::font_mono()))
                .when(!value.is_empty(), |cell| {
                    let selector = format!("thread-cost-value-{value}");
                    cell.child(value).debug_selector(move || selector.clone())
                })
        }))
}

fn thread_header_context(
    cx: &mut Context<RootView>,
    id: &'static str,
    heading: &'static str,
    label: String,
    value: String,
    theme: Theme,
) -> impl IntoElement {
    let selector = format!("{id}-{label}");
    let selection = SelectableText::new(TextRegion::ThreadInfo(id), value.as_str().into(), None, cx);
    let value_label = selection.span(0..value.len()).atom(crate::theme::single_line(label));
    let row = div().id(id).debug_selector(move || selector.clone())
        .flex().items_center().gap_2().min_w_0().cursor_pointer()
        .tooltip(crate::theme::tooltip(if id == "chip-cwd" { display_path(std::path::Path::new(&value)) } else { value.clone() }))
        .hover(|style| style.text_color(rgb(theme.fg[0])))
        .child(div().flex_shrink_0().text_color(rgb(theme.fg[1])).child(heading))
        .child(value_label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.close_thread_info();
            this.insert_chip(&value);
            cx.notify();
        }));
    selection.with_context_menu(row, None)
}

fn thread_info_value(cx: &Context<RootView>, id: &'static str, value: &str, body: gpui::Div) -> gpui::Div {
    let selection = SelectableText::new(TextRegion::ThreadInfo(id), value.into(), None, cx);
    selection.with_context_menu(selection.span(0..value.len()).atom(body), None)
}

fn thread_rate_limit_warning(limit: &hisyocode_core::agent::RateWindow) -> bool {
    limit.used_percent >= 80.0
}

pub(crate) fn command_button(
    cx: &mut Context<RootView>, command: &'static str, label: &str, theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    command_button_with_tooltip(cx, command, label, label, theme)
}

fn command_button_with_tooltip(
    cx: &mut Context<RootView>, command: &'static str, label: &str, tooltip: &str, theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::ui::compact_button(command, label.to_owned(), crate::ui::ButtonVariant::Secondary, false, true, theme)
        .when_some(toolbar_button_tooltip(label, tooltip), |button, tip| {
            button.tooltip(crate::theme::tooltip(tip.to_owned()))
        })
        .flex_shrink_0()
        .text_color(rgb(theme.fg[1]))
        .debug_selector(move || command.to_owned())
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            root.activate_from_button(command, window, cx);
        }))
}

impl RootView {
    pub(crate) fn activate_from_button(
        &mut self,
        command: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.last_error = self.activate_command(command).err();
        if self.settings.open && !self.palette.open {
            self.refresh_frame(cx);
        }
        self.ensure_focus(cx).focus(window);
        cx.notify();
    }
}

fn dispatch_icon_button(
    cx: &mut Context<RootView>,
    id: &'static str,
    glyph: Icon,
    tooltip: &'static str,
    command: &'static str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::ui::command_icon_button(id, glyph, tooltip, command, ButtonVariant::Ghost, false, true, theme)
        .debug_selector(|| id.into())
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            let _ = root.dispatch(command);
            root.ensure_focus(cx).focus(window);
            cx.notify();
        }))
}

fn disclosure_icon(open: bool, theme: Theme) -> impl IntoElement {
    crate::ui::animated_disclosure_icon(open, crate::theme::SP_3, theme.fg[1])
}

fn progress_count(id: &'static str, glyph: Icon, count: usize, label: &str, theme: Theme) -> impl IntoElement {
    div().id(id).debug_selector(|| id.into()).flex().items_center().gap_1().flex_shrink_0()
        .px_1p5().py_0p5().rounded(crate::theme::R_SM).bg(rgb(theme.bg[2]))
        .tooltip(crate::theme::tooltip(format!("{label} {count} 件")))
        .child(icon(glyph, px(12.), theme.fg[1]))
        .child(count.to_string())
}

fn split_button_shortcut(label: &str) -> (&str, Option<&str>) {
    if let Some((text, key)) = label.split_once("  ") {
        (text, Some(key))
    } else if let Some(index) = label.find(" Ctrl+").or_else(|| label.find(" ⌘")) {
        (&label[..index], Some(&label[index + 1..]))
    } else {
        (label, None)
    }
}

fn button(
    cx: &mut Context<RootView>,
    id: &'static str,
    label: &str,
    fill: u32,
    text: u32,
    command: &'static str,
) -> impl IntoElement {
    let theme = Theme::current();
    let (caption, shortcut) = split_button_shortcut(label);
    let bg_color = if fill != 0 { fill } else { theme.card };
    let border_color = if fill != 0 {
        fill
    } else if text == theme.danger {
        crate::theme::mix_u32(theme.danger, theme.line, 55)
    } else {
        theme.line
    };
    let hover_fill = if fill == 0 {
        theme.bg[2]
    } else {
        crate::theme::mix_u32(text, fill, 14)
    };
    div()
        .id(id)
        .debug_selector(|| id.into())
        .h(crate::theme::CONTROL_H)
        .px(crate::theme::SP_3)
        .rounded(crate::theme::R_SM)
        .border_1()
        .border_color(rgb(border_color))
        .bg(rgb(bg_color))
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(hover_fill)))
        .text_size(crate::theme::TEXT_XS)
        .when(fill != 0, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
        .text_color(rgb(text))
        .child(SharedString::from(caption.to_owned()))
        .when_some(shortcut, |el, key| {
            if fill != 0 {
                el.child(
                    div()
                        .px_1p5()
                        .py(px(1.))
                        .rounded(crate::theme::R_XS)
                        .border_1()
                        .border_color(Theme::mix(text, fill, 35))
                        .bg(Theme::mix(text, fill, 14))
                        .font_family(crate::theme::font_mono())
                        .text_size(crate::theme::TEXT_MICRO)
                        .text_color(rgb(text))
                        .whitespace_nowrap()
                        .child(SharedString::from(key.to_owned())),
                )
            } else {
                el.child(crate::ui::kbd_badge(key.to_owned(), theme))
            }
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            let _ = this.dispatch(command);
            cx.notify();
        }))
}


pub fn window_title(session_title: Option<&str>) -> String {
    match session_title.map(str::trim).filter(|text| !text.is_empty()) {
        Some(title) => format!("{} — {title}", hisyocode_core::app_name()),
        None => hisyocode_core::app_name().to_string(),
    }
}

pub fn window_title_with_status(session_title: Option<&str>, status: Option<RowStatus>) -> String {
    use session_list::AttentionReason;
    let Some(title) = session_title.map(str::trim).filter(|title| !title.is_empty()) else {
        return window_title(None);
    };
    let label = match status {
        Some(RowStatus::Running) => "作業中",
        Some(RowStatus::Completed) => "完了",
        Some(RowStatus::Attention(AttentionReason::Pending { .. })) => "確認が必要",
        Some(RowStatus::Attention(AttentionReason::Failure)) => "失敗",
        Some(RowStatus::Attention(AttentionReason::UsageLimit)) => "利用上限",
        Some(RowStatus::Attention(AttentionReason::Disconnected)) => "切断",
        Some(RowStatus::Attention(AttentionReason::Stopped)) => "停止",
        None => return window_title(Some(title)),
    };
    format!("{} — {label} · {title}", hisyocode_core::app_name())
}

pub fn usage_limited(session: &Session) -> bool {
    session.turns.iter().rev().any(|turn| {
        matches!(turn.status, TurnStatus::Failed(ErrorClass::UsageLimit))
            || turn.items.iter().any(|item| {
                matches!(item, TurnItem::Error { class: ErrorClass::UsageLimit, .. })
            })
    })
}

pub(crate) fn repo_lines(cwd: &std::path::Path) -> Vec<String> {
    hisyocode_core::project_repos::list(cwd)
        .into_iter()
        .map(|entry| {
            let mut line = display_path(&entry.path);
            if entry.excluded {
                line.push_str("（除外）");
            }
            if !entry.submodules.is_empty() {
                line.push_str(&format!(" サブモジュール {}", entry.submodules.join(", ")));
            }
            line
        })
        .collect()
}

fn is_linux_path(path: &std::path::Path) -> bool {
    let text = path.to_string_lossy();
    (text.starts_with('/') && !text.starts_with("//"))
        || hisyocode_core::agent::location::unc_linux(&text).is_some()
}

fn display_path(path: &std::path::Path) -> String {
    display_path_with_style(path, is_linux_path(path))
}

fn display_path_with_style(path: &std::path::Path, linux: bool) -> String {
    let text = path.to_string_lossy();
    if linux {
        hisyocode_core::agent::location::unc_linux(&text).map_or_else(|| text.replace('\\', "/"), |(_, path)| path)
    } else {
        text.into_owned()
    }
}

fn approval_command_label(command: &str) -> String {
    let trimmed = command.trim();
    let shell_and_args = if let Some(quoted) = trimmed.strip_prefix('"') {
        quoted.split_once('"').filter(|(_, rest)| rest.starts_with(char::is_whitespace))
    } else {
        trimmed.split_once(char::is_whitespace)
    };
    let Some((shell, rest)) = shell_and_args else { return command.to_owned(); };
    let shell = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    if !matches!(shell.trim_end_matches(".exe"), "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh") {
        return command.to_owned();
    }
    let Some((flag, arg)) = rest.trim_start().split_once(char::is_whitespace) else {
        return command.to_owned();
    };
    if !matches!(flag, "-c" | "-lc") {
        return command.to_owned();
    }
    let arg = arg.trim();
    if let Some(inner) = arg.strip_prefix('\'').and_then(|arg| arg.strip_suffix('\'')) {
        // Single-quoted shell arguments may escape a quote by closing and reopening the quote.
        let inner = inner.replace("'\\''", "\u{0}");
        if !inner.contains('\'') {
            return inner.replace('\0', "'");
        }
    }
    if let Some(inner) = arg.strip_prefix('"').and_then(|arg| arg.strip_suffix('"')) {
        let mut text = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => return command.to_owned(),
                '\\' if chars.peek().is_some_and(|ch| matches!(ch, '"' | '\\' | '$' | '`')) => {
                    text.extend(chars.next());
                }
                _ => text.push(ch),
            }
        }
        return text;
    }
    // 引用符なしの 1 語（`zsh -lc pwd`）はそのまま中身。
    if !arg.is_empty() && !arg.contains(char::is_whitespace) && !arg.contains(['\'', '"']) {
        return arg.to_owned();
    }
    command.to_owned()
}

fn project_label_path(path: &str) -> String {
    if hisyocode_core::worktrees::is_scratch_path_str(path) {
        return "一時作業".into();
    }
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_default()
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _span = ui_diagnostics::span("render.root");
        #[cfg(any(target_os = "macos", test))]
        crate::app_menu::apply_language(self.fill.prefs.language, cx);
        self.sync_provider_switch(Some(cx));
        if self.rollback_dialog_thread.as_ref().is_some_and(|key| self.displayed_key().as_ref() != Some(key)) {
            self.close_rollback_dialog();
        }
        self.persist_thread_drafts();
        window.set_paint_motion_enabled(!crate::theme::reduce_motion(cx));
        window.set_tooltip_show_delay(crate::theme::MOTION_DELAY_TOOLTIP);
        if let Some(spinner) = &self.turn_spinner {
            spinner.clear();
        }
        let rem = crate::theme::text_rem_size(self.fill.prefs.text_size);
        let previous = window.rem_size();
        if previous != rem {
            window.set_rem_size(rem);
            let scale_change = rem / previous;
            crate::theme::remeasure_text_rows(&self.detail_list, scale_change);
            for tabs in self.file_tabs.values() {
                tabs.remeasure_prose(scale_change);
            }
        }
        ui_diagnostics::beat();
        if self.queue_editing.as_ref().is_some_and(|edit| self.queue_key().as_ref() != Some(&edit.key)) {
            self.cancel_queue_edit();
        }
        self.sync_thread_draft();
        self.sync_plan_panel();
        self.restore_failed_send_draft();
        self.log_first_list_paint(window);
        self.drive_app_update(cx);
        self.drive_terminal_history(cx);
        crate::agent_mcp_settings::sync(self, cx);
        if self.settings.open && matches!(self.settings.page(), crate::settings::Page::Sharing | crate::settings::Page::Connection) {
            crate::mcp_settings::check_tailnet(self, cx);
        }
        if self.settings.open && self.settings.page() == crate::settings::Page::Providers
            && self.settings.provider_status_loading == 0
            && (!self.settings.provider_status_loaded
                || self.settings.provider_checked.is_some_and(|checked| checked.elapsed() >= provider_updates::CHECK_INTERVAL)) {
            self.refresh_provider_status(cx);
        }
        if self.settings.open && self.settings.page() == crate::settings::Page::Providers {
            self.refresh_provider_accounts(cx);
        }
        self.refresh_picker_accounts(cx);
        self.sync_empty_composer();
        if self.fullscreen_terminal() {
            self.plugins.webview.borrow_mut().hide_all();
        }
        self.sync_webview_state(window, cx);
        self.sidebar.sync_clock();
        self.refresh_detail(cx);
        self.sync_settings_data(cx);
        self.sync_model_picker(cx);
        self.sync_find(cx);
        self.refresh_palette_history(cx);
        Theme::set_light(self.settings.light);
        Theme::set_preset(self.settings.theme_preset);
        self.open_pending_folder(cx);
        self.sync_composer_attachments();
        self.sync_file_preview(cx);
        self.sync_image_lightbox(window, cx);
        self.sync_right_panel_reveal(window, cx);
        let closing_right_panel = self.panel_tab().is_none() && self.rendered_right_panel_tab().is_some();
        self.sync_right_panel_content(window, cx);
        self.sync_diff_actions(cx);
        if (!self.desktop_services || window.is_window_active()) && !self.settings.open && !self.usage_page.open {
            self.sync_project_git(cx);
            self.sync_scoped_diff(cx);
            self.sync_diff_review(cx);
            self.sync_git_flow(cx);
        }
        self.sync_folder_browser(cx);
        self.reset_tool_expansion_for_thread();
        let hide_hover = self.lightbox.is_some() || self.annotation.is_some() || self.settings.open || self.palette.open
            || self.pending_confirm.is_some() || self.rollback_dialog.is_some()
            || self.thread_actions_open || self.sidebar_context.is_some();
        crate::theme::hide_hover_tooltips(cx, hide_hover);
        crate::theme::set_conversation_fonts(cx, &self.fill.prefs.body_font, &self.fill.prefs.code_font);
        crate::theme::set_open_triggers(cx, [
            (self.thread_info_open, "thread-info"),
            (self.composer_menu == Some(ComposerMenu::Model), "composer-model"),
            (matches!(self.composer_menu, Some(ComposerMenu::Approval | ComposerMenu::Overflow)), "composer-approval"),
            (self.right_panel.overflow_open, "right-panel-more"),
            (self.terminal_menu_open(), "terminal-menu"),
            (self.sidebar_menu == Some(SidebarMenu::Filter), "sidebar-filter-menu"),
            (self.sidebar_menu == Some(SidebarMenu::Sort), "sidebar-sort-menu"),
        ].into_iter().filter_map(|(open, id)| open.then_some(id)).collect());
        if hide_hover {
            self.resources.close_card();
        }
        let (pane_title, pane_status) = self.window_title_parts();
        self.sync_unread_visibility(window);
        let theme = Theme::current();
        if self.focus != Focus::List {
            self.clear_child_input_list_focus();
        }
        self.sync_child_answer_target();
        let focus = self.ensure_focus(cx).tab_stop(self.settings.open);
        if let Some(annotation) = &self.annotation {
            annotation.focus(window);
        } else if let Some(lightbox) = &self.lightbox {
            lightbox.focus(window);
        } else if std::mem::take(&mut self.settings.focus_nav) || window.focused(cx).is_none() || self.rollback_dialog.is_some()
            || (self.focus != Focus::List && self.focus != Focus::Settings && self.input_target().is_some())
        {
            focus.focus(window);
        }
        self.sync_text_input(window, cx);
        self.init_window_regions(cx);
        let viewport_height = window.viewport_size().height;
        let widths = self.window_widths(window);
        let content_width = widths.content;
        let composer_column = || div().flex().flex_col().w(px(content_width)).min_w_0().mx_auto();
        self.resize_project_terminal(window, widths.available - widths.sidebar);
        let file_open = self.file_preview_visible();
        let terminal_visible = self.project_terminal_drawing(window, cx)
            && (!self.displaying_web_plugin() || file_open);
        let wide_info = (widths.conversation - widths.content) * 0.5
            >= THREAD_INFO_WIDTH + f32::from(crate::theme::SP_4 + crate::theme::SP_2);
        self.thread_info_card_wide = wide_info;
        self.refresh_usage_on_render(window.is_window_active(), cx);
        let sidebar_layout = self.cached_sidebar_layout();
        self.set_window_title(window, pane_title.as_deref(), pane_status);
        let views = self.window_regions.as_ref().unwrap().clone();
        let detail = (!self.settings.open && !self.usage_page.open && !self.new_thread.open && !file_open && !self.displaying_web_plugin())
            .then(|| views.transcript.clone());
        // Cached regions skip paint when only the composer or animation changes.
        if let Some(durations) = &self.live_durations {
            durations.retain(|view| {
                !self.settings.open && self.can_paint_over_main_view()
                    && (view == views.sidebar.entity_id()
                        || detail.as_ref().is_some_and(|detail| view == detail.entity_id())
                        || (!self.usage_page.open && self.panel_tab().is_some()
                            && view == views.right_panel.entity_id()))
            });
        }
        let body = div()
            .id("hisyocode-root")
            .track_focus(&focus)
            .key_context("hisyocode")
            .flex()
            .flex_row()
            .size_full()
            .min_w(crate::theme::WIDE_W)
            .bg(rgb(theme.bg[1]))
            .text_color(rgb(theme.fg[0]))
            .text_size(crate::theme::TEXT_SM)
            .when_some(crate::theme::font_sans(), |root, font| root.font_family(font))
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                if std::mem::replace(&mut this.keyboard_navigation, false) {
                    cx.notify();
                }
            }))
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.clear_readonly_selection() {
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                if this.drag_sidebar(event) || this.drag_terminal(event, window) || this.drag_project_files(event, window) {
                    cx.notify();
                }
            }))
            .on_mouse_up(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.finish_sidebar_drag();
                this.finish_terminal_drag();
                this.finish_project_files_drag();
                cx.notify();
            }))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _window, _| {
                #[cfg(windows)]
                this.log_ime_key("gpui.key_up", &event.keystroke, false, _window);
                if matches!(event.keystroke.key.as_str(), "enter" | "escape") {
                    this.ime_cancel_key_up();
                }
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.transfer_dialog.is_some() || this.delegate_dialog.is_some() || this.terminal_history.is_some() { return; }
                if (this.focus == Focus::List || event.keystroke.key == "tab")
                    && !std::mem::replace(&mut this.keyboard_navigation, true)
                {
                    cx.notify();
                }
                let stroke = keystroke_label(&event.keystroke);
                if this.rollback_dialog.is_some() || this.provider_switch.dialog.is_some() {
                    this.last_error = this.handle_key(&stroke).err();
                    this.ensure_focus(cx).focus(window);
                    cx.stop_propagation();
                    cx.notify();
                } else if this.annotation_key(&stroke, window, cx) || this.image_key(&stroke, window, cx) {
                    cx.stop_propagation();
                } else if stroke == "escape" && cx.stop_active_drag(window) {
                    cx.stop_propagation();
                } else if this.pending_confirm.is_some() {
                    this.last_error = this.handle_key(&stroke).err();
                    cx.stop_propagation();
                    cx.notify();
                } else if this.lookup_key(&stroke).as_deref() == Some("terminal.fullscreen") {
                    this.last_error = this.toggle_fullscreen_terminal(false).err();
                    this.ensure_focus(cx).focus(window);
                    cx.stop_propagation();
                    cx.notify();
                } else if this.fullscreen_terminal() {
                    if let Some(result) = this.terminal_search_key(&stroke) {
                        this.last_error = result.err();
                        this.ensure_focus(cx).focus(window);
                        cx.stop_propagation();
                        cx.notify();
                    } else if let Some(command) = this.terminal_shortcut(&stroke) {
                        this.last_error = this.dispatch(&command).err();
                        this.ensure_focus(cx).focus(window);
                        cx.stop_propagation();
                        cx.notify();
                    } else if this.focus != Focus::TerminalSearch
                        && (this.ime_commit_key(&event.keystroke.key, cx)
                            || (!this.is_composing() && this.write_terminal_key(&stroke).is_ok()))
                    {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.fanout_modal_open() {
                    let _ = this.handle_key(&keystroke_label(&event.keystroke));
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.fullscreen_terminal() {
                    return;
                }
                #[cfg(windows)]
                this.log_ime_key("gpui.key_down", &event.keystroke, event.is_held, window);
                let input = this.platform_input_target(window);
                let focus = this.focus;
                this.reset_text_caret();
                if this.ime_commit_key(&event.keystroke.key, cx)
                    || (event.is_held && event.keystroke.key == "enter" && !event.keystroke.modifiers.shift
                        && matches!(input, Some(InputField::ChildFollowUp | InputField::ChildApprovalAnswer)))
                    || (event.is_held && event.keystroke.key == "enter" && this.input_target() == Some(InputField::Composer)
                        && event.keystroke.modifiers.shift == this.fill.prefs.shift_enter_sends)
                {
                    cx.stop_propagation();
                    this.notify_text_input(input, cx);
                    return;
                }
                if this.is_composing() {
                    // XKB can return a composed character through the platform's key-to-text path.
                    if event.keystroke.key_char.as_deref().is_none_or(|text| text.chars().any(char::is_control)) {
                        cx.stop_propagation();
                    }
                    this.notify_text_input(input, cx);
                    return;
                }
                if this.terminal_history.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if matches!(stroke.as_str(), "escape" | "enter" | "up" | "down") {
                        if !event.is_held || matches!(stroke.as_str(), "up" | "down") {
                            this.terminal_history_key(&stroke);
                            this.ensure_focus(cx).focus(window);
                        }
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.delegate_dialog.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if matches!(stroke.as_str(), "escape" | "enter" | "shift-enter" | "cmd-enter" | "ctrl-enter" | "tab" | "shift-tab") {
                        if !event.is_held { this.last_error = this.delegate_dialog_key(&stroke).err(); }
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.transfer_dialog.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if matches!(stroke.as_str(), "escape" | "enter" | "tab" | "shift-tab") {
                        if !event.is_held {
                            this.last_error = this.transfer_dialog_key(&stroke).err();
                        }
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let modifiers = event.keystroke.modifiers;
                let focused = window.focused(cx);
                let tool_focused = focused.as_ref().is_some_and(|current| Some(current) != this.focus_handle.as_ref());
                if this.settings.open && !this.palette.open && this.pending_confirm.is_none()
                    && !this.terminal_input_focused()
                {
                    let key = keystroke_label(&event.keystroke);
                    if matches!(key.as_str(), "tab" | "shift-tab") {
                        this.settings.search_focused = false;
                        this.settings.focused_filter = None;
                        this.hermes.editing = None;
                        this.plugins.settings_editing = None;
                        if modifiers.shift {
                            window.focus_prev();
                        } else {
                            window.focus_next();
                        }
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if tool_focused && this.settings.scroll_key(&key) {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                }
                if event.keystroke.key == "escape" && this.right_panel.overflow_open {
                    this.right_panel.overflow_open = false;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" && this.sidebar_menu.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" && this.context_menu.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" && tool_focused && !this.thread_actions_open && !this.thread_info_open
                    && !this.settings.open && !this.palette.open && !this.new_thread.open && this.composer_menu.is_none()
                    && !this.file_preview_visible()
                {
                    this.list_stop_focused = false;
                    this.ensure_focus(cx).focus(window);
                    return;
                }
                if this.list_stop_focused && matches!(event.keystroke.key.as_str(), "up" | "down") {
                    this.list_stop_focused = false;
                    this.ensure_focus(cx).focus(window);
                }
                if event.keystroke.key == "tab"
                    && !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.function
                    && this.focus == Focus::List && !this.settings.open && !this.palette.open && !this.new_thread.open
                {
                    let moved = if modifiers.shift { window.focus_prev_no_wrap() } else { window.focus_next_no_wrap() };
                    if moved {
                        this.list_stop_focused = true;
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    // 最後の操作を過ぎたら入力欄へ出る。
                    this.list_stop_focused = false;
                    this.ensure_focus(cx).focus(window);
                }
                let submit = event.keystroke.key == "enter" && this.palette.open;
                let copy_thread = submit && this.palette.selected_item().is_some_and(|item| matches!(item.id.as_str(), "thread.copyRef" | "thread.copyLink"));
                let stroke = keystroke_label(&event.keystroke);
                if !(stroke == "escape" && this.thread_info_open) && this.on_text_edit_key(&stroke, window, cx) {
                    cx.stop_propagation();
                    this.notify_text_input(input.filter(|_| this.focus == focus), cx);
                    return;
                }
                let handled = this.on_window_key(event, &stroke, cx);
                if handled {
                    cx.stop_propagation();
                }
                if submit && !this.palette.open && this.last_error.is_none() {
                    if copy_thread {
                        this.write_thread_copy_to_clipboard(cx);
                    }
                    if this.settings.open {
                        this.refresh_frame(cx);
                    }
                }
                if handled || this.focus != focus {
                    cx.notify();
                } else {
                    this.notify_text_input(input, cx);
                }
            }));
        if self.fullscreen_terminal() {
            let body = body.child(views.sidebar.clone())
                .child(self.render_project_terminal(window, cx))
                .child(self.render_confirm(cx));
            return ui_diagnostics::TimedElement(body.into_element());
        }
        let body = body.when(self.settings.open, |view| view.child(crate::settings::element(self, widths.available, cx)))
            .when(!self.settings.open, |view| {
                view.child(gpui::AnyView::from(views.sidebar.clone()).cached(
                    div().w(px(widths.sidebar)).h_full().flex_shrink_0().style().clone(),
                ))
            })
            .when(!self.settings.open && self.usage_page.open, |view| view.child(self.render_usage(cx)))
            .when(!self.settings.open && !self.usage_page.open, |view| {
                let readonly_focus = self.readonly_focus(cx);
                let mut composer_popups = (!self.displaying_hermes() && !self.displaying_web_plugin())
                    .then(|| self.render_composer_popups(px(content_width), viewport_height, window, cx))
                    .flatten();
                let header_data = self.thread_header_data();
                let show_info = self.show_thread_info_card(header_data.limits.is_some());
                let float_visible = show_info && (wide_info || self.thread_info_chip_open);
                view.child(
                    div().id("thread-work-area").flex().flex_col().flex_1().min_w_0().min_h_0()
                    .child(div().id("thread-work-row").relative().flex().flex_row().flex_1().min_w_0().min_h_0()
                    .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .bg(rgb(theme.bg[1]))
                        .when(self.new_thread.open, |chat| chat
                            .children(self.render_file_tabs(pane_title.as_deref(), cx)).child(
                            self.render_fresh_chat(
                                views.composer.clone(), composer_popups.take(), &readonly_focus, window, cx,
                            )))
                        .when(!self.new_thread.open, |chat| chat
                        .child(self.render_thread_header(&sidebar_layout.statuses, px(content_width), &header_data, window, cx))
                        .children(self.render_fanout_bar(cx))
                        .children(self.render_child_controls_bar((viewport_height * 0.35).min(px(330.)), cx))
                        .children(self.render_thread_goal(cx))
                        .when(!self.archived_worktree_in_panel(), |chat| chat.children(self.render_file_tabs(pane_title.as_deref(), cx)))
                        .child(
                            div().flex().flex_col().flex_1().min_h_0()
                                .child({
                                    let web_full = self.displaying_web_plugin() && !file_open;
                                    div().id("conversation-content").flex().flex_col()
                                        .track_focus(&readonly_focus)
                                        .flex_1().min_h_0()
                                        .when(!web_full, |chat| chat.overflow_y_scroll())
                                        .when(file_open, |chat| chat.child(self.render_file_view(cx)))
                                        .when(web_full, |chat| chat.child(self.render_web_plugin_body(cx)))
                                        .when(!file_open && !web_full && detail.is_none()
                                            && self.list.sessions.is_empty() && self.remotes.is_empty(), |chat| {
                                            chat.child(self.empty_conversation(theme, cx))
                                        })
                                        .when_some(detail, |chat, detail| {
                                            chat.child(div().flex().flex_col().flex_1().min_h_0().min_w_0().overflow_hidden()
                                                .when(show_info && !wide_info, |area| area.child(
                                                    div().flex().flex_col().items_end().flex_shrink_0()
                                                        .px(crate::theme::SP_4).pt(crate::theme::SP_2)
                                                        .child(crate::ui::compact_button("thread-info-chip",
                                                            "スレッド情報", ButtonVariant::Ghost, self.thread_info_chip_open, true, theme)
                                                            .debug_selector(|| "thread-info-chip".into())
                                                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                                                root.thread_info_chip_open = !root.thread_info_chip_open;
                                                                if !root.thread_info_chip_open {
                                                                    root.project_git.picker = false;
                                                                }
                                                                cx.notify();
                                                            })))
                                                        .when(float_visible, |chip| chip.child(
                                                            div().id("floating-thread-info-scroll").debug_selector(|| "floating-thread-info-scroll".into()).max_h(viewport_height * 0.35).overflow_y_scroll()
                                                                .child(self.render_thread_info_card(&header_data, window,
                                                                    !self.fill.prefs.thread_info.expanded, cx)))),
                                                ))
                                                .child(div().relative().flex().flex_col().flex_1().min_h_0().child(detail)
                                                    .when(float_visible && wide_info, |transcript| transcript.child(
                                                        div().absolute().right(crate::theme::SP_4)
                                                            .bottom(crate::theme::SP_3).top(crate::theme::SP_3)
                                                            .flex().justify_end().items_start()
                                                            .child(self.render_thread_info_card(&header_data, window, false, cx)),
                                                    ))))
                                        })
                                })
                                .when(!self.displaying_web_plugin() && !self.showing_external_thread(), |area| {
                                    area.child(composer_column().relative().min_h_0()
                                        .children(composer_popups)
                                        .child(div().id("composer-dock").flex().flex_col().min_h_0().overflow_y_scroll()
                                            .when(!self.displaying_hermes(), |dock| dock.child(
                                                div().id("composer-context").flex().flex_col().flex_shrink_0()
                                                    .max_h(viewport_height * 0.18).overflow_y_scroll()
                                                    .child(crate::ui::animated_height("composer-queue-height", px(content_width),
                                                        self.render_queue(cx), crate::theme::MOTION_BASE))
                                                    .child(self.render_context_chips(cx))
                                                    .child(self.render_fill_panel(cx))
                                                    .when(self.empty_composer(), |context| context.child(self.render_fresh_context(window, cx)))))
                                            .child(self.render_composer_notices(px(content_width), cx))
                                            .child(crate::ui::animated_height("approval-dock-height", px(content_width),
                                                self.render_approval_dock(cx), crate::theme::MOTION_BASE)))
                                        .when(!file_open, |stack| stack
                                            .children(self.render_turn_progress())
                                            .children(self.render_fresh_launch_status(cx))
                                            .children(self.render_archived_worktree_banner(cx))
                                            .children(self.render_acp_reconnect())))
                                }),
                        )
                        .when(!self.displaying_web_plugin(), |chat| {
                            chat.child(
                                composer_column().flex_shrink_0().pb(crate::theme::SP_6)
                                    .when(!self.displaying_hermes() || self.hermes.can_compose(), |footer| footer.child(
                                        views.composer.clone())),
                            )
                        }))
                )
                    .when(widths.side > 0., |row| {
                        row.child(self.render_side_panel(widths.side, cx))
                    })
                    .when(widths.panel > 0., |row| {
                    let panel = gpui::AnyView::from(views.right_panel.clone()).cached(
                        div().w(px(widths.full_panel)).h_full().flex_shrink_0().style().clone(),
                    );
                    let panel = if widths.panel < widths.full_panel {
                        div().relative().w(px(widths.panel)).h_full().flex_shrink_0()
                            .overflow_hidden().child(panel)
                            .when(closing_right_panel, |panel| {
                                panel.child(div().absolute().inset_0().occlude())
                            })
                            .into_any_element()
                    } else {
                        panel.into_any_element()
                    };
                    if widths.panel_overlay {
                        row.child(div().absolute().top_0().right_0().bottom_0().occlude().child(panel))
                    } else {
                        row.child(panel)
                    }
                })
                    )
                    .when(terminal_visible, |area| area.child(self.render_project_terminal(window, cx)))
                )
                .when(self.right_panel.overflow_open, |root| root.child(
                    div().id("right-panel-more-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.right_panel.overflow_open = false;
                            cx.notify();
                        })),
                ))
                .when(self.sidebar_menu.is_some(), |root| root.child(
                    div().id("sidebar-menu-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.sidebar_menu = None;
                            cx.notify();
                        })),
                ))
                .when(self.project_git.picker && self.new_thread.open, |root| root.child(
                    div().id("branch-picker-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.project_git.picker = false;
                            cx.notify();
                        })),
                ))
                .when(self.thread_actions_open || self.thread_info_open, |root| root.child(
                    div().id("thread-actions-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.thread_actions_open = false;
                            this.close_thread_info();
                            cx.notify();
                        })),
                ))
                .when(self.composer_menu.is_some(), |root| root.child(
                    div().id("composer-popup-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.focus_composer();
                            cx.notify();
                        })),
                ))
            })
            .child(self.render_workspace_editor(window, cx))
            .child(self.render_sidebar_context(window, cx))
            .child(self.render_confirm(cx))
            .child(self.render_fork_dialog(cx))
            .children(self.render_transfer_dialog(cx))
            .children(self.render_delegate_dialog(cx))
            .children(self.render_fanout_dialog(cx))
            .children(self.render_fanout_comparison(cx))
            .children(self.render_provider_switch_dialog(cx))
            .child(self.render_rollback_dialog(cx))
            .when(self.palette.open, |parent| {
                self.palette.queue_send_action = Some(self.selected_queue_item().ok()
                    .and_then(|item| self.queue_send_plan(item).ok())
                    .map_or(QueueSendAction::Send, |(action, _)| action));
                parent.child(
                    div()
                        .id("palette-layer")
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_start()
                        .justify_center()
                        .pt(crate::theme::PALETTE_TOP)
                        .when(self.diff_comment_target().is_none(), |layer| layer
                            .child(crate::ui::scrim("palette-backdrop-motion", theme).absolute().inset_0()
                                .child(div().id("palette-backdrop").absolute().inset_0().occlude()
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        let _ = this.dispatch("palette.close");
                                        cx.notify();
                                    })))))
                        .child(crate::ui::surface_motion("palette-motion", div().id("palette-hit").occlude().max_w_full()
                            .child(self.palette.element(&self.text_input, &self.palette_scroll, &self.palette_shortcuts,
                                (viewport_height - crate::theme::PALETTE_TOP - px(64.)).clamp(px(120.), px(680.)),
                                window.rem_size(), self.last_error.as_deref(), self.fill.prefs.language, cx)), crate::theme::MOTION_BASE, -crate::theme::MOTION_SHIFT)),
                )
            })
            .children(self.render_terminal_history(cx))
            .child(crate::mcp_settings::approval(self, theme, cx))
            .child(self.text_mouse_capture(cx))
            .children(self.render_context_menu(cx))
            .children(self.render_image_lightbox(window, cx))
            .children(self.render_annotation(window, cx));
        ui_diagnostics::TimedElement(body.into_element())
    }
}


fn confirm_is_destructive(command: &str) -> bool {
    matches!(command, "thread.rollback" | project_git::DISCARD_CONFIRM) || ["storage.cleanup", "delete", "remove", "drop", "stop", "purge"]
        .iter().any(|action| command.contains(action))
}

fn confirm_ignores_enter(command: &str) -> bool {
    confirm_is_destructive(command) || matches!(command,
        github_panel::AUTO_MERGE_CONFIRM | github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM)
}

impl RootView {
    fn render_fork_dialog(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        if let Some(dialog) = &self.fork_dialog {
            let location_tabs = crate::ui::segment_control("fork-location", theme);
            div().id("fork-dialog").absolute().inset_0().flex().items_center().justify_center()
                .child(crate::ui::scrim("fork-dialog-scrim", theme).absolute().inset_0().occlude()
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(|root, _, _, cx| { root.fork_dialog = None; root.fork_dialog_thread = None; root.focus_composer(); cx.notify(); })))
                .child(crate::ui::modal_surface(theme).id("fork-dialog-body").w(crate::theme::SHEET_W)
                    .rounded(crate::theme::R_LG).p(crate::theme::SP_4).gap_3()
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.stop_propagation()))
                    .child(div().text_size(crate::theme::TEXT_BASE).font_weight(gpui::FontWeight::SEMIBOLD).child("会話をフォーク"))
                    .child(location_tabs.row([
                        location_tabs.item("fork-here", "この場所で", !dialog.use_worktree, true)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.set_fork_location(false); cx.notify(); })),
                        location_tabs.item("fork-worktree", "新しい worktree", dialog.use_worktree, dialog.git_available)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.set_fork_location(true); cx.notify(); })),
                    ]))
                    .when(dialog.use_worktree, |body| body
                        .child(input_field(&self.text_input, InputField::ForkBranch, &dialog.branch, "空欄なら自動で付けます", cx))
                        .child(div().flex().items_center().gap_1().child(format!("起点ブランチ（現在: {}）", dialog.current_branch.as_deref().unwrap_or("不明")))
                            .children(dialog.branches.iter().enumerate().map(|(index, name)| {
                                let selected = dialog.base_branch.as_deref() == Some(name.as_str());
                                let name_for_click = name.clone();
                                crate::ui::button_shell(("fork-base", index),
                                    if selected { crate::ui::ButtonVariant::Secondary } else { crate::ui::ButtonVariant::Ghost },
                                    false, true, theme)
                                    .child(name.clone())
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.set_fork_base(name_for_click.clone());
                                        cx.notify();
                                    }))
                            }))))
                    .child(div().flex().justify_end().gap_2().mt_2()
                        .child(crate::ui::button_shell("fork-cancel", crate::ui::ButtonVariant::Ghost, false, true, theme)
                            .child("キャンセル").on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.fork_dialog = None; root.fork_dialog_thread = None; root.focus_composer(); cx.notify(); })))
                        .child(crate::ui::button_shell("fork-confirm", crate::ui::ButtonVariant::Primary, false, true, theme)
                            .child("フォーク").on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.last_error = root.confirm_fork_dialog().err(); cx.notify(); }))))
                )
        } else {
            div().id("fork-dialog-empty")
        }
    }

    fn render_rollback_dialog(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::ui::{ButtonVariant, button_shell};
        use RollbackScope::*;
        let Some(dialog) = &self.rollback_dialog else { return div().id("rollback-dialog-empty"); };
        let theme = Theme::current();
        let entry = &dialog.entries[dialog.selected];
        let scopes = dialog.scopes();
        let scope_segments = crate::ui::segment_control("rollback-scopes", theme);
        let can_confirm = dialog.executable_scope().is_some();
        let heading = |text: String| div().font_weight(gpui::FontWeight::SEMIBOLD).child(text);
        let mut conversation = div().flex().flex_col().gap_1();
        if dialog.scope == Some(FilesOnly) {
            conversation = conversation.child("会話は残ります");
        } else if dialog.can_conversation {
            conversation = conversation.child(heading(format!("消える会話（{} ターン）", entry.dropped_turns)))
                .children(entry.dropped_messages.iter().cloned().map(|text| div().child(text)));
        }
        if let Some(reason) = &dialog.conversation_reason {
            conversation = conversation.child(reason.clone());
        }
        let mut files = div().flex().flex_col().gap_1();
        match &dialog.file_preview {
            RollbackFilePreview::Loading => files = files.child("変更を確認しています…"),
            RollbackFilePreview::Unavailable(reason) => {
                files = files.child(reason.clone());
                if dialog.scope == Some(ConversationOnly) {
                    files = files.child("ファイルは残ります");
                }
            }
            RollbackFilePreview::Repos(repos) if repos.len() == 1 => {
                files = files.child(heading(repos[0].label.clone()));
                files = match &repos[0].status {
                    RepoRestoreStatus::Unavailable(reason) => files.child(reason.clone())
                        .when(dialog.scope == Some(ConversationOnly), |files| files.child("ファイルは残ります")),
                    RepoRestoreStatus::Ready { .. } if dialog.scope == Some(ConversationOnly) => files.child("ファイルは残ります"),
                    RepoRestoreStatus::Ready { stats } if stats.is_empty() => files.child("ファイルに変更はありません"),
                    RepoRestoreStatus::Ready { stats } => files.child(heading(format!("戻る変更（{} ファイル）", stats.len()))
                        .id("rollback-file-changes").debug_selector(|| "rollback-file-changes".into()))
                        .children(stats.iter().map(|stat| div().child(format!(
                            "{} (+{} -{})", stat.path.display(), stat.additions, stat.deletions,
                        )))),
                };
            }
            RollbackFilePreview::Repos(repos) => {
                files = files.child(heading("対象リポジトリ".into()))
                    .when(dialog.scope == Some(ConversationOnly), |files| files.child("ファイルは残ります"))
                    .children(repos.iter().enumerate().map(|(index, repo)| {
                        let role = if index == 0 { "メイン" } else { "追加" };
                        let row = div().id(("rollback-repo", index)).debug_selector(move || format!("rollback-repo-{index}"))
                            .flex().flex_col().gap_1().pt(crate::theme::SP_2)
                            .child(heading(format!("{}（{role}）", repo.label)));
                        match &repo.status {
                            RepoRestoreStatus::Ready { stats } if stats.is_empty() => row.child("ファイルに変更はありません"),
                            RepoRestoreStatus::Ready { stats } => row.child(format!("{} ファイル", stats.len()))
                                .children(stats.iter().map(|stat| div().child(format!(
                                    "{} (+{} -{})", stat.path.display(), stat.additions, stat.deletions,
                                )))),
                            RepoRestoreStatus::Unavailable(reason) => row.child(reason.clone()),
                        }
                    }));
            }
        }
        let close = cx.listener(|root, _: &ClickEvent, _, cx| {
            root.close_rollback_dialog();
            root.focus_composer();
            cx.notify();
        });

        div().id("rollback-dialog").absolute().inset_0().p(crate::theme::SP_4).flex().items_center().justify_center()
            .child(crate::ui::scrim("rollback-dialog-scrim-motion", theme).id("rollback-dialog-scrim")
                .absolute().inset_0().occlude().on_click(close))
            .child(crate::ui::modal_surface(theme).id("rollback-dialog-body").debug_selector(|| "rollback-dialog-body".into())
                .occlude().w(crate::theme::SHEET_W)
                .max_w_full().max_h_full().rounded(crate::theme::R_LG)
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(heading("前の発言を選んで戻す".into()).text_size(crate::theme::TEXT_BASE))
                .child(div().id("rollback-dialog-content").min_h_0().overflow_y_scroll().flex().flex_col().gap_3()
                    .child(div().id("rollback-timeline").flex_none().max_h(px(180.)).overflow_y_scroll().track_scroll(&dialog.scroll)
                        .flex().flex_col().gap_1()
                        .children(dialog.entries.iter().enumerate().map(|(index, entry)| {
                            button_shell(("rollback-entry", index), ButtonVariant::Secondary, index == dialog.selected, true, theme)
                                .flex_none().justify_start()
                                .child(div().flex_none().child(format!("{} ターン目", entry.turn + 1)))
                                .child(div().min_w_0().flex_1().truncate().child(entry.summary.clone()))
                                .when(entry.has_checkpoint, |row| row.child(div().flex_none().child("ファイル記録")))
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.select_rollback_entry(index).err();
                                    cx.notify();
                                }))
                        })))
                    .child(div().flex().child(scope_segments.row([
                        (ConversationAndFiles, "rollback-conversation-files", "会話とファイル"),
                        (ConversationOnly, "rollback-conversation", "会話だけ"),
                        (FilesOnly, "rollback-files", "ファイルだけ"),
                    ].into_iter().map(|(scope, id, label)| {
                        let enabled = scopes.contains(&scope);
                        scope_segments.item(id, label, dialog.scope == Some(scope), enabled)
                            .debug_selector(move || id.into())
                            .when(enabled, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                if let Some(dialog) = &mut root.rollback_dialog {
                                    dialog.scope = Some(scope);
                                    dialog.user_chose_scope = true;
                                }
                                cx.notify();
                            })))
                    }))))
                    .child(conversation)
                    .child(files)
                    .child(div().flex().items_center().gap_2()
                        .child(crate::ui::toggle_switch("rollback-fill-composer", "選んだ発言を入力欄に戻す", dialog.fill_composer, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                if let Some(dialog) = &mut root.rollback_dialog {
                                    dialog.fill_composer = !dialog.fill_composer;
                                }
                                cx.notify();
                            })))
                        .child("選んだ発言を入力欄に戻す")))
                .child(div().flex().justify_end().gap_2()
                    .child(button_shell("rollback-cancel", ButtonVariant::Secondary, false, true, theme)
                        .child("キャンセル").on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.close_rollback_dialog();
                            root.focus_composer();
                            cx.notify();
                        })))
                    .child(button_shell("rollback-confirm", ButtonVariant::Danger, false, can_confirm, theme)
                        .debug_selector(|| "rollback-confirm".into()).child("戻す")
                        .when(can_confirm, |button| button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.confirm_rollback_dialog().err();
                            cx.notify();
                        }))))))
    }

    fn render_confirm(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        if let Some(pending) = &self.pending_confirm {
            div()
                .id("confirm-dialog")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(crate::ui::scrim("confirm-scrim-motion", theme).absolute().inset_0()
                    .when(matches!(pending.command.as_str(), project_git::DISCARD_CONFIRM | github_panel::AUTO_MERGE_CONFIRM
                        | github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM), |scrim| scrim.occlude()))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    let _ = this.dispatch("palette.close");
                    cx.notify();
                }))
                .child(
                    crate::ui::surface_motion("confirm-dialog-motion", crate::ui::modal_surface(theme)
                        .id("confirm-dialog-body")
                        .w(crate::theme::SHEET_W)
                        .gap_2()
                        .rounded(crate::theme::R_LG)
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.stop_propagation()))
                        .child(
                            div()
                                .text_size(crate::theme::TEXT_BASE)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(SharedString::from(pending.title.clone())),
                        )
                        .child(div().id(if pending.command == "storage.cleanup" { "storage-cleanup-detail" } else { "confirm-detail" })
                            .text_color(rgb(theme.fg[1]))
                            .when(matches!(pending.command.as_str(), "storage.cleanup" | github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM), |detail|
                                detail.max_h(px(280.)).overflow_y_scroll())
                            .child(SharedString::from(pending.detail.clone())))
                        .child({
                            let destructive = confirm_is_destructive(&pending.command);
                            let yes_variant = if destructive {
                                crate::ui::ButtonVariant::Danger
                            } else {
                                crate::ui::ButtonVariant::Primary
                            };
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .mt_2()
                                .child(
                                    crate::ui::button_shell(
                                        "confirm-no",
                                        crate::ui::ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "confirm-no".into())
                                    .child(match pending.command.as_str() {
                                        "action.trust" => "動かさない",
                                        "worktree.inspect" => "閉じる",
                                        _ => "キャンセル",
                                    })
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        let _ = this.dispatch("palette.close");
                                        cx.notify();
                                    })),
                                )
                                .when(pending.command != "worktree.inspect", |row| row.child(
                                    crate::ui::button_shell(
                                        "confirm-yes",
                                        yes_variant,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "confirm-yes".into())
                                    .child(match pending.command.as_str() {
                                        "action.trust" => "許可する",
                                        "thread.rollback" => "巻き戻す",
                                        project_git::DISCARD_CONFIRM => "破棄",
                                        "worktree.remove" => "削除",
                                        github_panel::AUTO_MERGE_CONFIRM => "設定",
                                        _ => "実行",
                                    })
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        let _ = this.dispatch("confirm");
                                        cx.notify();
                                    })),
                                ))
                        }), crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT),
                )
        } else {
            div().id("confirm-dialog-empty")
        }
    }


}

pub fn open_urls(cx: &mut App, urls: &mut Vec<String>) {
    if urls.is_empty() {
        return;
    }
    let Some(handle) = cx.active_window().into_iter().chain(cx.windows())
        .find_map(|window| window.downcast::<TurnSpinnerWindow>()) else { return };
    let _ = handle.update(cx, |shell, window, cx| {
        cx.activate(true);
        window.activate_window();
        shell.root.update(cx, |root, cx| {
            for raw in urls.drain(..) {
                let error = root.open_deep_link(&raw).err();
                root.report_deep_link_error(error);
            }
            cx.notify();
        });
    });
}

pub fn open(cx: &mut App, cwd: Option<String>, urls: Rc<RefCell<Vec<String>>>) {
    #[cfg(feature = "bench")]
    bench::start_sampling(cx);
    hisyocode_core::dlog::start_background_writer();
    let monitor = ui_diagnostics::Monitor::start();
    let started = std::time::Instant::now();
    let started_at = unread::now_ms();
    let load = cx.background_executor().spawn(async move {
        let _span = hisyocode_core::dlog::slow("startup.settings");
        use hisyocode_core::{hermes::Config, project_meta, project_providers::ProjectProviders, sidebar_plugins};
        use hisyocode_core::workspaces::{RecentFolders, Workspaces};
        let home = hisyocode_core::sys::home_dir();
        let pairing_file = crate::settings::default_pairing_file();
        let (theme, lan_ips, connection) = Settings::startup_preferences(&pairing_file);
        StartupData {
            fill: crate::fill::FillState::load(), pairing_file, theme, lan_ips, connection,
            remotes: links::remotes(), sidebar: Sidebar::load_from(home.clone()),
            project_terminals: ProjectTerminals::load(&home), workspaces: Workspaces::load(&home),
            remote_delegations: delegate::remote_delegations(&home).map(|links| {
                let native_ids = child_controls_ui::saved_delegation_native_ids(&home, &links);
                (links, native_ids)
            }),
            recent_folders: RecentFolders::load(&home), hermes: Config::load(&home),
            plugins: sidebar_plugins::load_descriptors(&home, plugin_host::builtins()), plugin_config: sidebar_plugins::load_config(&home),
            projects: project_meta::load(&home), queue: QueueStore::load(&home),
            providers: ProjectProviders::load(&home), live: LivePanel::desktop(),
            unread: unread::Unread::new(unread::ThreadReads::load(&home), started_at),
            features: hisyocode_core::extra::get_in(&home),
            archived_worktrees: worktrees::list_archived_worktrees(&home), home,
        }
    });
    cx.spawn(async move |cx| {
        let startup = load.await;
        let _ = cx.update(|cx| {
            open_window(cx, startup, monitor, started, started_at, cwd);
            let mut pending = std::mem::take(&mut *urls.borrow_mut());
            open_urls(cx, &mut pending);
            if !pending.is_empty() {
                urls.borrow_mut().splice(0..0, pending);
            }
        });
    }).detach();
}

struct StartupData {
    archived_worktrees: Vec<ArchivedWorktree>,
    home: std::path::PathBuf,
    fill: crate::fill::FillState,
    pairing_file: std::path::PathBuf,
    theme: (crate::settings::ThemeMode, ThemePreset),
    lan_ips: Vec<String>,
    connection: crate::settings::ConnectionPreferences,
    remotes: Result<Vec<Remote>, String>,
    sidebar: Sidebar,
    project_terminals: ProjectTerminals,
    workspaces: Result<hisyocode_core::workspaces::Workspaces, String>,
    remote_delegations: Result<(Vec<delegate::RemoteDelegation>, BTreeMap<String, String>), String>,
    recent_folders: Result<hisyocode_core::workspaces::RecentFolders, String>,
    hermes: hisyocode_core::hermes::Config,
    plugins: Vec<hisyocode_core::sidebar_plugins::PluginDescriptor>,
    plugin_config: hisyocode_core::sidebar_plugins::SidebarPluginsConfig,
    projects: hisyocode_core::project_meta::Store,
    queue: Result<QueueStore, &'static str>,
    providers: hisyocode_core::project_providers::ProjectProviders,
    live: LivePanel,
    unread: unread::Unread,
    features: hisyocode_core::extra::Features,
}

fn open_window(cx: &mut App, startup: StartupData, monitor: Arc<ui_diagnostics::Monitor>, started: Instant, started_at_ms: u64, cwd: Option<String>) {
    let _span = ui_diagnostics::span("startup");
    #[cfg(target_os = "macos")]
    crate::app_menu::apply_language(startup.fill.prefs.language, cx);
    let bounds = Bounds::centered(None, size(px(960.0), px(720.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(720.0), px(480.0))),
        titlebar: Some(TitlebarOptions {
            title: Some(hisyocode_core::app_name().into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    #[cfg(feature = "bench")]
    let options = bench::window_options(options, cx);
    cx.open_window(
        options,
        move |window, cx| {
            cx.set_global(Theme::current());
            hisyocode_core::notify::set_sound(&startup.fill.prefs.notify_sound);
            cx.set_global(crate::theme::MotionPreference {
                system: false,
                setting: startup.fill.prefs.reduced_motion,
            });
            let root = cx.new(|cx| {
                let mut settings = Settings::from_startup(
                    startup.pairing_file,
                    startup.theme,
                    startup.lan_ips,
                    startup.connection,
                );
                settings.apply_system_theme(window, cx);
                let mut root = RootView::with_startup(Vec::new(), startup.fill, settings);
                root.started_at_ms = started_at_ms;
                root.focus_handle = Some(cx.focus_handle());
                if let Some(handle) = root.focus_handle.as_ref() {
                    handle.focus(window);
                }
                match startup.remotes {
                    Ok(remotes) => root.set_remotes(remotes),
                    Err(error) => root.last_error = Some(error),
                }
                root.sidebar = startup.sidebar;
                root.sidebar.collapsed = root.fill.sidebar.collapsed;
                root.sidebar.sort = root.fill.sidebar.sort;
                let home = startup.home;
                root.project_terminals = startup.project_terminals;
                root.term_base = Some(home.clone());
                root.reload_archived_worktrees(startup.archived_worktrees);
                root.ops.load_resume(&home);
                root.unread = startup.unread;
                root.unread.focused = window.is_window_active();
                cx.observe_window_appearance(window, |root: &mut RootView, window, cx| {
                    root.settings.apply_system_theme(window, cx);
                    cx.notify();
                })
                .detach();
                cx.observe_window_activation(window, |root: &mut RootView, window, cx| {
                    root.sync_unread_visibility(window);
                    if window.is_window_active() {
                        root.ops.quit_when_idle = false;
                        root.refresh_system_motion(cx);
                        root.refresh_frame(cx);
                    }
                    cx.notify();
                }).detach();
                root.refresh_system_motion(cx);
                root.apply_workspaces(startup.workspaces, startup.recent_folders);
                root.start_hermes(startup.hermes, cx);
                root.apply_plugins(&home, startup.plugins, startup.plugin_config);
                cx.on_app_quit(|root, cx| {
                    root.settings.shutdown_serve();
                    let webview = root.plugins.webview.borrow_mut().shutdown(cx);
                    let state = root.state_writer.take();
                    let sidebar = root.sidebar.take_writer();
                    let drafts = root.take_draft_flush();
                    let mut speech = std::mem::take(&mut root.fill.screen_reader);
                    let saves = cx.background_executor().spawn(async move {
                        drop(drafts);
                        drop(state);
                        drop(sidebar);
                        hisyocode_core::dlog::flush();
                        speech.stop();
                    });
                    async move {
                        webview.await;
                        saves.await;
                    }
                })
                .detach();
                root.refresh.frame.projects = startup.projects;
                root.refresh.frame.features = startup.features;
                root.start_loaded_state_writer(home.clone(), startup.queue);
                root.start_draft_store(&home);
                root.start_fanout_store(&home);
                match startup.remote_delegations {
                    Ok((links, native_ids)) => root.load_delegation_links(links, native_ids),
                    Err(error) => hisyocode_core::dlog::err("delegate.links.load", &error),
                }
                root.providers = startup.providers;
                root.providers_dir = Some(home.clone());
                root.settings.restore_page(&root.fill.prefs.settings_page);
                Theme::set_light(root.settings.light);
                Theme::set_preset(root.settings.theme_preset);
                cx.set_global(Theme::current());
                root.pending_open = cwd.map(std::path::PathBuf::from).or_else(|| {
                    let value = std::env::var_os("HISYOCODE_OPEN_CWD").map(std::path::PathBuf::from);
                    unsafe { std::env::remove_var("HISYOCODE_OPEN_CWD") };
                    value
                });
                root.sidebar.start_background_saves();
                root.start_desktop_services(startup.live, cx);
                if let Some(supervisor) = root.live.supervisor_handle() {
                    root.settings.restore_connection(supervisor.handle());
                    root.start_resource_sampler(supervisor, cx);
                }
                root.start_owned_list(home.clone(), started);
                root.start_native_plugins(&home, cx);
                model_catalog::request_refresh(false);
                root.models = model_catalog::snapshot(None).unwrap_or_default();
                start_refresh_tick(window, cx);
                start_terminal_tick(window, monitor, cx);
                root
            });
            let shell = cx.new(|cx| TurnSpinnerWindow::new(root, cx));
            #[cfg(feature = "bench")]
            bench::attach(&shell, window, cx);
            shell
        },
    )
    .unwrap();
}

/// バックグラウンドの更新結果を受け取る。
fn start_refresh_tick(window: &mut Window, cx: &mut Context<RootView>) {
    let started = cx.background_executor().now();
    let handle = window.window_handle();
    let closing = cx.weak_entity();
    window.on_window_should_close(cx, move |window, cx| {
        let hold = closing.update(cx, |root, _| root.hold_for_work()).unwrap_or(false);
        if hold {
            window.minimize_window();
        }
        !hold
    });
    cx.spawn_in(window, async move |this, cx| {
        let mut ticks: u64 = 0;
        loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(REFRESH_TICK_MS))
                .await;
            ticks = ticks.wrapping_add(1);
            if this.update_in(cx, |root, window, cx| {
                let _span = ui_diagnostics::span("refresh.tick");
                if !root.desktop_services {
                    return;
                }
                root.refresh_resources(cx);
                root.sync_keep_awake();
                root.drive_ops(cx);
                root.open_unread_notification(handle, cx);
                let models = {
                    let _span = ui_diagnostics::span("model_catalog.snapshot");
                    model_catalog::snapshot(Some(root.models.revision))
                };
                if let Some(models) = models {
                    root.models = models;
                    cx.notify();
                }
                root.drive_app_update(cx);
                let previous_minute = root.sidebar.now_ms / 60_000;
                let toast_was_visible = root.sidebar.visible_toast().is_some();
                root.sidebar.sync_clock();
                if toast_was_visible && root.sidebar.visible_toast().is_none() {
                    cx.notify();
                }
                if root.sidebar.now_ms / 60_000 != previous_minute
                    && (root.unread.focused && (root.usage_page.showing_limits()
                        || root.thread_limits_can_appear() && root.thread_header_data().limits.is_some())
                        || root.transcript_session().is_some_and(|session| {
                            root.auto_resume_banner(&ThreadKey::of(session), session).is_some()
                        }))
                {
                    cx.notify();
                }
                root.poll_owned_list(cx);
                if root.sidebar.absorb_disk() {
                    root.palette.invalidate_search();
                    cx.notify();
                }
                if root.drive_side_session() {
                    cx.notify();
                }
                root.drive_thread_titles(cx);
                if !root.reconnect_switched_selection() {
                    root.reconnect_selected_acp(cx);
                }
                root.refresh_detail(cx);
                root.sync_provider_switch(Some(cx));
                root.drive_fanout(cx);
                if root.finish_thread_controls() {
                    cx.notify();
                }
                root.drive_limit_fallback();
                if root.poll_voice() {
                    cx.notify();
                }
                let active = root.unread.focused;
                root.refresh_limits(active, cx);
                root.flush_queue_background(cx);
                if root.poll_child_prompt_jobs() | root.flush_remote_child_queue()
                    | root.drive_delegation_watches() | root.drive_pending_remote_stops()
                {
                    cx.notify();
                }
                if ticks % 2 == 0 || root.live.threads.iter().any(|thread| !thread.status.is_exited()) {
                    root.refresh_live(cx);
                }
                root.drive_remotes(started, cx);
                root.drive_github_stacks(cx);
                root.prune_approval_answers();
                root.drop_closed_secret_input();
                root.drive_hermes(cx);
                root.resolve_pending_deep_link(cx);
                if root.sync_webview_nav_updates() | root.sync_web_unread(cx) {
                    cx.notify();
                }
                if active && !root.settings.open && !root.usage_page.open && !root.new_thread.open && root.file_view().is_none()
                    && root.progress_turn().is_some()
                {
                    root.notify_composer(cx);
                }
                if !cfg!(test) && root.settings.lan {
                    crate::settings::poll_listen_ips(root, cx);
                    if root.settings.is_running() {
                        crate::mcp_settings::poll_tailnet(root, cx);
                    }
                }
                if root.settings.is_running() {
                    root.settings.mcp.pending = root.settings.mcp.auth.pending(std::time::SystemTime::now()).into_iter().next();
                }
                root.running_actions.retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
                if active {
                    if ticks % 2 == 0 {
                        root.refresh_usage(cx);
                    }
                    root.refresh_remote_usage(cx);
                    if !root.settings.open && !root.usage_page.open {
                        if !root.new_thread.open {
                            root.refresh_git_background(cx);
                        }
                        root.sync_project_git(cx);
                        root.sync_browser_ports(cx);
                        root.sync_agy_subagents(cx);
                        root.sync_shell_subagents(cx);
                    }
                    root.sync_github(cx);
                }
                if ticks == 1 || ticks % 10 == 0 {
                    use hisyocode_server::phone_sidebar::{DesktopSettings, ProviderSettingStatus, UsageSettingStatus};
                    let providers = root.settings.provider_status.iter().filter_map(|(_, _, status)| status.as_ref()).map(|status| ProviderSettingStatus {
                        provider: status.provider.clone(), location: status.location.clone(),
                        installed: status.installed, version: status.version.clone(), auth: status.auth,
                    }).collect();
                    let mut running_servers = BTreeMap::new();
                    for (project, _) in root.running_actions.keys() {
                        if let Some(project) = project {
                            *running_servers.entry(project.clone()).or_insert(0usize) += 1;
                        }
                    }
                    let usage = root.saved_usage_summary().map(|summary| UsageSettingStatus {
                        tokens: summary.total.token_count(), cost_usd: summary.total.cost,
                        estimated: summary.total.estimated,
                    });
                    let custom_themes = crate::custom_theme::all().into_iter()
                        .map(|preset| preset.label().to_owned()).collect();
                    root.settings.phone_sidebar.publish_settings(DesktopSettings {
                        providers, resources: root.mcp_resource_status(), usage, custom_themes, running_servers,
                    });
                }
                if ticks % 10 == 0 {
                    root.refresh_schedule_background(cx);
                }
                root.refresh_pr_watches(ticks, cx);
                root.refresh_frame_periodically(active, cx);
                root.sync_window_title(window);
            }).is_err() {
                break;
            }
        }
    }).detach();
}

fn start_terminal_tick(window: &mut Window, monitor: std::sync::Arc<ui_diagnostics::Monitor>, cx: &mut Context<RootView>) {
    cx.spawn_in(window, async move |this, cx| {
        let _monitor = monitor;
        let mut interval = Duration::from_millis(40);
        loop {
            cx.background_executor().timer(interval).await;
            let Ok(next) = this.update(cx, |root, cx| {
                ui_diagnostics::beat();
                let _span = ui_diagnostics::span("terminal.tick");
                root.drive_manual_jobs(cx);
                root.sync_phone_settings(cx);
                root.drive_local_jobs(cx);
                if root.poll_agent_jobs() {
                    root.refresh_live(cx);
                    cx.notify();
                }
                root.drive_worktree_checks();
                root.poll_state_save(cx);
                if root.settings.poll_server() {
                    cx.notify();
                }
                if root.settings.poll_phone(Instant::now()) | root.unread.phone_changed() | root.apply_phone_sidebar_edits() {
                    cx.notify();
                }
                if root.apply_terminal_updates(cx) | root.poll_project_files() | root.poll_project_git() {
                    cx.notify();
                }
                let terminal_visible = !root.settings.open && !root.usage_page.open && root.project_terminal_open();
                if root.unread.focused && terminal_visible {
                    Duration::from_millis(40)
                } else {
                    Duration::from_millis(200)
                }
            }) else {
                break;
            };
            interval = next;
        }
    }).detach();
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
mod tests {
    use super::*;

    #[gpui::test]
    fn deep_link_opens_pending_local_and_remote_threads(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::new());
        view.update(cx, |root, cx| {
            let local = session("linked-local", "開く会話", TurnStatus::Completed);
            let key = ThreadKey::of(&local);
            let url = deep_link::thread_url(&key);
            root.open_deep_link(&url).unwrap();
            assert!(root.pending_deep_link.is_some());
            assert!(root.displayed_key().is_none());

            root.list = SessionList::new(vec![local]);
            root.refresh.revision += 1;
            root.sidebar.store.archive(key.clone(), root.sidebar.now_ms);
            root.resolve_pending_deep_link(cx);
            assert!(root.pending_deep_link.is_none());
            assert_eq!(root.displayed_key(), Some(key.clone()));

            root.copy_thread_text(&key, "copy.link", cx).unwrap();
            assert_eq!(cx.read_from_clipboard().unwrap().text().as_deref(), Some(url.as_str()));
            root.open_new_thread().unwrap();
            root.open_deep_link(root.fill.clipboard.clone().unwrap().as_str()).unwrap();
            assert_eq!(root.displayed_key(), Some(key));

            root.set_remotes(vec![Remote {
                id: "http://127.0.0.1:1".into(), name: "Laptop".into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
            }]);
            let origin_key = ThreadKey("@http://127.0.0.1:1:h-1".into());
            let origin_url = deep_link::thread_url(&origin_key);
            root.open_deep_link(&origin_url).unwrap();
            assert!(root.pending_deep_link.is_some());
            let remote = &mut root.remotes[0];
            remote.panel.threads.push(hisyocode_core::agent::ThreadInfo {
                parent: None, delegated: false, thread_id: ThreadId("h-1".into()),
                provider: ProviderId("codex".into()), account_profile: None, native_session_id: None,
                status: hisyocode_core::agent::SessionStatus::Running, pending_approvals_count: 0,
                started_at_ms: 1, location: Location::Native, supports_images: false,
                prompt_title: None, available_commands: None,
            });
            remote.has_history = true;
            let remote_key = remote.key(&ThreadId("h-1".into()));
            root.sidebar.store.snooze(remote_key.clone(), root.sidebar.now_ms + 60_000, root.sidebar.now_ms);
            root.resolve_pending_deep_link(cx);
            assert_eq!(root.displayed_key(), Some(remote_key.clone()));
            assert!(root.pending_deep_link.is_none());
            root.copy_thread_text(&remote_key, "copy.link", cx).unwrap();
            assert_eq!(cx.read_from_clipboard().unwrap().text(), Some(deep_link::thread_url(&remote_key)));
            let copied_link = deep_link::thread_url(&remote_key);
            root.open_new_thread().unwrap();
            root.open_deep_link(&copied_link).unwrap();
            assert_eq!(root.displayed_key(), Some(remote_key.clone()));

            root.dispatch("palette.open").unwrap();
            root.type_text("thread.copyLink");
            complete_palette_fixture(root);
            root.confirm_palette_click(cx);
            assert_eq!(cx.read_from_clipboard().unwrap().text(), Some(deep_link::thread_url(&remote_key)));
            assert_eq!(root.open_deep_link(&deep_link::thread_url(&ThreadKey("@http://127.0.0.1:1:missing".into()))).unwrap_err(),
                "指定された会話が見つかりませんでした");
        });
    }

    #[gpui::test]
    fn deep_link_os_delivery_waits_for_a_window_and_resolves_switch_anchor(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};

        let anchor = session("anchor", "切り替え元", TurnStatus::Completed);
        let anchor_key = ThreadKey::of(&anchor);
        let segment_key = ThreadKey("claude/segment".into());
        let mut urls = vec![deep_link::thread_url(&segment_key)];
        cx.update(|cx| open_urls(cx, &mut urls));
        assert_eq!(urls.len(), 1);

        let window = cx.add_window(|_, cx| {
            let mut root = RootView::with_sessions(vec![anchor]);
            root.ensure_provider_switch_home();
            let segment = |key: ThreadKey, provider: &str| SwitchSegment {
                key, provider: provider.into(), model: None, started_at: None,
            };
            root.provider_switch.store.chains.insert(anchor_key.clone(), SwitchChain {
                anchor: anchor_key.clone(),
                segments: vec![segment(anchor_key.clone(), "codex"), segment(segment_key, "claude")],
                pending: None,
            });
            TurnSpinnerWindow::new(cx.new(|_| root), cx)
        });
        cx.update(|cx| open_urls(cx, &mut urls));
        assert!(urls.is_empty());
        cx.read(|cx| {
            let shell = window.read(cx).unwrap();
            assert_eq!(shell.root.read(cx).displayed_key(), Some(anchor_key));
        });
    }

    #[gpui::test]
    fn deep_link_waits_for_remote_draft_and_rejects_unusable_targets(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::new());
        view.update(cx, |root, cx| {
            root.set_remotes(vec![Remote {
                id: "laptop".into(), name: "Laptop".into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
            }]);
            assert!(root.open_deep_link("hisyocode://new?remote=missing").is_err());
            assert!(root.open_deep_link("hisyocode://new?provider=unknown").is_err());
            let folder = tempfile::tempdir().unwrap();
            let mut url = reqwest::Url::parse("hisyocode://new").unwrap();
            url.query_pairs_mut().append_pair("cwd", folder.path().join("missing").to_str().unwrap());
            assert_eq!(root.open_deep_link(url.as_str()).unwrap_err(), "指定された作業フォルダを開けませんでした");

            root.open_deep_link("hisyocode://thread/codex%2Fmissing").unwrap();
            root.pending_deep_link.as_mut().unwrap().1 = Instant::now();
            root.select_key(&ThreadKey("codex/manual-selection".into()));
            assert!(root.pending_deep_link.is_none());
            root.open_deep_link("hisyocode://thread/codex%2Fmissing").unwrap();
            root.pending_deep_link.as_mut().unwrap().1 = Instant::now();
            root.resolve_pending_deep_link(cx);
            assert!(root.pending_deep_link.is_none());
            assert_eq!(root.last_error.as_deref(), Some("指定された会話が見つかりませんでした"));
            assert!(!root.new_thread.open);
            root.open_deep_link("hisyocode://new?remote=Laptop&location=wsl%3AUbuntu&prompt=abc").unwrap();
            assert!(root.pending_deep_link.is_some());
            assert!(!root.new_thread.open);

            root.remotes[0].state = crate::remote::RemoteState::Connected;
            root.resolve_pending_deep_link(cx);
            assert!(root.pending_deep_link.is_none());
            assert!(root.new_thread.open);
            assert_eq!(root.new_thread.remote.as_deref(), Some("laptop"));
            assert_eq!(root.composer_location(), Location::Wsl { distro: "Ubuntu".into() });
            assert_eq!(root.composer.draft, "abc");
            assert!(root.remote_job.is_none());
        });
    }

    #[gpui::test]
    fn deep_link_opens_draft_from_palette_without_start_or_send(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::FakeScript;

        let cwd = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("existing", "会話", TurnStatus::Completed)]);
            let mut script = FakeScript::new("deep-link");
            script.provider_id = Some("codex".into());
            root.live = LivePanel::fake(script);
            root.select_key(&ThreadKey("codex/existing".into()));
            root.composer.set_draft("既存の会話の下書き");
            root.open_new_thread().unwrap();
            root.composer.set_draft("新規の下書き");
            root.close_new_thread();
            root
        });
        view.update(cx, |root, cx| {
            let supervisor = root.live.supervisor_handle().unwrap();
            let (send, events) = std::sync::mpsc::channel();
            let _subscription = supervisor.subscribe(Arc::new(move |event| {
                let _ = send.send(event.thread_id.clone());
            }));
            root.dispatch("palette.open").unwrap();
            root.type_text("link.open");
            complete_palette_fixture(root);
            root.confirm_palette_click(cx);
            assert_eq!(root.palette.argument.map(|(id, _)| id), Some("link.open"));
            let mut url = reqwest::Url::parse("hisyocode://new").unwrap();
            url.query_pairs_mut()
                .append_pair("cwd", cwd.path().to_str().unwrap())
                .append_pair("provider", "codex")
                .append_pair("model", "linked-model")
                .append_pair("location", "native")
                .append_pair("pr", "42")
                .append_pair("prompt", "確認して
続き");
            root.type_text(url.as_str());
            root.confirm_palette_click(cx);
            assert!(root.last_error.is_none(), "{:?}", root.last_error);
            assert!(!root.palette.open);
            assert!(root.new_thread.open);
            assert!(root.displayed_key().is_none());
            assert_eq!(root.new_thread.cwd, cwd.path().to_str().unwrap());
            assert_eq!(root.composer_provider(), Some(ProviderId("codex".into())));
            assert_eq!(root.composer_location(), Location::Native);
            assert_eq!(root.composer.model.as_deref(), Some("linked-model"));
            assert_eq!(root.composer.draft, "#42

確認して
続き");
            assert_eq!(root.focus, Focus::Composer);
            root.type_text("。");
            assert!(root.composer.draft.ends_with("続き。"));
            assert_eq!(root.composer.prompt_stashes()[0].draft, "新規の下書き");
            assert!(supervisor.list().is_empty());
            assert!(events.try_recv().is_err());
            assert!(root.fresh_launches.is_empty());
            assert!(root.pending_prompts.is_empty());
            assert!(!root.fresh_starting);

            root.close_new_thread();
            assert_eq!(root.composer.draft, "既存の会話の下書き");
        });
    }

    #[test]
    fn diff_comment_batch_sends_once_to_existing_thread_and_keeps_comments_on_rejection() {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
        use hisyocode_core::diff_comments;

        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        root.live = LivePanel::fake(FakeScript::new("review-existing"));
        root.live.cwd = cwd.display().to_string();
        let thread = root.live.start().unwrap();
        let mut row = session(&thread.0, "既存", TurnStatus::Completed);
        row.agent = AgentKind::Other("fake".into());
        row.cwd = Some(cwd.clone());
        root.list = SessionList::new(vec![row]);
        root.list.select(0);
        let key = root.selected_key().unwrap();
        for (file, body) in [("src/b.rs", "確認"), ("src/a.rs", "修正")] {
            root.command_with_value("diff.comment", &format!("{file}:8-12 {body}")).unwrap();
        }
        let comments = diff_comments::list(home.path(), &cwd);
        let prompt = diff_comments::format_batch_prompt(&comments).unwrap();
        root.composer.set_draft("別の下書き");
        root.composer.reply = Some("別の引用".into());

        let supervisor = root.live.supervisor_handle().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                sent.send((event.thread_id.clone(), text.clone())).unwrap();
            }
        }));

        root.desktop_services = true;
        let wait_for_send = |root: &mut RootView| {
            let until = Instant::now() + Duration::from_secs(4);
            loop {
                if let Some(result) = root.poll_thread_send(&key) {
                    break result;
                }
                assert!(Instant::now() < until, "送信結果がありません");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        root.turn_options.insert(key.clone(), TurnOptions { model: Some("unsupported".into()), ..Default::default() });
        root.dispatch("diff.sendComments").unwrap();
        assert!(!wait_for_send(&mut root));
        assert!(root.shown_error().is_some());
        assert!(root.manual_jobs.is_empty());
        assert_eq!(diff_comments::list(home.path(), &cwd), comments);
        assert_eq!(root.composer.draft, "別の下書き");
        assert!(received.try_recv().is_err());

        root.turn_options.remove(&key);
        root.dispatch("diff.sendComments").unwrap();
        assert!(wait_for_send(&mut root));
        assert_eq!(received.recv_timeout(Duration::from_secs(4)).unwrap(), (thread, prompt));
        let (_, persist) = root.manual_jobs.pop_front().unwrap();
        persist().unwrap()(&mut root).unwrap();
        assert!(received.try_recv().is_err());
        assert!(root.cached_diff_comments().is_empty());
        assert!(diff_comments::list(home.path(), &cwd).is_empty());
        assert_eq!(root.composer.draft, "別の下書き");
        assert_eq!(root.composer.reply.as_deref(), Some("別の引用"));
        assert_eq!(root.fill.status.as_deref(), Some("コメント 2 件を送信しました"));
        supervisor.unsubscribe(subscription);
    }

    #[test]
    fn diff_comment_batch_starts_selected_provider_and_preserves_fresh_draft() {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
        use hisyocode_core::diff_comments;

        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_owned());
        let mut script = FakeScript::new("review-fresh");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        root.open_folder_path(&cwd).unwrap();
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.new_thread.worktree = Some(false);
        root.composer.set_draft("新規スレッドの下書き");

        for file in ["a.rs", "b.rs"] {
            root.command_with_value("diff.comment", &format!("{file}:4 確認")).unwrap();
        }
        let prompt = diff_comments::format_batch_prompt(&diff_comments::list(home.path(), &cwd)).unwrap();
        let supervisor = root.live.supervisor_handle().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                sent.send((event.thread_id.clone(), text.clone())).unwrap();
            }
        }));
        root.dispatch("diff.sendComments").unwrap();
        let (thread, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
        assert_eq!(text, prompt);
        assert!(received.try_recv().is_err());
        let selected = root.list.selected_session().unwrap();
        assert_eq!(selected.id.0, thread.0);
        assert_eq!(selected.cwd.as_deref(), Some(cwd.as_path()));
        assert_eq!(selected.agent, AgentKind::Codex);
        assert!(diff_comments::list(home.path(), &cwd).is_empty());
        assert_eq!(root.fill.status.as_deref(), Some("コメント 2 件を送信しました"));
        root.open_new_thread().unwrap();
        assert_eq!(root.composer.draft, "新規スレッドの下書き");
        supervisor.unsubscribe(subscription);
    }

    #[test]
    fn picker_commands_open_their_composer_and_git_surfaces() {
        let mut root = RootView::with_sessions(vec![]);
        root.open_new_thread().unwrap();
        root.dispatch_inner("composer.locationPicker").unwrap();
        assert_eq!(root.composer_menu, Some(ComposerMenu::Location));
        root.dispatch_inner("composer.permissionPicker").unwrap();
        assert_eq!(root.composer_menu, Some(ComposerMenu::Approval));
        let directory = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(directory.path()).status().unwrap().success());
        root.project_git.project = Some(project_terminal::ProjectTarget::Local(
            hisyocode_core::terminal::ProjectDirectory::new(directory.path(), Location::Native).unwrap(),
        ));
        root.dispatch_inner("git.branchPicker").unwrap();
        assert!(root.project_git.picker);
        root.project_git.project = None;
        assert_eq!(root.dispatch_inner("git.branchPicker"), Err("Git リポジトリがありません".into()));
    }

    #[test]
    fn next_attention_selects_attention_and_reports_empty_list() {
        let waiting = session("attention", "要対応", TurnStatus::WaitingApproval);
        let key = ThreadKey::of(&waiting);
        let mut root = RootView::with_sessions(vec![waiting]);
        root.next_attention();
        assert_eq!(root.displayed_key(), Some(key));
        let mut empty = RootView::with_sessions(Vec::new());
        empty.next_attention();
        assert_eq!(empty.fill.status.as_deref(), Some("要対応の会話はありません"));
    }

    #[test]
    fn next_attention_cycles_through_local_threads_in_sidebar_order() {
        let sessions = vec![
            session("attention-a", "要対応 A", TurnStatus::WaitingApproval),
            session("attention-b", "要対応 B", TurnStatus::WaitingApproval),
        ];
        let mut root = RootView::with_sessions(sessions);
        let expected: Vec<_> = root.compute_sidebar_index().layout.0.into_iter()
            .flat_map(|(_, _, keys)| keys)
            .filter(|key| root.sidebar_session(key).is_some_and(|row| matches!(root.local_row_status(row), RowStatus::Attention(_))))
            .collect();
        assert_eq!(expected.len(), 2);

        root.next_attention();
        assert_eq!(root.displayed_key(), Some(expected[0].clone()));
        root.next_attention();
        assert_eq!(root.displayed_key(), Some(expected[1].clone()));
        root.next_attention();
        assert_eq!(root.displayed_key(), Some(expected[0].clone()));
    }

    #[test]
    fn next_attention_opens_collapsed_parent_for_waiting_child() {
        let parent = session("attention-parent", "親", TurnStatus::Completed);
        let mut child = session("attention-child", "子", TurnStatus::WaitingApproval);
        child.parent = Some(parent.id.clone());
        let parent_key = ThreadKey::of(&parent);
        let child_key = ThreadKey::of(&child);
        let mut root = RootView::with_sessions(vec![parent, child]);
        root.open_children.insert(parent_key.clone(), false);

        root.next_attention();

        assert_eq!(root.displayed_key(), Some(child_key));
        assert_eq!(root.open_children.get(&parent_key), Some(&true));
    }

    #[test]
    fn next_attention_skips_archived_and_snoozed_threads() {
        let archived = session("attention-archived", "保管", TurnStatus::WaitingApproval);
        let snoozed = session("attention-snoozed", "スヌーズ", TurnStatus::WaitingApproval);
        let active = session("attention-active", "対応", TurnStatus::WaitingApproval);
        let archived_key = ThreadKey::of(&archived);
        let snoozed_key = ThreadKey::of(&snoozed);
        let active_key = ThreadKey::of(&active);
        let mut root = RootView::with_sessions(vec![archived, snoozed, active]);
        let now = root.sidebar.now_ms;
        root.sidebar.store.archive(archived_key, now);
        root.sidebar.store.snooze(snoozed_key, now + 60_000, now);

        root.next_attention();

        assert_eq!(root.displayed_key(), Some(active_key));
    }

    #[test]
    fn next_attention_visits_remote_pc_waiting_for_approval() {
        let mut root = RootView::with_sessions(Vec::new());
        root.set_remotes(vec![hisyocode_core::links::Remote {
            id: "laptop".into(), name: "Laptop".into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
        }]);
        let thread = ThreadId("remote-waiting".into());
        root.remotes[0].panel.threads.push(hisyocode_core::agent::ThreadInfo {
            parent: None,
            delegated: false,
            thread_id: thread.clone(), provider: hisyocode_core::agent::ProviderId("codex".into()),
            account_profile: None, native_session_id: None,
            status: hisyocode_core::agent::SessionStatus::WaitingApproval, pending_approvals_count: 1,
            started_at_ms: 1, location: Location::Native, supports_images: false,
            prompt_title: None, available_commands: None,
        });

        root.next_attention();

        assert_eq!(root.remote_selected.as_ref(), Some(&("laptop".into(), thread)));
    }

    #[test]
    fn cache_compaction_progress_is_active_only() {
        let mut session = session("compact-status", "圧縮", TurnStatus::Running);
        session.turns[0].items.push(TurnItem::Notice { text: "送信前に圧縮".into() });
        assert_eq!(TurnProgress::from_turn(&session.turns[0]).activity.as_ref(), "圧縮中…");
        session.turns[0].status = TurnStatus::Completed;
        assert_eq!(TurnProgress::from_turn(&session.turns[0]).activity.as_ref(), "作業中");
        session.turns[0].status = TurnStatus::Running;
        session.turns[0].items = vec![TurnItem::Reasoning { text: "確認する".into() }];
        assert_eq!(TurnProgress::from_turn(&session.turns[0]).activity.as_ref(), "考え中…");
    }

    #[gpui::test]
    fn suggestion_keys_insert_only_into_an_empty_existing_composer(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = root_with_slash_commands(
                session("suggestions", "提案", TurnStatus::Completed), Vec::new(),
            );
            root.open_new_thread().unwrap();
            root.focus = Focus::Composer;
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        view.update(cx, |root, cx| {
            root.new_thread.open = false;
            root.suggestions = vec!["状況を確認".into(), "進捗を教えて".into()];
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let composer_bounds = cx.debug_bounds("composer").unwrap();
        let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
        cx.simulate_click(composer_input, gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert!(root.suggestion_keys_active(), "active={} new_thread={} composing={} draft={:?} suggestions={} completions={}",
                root.slash_keys_active(), root.new_thread.open, root.is_composing(), root.composer.draft,
                root.suggestions.len(), root.completion_items().len());
        });

        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "状況を確認");
            assert_eq!(root.focus, Focus::Composer);
            assert!(root.queue.threads.is_empty());
        });
        cx.simulate_input(" よろしく");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "状況を確認 よろしく"));

        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "状況を確認 よろしく");
            assert_eq!(root.focus, Focus::List);
        });

        view.update(cx, |root, cx| {
            root.focus = Focus::Composer;
            root.composer.set_draft("");
            cx.notify();
        });
        let composer_bounds = cx.debug_bounds("composer").unwrap();
        let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
        cx.simulate_click(composer_input, gpui::Modifiers::default());
        cx.simulate_keystrokes("right");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "状況を確認");
            assert_eq!(root.focus, Focus::Composer);
        });
        cx.simulate_input(" よろしく");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "状況を確認 よろしく"));

        view.update(cx, |root, cx| {
            root.focus = Focus::Composer;
            root.composer.set_draft("");
            root.new_thread.open = true;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let composer_bounds = cx.debug_bounds("composer").unwrap();
        let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
        cx.simulate_click(composer_input, gpui::Modifiers::default());
        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| {
            assert_eq!(root.suggestions.len(), 2);
            assert!(root.composer.draft.is_empty());
        });
        view.update(cx, |root, cx| {
            root.focus = Focus::Composer;
            cx.notify();
        });
        let composer_bounds = cx.debug_bounds("composer").unwrap();
        let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
        cx.simulate_click(composer_input, gpui::Modifiers::default());
        cx.simulate_keystrokes("right");
        view.read_with(cx, |root, _| {
            assert_eq!(root.suggestions.len(), 2);
            assert!(root.composer.draft.is_empty());
        });

        view.update(cx, |root, cx| {
            root.new_thread.open = false;
            root.suggestions.clear();
            root.focus = Focus::Composer;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let composer_bounds = cx.debug_bounds("composer").unwrap();
        let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
        cx.simulate_click(composer_input, gpui::Modifiers::default());
        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| assert!(root.composer.draft.is_empty()));
        view.update(cx, |root, cx| {
            root.focus = Focus::Composer;
            cx.notify();
        });
        let composer_bounds = cx.debug_bounds("composer").unwrap();
        let composer_input = gpui::point(composer_bounds.center().x, composer_bounds.top() + px(30.));
        cx.simulate_click(composer_input, gpui::Modifiers::default());
        cx.simulate_keystrokes("right");
        view.read_with(cx, |root, _| assert!(root.composer.draft.is_empty()));
    }

    #[gpui::test]
    fn manual_operations_apply_in_order_and_drop_results_for_previous_selection(cx: &mut gpui::TestAppContext) {
        use std::sync::Mutex;

        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![
                session("manual-a", "A", TurnStatus::Completed),
                session("manual-b", "B", TurnStatus::Completed),
            ]);
            root.desktop_services = true;
            root.list.select(0);
            root
        });
        let order = Arc::new(Mutex::new(Vec::new()));
        view.update(cx, |root, cx| {
            for id in [1, 2] {
                let order = order.clone();
                root.manual_command("test.manual", move || {
                    order.lock().unwrap().push(id);
                    Ok(id)
                }, |root, id| {
                    let applied = root.fill.status.get_or_insert_with(String::new);
                    applied.push_str(&id.to_string());
                    Ok(())
                }).unwrap();
            }
            root.drive_manual_jobs(cx);
        });
        cx.run_until_parked();
        assert_eq!(*order.lock().unwrap(), [1, 2]);
        assert_eq!(view.read_with(cx, |root, _| root.fill.status.clone()).as_deref(), Some("12"));

        view.update(cx, |root, cx| {
            let order = order.clone();
            root.manual_command("test.manual", move || {
                order.lock().unwrap().push(3);
                Err::<(), _>("old target".into())
            }, |_, ()| unreachable!()).unwrap();
            root.drive_manual_jobs(cx);
            root.list.select(1);
        });
        cx.run_until_parked();
        assert_eq!(*order.lock().unwrap(), [1, 2, 3]);
        assert!(view.read_with(cx, |root, _| root.last_error.is_none()));

        view.update(cx, |root, cx| {
            root.manual_command("test.manual", || Ok("old generation"), |root, text| {
                root.fill.note(text);
                Ok(())
            }).unwrap();
            root.drive_manual_jobs(cx);
            let first = ThreadKey::of(&root.list.sessions[0]);
            let second = ThreadKey::of(&root.list.sessions[1]);
            root.select_key(&first);
            root.select_key(&second);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |root, _| root.fill.status.is_none()));
    }

    #[gpui::test]
    fn hover_keeps_label_dimensions(cx: &mut gpui::TestAppContext) {
        use crate::theme::hover_test::Labels;
        use gpui::{point, Modifiers, VisualTestContext};

        let diff_labels = [
            ("ファイル", true),
            ("差分", false),
            ("作業中", false),
            ("ステージ", true),
            ("未ステージ", true),
            ("ターン", true),
            ("ブランチ", true),
            ("コミット", true),
            ("履歴", true),
            ("レビュー", true),
        ];
        let settings_labels = [("一般", false), (crate::settings::Page::Keys.title(), true)];
        let palette_labels = [("レビューを開く", true)];
        cx.update(|app| app.set_global(Labels(
            diff_labels.iter().chain(&settings_labels).chain(&palette_labels)
                .map(|(label, _)| (SharedString::from(*label), None)).collect(),
        )));
        let clock = cx.executor();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.show_panel_tab(PanelTab::Diff);
            root
        });
        cx.simulate_resize(size(px(1280.), px(720.)));

        let check_labels = |cx: &mut VisualTestContext, labels: &[(&str, bool)]| {
            let draw = |cx: &mut VisualTestContext, label: &str| cx.update(|window, app| {
                *app.global_mut::<Labels>().0.get_mut(label).unwrap() = None;
                crate::ui_diagnostics::draw_for_bounds(window, app);
                app.global::<Labels>().0[label].unwrap_or_else(|| panic!("{label} was not painted"))
            });
            for &(label, changes_color) in labels {
                cx.simulate_mouse_move(point(px(0.), px(0.)), None, Modifiers::default());
                let before = draw(cx, label);
                assert!(before.bounds.size.width > px(0.) && before.bounds.size.height > px(0.), "{label}");
                cx.simulate_mouse_move(before.bounds.center(), None, Modifiers::default());
                let hovered = draw(cx, label);
                if changes_color {
                    assert_ne!(before.color, hovered.color, "{label}: hover did not reach the label");
                } else {
                    assert_eq!(before.color, hovered.color, "{label}: label color");
                }
                assert_eq!(before.bounds.size, hovered.bounds.size, "{label}: layout dimensions");
                assert_eq!(before.text_size, hovered.text_size, "{label}: painted text dimensions");
                assert_eq!(before.weight, hovered.weight, "{label}: font weight");
            }
        };

        check_labels(cx, &diff_labels);
        view.update(cx, |root, cx| {
            root.settings.select_page(crate::settings::Page::General);
            root.settings.open = true;
            cx.notify();
        });
        check_labels(cx, &settings_labels);
        view.update(cx, |root, cx| {
            root.settings.open = false;
            root.dispatch("palette.open").unwrap();
            root.type_text("レビュー");
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        check_labels(cx, &palette_labels);
    }

    #[gpui::test]
    fn sidebar_and_composer_show_provider_logos(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut parent = session("agy-logos", "親スレッド", TurnStatus::Completed);
            parent.agent = AgentKind::Other("agy".into());
            let mut child = session("claude-logos", "子スレッド", TurnStatus::Completed);
            child.agent = AgentKind::Claude;
            child.parent = Some(parent.id.clone());
            let parent_key = ThreadKey::of(&parent);
            let mut root = RootView::with_sessions(vec![parent, child]);
            root.list.select(0);
            root.open_children.insert(parent_key, true);
            root
        });
        cx.simulate_resize(size(px(1000.), px(640.)));
        cx.update(|window, app| window.draw(app).clear());

        for (container, selector) in [
            ("thread-other:agy/agy-logos", "thread-provider-logo-other:agy/agy-logos"),
            ("thread-claude/claude-logos", "thread-provider-logo-claude/claude-logos"),
            ("composer-model", "composer-provider-logo"),
        ] {
            let logo = cx.debug_bounds(selector).expect(selector);
            assert_eq!(logo.size, size(px(14.), px(14.)), "{selector}");
            assert!(cx.debug_bounds(container).expect(container).contains(&logo.center()));
        }
    }

    #[gpui::test]
    fn lucide_icons_render_and_existing_threads_keep_git_controls_in_info(cx: &mut gpui::TestAppContext) {
        use gpui::{AssetSource, Image, ImageFormat};
        use hisyocode_core::project_git::Branches;

        let assets = crate::ui::IconAssets;
        let paths = assets.list("icons/").unwrap();
        assert!(paths.iter().any(|path| path.as_ref() == "icons/info.svg"));
        cx.update(|app| {
            let renderer = app.svg_renderer();
            for path in paths {
                let bytes = assets.load(&path).unwrap().expect("embedded SVG");
                let image = Image::from_bytes(ImageFormat::Svg, bytes.into_owned())
                    .to_image_data(renderer.clone())
                    .unwrap();
                assert!(image.as_bytes(0).unwrap().chunks_exact(4).any(|pixel| pixel[3] > 0), "{path}");
            }
        });

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("icon-controls", "会話", TurnStatus::Running);
            row.turns[0].items.extend([
                TurnItem::FileChange { path: "src/main.rs".into(), additions: Some(1), deletions: None },
                TurnItem::Command {
                    context: Default::default(),
                    command: "cargo check".into(), exit_code: None, output: None, end: Default::default(),
                },
            ]);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.project_git.branches = Some(Branches {
                current: Some("main".into()),
                local: vec!["main".into(), "feature".into()],
                changed: 2,
                has_head: true,
                root: std::env::temp_dir(),
            });
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(1000.), px(640.)));
        draw(cx);

        let progress = cx.debug_bounds("turn-progress").unwrap();
        for selector in ["turn-files", "turn-commands"] {
            assert!(progress.contains(&cx.debug_bounds(selector).unwrap().center()), "{selector}");
        }
        assert!(cx.debug_bounds("thread-interrupt").is_none());
        assert!(cx.debug_bounds("composer-send").is_some());

        let chip = cx.debug_bounds("thread-info-chip").unwrap();
        assert_eq!(cx.debug_bounds("detail").unwrap().top(), chip.bottom());
        cx.simulate_click(chip.center(), gpui::Modifiers::default());
        draw(cx);
        if cx.debug_bounds("thread-info-pill").is_some() {
            let pill = cx.debug_bounds("thread-info-pill").unwrap();
            cx.simulate_click(pill.center(), gpui::Modifiers::default());
            draw(cx);
            std::thread::sleep(Duration::from_millis(240));
            draw(cx);
        }
        let branch = cx.debug_bounds("composer-branch").unwrap().center();
        assert!(cx.debug_bounds("thread-info-float-card").unwrap().contains(&branch));
        assert!(cx.debug_bounds("chip-branch-main").is_some());

        cx.simulate_click(branch, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("branch-picker").is_some());
        cx.simulate_keystrokes("escape");
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.project_git.picker);
            assert!(root.thread_info_chip_open);
        });

        let diff = cx.debug_bounds("thread-info-diff").unwrap().center();
        cx.simulate_click(diff, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
            assert!(!root.thread_info_open);
            assert!(!root.project_git.picker);
        });
    }

    #[gpui::test]
    fn thread_info_shows_context_breakdown_for_the_current_thread(cx: &mut gpui::TestAppContext) {
        const ID: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        let record = serde_json::json!({"type":"user","isVisibleInTranscriptOnly":true,"message":{"content":
            "<local-command-stdout>\n40k / 200k tokens\nSystem prompt: 10k tokens (5%)\nMessages: 30k tokens (15%)\nFree space: 160k tokens (80%)\n</local-command-stdout>"
        }});
        std::fs::write(project.join(format!("{ID}.jsonl")), record.to_string()).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut first = session(ID, "最初のスレッド", TurnStatus::Completed);
            first.agent = AgentKind::Claude;
            first.context = Some(hisyocode_core::session::ContextWindow {
                used: 40_000, max: Some(200_000), auto_compact_threshold: None,
            });
            let mut second = first.clone();
            second.id.0 = "no-context-transcript".into();
            let mut root = RootView::with_sessions(vec![first, second]);
            root.list.select(0);
            root.term_base = Some(home.path().to_owned());
            root.fill.prefs.thread_info.visible = false;
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(1100.), px(720.)));
        draw(cx);
        let gauge = cx.debug_bounds("thread-header-context-usage").unwrap().center();
        cx.simulate_mouse_move(gauge, None, gpui::Modifiers::default());
        cx.run_until_parked();
        draw(cx);
        let hint = cx.debug_bounds("context-gauge-hover").unwrap();
        let summary = cx.debug_bounds("コンテキスト内訳: 会話 30k · システム指示 10k").unwrap();
        assert!(hint.contains(&summary.center()));

        cx.simulate_click(gauge, gpui::Modifiers::default());
        draw(cx);
        let detail = cx.debug_bounds("thread-context-breakdown").unwrap();
        for row in ["システム指示 10k · 5.0%", "会話 30k · 15.0%"] {
            assert!(detail.contains(&cx.debug_bounds(row).unwrap().center()));
        }

        view.update(cx, |root, cx| {
            assert!(root.thread_context_breakdown().is_some());
            root.list.select(1);
            assert!(root.thread_context_breakdown().is_none(), "the previous thread is still cached");
            cx.notify();
        });
        draw(cx);
        let gauge = cx.debug_bounds("thread-header-context-usage").unwrap().center();
        cx.simulate_click(gauge, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(root.thread_info_open);
            assert!(root.thread_context_breakdown().is_none());
        });

        // Debug bounds retain entries from earlier frames. Paint the selected thread in a fresh window.
        let window = cx.update(|_, app| app.open_window(gpui::WindowOptions::default(), |_, _| view.clone()).unwrap());
        let mut fresh = gpui::VisualTestContext::from_window(*window, cx);
        fresh.simulate_resize(size(px(1100.), px(720.)));
        draw(&mut fresh);
        assert!(fresh.debug_bounds("thread-info-popover").is_some());
        assert!(fresh.debug_bounds("thread-context-breakdown").is_none());
    }

    #[gpui::test]
    fn hovering_the_context_gauge_shows_exact_usage_immediately(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};
        use hisyocode_core::session::{ContextWindow, ReportedUsage};
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("context-hover", "会話", TurnStatus::Completed);
            row.agent = AgentKind::Claude;
            row.context = Some(ContextWindow {
                used: 23_450, max: Some(100_000), auto_compact_threshold: Some(80_000),
            });
            row.usage.input = 12_000;
            row.usage.output = 320;
            row.turns[0].reported_usage.push(ReportedUsage {
                request: None, model: "Opus".into(), usage: row.usage.clone(),
                cost_usd: Some("0.44".parse().unwrap()), service_tier: None,
            });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.prefs.claude_auto_compact = true;
            root.live.usage = vec![(ProviderId("claude".into()), None, UsageState::Known {
                snapshot: RateLimitSnapshot {
                    windows: vec![
                        RateWindow {
                            label: "5 時間".into(), used_percent: 32., window_minutes: Some(300),
                            resets_at_ms: None,
                        },
                        RateWindow {
                            label: "週間".into(), used_percent: 10., window_minutes: Some(10_080),
                            resets_at_ms: Some(root.sidebar.now_ms + 7 * 24 * 60 * 60_000),
                        },
                    ],
                    plan: None,
                },
                at_ms: 1,
            })];
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(970.), px(560.)));
        draw(cx);
        assert!(cx.debug_bounds("context-gauge-hover").is_none());
        let gauge = cx.debug_bounds("thread-header-context-usage").unwrap();
        cx.simulate_mouse_move(gauge.center(), None, gpui::Modifiers::default());
        draw(cx);
        let card = cx.debug_bounds("context-gauge-hover").unwrap();
        for label in ["コンテキスト 23k / 100k トークン (23.4%)", "自動圧縮 80k トークン",
            "入力 12k · 出力 320", "5 時間 32.0% 使用", "週間 10.0% 使用（リセット あと 7 日）",
            "スレッドの費用 $0.44"] {
            let bounds = cx.debug_bounds(label).unwrap_or_else(|| panic!("missing row: {label}"));
            assert!(card.contains(&bounds.center()), "{label}");
        }
        assert!(card.right() <= px(970.));
        cx.simulate_mouse_move(gpui::point(px(5.), px(300.)), None, gpui::Modifiers::default());
        draw(cx);
        assert!(!view.read_with(cx, |root, _| root.context_gauge_hovered));
    }

    #[gpui::test]
    fn shift_tab_in_composer_cycles_permission(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session::PermissionMode;
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("perm", "会話", TurnStatus::Completed);
            row.agent = AgentKind::Claude;
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.focus = Focus::Composer;
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(view.read_with(cx, |root, _| root.current_permission()), PermissionMode::Supervised);
        for expected in [PermissionMode::AutoEdits, PermissionMode::Auto, PermissionMode::FullAccess, PermissionMode::Supervised] {
            cx.simulate_keystrokes("shift-tab");
            let (mode, focus) = view.read_with(cx, |root, _| (root.current_permission(), root.focus));
            assert_eq!(mode, expected);
            assert_eq!(focus, Focus::Composer);
        }
    }

    #[gpui::test]
    fn composer_menu_toggles_claude_auto_compact_for_the_next_send(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session::ContextWindow;
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut claude = session("auto-compact", "会話", TurnStatus::Completed);
            claude.agent = AgentKind::Claude;
            claude.context = Some(ContextWindow {
                used: 23_450, max: Some(100_000), auto_compact_threshold: Some(80_000),
            });
            let mut root = RootView::with_sessions(vec![claude]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(970.), px(560.)));
        draw(cx);
        let key = view.read_with(cx, |root, _| root.selected_key().unwrap());
        assert_eq!(view.read_with(cx, |root, _| root.thread_turn_options(&key).auto_compact), Some(true));

        let toggle = |cx: &mut gpui::VisualTestContext| {
            let trigger = cx.debug_bounds("composer-actions").unwrap();
            cx.simulate_click(trigger.center(), gpui::Modifiers::default());
            cx.update(|window, cx| window.draw(cx).clear());
            let row = cx.debug_bounds("composer.toggleAutoCompact").expect("Claude の自動圧縮");
            cx.simulate_click(row.center(), gpui::Modifiers::default());
            cx.update(|window, cx| window.draw(cx).clear());
        };
        toggle(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.fill.prefs.claude_auto_compact);
            assert_eq!(root.thread_turn_options(&key).auto_compact, Some(false));
            assert!(root.composer_menu.is_none());
        });
        assert!(!hisyocode_core::ui_prefs::load(&hisyocode_core::sys::home_dir()).claude_auto_compact);
        let gauge = cx.debug_bounds("thread-header-context-usage").unwrap();
        cx.simulate_mouse_move(gauge.center(), None, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("自動圧縮 オフ").is_some());
        assert!(cx.debug_bounds("自動圧縮 80000 トークン").is_none());
        cx.simulate_mouse_move(gpui::point(px(5.), px(300.)), None, gpui::Modifiers::default());
        draw(cx);

        toggle(cx);
        view.read_with(cx, |root, _| {
            assert!(root.fill.prefs.claude_auto_compact);
            assert_eq!(root.thread_turn_options(&key).auto_compact, Some(true));
        });

        let (codex, cx) = cx.add_window_view(|_, _| {
            let mut codex = session("auto-compact-codex", "Codex", TurnStatus::Completed);
            codex.agent = AgentKind::Codex;
            let mut root = RootView::with_sessions(vec![codex]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(970.), px(560.)));
        codex.update(cx, |root, cx| {
            let key = root.selected_key().unwrap();
            assert_eq!(root.thread_turn_options(&key).auto_compact, None);
            root.toggle_composer_menu(ComposerMenu::Actions);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("composer-actions-menu").is_some());
        assert!(cx.debug_bounds("composer.toggleAutoCompact").is_none());
    }

    #[gpui::test]
    fn transcript_messages_hide_speaker_labels_and_show_actions_on_hover(cx: &mut gpui::TestAppContext) {
        let (_view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("nolabel", "会話", TurnStatus::Interrupted);
            row.agent = AgentKind::Claude;
            row.turns[0].items.extend([
                TurnItem::UserMessage { text: "質問".into() },
                TurnItem::AssistantMessage { text: "回答".into() },
            ]);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(1000.), px(640.)));
        draw(cx);
        assert!(cx.debug_bounds("transcript-user-label").is_none());
        assert!(cx.debug_bounds("transcript-assistant-label").is_none());
        assert!(cx.debug_bounds("transcript-message-interrupted").is_some());
        let assistant = cx.debug_bounds("assistant-message").unwrap();
        cx.simulate_mouse_move(assistant.center(), None, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("transcript-cite").is_some());
        let user = cx.debug_bounds("user-message-bubble").unwrap();
        cx.simulate_mouse_move(user.center(), None, gpui::Modifiers::default());
        draw(cx);
        let edit = cx.debug_bounds("transcript-edit-from").unwrap();
        assert!(edit.top() >= user.bottom(), "actions {edit:?} overlap the bubble {user:?}");
        let cite = cx.debug_bounds("transcript-cite").unwrap();
        assert!(cite.top() >= user.bottom(), "actions {cite:?} overlap the bubble {user:?}");
    }

    #[gpui::test]
    fn message_action_opens_matching_new_thread_with_quote(cx: &mut gpui::TestAppContext) {
        let (_view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("spawn-source", "元の会話", TurnStatus::Completed);
            row.agent = AgentKind::Claude;
            row.cwd = Some(std::path::PathBuf::from("/tmp/source-workspace"));
            row.model.model = Some("claude-test-model".into());
            row.model.effort = Some(hisyocode_core::session::ReasoningEffort::High);
            row.turns[0].items.push(TurnItem::AssistantMessage { text: "引用する本文\n続き".into() });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            let key = ThreadKey::of(&root.list.sessions[0]);
            root.sidebar.store.threads.entry(key.clone()).or_default().permission_mode =
                Some(hisyocode_core::session::PermissionMode::AutoEdits);
            root.workspaces.workspaces.push(hisyocode_core::workspaces::Workspace {
                id: 1,
                name: "元のワークスペース".into(),
                folder: "/tmp".into(),
                location: Location::Native,
                remote: None,
                additional_folders: Vec::new(),
            });
            root.workspaces.threads.insert(key, 1);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(1000.), px(640.)));
        draw(cx);
        let message = cx.debug_bounds("assistant-message").unwrap();
        cx.simulate_mouse_move(message.center(), None, gpui::Modifiers::default());
        draw(cx);
        let action = cx.debug_bounds("transcript-new-thread").unwrap();
        cx.simulate_click(action.center(), gpui::Modifiers::default());
        draw(cx);
        _view.read_with(cx, |root, _| {
            assert!(root.new_thread.open);
            assert_eq!(root.new_thread.cwd, "/tmp/source-workspace");
            assert_eq!(root.new_thread.location, Location::Native);
            assert_eq!(root.new_thread.workspace, Some(1));
            assert_eq!(root.new_thread.provider.as_ref().map(|id| id.as_str()), Some("claude"));
            assert_eq!(root.composer.model.as_deref(), Some("claude-test-model"));
            assert_eq!(root.composer.effort, Some(hisyocode_core::session::ReasoningEffort::High));
            assert_eq!(root.composer.permission, hisyocode_core::session::PermissionMode::AutoEdits);
            assert_eq!(root.composer.draft, "> 引用する本文\n> 続き\n\n");
        });
    }

    #[gpui::test]
    fn thread_info_card_shows_per_model_cost_and_total(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session::{ReportedUsage, TokenUsage};
        let (_view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("thread-cost", "使用量", TurnStatus::Completed);
            row.turns[0].reported_usage = vec![
                ReportedUsage {
                    request: None, model: "Opus".into(), cost_usd: Some("0.44".parse().unwrap()), service_tier: None,
                    usage: TokenUsage { input: 3_000, output: 220, cached_input: 70_000,
                        cache_write: 500, ..Default::default() },
                },
                ReportedUsage {
                    request: None, model: "Sonnet".into(), cost_usd: Some("0.13".parse().unwrap()), service_tier: None,
                    usage: TokenUsage { input: 280, output: 300, ..Default::default() },
                },
            ];
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(1360.), px(640.)));
        draw(cx);
        assert!(cx.debug_bounds("thread-cost").is_none());
        let info = cx.debug_bounds("thread-info").unwrap().center();
        cx.simulate_click(info, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("thread-cost").is_some());
        let items = cx.debug_bounds("thread-info-items").unwrap().center();
        cx.simulate_click(items, gpui::Modifiers::default());
        draw(cx);
        let cost_toggle = cx.debug_bounds("thread-info-toggle-cost").unwrap().center();
        cx.simulate_click(cost_toggle, gpui::Modifiers::default());
        draw(cx);
        cx.simulate_keystrokes("escape");
        draw(cx);
        let table = cx.debug_bounds("thread-cost").unwrap();
        for (model, cost) in [
            ("thread-cost-row-Opus", "thread-cost-value-$0.44"),
            ("thread-cost-row-Sonnet", "thread-cost-value-$0.13"),
            ("thread-cost-row-合計", "thread-cost-value-$0.57"),
        ] {
            let row = cx.debug_bounds(model).unwrap();
            assert!(table.contains(&row.center()));
            assert!(row.contains(&cx.debug_bounds(cost).unwrap().center()));
        }
    }

    #[gpui::test]
    fn conversation_image_lightbox_opens_steps_and_dismisses(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::conversation_image::ConversationImage;

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("images", "画像", TurnStatus::Completed);
            row.turns[0].items = vec![
                TurnItem::OtherTool { name: "Read".into() },
                TurnItem::OutputImages {
                    images: vec![
                        ConversationImage::reference("/missing/chart.png", ""),
                        ConversationImage::reference("/missing/screenshot.png", ""),
                    ],
                    tool: true,
                },
            ];
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("work-log").is_some());
        let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap().center();
        cx.simulate_click(thumbnail, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("transcript-image-lightbox").is_some());
        assert!(view.read_with(cx, |root, _| root.lightbox.is_some()));

        cx.simulate_keystrokes("left");
        assert_eq!(view.read_with(cx, |root, _| root.lightbox.as_ref().unwrap().image_index()), 0);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let next = cx.debug_bounds("image-next").unwrap().center();
        cx.simulate_click(next, gpui::Modifiers::default());
        assert_eq!(view.read_with(cx, |root, _| root.lightbox.as_ref().unwrap().image_index()), 1);
        cx.simulate_keystrokes("left");
        cx.simulate_keystrokes("right");
        assert_eq!(view.read_with(cx, |root, _| root.lightbox.as_ref().unwrap().image_index()), 1);
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |root, _| root.lightbox.is_none()), "Escape closes the viewer");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap().center();
        cx.simulate_click(thumbnail, gpui::Modifiers::default());
        assert!(view.read_with(cx, |root, _| root.lightbox.is_some()));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let backdrop = cx.debug_bounds("image-backdrop").unwrap();
        cx.simulate_click(backdrop.origin + gpui::point(px(10.), px(10.)), gpui::Modifiers::default());
        assert!(view.read_with(cx, |root, _| root.lightbox.is_none()), "Backdrop click closes the viewer");
    }

    #[gpui::test]
    fn transcript_and_composer_share_the_centered_column(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = work_log_test_root(TurnStatus::Completed);
            root.fill.sidebar.width = 280;
            let items = &mut root.list.selected_session_mut().unwrap().turns[0].items;
            items.insert(0, TurnItem::UserMessage { text: "質問".into() });
            items.push(TurnItem::AssistantMessage { text: "回答".into() });
            root
        });
        for virtualized in [false, true] {
            if virtualized {
                view.update(cx, |root, cx| {
                    let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
                    turn.items.splice(0..0, (0..33).map(|index| TurnItem::AssistantMessage {
                        text: format!("前の発言 {index}"),
                    }));
                    cx.notify();
                });
            }
            for (chat_width, widest) in [
                (hisyocode_core::ui_prefs::ChatWidth::Standard, crate::theme::CHAT_W),
                (hisyocode_core::ui_prefs::ChatWidth::Wide, crate::theme::CHAT_W * 1.3),
                (hisyocode_core::ui_prefs::ChatWidth::Full, px(100000.)),
            ] {
            for width in [1000., 1430., 1900.] {
                cx.simulate_resize(size(px(width), px(700.)));
                for panel_open in [false, true] {
                    for card_visible in [false, true] {
                        view.update(cx, |root, cx| {
                            root.fill.prefs.right_panel.open = panel_open;
                            root.fill.prefs.right_panel.tab = PanelTab::Diff;
                            root.fill.prefs.thread_info.visible = card_visible;
                            root.fill.prefs.chat_width = chat_width;
                            root.thread_info_chip_open = true;
                            cx.notify();
                        });
                        cx.update(crate::ui_diagnostics::draw_for_bounds);
                        let state = (virtualized, width, panel_open, card_visible);
                        assert_eq!(view.read_with(cx, |root, _| root.detail_list_key.is_some()), virtualized);
                        let detail = cx.debug_bounds("detail").unwrap();
                        let main_right = if panel_open && px(width) > crate::theme::NARROW_W {
                            cx.debug_bounds("right-panel").unwrap().left()
                        } else {
                            px(width)
                        };
                        assert!((detail.right() - main_right).abs() <= px(1.), "{state:?}");
                        if card_visible {
                            let selector = if detail.size.width < crate::theme::CHAT_W + (px(THREAD_INFO_WIDTH) + crate::theme::SP_4 + crate::theme::SP_2) * 2. {
                                "thread-info-pill"
                            } else {
                                "thread-info-float-card"
                            };
                            let card = cx.debug_bounds(selector).unwrap();
                            assert!((card.right() - (detail.right() - crate::theme::SP_4)).abs() <= px(1.), "{state:?}");
                        }
                        let composer = cx.debug_bounds("composer").unwrap();
                        let expected_width = (detail.size.width - crate::theme::SP_4 * 2.).min(widest);
                        assert!((composer.size.width - expected_width).abs() <= px(1.), "{state:?}");
                        assert!((composer.center().x - detail.center().x).abs() <= px(1.), "{state:?}");
                        for selector in ["transcript-rows", "work-log", "user-message-bubble"] {
                            let row = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}: {state:?}"));
                            assert!((row.right() - composer.right()).abs() <= px(1.), "{selector}: {state:?}");
                            if selector == "user-message-bubble" {
                                assert!(row.left() > composer.left(), "{state:?}");
                            } else {
                                assert!((row.left() - composer.left()).abs() <= px(1.), "{selector}: {state:?}");
                            }
                        }
                    }
                }
            }
            }
        }
    }

    #[gpui::test]
    fn floating_thread_info_uses_the_gutter_and_persists_switches(cx: &mut gpui::TestAppContext) {
        let home = temp_home("thread-info");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("float-card", "会話", TurnStatus::Completed);
            row.cwd = Some(home.join("project"));
            row.turns[0].items.push(TurnItem::AssistantMessage { text: "会話の本文".into() });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.prefs = hisyocode_core::ui_prefs::load(&home);
            root.start_state_writer(home.clone());
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        // 縮小と拡大の動きは実時間で進むので、終わったことにしてから次を押す。
        let settle = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |root, _| root.thread_info_animation_started = None);
            draw(cx);
        };
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let point = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}; card={:?}, pill={:?}",
                cx.debug_bounds("thread-info-float-card"), cx.debug_bounds("thread-info-pill"))).center();
            cx.simulate_click(point, gpui::Modifiers::default());
            draw(cx);
        };
        cx.simulate_resize(size(px(1800.), px(650.)));
        draw(cx);
        let card = cx.debug_bounds("thread-info-float-card").unwrap();
        let detail = cx.debug_bounds("detail").unwrap();
        assert!(cx.debug_bounds("thread-info-identity").is_some());
        assert!(cx.debug_bounds("chip-cwd-project").is_some());
        assert!(cx.debug_bounds("transcript-rows").unwrap().right() <= card.left());
        assert!(card.right() <= detail.right());
        assert!(card.bottom() <= cx.debug_bounds("composer").unwrap().top());
        click(cx, "thread-info-collapse");
        assert!(cx.debug_bounds("thread-info-pill").is_some());
        view.read_with(cx, |root, _| assert!(root.fill.prefs.thread_info.collapsed));
        settle(cx);
        click(cx, "thread-info-pill");
        view.read_with(cx, |root, _| assert!(!root.fill.prefs.thread_info.collapsed));
        settle(cx);
        assert!(cx.debug_bounds("thread-info-float-card").is_some());
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert_eq!(cx.debug_bounds("detail").unwrap(), detail);

        click(cx, "thread-info");
        assert!(cx.debug_bounds("thread-info-toggle-identity").is_none());
        click(cx, "thread-info-items");
        click(cx, "thread-info-toggle-identity");
        assert!(cx.debug_bounds("thread-info-float-card").unwrap().size.height < card.size.height);
        assert_eq!(cx.debug_bounds("detail").unwrap(), detail);
        let toggle = cx.debug_bounds("thread-info-toggle-visible").unwrap();
        let popover = cx.debug_bounds("thread-info-popover").unwrap();
        assert!(popover.contains(&toggle.center()), "toggle={toggle:?}, popover={popover:?}");
        click(cx, "thread-info-toggle-visible");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while hisyocode_core::ui_prefs::load(&home).thread_info.visible {
            assert!(std::time::Instant::now() < deadline, "thread info visibility was not saved");
            std::thread::sleep(Duration::from_millis(10));
        }
        view.read_with(cx, |root, _| {
            assert!(!root.show_thread_info_card(false));
            assert!(!root.thread_info_items_open);
            assert!(root.thread_info_open);
        });
        assert_eq!(cx.debug_bounds("detail").unwrap(), detail);
        let popover = cx.debug_bounds("thread-info-popover").unwrap();
        for row in ["thread-info-identity", "chip-cwd-project", "thread-info-editor", "thread-cost"] {
            assert!(popover.contains(&cx.debug_bounds(row).unwrap().center()), "{row}");
        }
        click(cx, "thread-info-toggle-visible");
        view.read_with(cx, |root, _| {
            assert!(root.show_thread_info_card(false));
            assert!(!root.thread_info_items_open);
        });
        assert!(cx.debug_bounds("thread-info-float-card").is_some());
        cx.simulate_keystrokes("escape");
        draw(cx);
        click(cx, "thread-info-collapse");
        settle(cx);
        view.read_with(cx, |root, _| assert!(root.fill.prefs.thread_info.collapsed));
        view.update(cx, |root, _| drop(root.state_writer.take()));
        let saved = hisyocode_core::ui_prefs::load(&home).thread_info;
        assert!(saved.visible);
        assert!(saved.collapsed);
        assert_eq!(saved.hidden, BTreeSet::from([ThreadInfoItem::Identity, ThreadInfoItem::Cost]));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn floating_thread_info_auto_collapses_on_narrow_conversation(cx: &mut gpui::TestAppContext) {
        let home = temp_home("thread-info-narrow");
        std::fs::create_dir_all(&home).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("float-narrow", "会話", TurnStatus::Completed);
            row.cwd = Some(home.join("project"));
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.prefs = hisyocode_core::ui_prefs::load(&home);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(720.), px(560.)));
        draw(cx);
        let chip = cx.debug_bounds("thread-info-chip").unwrap();
        cx.simulate_click(chip.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("thread-info-pill").is_some());
        assert!(cx.debug_bounds("thread-info-pill").unwrap().size.width <= px(THREAD_INFO_PILL_WIDTH));
        view.read_with(cx, |root, _| {
            assert!(!root.fill.prefs.thread_info.collapsed);
            assert!(!root.fill.prefs.thread_info.expanded);
        });
        let pill = cx.debug_bounds("thread-info-pill").unwrap();
        cx.simulate_click(pill.center(), gpui::Modifiers::default());
        draw(cx);
        cx.executor().advance_clock(Duration::from_millis(240));
        draw(cx);
        assert!(cx.debug_bounds("thread-info-float-card").is_some());
        view.read_with(cx, |root, _| {
            assert!(root.fill.prefs.thread_info.expanded);
        });
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn compact_thread_header_opens_and_dismisses_thread_info(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};
        use hisyocode_core::session::{ContextWindow, GitContext};

        let clock = cx.executor();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("header-info", &"長いスレッド名".repeat(30), TurnStatus::Completed);
            row.cwd = Some(std::env::temp_dir().join("header-project"));
            row.git = Some(GitContext { branch: Some("feature/header".into()), worktree: None });
            row.model.model = Some("test-model".into());
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.sidebar.width = 280;
            root.live.usage = vec![(ProviderId("codex".into()), None, UsageState::Known {
                snapshot: RateLimitSnapshot {
                    windows: vec![RateWindow {
                        label: "5 時間".into(), used_percent: 79.0, window_minutes: Some(300), resets_at_ms: None,
                    }],
                    plan: None,
                },
                at_ms: 1,
            })];
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(720.), px(560.)));
        view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().context = Some(ContextWindow {
                used: 20_000, max: Some(100_000), auto_compact_threshold: None,
            });
            cx.notify();
        });
        draw(cx);

        let header = cx.debug_bounds("detail-header").unwrap();
        let button = cx.debug_bounds("thread-info").unwrap();
        assert!(header.size.height <= px(44.), "{header:?}");
        assert!(button.top() >= header.top() && button.bottom() <= header.bottom());
        assert!(cx.debug_bounds("thread-info-popover").is_none());
        let chip = cx.debug_bounds("thread-info-chip").unwrap();
        assert_eq!(cx.debug_bounds("detail").unwrap().top(), chip.bottom());
        assert!(cx.debug_bounds("context-usage-bar").is_none());
        assert!(cx.debug_bounds("thread-rate-limit").is_none());

        view.update(cx, |root, cx| {
            let UsageState::Known { snapshot, .. } = &mut root.live.usage[0].2 else { unreachable!() };
            snapshot.windows[0].used_percent = 80.0;
            cx.notify();
        });
        draw(cx);
        let warning = cx.debug_bounds("thread-rate-limit").unwrap();
        assert!(warning.top() >= header.top() && warning.bottom() <= header.bottom());

        cx.simulate_click(button.center(), gpui::Modifiers::default());
        draw(cx);
        let popover = cx.debug_bounds("thread-info-popover").unwrap();
        assert!(popover.top() >= button.bottom());
        assert_eq!(popover.right(), button.right());
        assert_eq!(cx.debug_bounds("detail-header").unwrap(), header);
        assert!(popover.contains(&cx.debug_bounds("chip-branch-feature/header").unwrap().center()));
        assert!(cx.debug_bounds("thread-info-toggle-branch").is_none());
        assert_eq!(cx.debug_bounds("detail").unwrap().top(), chip.bottom());

        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(!view.read_with(cx, |root, _| root.thread_info_open), "Esc should close thread info");

        cx.simulate_keystrokes("ctrl-k");
        cx.simulate_input("スレッド情報");
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.thread_info_open));
        cx.simulate_click(gpui::point(header.left() + px(12.), popover.bottom() + px(12.)),
            gpui::Modifiers::default());
        draw(cx);
        assert!(!view.read_with(cx, |root, _| root.thread_info_open));

        cx.simulate_click(chip.center(), gpui::Modifiers::default());
        draw(cx);
        if let Some(pill) = cx.debug_bounds("thread-info-pill") {
            cx.simulate_click(pill.center(), gpui::Modifiers::default());
            draw(cx);
            clock.advance_clock(std::time::Duration::from_millis(240));
            std::thread::sleep(std::time::Duration::from_millis(240));
            draw(cx);
        }
        let card = cx.debug_bounds("thread-info-float-card").unwrap();
        let branch = cx.debug_bounds("chip-branch-feature/header").unwrap();
        assert!(card.contains(&branch.center()));
        assert!(card.contains(&cx.debug_bounds("thread-cost-row-test-model").unwrap().center()));
        assert!(cx.debug_bounds("context-usage-bar").is_some());
        assert!(cx.debug_bounds("chip-cwd-header-project").is_some());
        assert!(card.top() >= chip.bottom());
        assert!(cx.debug_bounds("floating-thread-info-scroll").unwrap().bottom() <= cx.debug_bounds("detail").unwrap().top());
        cx.simulate_click(branch.center(), gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.thread_info_open);
            assert_eq!(root.composer.draft, "feature/header");
        });

        cx.simulate_resize(size(px(1200.), px(560.)));
        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Diff);
            cx.notify();
        });
        draw(cx);
        let header_with_panel = cx.debug_bounds("detail-header").unwrap();
        let button_with_panel = cx.debug_bounds("thread-info").unwrap();
        assert_eq!(header_with_panel.size.height, header.size.height);
        assert!(button_with_panel.right() <= header_with_panel.right());
        cx.simulate_click(button_with_panel.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.thread_info_open));

        cx.simulate_keystrokes("escape");
        cx.simulate_resize(size(px(1200.), px(560.)));
        draw(cx);
        assert!(cx.debug_bounds("thread-header-context-usage").is_some());
    }

    #[gpui::test]
    fn thread_info_popover_scrolls_and_runs_git_actions_with_float_off(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::project_git::Branches;
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("info-actions", "会話", TurnStatus::Completed);
            let cwd = std::env::temp_dir();
            row.cwd = Some(cwd.clone());
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.prefs.thread_info.visible = false;
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let height = px(320.);
        cx.simulate_resize(size(px(720.), height));
        draw(cx);
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.project_git.branches = Some(Branches {
                current: Some("main".into()),
                local: (0..15).map(|index| format!("branch-{index}")).collect(),
                changed: 4,
                has_head: true,
                root: std::env::temp_dir(),
            });
            // 時間経過の読み直しで差し替えたブランチを上書きさせない。
            root.project_git.reading = true;
            cx.notify();
        });
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let point = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}")).center();
            cx.simulate_click(point, gpui::Modifiers::default());
            draw(cx);
        };
        draw(cx);
        click(cx, "thread-info");
        click(cx, "composer-branch");
        let popover = cx.debug_bounds("thread-info-popover").unwrap();
        let picker = cx.debug_bounds("branch-picker").unwrap();
        assert!(popover.bottom() <= height);
        assert!(popover.contains(&picker.origin));
        let toggle = cx.debug_bounds("thread-info-toggle-visible").unwrap();
        assert!(toggle.top() > popover.bottom());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(popover.right() - px(9.), popover.top() + px(10.)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-600.))),
            ..Default::default()
        });
        draw(cx);
        assert!(popover.contains(&cx.debug_bounds("thread-info-toggle-visible").unwrap().center()));

        cx.simulate_keystrokes("escape");
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.project_git.picker);
            assert!(root.thread_info_open);
        });
        click(cx, "thread-info-diff");
        view.read_with(cx, |root, _| {
            assert!(!root.thread_info_open);
            assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        });
    }

    #[gpui::test]
    fn virtual_transcript_keeps_its_position_and_can_follow_the_last_message(cx: &mut gpui::TestAppContext) {
        let markdown = "# Heading\n\nBody\n\n```sh\necho value\n```";
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("long-follow", "会話", TurnStatus::Running);
            row.turns[0].items.extend((0..79).map(|index| TurnItem::AssistantMessage {
                text: format!("発言 {index}"),
            }));
            row.turns[0].items.push(TurnItem::AssistantMessage { text: markdown.into() });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(960.), px(720.)));
        draw(cx);
        let offset = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            (root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count())
        });
        assert_eq!(offset(cx), (81, 81));
        view.read_with(cx, |root, _| {
            let row = root.list.selected_session().unwrap();
            let key = ThreadKey::of(row);
            let cache = root.markdown_cache.borrow();
            assert_eq!(cache.display_text(&key, (row.turns[0].index, 79), markdown),
                Some("Heading\nBody\necho value\n"));
            assert!(cache.display_text(&key, (row.turns[0].index, 0), "発言 0").is_none(),
                "opening the transcript at the end should leave the first row unprepared");
        });
        let code = cx.debug_bounds("transcript-code-text").unwrap();
        let start = gpui::point(code.left() + px(14.), code.top() + px(12.));
        let end = gpui::point(code.left(), code.top() - px(180.));
        cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_move(end, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_keystrokes("ctrl-c");
        cx.update(|_, cx| {
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some("Heading\nBody\n"));
        });
        let composer = cx.debug_bounds("composer").unwrap();
        let progress = cx.debug_bounds("turn-progress").unwrap();
        let position = cx.debug_bounds("detail").unwrap().center();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position, delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(240.))),
            ..Default::default()
        });
        draw(cx);
        let (scrolled, _) = offset(cx);
        assert!(scrolled < 80);
        let append = |cx: &mut gpui::VisualTestContext| view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::AssistantMessage {
                text: "最新の発言".to_owned(),
            });
            cx.notify();
        });
        append(cx);
        draw(cx);
        assert_eq!(offset(cx), (scrolled, 82));
        assert_eq!(cx.debug_bounds("composer"), Some(composer));
        assert_eq!(cx.debug_bounds("turn-progress"), Some(progress));
        let latest = cx.debug_bounds("transcript-latest").unwrap().center();
        cx.simulate_click(latest, gpui::Modifiers::default());
        draw(cx);
        assert_eq!(offset(cx), (82, 82));
        append(cx);
        draw(cx);
        assert_eq!(offset(cx), (83, 83));
    }

    #[gpui::test]
    fn approval_is_hidden_before_the_background_job_runs(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let (live, id) = start_waiting_child();
            let mut root = RootView::with_sessions(vec![session(&id.0, "承認", TurnStatus::WaitingApproval)]);
            root.live = live;
            root.list.select(0);
            root.desktop_services = true;
            root
        });
        view.update(cx, |root, _| {
            assert!(root.has_open_approval());
            root.dispatch("approval.allow").unwrap();
            assert!(!root.has_open_approval());
            assert_eq!(root.local_jobs.len(), 1);
            assert_eq!(root.live.pending.len(), 1);
        });
    }

    #[gpui::test]
    fn short_user_message_bubble_wraps_in_scroll_view(cx: &mut gpui::TestAppContext) {
        check_short_user_message_bubble(cx, false);
    }

    #[gpui::test]
    fn fresh_composer_keeps_send_at_the_right_edge_with_a_wrapping_draft(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.simulate_resize(gpui::size(px(1400.), px(900.)));
        for draft in ["short".to_owned(), format!("https://example.com/{}", "a".repeat(300)), "word ".repeat(200)] {
            view.update(cx, |root, cx| {
                root.open_new_thread().unwrap();
                root.composer.set_draft(&draft);
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear());
            let composer = cx.debug_bounds("composer").unwrap();
            let send = cx.debug_bounds("composer-send").unwrap();
            assert!(composer.right() - send.right() < px(32.),
                "draft len {}: send {:?} composer {:?}", draft.len(), send, composer);
        }
    }

    #[gpui::test]
    fn short_user_message_bubble_wraps_in_virtual_list(cx: &mut gpui::TestAppContext) {
        check_short_user_message_bubble(cx, true);
    }

    fn check_short_user_message_bubble(cx: &mut gpui::TestAppContext, virtualized: bool) {
        let message = "これとか画像貼ってるんだからサムネイル出して欲しい";
        assert!(session_list::is_short_message(message));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("short-user-message", "会話", TurnStatus::Completed);
            if virtualized {
                row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
                    text: format!("発言 {index}"),
                }));
            }
            row.turns[0].items.push(TurnItem::UserMessage { text: message.into() });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.sidebar.width = 430;
            root
        });
        let draw_bubble = |cx: &mut gpui::VisualTestContext, width, lines| {
            cx.simulate_resize(size(px(width), px(720.)));
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            assert_eq!(view.read_with(cx, |root, _| root.detail_list_key.is_some()), virtualized);
            let bubble = cx.debug_bounds("user-message-bubble").unwrap();
            let prose = cx.debug_bounds("transcript-prose-line").unwrap();
            let line_height = crate::theme::TEXT_BASE.to_pixels(crate::theme::text_rem_size(TextSize::Standard)) * 1.6;
            let text_bottom = prose.bottom().max(prose.top() + line_height * lines);
            assert!(prose.top() >= bubble.top()
                && text_bottom <= bubble.bottom() - crate::theme::SP_2 + px(0.5),
                "prose {prose:?} extends past the bubble's bottom padding {bubble:?}");
            assert!((prose.size.height - line_height * lines).abs() <= px(0.5),
                "expected {lines} lines at {line_height:?}, got {prose:?}");
            bubble
        };
        let narrow = draw_bubble(cx, 720., 2.);
        let wide = draw_bubble(cx, 1200., 1.);
        assert!(wide.size.width < cx.debug_bounds("transcript-rows").unwrap().size.width * 0.8);
        assert!(narrow.size.width < wide.size.width);
        assert_eq!(draw_bubble(cx, 720., 2.).size, narrow.size);
    }

    #[gpui::test]
    fn sidebar_header_stays_on_one_line_at_every_width(cx: &mut gpui::TestAppContext) {
        for width in [140_u32, 180, 220, 260, 320] {
            // 幅ごとに描き直す。前の幅の位置を読まないよう、ウィンドウを作り直す。
            let (_view, cx) = cx.add_window_view(move |_, _| {
                let mut root = RootView::with_sessions(Vec::new());
                root.fill.sidebar.width = width.into();
                root
            });
            cx.simulate_resize(gpui::size(px(1200.), px(720.)));
            let control_height = cx.update(|window, cx| {
                window.draw(cx).clear();
                crate::theme::CONTROL_H.to_pixels(window.rem_size())
            });
            let search = cx.debug_bounds("sidebar-search").unwrap();
            assert!(search.size.height <= control_height + px(1.), "width {width}: {search:?}");
            // 文字を出すときは 1 行で欄の中に収める（「検/索」と縦に折り返さない）。
            if let Some(label) = cx.debug_bounds("sidebar-search-label") {
                assert!(label.size.height < px(22.), "width {width}: {label:?}");
                assert!(label.right() <= search.right(), "width {width}: {label:?} {search:?}");
            }
        }
    }

    #[gpui::test]
    fn model_picker_opens_from_the_fixed_right_edge_of_its_chip(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.simulate_resize(gpui::size(px(1400.), px(900.)));
        cx.update(|window, cx| window.draw(cx).clear());
        view.update(cx, |root, cx| {
            root.open_model_picker();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let chip = cx.debug_bounds("composer-approval").unwrap();
        let composer = cx.debug_bounds("composer").unwrap();
        let popup = cx.debug_bounds("model-picker-popup").unwrap();
        // モデル名や承認方法の幅が変わっても、パネルは承認方法の右端にそろう。
        assert!((popup.right() - chip.right()).abs() < px(1.), "{popup:?} {chip:?}");
        view.update(cx, |root, cx| {
            let _ = root.dispatch("composer.cyclePermission");
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let moved = cx.debug_bounds("model-picker-popup").unwrap();
        assert!((moved.right() - popup.right()).abs() < px(1.), "{moved:?} {popup:?}");
        assert!((composer.top() - popup.bottom() - crate::theme::SP_1_5).abs() <= px(1.), "{popup:?} {composer:?}");

        let place = cx.debug_bounds("model-picker-place").unwrap();
        cx.simulate_click(place.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let location = cx.debug_bounds("location-picker-popup").unwrap();
        assert!((composer.top() - location.bottom() - crate::theme::SP_1_5).abs() <= px(1.));
        assert!((location.right() - chip.right()).abs() <= px(1.));
        assert!(location.size.height < popup.size.height);

        view.update(cx, |root, cx| {
            root.focus_composer();
            root.open_model_picker();
            root.set_picker_query("存在しないモデル".into());
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let filtered = cx.debug_bounds("model-picker-popup").unwrap();
        assert!(filtered.size.height < popup.size.height);
    }

    #[test]
    fn send_key_setting_swaps_enter_and_shift_enter_in_the_composer() {
        let mut root = RootView::with_sessions(vec![session("send-key", "会話", TurnStatus::Completed)]);
        root.list.select(0);
        let key = ThreadKey::of(&root.list.sessions[0]);
        let (_done, result) = std::sync::mpsc::channel();
        root.refresh.reconnecting.insert(key.clone(), refresh::ThreadJob(result));
        root.focus = Focus::Composer;
        root.composer.set_draft("一行目");
        root.handle_key("shift-enter").unwrap();
        assert_eq!(root.composer.draft, "一行目\n");
        root.fill.prefs.shift_enter_sends = true;
        root.handle_key("enter").unwrap();
        assert_eq!(root.composer.draft, "一行目\n\n");
        root.handle_key("shift-enter").unwrap();
        assert_eq!(root.composer.draft, "");
        assert_eq!(root.queue.list(&key).len(), 1);
    }

    #[test]
    fn storage_cleanup_shows_a_confirmation_and_preserves_user_files() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join(".hisyocode");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("list-cache.json"), "cache").unwrap();
        std::fs::write(data.join("config.json"), "user setting").unwrap();
        let plan = hisyocode_core::storage::cleanup_plan(home.path(), hisyocode_core::storage::now_ms());
        assert!(plan.items.iter().any(|item| item.label.ends_with("list-cache.json")));
        assert!(!plan.items.iter().any(|item| item.label.ends_with("config.json")));

        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(home.path().to_owned());
        let plan = Arc::new(plan);
        root.request_storage_cleanup(plan.clone());
        let pending = root.pending_confirm.as_ref().unwrap();
        assert_eq!(pending.command, "storage.cleanup");
        assert!(pending.title.contains("この PC"));
        assert!(pending.detail.contains("list-cache.json"));
        assert!(pending.detail.contains("合計"));
        assert!(data.join("list-cache.json").exists());
        root.dispatch("palette.close").unwrap();
        assert!(root.pending_storage_plan.is_none());
        assert!(data.join("list-cache.json").exists());

        root.request_storage_cleanup(plan);
        root.confirm_pending().unwrap();
        assert!(!data.join("list-cache.json").exists());
        assert_eq!(std::fs::read_to_string(data.join("config.json")).unwrap(), "user setting");
        assert_eq!(root.storage_freed, Some(5));
    }

    #[test]
    fn sending_while_reconnecting_holds_the_message_in_the_queue() {
        let mut root = RootView::with_sessions(vec![session("reconnect-send", "会話", TurnStatus::Completed)]);
        root.list.select(0);
        let key = ThreadKey::of(&root.list.sessions[0]);
        let (_done, result) = std::sync::mpsc::channel();
        root.refresh.reconnecting.insert(key.clone(), refresh::ThreadJob(result));
        root.composer.set_draft("はい");
        root.send_composer().unwrap();
        assert_eq!(root.composer.draft, "");
        let queued = root.queue.list(&key);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].text, "はい");
        assert!(root.last_error.is_none());
    }

    #[gpui::test]
    fn transcript_scroll_reaches_the_end_after_long_markdown(cx: &mut gpui::TestAppContext) {
        let mut row = session("long-markdown", "会話", TurnStatus::Completed);
        row.turns[0].items.push(TurnItem::AssistantMessage {
            text: format!("{}\n\n", "集計結果をもう一度確認します。".repeat(28)).repeat(24),
        });
        row.turns.push(Turn {
            index: 1,
            items: vec![
                TurnItem::UserMessage { text: "続きも見せてください".into() },
                TurnItem::Reasoning { text: "確認中".into() },
            ],
            ..row.turns[0].clone()
        });
        check_transcript_scroll_end(cx, row, size(px(1600.), px(900.)));
    }

    #[gpui::test]
    #[ignore = "requires the owner's event snapshot in HISYOCODE_REPLAY_HOME"]
    fn transcript_scroll_reaches_the_end_in_real_replay(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::{event_replay, events};

        let home = std::path::PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_HOME").unwrap());
        let id = "h-22f4cab700000001";
        let mut row = session_list::load_thread(&home, id, None).unwrap();
        let meta = event_replay::load_meta(&home, id);
        let records = events::load(&home, id).unwrap();
        // Keep the running turn from the snapshot, as the app does with a live supervisor.
        row.turns = event_replay::session_from_events(id, meta.as_ref(), &records).turns;
        let latest = row.turns.last().unwrap();
        assert!(latest.status.is_active());
        assert!(latest.items.iter().any(|item| {
            matches!(item, TurnItem::UserMessage { text } if text == "やっぱりこの先が見えない")
        }));
        check_transcript_scroll_end(cx, row, size(px(3440.), px(1369.)));
    }

    fn check_transcript_scroll_end(
        cx: &mut gpui::TestAppContext,
        row: Session,
        window_size: gpui::Size<gpui::Pixels>,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(window_size);
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.detail_list_key.is_none()));

        let detail = cx.debug_bounds("detail").unwrap();
        let check_end = |cx: &mut gpui::VisualTestContext| {
            let rows = cx.debug_bounds("transcript-rows").unwrap();
            let work = cx.debug_bounds("work-log").unwrap();
            assert!(rows.bottom() <= detail.bottom(),
                "transcript ends at {:?}, viewport ends at {:?}", rows.bottom(), detail.bottom());
            assert!(work.top() >= detail.top() && work.bottom() <= detail.bottom());
            view.read_with(cx, |root, _| {
                let max = root.detail_scroll.max_offset().height;
                assert!(max > px(0.));
                assert_eq!(root.detail_scroll.offset().y, -max);
            });
        };
        check_end(cx);
        assert!(cx.debug_bounds("transcript-latest").is_none());

        let wheel = |cx: &mut gpui::VisualTestContext, delta| {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: gpui::point(detail.left() + px(20.), detail.center().y),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
                ..Default::default()
            });
            draw(cx);
        };
        wheel(cx, 240.);
        assert!(cx.debug_bounds("transcript-rows").unwrap().bottom() > detail.bottom());
        assert!(cx.debug_bounds("transcript-latest").is_some());
        wheel(cx, -240.);
        check_end(cx);

        wheel(cx, 240.);
        let latest = cx.debug_bounds("transcript-latest").unwrap().center();
        cx.simulate_click(latest, gpui::Modifiers::default());
        draw(cx);
        check_end(cx);
    }

    #[gpui::test]
    fn virtual_transcript_reaches_the_end_after_long_markdown_on_wide_window(cx: &mut gpui::TestAppContext) {
        let mut row = session("wide-virtual", "会話", TurnStatus::Completed);
        row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
            text: format!("発言 {index}"),
        }));
        row.turns[0].items.push(TurnItem::AssistantMessage {
            text: format!("{}\n\n", "集計結果をもう一度確認します。".repeat(20)).repeat(6),
        });
        row.turns.push(Turn {
            index: 1,
            items: vec![
                TurnItem::UserMessage { text: "続きも見せてください".into() },
                TurnItem::Reasoning { text: "確認中".into() },
            ],
            ..row.turns[0].clone()
        });
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(3440.), px(900.)));
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.detail_list_key.is_some()));
        assert!(cx.debug_bounds("transcript-latest").is_none());

        let detail = cx.debug_bounds("detail").unwrap();
        let check_end = |cx: &mut gpui::VisualTestContext| {
            let work = cx.debug_bounds("work-log").unwrap();
            assert!(work.top() >= detail.top() && work.bottom() <= detail.bottom(),
                "work-log ends at {:?}, viewport ends at {:?}", work.bottom(), detail.bottom());
            view.read_with(cx, |root, _| {
                assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
            });
        };
        check_end(cx);

        let wheel = |cx: &mut gpui::VisualTestContext, delta| {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: gpui::point(detail.left() + px(20.), detail.center().y),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
                ..Default::default()
            });
            draw(cx);
        };
        wheel(cx, 240.);
        assert!(cx.debug_bounds("transcript-latest").is_some());
        assert!(view.read_with(cx, |root, _| {
            root.detail_list.logical_scroll_top().item_ix < root.detail_list.item_count()
                && root.detail_list.scroll_px_offset_for_scrollbar().y
                    > -root.detail_list.max_offset_for_scrollbar().height
        }));
        wheel(cx, -240.);
        check_end(cx);

        wheel(cx, 240.);
        let latest = cx.debug_bounds("transcript-latest").unwrap().center();
        cx.simulate_click(latest, gpui::Modifiers::default());
        draw(cx);
        check_end(cx);

        let before_expand = view.read_with(cx, |root, _| root.detail_list.item_count());
        let work = cx.debug_bounds("work-log").unwrap();
        cx.simulate_click(work.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.detail_list.item_count() > before_expand));
    }

    #[gpui::test]
    fn virtual_transcript_japanese_reply_has_no_viewport_sized_gap(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut row = session("gap-regression", "会話", TurnStatus::Completed);
            row.agent = AgentKind::Claude;
            row.turns[0].items.extend((0..40).map(|i| TurnItem::AssistantMessage { text: format!("履歴 {i}") }));
            row.turns[0].items.push(TurnItem::AssistantMessage {
                text: format!("確認できたことをまとめます。\n\n{}\n\n次の作業に進みます。",
                    "日本語の長い段落を画面の幅に合わせて折り返します。".repeat(8)),
            });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        for width in [860., 1052., 1220.] {
            cx.simulate_resize(size(px(width), px(980.)));
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let message = cx.debug_bounds("assistant-message").expect("reply rendered");
            assert!(message.size.height >= px(64.) && message.size.height < px(380.),
                "unexpected reply height {:?} for width {width}", message.size.height);
        }
    }

    #[gpui::test]
    fn virtual_transcript_reaches_the_header_after_resize(cx: &mut gpui::TestAppContext) {
        let mut row = session("resize-virtual", "会話", TurnStatus::Running);
        row.turns[0].items.extend((0..160).map(|index| TurnItem::AssistantMessage {
            text: format!("発言 {index} {}", "折り返す長さの文章です。".repeat(1 + index % 32)),
        }));
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        check_virtual_transcript_resize_and_append(cx, root, 640.);
    }

    #[gpui::test]
    #[ignore = "requires the event snapshot file in HISYOCODE_RESIZE_REPLAY"]
    fn virtual_transcript_reaches_the_header_after_resize_in_real_replay(cx: &mut gpui::TestAppContext) {
        let path = std::env::var_os("HISYOCODE_RESIZE_REPLAY").unwrap();
        let snapshot = std::fs::read_to_string(path).unwrap();
        let records: Vec<hisyocode_core::agent::ThreadEvent> = snapshot.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let id = &records.first().unwrap().thread_id.0;
        let row = hisyocode_core::event_replay::session_from_events(id, None, &records);
        // The saved turns are completed and collapsed. Open the largest work log
        // so the replay exercises the virtual list with actual tool and message rows.
        let rows = session_list::transcript_rows(&row, TranscriptDetail::Replies, None, None);
        let (_, work_log) = rows.iter().filter_map(|item| match item {
            session_list::TranscriptRow::WorkLog { key, range, open: false, .. } => {
                Some((range.len(), *key))
            }
            _ => None,
        }).max_by_key(|(len, _)| *len).unwrap();
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.toggle_work_log(work_log, false);
        check_virtual_transcript_resize_and_append(cx, root, 8192.);
    }

    fn check_virtual_transcript_resize_and_append(cx: &mut gpui::TestAppContext, root: RootView, wheel_step: f32) {
        let (view, cx) = cx.add_window_view(|_, _| root);
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(1600.), px(720.)));
        let started = std::time::Instant::now();
        draw(cx);
        let initial_layout = started.elapsed();
        let top = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            let top = root.detail_list.logical_scroll_top();
            (top.item_ix, top.offset_in_item)
        });
        let count = view.read_with(cx, |root, _| root.detail_list.item_count());
        assert!(count > 33, "expected a virtual transcript, got {count} list slots");
        assert_eq!(top(cx), (count, px(0.)));
        // The list width changes here while the transcript column stays capped.
        cx.simulate_resize(size(px(1280.), px(720.)));
        draw(cx);
        assert_eq!(top(cx), (count, px(0.)));
        assert!(cx.debug_bounds("transcript-latest").is_none());

        let wheel = |cx: &mut gpui::VisualTestContext, delta| {
            let detail = cx.debug_bounds("detail").unwrap();
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: gpui::point(detail.left() + px(20.), detail.center().y),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
                ..Default::default()
            });
            draw(cx);
        };
        wheel(cx, 240.);
        let before_resize = top(cx);
        assert!(before_resize.0 < count);
        cx.simulate_resize(size(px(960.), px(720.)));
        let started = std::time::Instant::now();
        draw(cx);
        let resize_layout = started.elapsed();
        assert_eq!(top(cx), before_resize);
        assert!(cx.debug_bounds("transcript-latest").is_some());

        for _ in 0..32 {
            wheel(cx, wheel_step);
            if top(cx) == (0, px(0.)) {
                break;
            }
        }
        assert_eq!(top(cx), (0, px(0.)), "the wheel must reach the header after resizing");
        view.read_with(cx, |root, _| {
            assert!(root.detail_list.bounds_for_item(0).unwrap().size.height > px(0.));
        });

        view.update(cx, |root, cx| {
            let turn = root.list.selected_session_mut().unwrap().turns.last_mut().unwrap();
            turn.items.extend((0..40).map(|index| TurnItem::AssistantMessage {
                text: format!("追記 {index} {}", "新しく届いた文章です。".repeat(1 + index % 24)),
            }));
            turn.items.push(TurnItem::AssistantMessage { text: "```sh\necho new-end\n```".into() });
            cx.notify();
        });
        let started = std::time::Instant::now();
        draw(cx);
        let append_layout = started.elapsed();
        assert_eq!(top(cx), (0, px(0.)));
        let new_count = count + 41;
        view.read_with(cx, |root, _| {
            assert_eq!(root.detail_list.item_count(), new_count);
            assert!(root.detail_list.bounds_for_item(new_count - 1).is_none(),
                "appending offscreen should not lay out the tail while reading the header");
        });
        for _ in 0..42 {
            wheel(cx, -wheel_step);
            if top(cx) == (new_count, px(0.)) {
                break;
            }
        }
        assert_eq!(top(cx), (new_count, px(0.)));
        cx.run_until_parked();
        draw(cx);
        let code = cx.debug_bounds("transcript-code").unwrap();
        let detail = cx.debug_bounds("detail").unwrap();
        assert!(code.top() >= detail.top() && code.bottom() <= detail.bottom());

        let mut redraws = [std::time::Duration::ZERO; 7];
        for duration in &mut redraws {
            view.update(cx, |_, cx| cx.notify());
            let started = std::time::Instant::now();
            draw(cx);
            *duration = started.elapsed();
        }
        redraws.sort();
        let redraw = redraws[redraws.len() / 2];
        eprintln!("{count} rows: initial={initial_layout:?} resize={resize_layout:?} append 41={append_layout:?} redraw median={redraw:?}");
    }

    #[gpui::test]
    fn virtual_transcript_remeasures_deferred_markdown_and_streaming_growth(cx: &mut gpui::TestAppContext) {
        let mut row = session("deferred-virtual", "長い応答", TurnStatus::Running);
        row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
            text: if index == 20 {
                "途中の長い確認文。\n".repeat(12)
            } else {
                format!("発言 {index}")
            },
        }));
        let deferred_markdown = format!(
            "{}\n\n```sh\necho deferred-end\n```",
            format!("{}\n\n", "長い回答の本文です。折り返しと高さ計測を確認します。".repeat(8)).repeat(26),
        );
        assert!(deferred_markdown.len() > 12 * 1024);

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(1600.), px(900.)));
        draw(cx);
        view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::AssistantMessage {
                text: deferred_markdown,
            });
            cx.notify();
        });
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.detail_list_key.is_some()));
        let initial_max = view.read_with(cx, |root, _| root.detail_list.max_offset_for_scrollbar().height);

        cx.run_until_parked();
        draw(cx);
        let parsed_max = view.read_with(cx, |root, _| root.detail_list.max_offset_for_scrollbar().height);
        assert!(parsed_max > initial_max + px(200.), "parsed={parsed_max:?} initial={initial_max:?}");

        let detail = cx.debug_bounds("detail").unwrap();
        let code = cx.debug_bounds("transcript-code").unwrap();
        assert!(code.top() >= detail.top() && code.bottom() <= detail.bottom(),
            "code={code:?} detail={detail:?}");
        assert!(cx.debug_bounds("transcript-latest").is_none());

        cx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(detail.left() + px(20.), detail.center().y),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(240.))),
            ..Default::default()
        });
        draw(cx);
        assert!(cx.debug_bounds("transcript-latest").is_some());

        view.update(cx, |root, cx| {
            let items = &mut root.list.selected_session_mut().unwrap().turns[0].items;
            if let TurnItem::AssistantMessage { text } = &mut items[40] {
                text.push_str(&format!(
                    "\n\n{}\n\n| 列 |\n| --- |\n| 追記末尾 |",
                    "追記の段落です。高さ増加を確認します。\n".repeat(40),
                ));
            }
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        assert!(cx.debug_bounds("transcript-latest").is_some());
        let grown_max = view.read_with(cx, |root, _| root.detail_list.max_offset_for_scrollbar().height);
        assert!(grown_max > parsed_max + px(200.), "grown={grown_max:?} parsed={parsed_max:?}");
        assert!(cx.debug_bounds("transcript-table").is_none_or(|table| table.bottom() > detail.bottom()));

        let latest = cx.debug_bounds("transcript-latest").unwrap().center();
        cx.simulate_click(latest, gpui::Modifiers::default());
        draw(cx);
        let table = cx.debug_bounds("transcript-table").unwrap();
        assert!(table.top() >= detail.top() && table.bottom() <= detail.bottom(),
            "table={table:?} detail={detail:?}");
        view.read_with(cx, |root, _| {
            assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
        });

        // 途中の行を読んでいる最中に内容が更新されても、行内の読みかけ位置を先頭へ戻さない。
        view.update(cx, |root, cx| {
            root.detail_list.scroll_to(gpui::ListOffset { item_ix: 21, offset_in_item: px(25.) });
            cx.notify();
        });
        draw(cx);
        view.update(cx, |root, cx| {
            if let TurnItem::AssistantMessage { text } = &mut root.list.selected_session_mut().unwrap().turns[0].items[20] {
                text.push_str("\n更新行を追加");
            }
            cx.notify();
        });
        draw(cx);
        view.read_with(cx, |root, _| {
            let top = root.detail_list.logical_scroll_top();
            assert_eq!(top.item_ix, 21);
            assert_eq!(top.offset_in_item, px(25.));
        });
    }

    #[gpui::test]
    fn settings_scroll_reaches_the_end_on_wide_window(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("settings-scroll", "設定", TurnStatus::Completed)]);
            root.settings.open = true;
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(1280.), px(520.)));
        draw(cx);
        let baseline_max = view.read_with(cx, |root, _| root.settings.scroll().max_offset().height);
        assert!(baseline_max > px(0.));

        cx.simulate_resize(size(px(3440.), px(520.)));
        draw(cx);
        view.update(cx, |root, cx| {
            root.settings.scroll().scroll_to_bottom();
            cx.notify();
        });
        draw(cx);
        view.read_with(cx, |root, _| {
            let max = root.settings.scroll().max_offset().height;
            assert_eq!(max, baseline_max);
            assert_eq!(root.settings.scroll().offset().y, -max);
        });
    }

    #[gpui::test]
    fn user_message_shows_attached_image_thumbnail_and_opens_preview_on_click(
        cx: &mut gpui::TestAppContext,
    ) {
        const TEST_PNG: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99,
            0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let png_path = std::env::temp_dir()
            .join(format!("hisyocode-thumb-test-{}.png", std::process::id()));
        std::fs::write(&png_path, TEST_PNG).unwrap();
        let missing_path = std::env::temp_dir()
            .join(format!("hisyocode-thumb-missing-{}.png", std::process::id()));
        let _ = std::fs::remove_file(&missing_path);

        let mut row = session("thumb-test", "画像", TurnStatus::Completed);
        row.turns[0].items = vec![
            TurnItem::Attachment { path: missing_path },
            TurnItem::UserMessage { text: "欠損画像".into() },
            TurnItem::Attachment { path: png_path.clone() },
            TurnItem::UserMessage { text: "スクリーンショットです".into() },
        ];
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(1200.), px(720.)));
        draw(cx);
        cx.run_until_parked();
        draw(cx);

        let thumb = cx.debug_bounds("transcript-attachment-thumb").unwrap();
        assert_eq!(thumb.size, size(px(180.), px(112.)));
        assert!(cx.debug_bounds("transcript-attachment-chip").is_some());

        cx.simulate_click(thumb.center(), gpui::Modifiers::default());
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            let file = root.file_view().expect("image preview opened");
            assert_eq!(file.kind, hisyocode_core::file_view::Kind::Image);
            assert_eq!(file.path, png_path);
        });
        let _ = std::fs::remove_file(&png_path);
    }

    #[gpui::test]
    fn typing_with_a_long_transcript_and_open_panel(cx: &mut gpui::TestAppContext) {
        let mut row = if let Some(path) = std::env::var_os("HISYOCODE_COMPOSER_REPLAY") {
            let events: Vec<hisyocode_core::agent::ThreadEvent> = std::fs::read_to_string(path)
                .unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            hisyocode_core::event_replay::session_from_events(&events[0].thread_id.0, None, &events)
        } else {
            let mut row = session("typing-replay", "入力の計測", TurnStatus::Running);
            row.turns[0].items.extend((0..600).map(|index| TurnItem::AssistantMessage {
                text: format!("## 手順 {index}\n\n本文の説明と **強調**\n\n```sh\nprintf '%s' value\n```"),
            }));
            row
        };
        // Keep the work rows visible, as in an active conversation.
        for turn in &mut row.turns {
            turn.status = TurnStatus::Running;
        }
        let (layer, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Diff);
            root.focus = Focus::Composer;
            let root = cx.new(|_| root);
            TurnSpinnerWindow::new(root, cx)
        });
        let view = layer.read_with(cx, |layer, _| layer.root.clone());
        cx.simulate_resize(size(px(1600.), px(1000.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| window.draw(app).clear());
        cx.update(ui_diagnostics::draw_for_bounds);
        let close_panel = cx.debug_bounds("right-panel-close").unwrap().center();
        cx.run_until_parked();
        cx.simulate_keystrokes("a");
        draw(cx);
        let rows = view.read_with(cx, |root, _| root.detail_list.item_count());
        assert!(rows >= 250, "transcript rows: {rows}");
        let mut samples = BTreeMap::<_, Vec<_>>::new();
        for _ in 0..31 {
            let start = std::time::Instant::now();
            let input_spans = ui_diagnostics::measure_frame(|| cx.simulate_keystrokes("a"));
            samples.entry("input").or_default().push(start.elapsed());
            let start = std::time::Instant::now();
            let draw_spans = ui_diagnostics::measure_frame(|| draw(cx));
            samples.entry("frame.total").or_default().push(start.elapsed());
            assert!(draw_spans.iter().any(|&(name, _)| name == "render.composer"));
            for &(name, _) in input_spans.iter().chain(&draw_spans) {
                assert!(!(name.starts_with("render.transcript") || name.starts_with("render.sidebar")
                    || name == "render.right_panel"),
                    "background view re-rendered during typing: {name}");
            }
            for (name, duration) in draw_spans {
                samples.entry(name).or_default().push(duration);
            }
        }
        assert_eq!(view.read_with(cx, |root, _| root.composer.draft.len()), 32);
        eprintln!("composer typing rows={rows}");
        for (name, mut durations) in samples {
            durations.sort();
            let n = durations.len();
            eprintln!("{name:24} n={n:3} p50={:7.3}ms p95={:7.3}ms",
                durations[n / 2].as_secs_f64() * 1000.,
                durations[(n * 95).div_ceil(100) - 1].as_secs_f64() * 1000.);
        }
        let update_spans = ui_diagnostics::measure_frame(|| {
            view.update(cx, |root, cx| {
                root.list.selected_session_mut().unwrap().turns.last_mut().unwrap()
                    .items.push(TurnItem::AssistantMessage { text: "新着の発言".into() });
                cx.notify();
            });
            draw(cx);
        });
        assert!(update_spans.iter().any(|&(name, _)| name == "render.transcript"));
        assert_eq!(view.read_with(cx, |root, _| root.detail_list.item_count()), rows + 1);
        draw(cx);
        cx.simulate_click(close_panel, gpui::Modifiers::default());
        assert!(view.read_with(cx, |root, _| root.panel_tab().is_none()));
    }

    #[gpui::test]
    #[ignore = "requires the owner's event snapshot in HISYOCODE_REPLAY_HOME"]
    fn real_replay_frame_budget(cx: &mut gpui::TestAppContext) {
        let home = std::path::PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_HOME").unwrap());
        let rows = session_list::load_owned(&home, None).sessions;
        let index = rows.iter().position(|session| session.id.0 == "h-22f4cab700000001").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(rows);
            root.list.select(index);
            root.desktop_services = true;
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        draw(cx);
        cx.run_until_parked();
        let mut measurements = Vec::new();
        for _ in 0..31 {
            view.update(cx, |_, cx| cx.notify());
            let start = std::time::Instant::now();
            draw(cx);
            measurements.push(start.elapsed());
        }
        measurements.sort();
        let p95 = measurements[29];
        let rows = view.read_with(cx, |root, _| root.detail_list.item_count());
        eprintln!("real replay rows={rows} frame p50={:?} p95={p95:?} max={:?}", measurements[15], measurements[30]);
        assert!(rows > 32, "long transcript should use a virtual list");
        assert!(p95 < std::time::Duration::from_micros(16_667), "60 Hz frame budget: {p95:?}");
    }

    #[test]
    fn detail_follows_new_messages_only_while_at_the_bottom() {
        let follow = DetailFollow::default();
        let key = Some("a".to_string());
        // 開いた直後は下端へ。
        assert!(follow.step(key.clone(), 0.0, 0.0));
        // 次のレイアウトに入る前に、今の下端にいるかを判定する。
        assert!(follow.step(key.clone(), -300.0, 300.0));
        assert!(follow.step(key.clone(), -600.0, 600.0));
        // 利用者が上へ戻ったりツールを開いたりしたら動かさない。
        assert!(!follow.step(key.clone(), -590.0, 600.0));
        assert!(!follow.step(key.clone(), -100.0, 900.0));
        follow.keep_offset();
        assert!(!follow.step(key.clone(), -900.0, 900.0));
        // 下端へ戻れば再び追従する。
        assert!(follow.step(key.clone(), -900.0, 900.0));
        // 別の会話を選んだら、上にいても下端から始める。
        assert!(!follow.step(key.clone(), -100.0, 900.0));
        assert!(follow.step(Some("b".to_string()), -100.0, 900.0));
    }

    #[gpui::test]
    fn plain_work_log_toggle_keeps_the_tail_visible(cx: &mut gpui::TestAppContext) {
        check_work_log_toggle_follows_tail(cx, 12, false);
    }

    #[gpui::test]
    fn virtual_work_log_toggle_keeps_the_tail_visible(cx: &mut gpui::TestAppContext) {
        check_work_log_toggle_follows_tail(cx, 36, true);
    }

    fn check_work_log_toggle_follows_tail(cx: &mut gpui::TestAppContext, messages: usize, virtualized: bool) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("work-tail", "作業", TurnStatus::Completed);
            row.turns[0].items.push(TurnItem::OtherTool { name: "先頭のツール".into() });
            row.turns[0].items.extend((0..messages).map(|index| TurnItem::AssistantMessage {
                text: format!("発言 {index}"),
            }));
            row.turns[0].items.extend((0..8).map(|index| TurnItem::OtherTool { name: format!("tool {index}") }));
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(900.), px(470.)));
        draw(cx);
        let assert_end = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |root, _| {
                assert_eq!(root.detail_list_key.is_some(), virtualized);
                if virtualized {
                    assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
                } else {
                    assert_eq!(root.detail_scroll.offset().y, -root.detail_scroll.max_offset().height);
                }
            });
        };
        let detail = cx.debug_bounds("detail").unwrap();
        let wheel = |cx: &mut gpui::VisualTestContext, delta| {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: detail.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
                ..Default::default()
            });
            draw(cx);
        };
        assert_end(cx);
        wheel(cx, 5.);
        assert!(cx.debug_bounds("transcript-latest").is_some());
        let work = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(work, gpui::Modifiers::default());
        draw(cx);
        assert_end(cx);
        assert!(cx.debug_bounds("tool-row").is_some());
        let work = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(work, gpui::Modifiers::default());
        draw(cx);
        assert_end(cx);
        wheel(cx, 3000.);
        assert!(cx.debug_bounds("transcript-latest").is_some());
        view.update(cx, |root, cx| {
            let key = session_list::WorkLogKey::at_item(&root.transcript_session().unwrap().turns[0], 0);
            root.toggle_work_log(key, false);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("transcript-latest").is_some());
    }

    #[gpui::test]
    fn typing_sending_and_reconciling_preserve_open_work_logs_and_scroll(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, ItemPhase, ThreadEvent, TurnOutcome};
        use hisyocode_core::event_replay::session_from_events;
        use session_list::TranscriptRow;

        let text = "follow up";
        let mut live = LivePanel::fake(FakeScript::new("work-log-follow-up"));
        live.cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let thread = live.start().unwrap();
        let event = |seq, event| ThreadEvent {
            thread_id: thread.clone(), seq, at_ms: 1_000 + seq, event,
        };
        let start = |seq, id: &str| event(seq, AgentEvent::TurnStarted { turn_id: id.into() });
        let item = |seq, id: &str, kind, text: &str| event(seq, AgentEvent::Item {
            turn_id: id.into(), item_id: format!("item-{seq}"), phase: ItemPhase::Completed,
            kind, text: text.into(), exit_code: None, outcome: None,
        });
        let tool = |seq, id| item(seq, id, ItemKind::Other { name: "test tool".into() }, "test tool");
        let mut events = vec![start(1, "old")];
        events.extend((2..42).map(|seq| item(seq, "old", ItemKind::AgentMessage, "Earlier reply")));
        events.extend([
            tool(42, "old"),
            event(43, AgentEvent::TurnCompleted { turn_id: "old".into(), outcome: TurnOutcome::Completed }),
            start(44, "active"),
            tool(45, "active"),
            item(46, "active", ItemKind::AgentMessage, "Working"),
            tool(47, "active"),
        ]);
        let initial = session_from_events(&thread.0, None, &events);
        let key = ThreadKey::of(&initial);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![initial]);
            root.live = live;
            root.list.select(0);
            root.composer.send_mode = "now".into();
            root.focus = Focus::Composer;
            root
        });
        cx.simulate_resize(size(px(960.), px(670.)));
        draw_work_log_test(cx);
        let groups = |root: &RootView| root.detail_rows.iter().filter_map(|row| match row {
            TranscriptRow::WorkLog { key, open, .. } => Some((*key, *open)),
            _ => None,
        }).collect::<Vec<_>>();
        let top = gpui::ListOffset { item_ix: 12, offset_in_item: px(4.) };
        let assert_scroll = |root: &RootView| {
            let actual = root.detail_list.logical_scroll_top();
            assert_eq!((actual.item_ix, actual.offset_in_item), (top.item_ix, top.offset_in_item));
        };
        view.update(cx, |root, cx| {
            root.detail_list.scroll_to(top);
            let initial = groups(root);
            assert_eq!(initial.iter().map(|(_, open)| *open).collect::<Vec<_>>(), [false, false, false]);
            root.toggle_work_log(initial[0].0, false);
            cx.notify();
        });
        draw_work_log_test(cx);
        let expected = view.read_with(cx, |root, _| groups(root));
        assert_eq!(expected.iter().map(|(_, open)| *open).collect::<Vec<_>>(), [true, false, false]);

        view.update(cx, |root, cx| {
            root.type_text(text);
            root.notify_text_input(Some(InputField::Composer), cx);
            assert_eq!(root.composer.draft, text);
        });
        draw_work_log_test(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(groups(root), expected);
            assert_scroll(root);
            assert!(root.pending_prompts.is_empty());
        });
        view.update(cx, |root, cx| {
            root.dispatch("composer.send").unwrap();
            assert!(root.composer.draft.is_empty());
            cx.notify();
        });
        draw_work_log_test(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(groups(root), expected);
            assert_scroll(root);
            assert!(matches!(root.detail_rows.last(), Some(TranscriptRow::Pending(_))));
        });

        // Read the entire transcript again after the provider echoes the prompt.
        events.extend([
            event(48, AgentEvent::TurnCompleted { turn_id: "active".into(), outcome: TurnOutcome::Completed }),
            start(49, "next"),
            item(50, "next", ItemKind::UserMessage, text),
            tool(51, "next"),
        ]);
        view.update(cx, |root, cx| {
            *root.list.selected_session_mut().unwrap() = session_from_events(&thread.0, None, &events);
            cx.notify();
        });
        draw_work_log_test(cx);
        view.read_with(cx, |root, _| {
            let actual = groups(root);
            assert_eq!(&actual[..3], &expected);
            assert!(!actual[3].1);
            assert!(!expected.iter().any(|(key, _)| *key == actual[3].0));
            assert_scroll(root);
            assert!(!root.pending_prompts.contains_key(&key));
        });
    }

    #[gpui::test]
    fn a_reloaded_work_log_keeps_its_choice_when_earlier_groups_merge(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = work_log_test_root(TurnStatus::Completed);
            let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
            turn.items = vec![
                TurnItem::OtherTool { name: "first".into() },
                TurnItem::AssistantMessage { text: "first boundary".into() },
                TurnItem::OtherTool { name: "second".into() },
                TurnItem::AssistantMessage { text: "second boundary".into() },
                TurnItem::OtherTool { name: "third".into() },
            ];
            turn.event_ids.turn = Some(11);
            turn.event_ids.work_items = [(0, (12, 0)), (2, (14, 0)), (4, (16, 0))].into();
            root
        });
        draw_work_log_test(cx);
        let key = view.read_with(cx, |root, _| {
            session_list::WorkLogKey::at_item(&root.transcript_session().unwrap().turns[0], 4)
        });
        view.update(cx, |root, cx| {
            root.toggle_work_log(key, false);
            cx.notify();
        });
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false, false, true]);

        view.update(cx, |root, cx| {
            let session = root.list.selected_session_mut().unwrap();
            let mut reloaded = session.clone();
            let turn = &mut reloaded.turns[0];
            turn.items.remove(1);
            turn.event_ids.work_items = [(0, (12, 0)), (1, (14, 0)), (3, (16, 0))].into();
            assert_eq!(session_list::WorkLogKey::at_item(turn, 3), key);
            *session = reloaded;
            cx.notify();
        });
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false, true]);
    }

    #[gpui::test]
    fn manually_opened_work_log_survives_the_next_turn_and_replayed_prompt(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| work_log_test_root(TurnStatus::Completed));
        draw_work_log_test(cx);
        let header = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(header, gpui::Modifiers::default());
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true]);

        view.update(cx, |root, cx| {
            let session = root.list.selected_session_mut().unwrap();
            let mut replayed = session.clone();
            replayed.turns[0].items.insert(0, TurnItem::UserMessage { text: "再読込した指示".into() });
            replayed.turns.push(work_log_test_turn(1, TurnStatus::Running));
            *session = replayed;
            cx.notify();
        });
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true, false]);
        complete_work_log_test_turn(&view, cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true, false]);
    }

    #[gpui::test]
    fn manually_closed_running_work_log_stays_closed_at_completion(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| work_log_test_root(TurnStatus::Running));
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
        let header = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(header, gpui::Modifiers::default());
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [true]);
        let header = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(header, gpui::Modifiers::default());
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
        complete_work_log_test_turn(&view, cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
        assert_eq!(transcript_rows_height(cx), cx.debug_bounds("work-log").unwrap().size.height);
    }

    #[gpui::test]
    fn collapsed_work_log_keeps_its_height_after_completion_and_the_next_turn(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = work_log_test_root(TurnStatus::Running);
            root.list.selected_session_mut().unwrap().turns[0].items.splice(0..0,
                (0..8).map(|index| TurnItem::AssistantMessage { text: format!("発言 {index}") }));
            root
        });
        cx.simulate_resize(size(px(900.), px(340.)));
        draw_work_log_test(cx);
        let assert_at_bottom = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |root, _| {
                let max = root.detail_scroll.max_offset().height;
                assert!(max > px(0.));
                assert_eq!(root.detail_scroll.offset().y, -max);
            });
        };
        let before = transcript_rows_height(cx);
        assert!(cx.debug_bounds("work-log-more").is_none());
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
        assert_at_bottom(cx);
        complete_work_log_test_turn(&view, cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false]);
        assert_eq!(transcript_rows_height(cx), before);
        assert_at_bottom(cx);
        view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns.push(work_log_test_turn(1, TurnStatus::Running));
            cx.notify();
        });
        draw_work_log_test(cx);
        assert_eq!(view.read_with(cx, |root, _| work_log_open_states(root)), [false, false]);
    }

    fn work_log_test_turn(index: u32, status: TurnStatus) -> Turn {
        let mut turn = session("unused", "作業", status).turns.remove(0);
        turn.index = index;
        turn.started_at = Some(10 + u64::from(index));
        turn.items = (0..7).map(|i| TurnItem::OtherTool { name: format!("ツール {i}") }).collect();
        turn
    }

    fn work_log_test_root(status: TurnStatus) -> RootView {
        let mut thread = session("work-log-states", "作業", status.clone());
        thread.turns[0] = work_log_test_turn(0, status);
        let mut root = RootView::with_sessions(vec![thread]);
        root.list.select(0);
        root
    }

    fn draw_work_log_test(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    fn complete_work_log_test_turn(view: &gpui::Entity<RootView>, cx: &mut gpui::VisualTestContext) {
        view.update(cx, |root, cx| {
            let turn = root.list.selected_session_mut().unwrap().turns.last_mut().unwrap();
            turn.status = TurnStatus::Completed;
            turn.completed_at = Some(20);
            cx.notify();
        });
        draw_work_log_test(cx);
    }

    fn work_log_open_states(root: &RootView) -> Vec<bool> {
        session_list::transcript_rows(root.transcript_session().unwrap(), TranscriptDetail::Replies, None, root.selected_work_logs())
            .iter().filter_map(|row| match row {
                session_list::TranscriptRow::WorkLog { open, .. } => Some(*open),
                _ => None,
            }).collect()
    }

    #[gpui::test]
    fn thinking_disclosure_collapses_and_progress_disappears_when_the_turn_ends(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("progress", "進捗", TurnStatus::Running);
            row.turns[0].items.push(TurnItem::Reasoning { text: "次の手順を確認する。".into() });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("reasoning-block").is_none());
        assert!(cx.debug_bounds("turn-progress").is_some());
        let header = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(header, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let disclosure = cx.debug_bounds("reasoning-block").unwrap();
        assert!(cx.debug_bounds("reasoning-text").is_none());
        assert!(cx.debug_bounds("turn-progress").is_some());
        cx.simulate_click(disclosure.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("reasoning-text").is_some());

        view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Completed;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(transcript_rows_height(cx) > cx.debug_bounds("work-log").unwrap().size.height);
        view.read_with(cx, |root, _| {
            assert!(root.progress_turn().is_none());
            assert_eq!(root.expanded_reasoning.iter().map(|key| key.2).collect::<Vec<_>>(), [true]);
        });
    }

    #[gpui::test]
    fn conversation_work_log_and_tool_row_open_by_click_and_enter(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("disclosure", "ツール", TurnStatus::Completed);
            row.turns[0].items.extend([
                TurnItem::OtherTool { name: "Read".into() },
                TurnItem::Command {
                    context: Default::default(),
                    command: "echo hello\necho again".into(),
                    exit_code: Some(0),
                    output: Some("hello\nagain\n".into()),
                    end: hisyocode_core::session::CommandEnd::Finished,
                },
            ]);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.focus = Focus::List;
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("work-log").is_some());
        assert!(cx.debug_bounds("tool-row").is_none());
        cx.simulate_keystrokes(&format!("{}enter", "tab ".repeat(24)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(view.read_with(cx, |root, _| root.selected_work_logs().unwrap().choices.len()), 1);
        let row = cx.debug_bounds("tool-row").unwrap();
        assert!(cx.debug_bounds("transcript-code").is_none());

        cx.simulate_click(row.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("transcript-code").is_some());
        assert_eq!(view.read_with(cx, |root, _| root.expanded_tools.len()), 1);
        cx.simulate_keystrokes("enter");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(view.read_with(cx, |root, _| root.expanded_tools.is_empty()));
    }

    #[gpui::test]
    fn active_work_log_keeps_its_toggle_during_streaming_and_reveals_older_entries(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("active-work", "作業", TurnStatus::Running);
            row.turns[0].items.extend([
                TurnItem::UserMessage { text: "確認して".into() },
                TurnItem::Reasoning { text: "古い検索対象".into() },
            ]);
            row.turns[0].items.extend((0..4).map(|index| TurnItem::OtherTool { name: format!("tool {index}") }));
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("tool-row").is_none());
        let header = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(header, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("work-log-more").is_some());
        assert!(cx.debug_bounds("reasoning-block").is_none());
        let preview_height = transcript_rows_height(cx);
        let header = cx.debug_bounds("work-log").unwrap();
        cx.simulate_click(header.center(), gpui::Modifiers::default());
        view.update(cx, |root, cx| {
            let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
            turn.items.push(TurnItem::OtherTool { name: "latest tool".into() });
            let key = session_list::WorkLogKey::at_item(turn, 1);
            assert_eq!(root.selected_work_logs().unwrap().choices[&key].open, Some(false));
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let collapsed_height = transcript_rows_height(cx);
        assert!(collapsed_height < preview_height);

        view.update(cx, |root, cx| {
            root.handle_key("ctrl-f").unwrap();
            root.type_text("古い検索対象");
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("reasoning-text").is_some());
        assert!(transcript_rows_height(cx) > preview_height);

        view.update(cx, |root, cx| {
            root.handle_key("escape").unwrap();
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(transcript_rows_height(cx), collapsed_height);
        let header = cx.debug_bounds("work-log").unwrap();
        cx.simulate_click(header.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let more = cx.debug_bounds("work-log-more").unwrap();
        let preview_height = transcript_rows_height(cx);
        cx.simulate_click(more.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(transcript_rows_height(cx) > preview_height);
        assert!(cx.debug_bounds("reasoning-block").is_some());

        view.update(cx, |root, cx| {
            let home = tempfile::tempdir().unwrap();
            root.start_state_writer(home.path().to_owned());
            root.dispatch("detail.modeTools").unwrap();
            drop(root.state_writer.take());
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("reasoning-text").is_some());
        assert!(cx.debug_bounds("transcript-code").is_some());
    }

    #[gpui::test]
    fn transcript_detail_header_palette_and_settings_share_saved_mode(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::ui_prefs;
        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let make_session = || {
            let mut row = session_with_user("display-mode", "表示段階");
            row.turns[0].items.extend([
                TurnItem::Reasoning { text: "途中の考え".into() },
                TurnItem::Command { context: Default::default(), command: "printf test".into(), output: Some("test".into()), exit_code: Some(0), end: hisyocode_core::session::CommandEnd::Finished },
                TurnItem::AssistantMessage { text: "返答".into() },
            ]);
            row
        };
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![make_session(), session_with_user("other-display-mode", "別の会話")]);
            root.fill.prefs = ui_prefs::load(home.path());
            root.start_state_writer(home.path().to_owned());
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(1100.), px(900.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let position = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(position, gpui::Modifiers::default());
            draw(cx);
        };
        draw(cx);
        assert!(cx.debug_bounds("reasoning-text").is_none());
        click(cx, "work-log");
        assert!(cx.debug_bounds("tool-row").is_some());
        view.update(cx, |root, cx| {
            root.list.select(1);
            cx.notify();
        });
        draw(cx);
        view.update(cx, |root, cx| {
            root.set_transcript_detail(TranscriptDetail::Thinking).unwrap();
            cx.notify();
        });
        draw(cx);
        view.update(cx, |root, cx| {
            root.list.select(0);
            cx.notify();
        });
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(root.selected_work_logs().is_none());
            assert!(matches!(root.presented_transcript.as_ref().unwrap().1.as_slice(),
                [_, session_list::TranscriptRow::WorkItem(0, 1, _),
                    session_list::TranscriptRow::WorkLog { open: false, .. }, _]));
        });
        assert!(cx.debug_bounds("reasoning-text").is_some());
        view.update(cx, |root, cx| {
            root.set_transcript_detail(TranscriptDetail::Replies).unwrap();
            cx.notify();
        });
        draw(cx);
        click(cx, "transcript-detail");
        assert!(cx.debug_bounds("reasoning-text").is_some());
        view.read_with(cx, |root, _| {
            use session_list::TranscriptRow::{WorkItem, WorkLog};
            assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Thinking);
            assert!(root.selected_work_logs().is_none());
            assert!(matches!(root.presented_transcript.as_ref().unwrap().1.as_slice(),
                [_, WorkItem(0, 1, _), WorkLog { open: false, .. }, _]));
        });

        cx.simulate_keystrokes("ctrl-k");
        cx.simulate_input("detail.modeTools");
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(80));
        cx.run_until_parked();
        draw(cx);
        assert!(view.read_with(cx, |root, _|
            root.palette.selected_item().is_some_and(|item| item.id == "detail.modeTools")));
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(cx.debug_bounds("reasoning-text").is_some());
        assert!(cx.debug_bounds("transcript-code").is_some());

        // The same header wraps from Tools to Replies.
        click(cx, "transcript-detail");
        view.read_with(cx, |root, _| {
            use session_list::TranscriptRow::{Item, WorkLog};
            assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Replies);
            assert!(matches!(root.presented_transcript.as_ref().unwrap().1.as_slice(),
                [Item(0, 0), WorkLog { open: false, .. }, Item(0, 3)]));
        });

        view.update(cx, |root, cx| {
            root.dispatch("settings.open").unwrap();
            cx.notify();
        });
        draw(cx);
        click(cx, "settings-transcript-detail-Thinking");
        view.update(cx, |root, _| {
            assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Thinking);
            drop(root.state_writer.take());
        });
        let (reopened, restarted) = cx.add_window_view(|_, _| {
            let mut fill = crate::fill::FillState::default();
            fill.prefs = ui_prefs::load(home.path());
            let mut root = RootView::with_startup(vec![make_session()], fill, Settings::new());
            root.list.select(0);
            root
        });
        restarted.simulate_resize(size(px(1100.), px(900.)));
        draw(restarted);
        assert_eq!(reopened.read_with(restarted, |root, _| root.fill.prefs.transcript_detail), TranscriptDetail::Thinking);
        assert!(restarted.debug_bounds("reasoning-text").is_some());
        assert!(restarted.debug_bounds("tool-row").is_none());
    }

    #[gpui::test]
    fn detail_message_jump_reveals_short_transcript_and_clears_on_thread_change(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session_with_user("short-jump", "最初の発言");
            row.turns[0].items.extend((0..20).map(|i| TurnItem::AssistantMessage {
                text: format!("発言 {i}"),
            }));
            let empty = session("empty-jump", "空の会話", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![row, empty]);
            root.list.select(0);
            root.focus = Focus::Composer;
            root
        });
        cx.simulate_resize(size(px(960.), px(560.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        let assert_jump = |cx: &mut gpui::VisualTestContext, item| {
            draw(cx);
            draw(cx);
            view.read_with(cx, |root, _| {
                assert!(root.detail_list_key.is_none());
                assert_eq!(root.message_jump.as_ref().unwrap().target, session_list::TranscriptRow::Item(0, item));
            });
            assert!(cx.debug_bounds("detail").unwrap().contains(
                &cx.debug_bounds("transcript-message-focus").unwrap().center()));
        };
        cx.simulate_keystrokes("alt-up");
        assert_jump(cx, 20);
        for item in (0..20).rev() {
            cx.simulate_keystrokes("alt-up");
            assert_jump(cx, item);
        }
        cx.simulate_keystrokes("alt-up");
        assert_jump(cx, 0);
        cx.simulate_keystrokes("alt-down");
        assert_jump(cx, 1);
        view.update(cx, |root, cx| {
            root.list.select(1);
            cx.notify();
        });
        draw(cx);
        cx.simulate_keystrokes("alt-up alt-down");
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.message_jump.is_none()));
    }

    #[gpui::test]
    fn detail_message_jump_starts_at_the_viewport_after_wheel_and_click(cx: &mut gpui::TestAppContext) {
        for count in [20, 48] {
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut row = session_with_user("viewport-jump", "最初の発言");
                row.turns[0].items.extend((1..count).map(|i| TurnItem::AssistantMessage {
                    text: if i < count / 2 {
                        format!("発言 {i}\n\n{}", "長い返答\n\n".repeat(4))
                    } else {
                        format!("発言 {i}")
                    },
                }));
                let mut root = RootView::with_sessions(vec![row]);
                root.list.select(0);
                root.focus = Focus::Composer;
                root
            });
            cx.simulate_resize(size(px(960.), px(560.)));
            let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
            draw(cx);
            let position = cx.debug_bounds("detail").unwrap().center();
            cx.simulate_event(gpui::ScrollWheelEvent {
                position,
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(750.))),
                ..Default::default()
            });
            draw(cx);
            let top_row = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
                if count > 32 {
                    root.detail_list.logical_scroll_top().item_ix - 1
                } else {
                    root.detail_row_tops.iter().rposition(|&y| y <= -root.detail_scroll.offset().y).unwrap()
                }
            });
            let assert_target = |cx: &mut gpui::VisualTestContext, target| {
                draw(cx);
                draw(cx);
                view.read_with(cx, |root, _| {
                    assert_eq!(root.message_jump.as_ref().unwrap().target, session_list::TranscriptRow::Item(0, target));
                });
            };
            let top = top_row(cx);
            assert!((2..count - 2).contains(&top), "{count} rows, viewport starts at {top}");
            cx.simulate_keystrokes("alt-up");
            assert_target(cx, top - 1);
            cx.simulate_click(position, gpui::Modifiers::default());
            draw(cx);
            assert!(view.read_with(cx, |root, _| root.message_jump.is_none()));
            let top = top_row(cx);
            cx.simulate_keystrokes("alt-down");
            assert_target(cx, top + 1);
        }
    }

    #[gpui::test]
    fn detail_message_jump_resumes_tail_following_and_tracks_the_pending_echo(cx: &mut gpui::TestAppContext) {
        use session_list::TranscriptRow;
        for count in [20, 48] {
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut row = session_with_user("follow-jump", "最初の発言");
                row.turns[0].items.extend((1..count).map(|i| TurnItem::AssistantMessage {
                    text: format!("発言 {i}"),
                }));
                let mut root = RootView::with_sessions(vec![row]);
                root.list.select(0);
                root.focus = Focus::Composer;
                root
            });
            cx.simulate_resize(size(px(960.), px(560.)));
            let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
            let append = |cx: &mut gpui::VisualTestContext, item| {
                view.update(cx, |root, cx| {
                    root.list.selected_session_mut().unwrap().turns[0].items.push(item);
                    cx.notify();
                });
                draw(cx);
            };
            let assert_tail = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
                if count > 32 {
                    assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
                } else {
                    assert_eq!(root.detail_scroll.offset().y, -root.detail_scroll.max_offset().height);
                }
            });
            let assert_target = |cx: &mut gpui::VisualTestContext, target| {
                draw(cx);
                draw(cx);
                view.read_with(cx, |root, _| {
                    assert_eq!(root.message_jump.as_ref().map(|jump| jump.target.clone()), target);
                });
            };
            draw(cx);
            for _ in 0..14 {
                cx.simulate_keystrokes("alt-up");
                draw(cx);
            }
            assert_target(cx, Some(TranscriptRow::Item(0, count - 14)));
            assert!(cx.debug_bounds("transcript-latest").is_some());
            let pending = view.update(cx, |root, cx| {
                let key = root.displayed_key().unwrap();
                let pending = root.show_pending_prompt(&key, "続き", &[], false).unwrap();
                cx.notify();
                pending
            });
            assert_target(cx, None);
            assert_tail(cx);

            cx.simulate_keystrokes("alt-up");
            assert_target(cx, Some(TranscriptRow::Pending(pending)));
            append(cx, TurnItem::UserMessage { text: "続き".into() });
            assert_target(cx, Some(TranscriptRow::Item(0, count)));
            assert_tail(cx);
            append(cx, TurnItem::AssistantMessage { text: "次の返答".into() });
            assert_tail(cx);
            cx.simulate_keystrokes("alt-down");
            assert_target(cx, Some(TranscriptRow::Item(0, count + 1)));
            cx.simulate_keystrokes("alt-down");
            assert_target(cx, None);
            assert_tail(cx);
            append(cx, TurnItem::AssistantMessage { text: "最新の返答".into() });
            assert_target(cx, None);
            assert_tail(cx);

            cx.simulate_keystrokes("alt-up");
            assert_target(cx, Some(TranscriptRow::Item(0, count + 2)));
            append(cx, TurnItem::AssistantMessage { text: "新しい長い返答\n\n".repeat(30) });
            assert_tail(cx);
        }
    }

    fn transcript_rows_height(cx: &mut gpui::VisualTestContext) -> gpui::Pixels {
        cx.debug_bounds("transcript-rows").unwrap().size.height
    }

    #[gpui::test]
    fn hooks_are_hidden_in_the_transcript_and_expand_in_the_right_panel(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("hook-log", "フック", TurnStatus::Running);
            row.agent = AgentKind::Claude;
            row.turns[0].items.push(TurnItem::UserMessage { text: "質問".into() });
            row.turns[0].items.push(TurnItem::Hook(hisyocode_core::session::HookRun {
                event: "PreToolUse".into(), label: "PreToolUse:Bash".into(),
                status: hisyocode_core::agent::HookStatus::Blocked, exit_code: Some(2),
                output: "blocked by hook".into(), at: Some(1000), source: None, duration_ms: None,
            }));
            row.turns[0].items.push(TurnItem::HookContext(hisyocode_core::session::HookContext {
                event: "UserPromptSubmit".into(),
                text: "日本語で答えてください".into(),
            }));
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(960.), px(720.)));
        draw(cx);
        assert!(cx.debug_bounds("tool-row").is_none());
        assert!(cx.debug_bounds("work-log").is_none());
        view.read_with(cx, |root, _| {
            let session = root.list.selected_session().unwrap();
            assert!(session_list::transcript_rows(session, TranscriptDetail::Tools, None, None).iter().all(|row| {
                matches!(row, session_list::TranscriptRow::Item(0, 0))
            }));
        });
        view.update(cx, |root, cx| {
            root.show_panel_tab(right_panel::PanelTab::Hooks);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("hook-run-output").is_none());
        let hook = cx.debug_bounds("hook-run-toggle").unwrap().center();
        cx.simulate_click(hook, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("hook-run-output").is_some());
        assert!(cx.debug_bounds("work-log").is_none());
        view.update(cx, |root, cx| {
            root.show_panel_tab(right_panel::PanelTab::Prompts);
            cx.notify();
        });
        draw(cx);
        let prompt = cx.debug_bounds("prompt-turn").unwrap().center();
        cx.simulate_click(prompt, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("prompt-hook-event").is_some());
        assert!(cx.debug_bounds("prompt-turn-text").is_some());
        assert!(cx.debug_bounds("work-log").is_none());
    }

    #[gpui::test]
    fn virtual_work_log_remeasures_disclosures_and_follows_the_bottom(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("virtual-work", "作業", TurnStatus::Running);
            row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
                text: format!("発言 {index}"),
            }));
            row.turns[0].items.push(TurnItem::Reasoning { text: "古い検索対象".into() });
            row.turns[0].items.extend((0..4).map(|index| TurnItem::Command {
                context: Default::default(),
                command: format!("echo {index}"),
                exit_code: Some(0),
                output: Some("結果\n".repeat(4)),
                end: hisyocode_core::session::CommandEnd::Finished,
            }));
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let offset = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            (root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count())
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        draw(cx);
        assert_eq!(offset(cx), (42, 42));
        let header = cx.debug_bounds("work-log").unwrap().center();
        cx.simulate_click(header, gpui::Modifiers::default());
        draw(cx);
        assert_eq!(offset(cx), (47, 47));
        let header = cx.debug_bounds("work-log").unwrap();
        let tool = cx.debug_bounds("tool-row").unwrap();
        assert!(cx.debug_bounds("work-log-more").is_some());
        assert!(cx.debug_bounds("reasoning-block").is_none());

        cx.simulate_click(tool.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("transcript-code").is_some());
        assert!(cx.debug_bounds("work-log").unwrap().top() < header.top());
        assert_eq!(offset(cx), (47, 47));
        let tool = cx.debug_bounds("tool-row").unwrap();
        cx.simulate_click(tool.center(), gpui::Modifiers::default());
        draw(cx);
        assert_eq!(cx.debug_bounds("work-log"), Some(header));

        cx.simulate_click(header.center(), gpui::Modifiers::default());
        draw(cx);
        assert_eq!(offset(cx), (42, 42));
        view.update(cx, |root, cx| {
            root.handle_key("ctrl-f").unwrap();
            root.type_text("古い検索対象");
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        draw(cx);
        let reason = cx.debug_bounds("reasoning-text").unwrap();
        assert!(reason.top() >= cx.debug_bounds("detail").unwrap().top());
        assert_eq!(offset(cx).1, 47);

        view.update(cx, |root, cx| {
            root.handle_key("escape").unwrap();
            root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::AssistantMessage {
                text: "最新の発言".into(),
            });
            cx.notify();
        });
        draw(cx);
        assert_eq!(offset(cx), (43, 43));
    }

    #[gpui::test]
    fn streaming_work_log_keeps_the_reader_on_an_older_entry(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("long-work", "作業", TurnStatus::Running);
            row.turns[0].items.extend((0..40).map(|index| TurnItem::OtherTool {
                name: format!("tool {index}"),
            }));
            let key = session_list::WorkLogKey::at_item(&row.turns[0], 0);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.toggle_work_log(key, false);
            root.show_all_work_log_entries(key);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, cx| {
            assert_eq!(root.detail_list.item_count(), 42);
            root.detail_list.scroll_to(gpui::ListOffset { item_ix: 9, offset_in_item: px(3.) });
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::OtherTool {
                name: "latest tool".into(),
            });
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            let top = root.detail_list.logical_scroll_top();
            assert_eq!((top.item_ix, top.offset_in_item), (9, px(3.)));
            assert_eq!(root.detail_list.item_count(), 43);
        });
        assert!(cx.debug_bounds("transcript-latest").is_some());
    }

    #[gpui::test]
    fn markdown_code_scrolls_horizontally_inside_the_conversation(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("wide-code", "コード", TurnStatus::Completed);
            row.turns[0].items.push(TurnItem::AssistantMessage {
                text: format!("```sh\n{}\n```", "long-command-arguments ".repeat(25)),
            });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let viewport = cx.debug_bounds("transcript-code").unwrap();
        let content = cx.debug_bounds("transcript-code-text").unwrap();
        let before = view.read_with(cx, |root, _| root.detail_scroll.offset());
        assert!(content.size.width > viewport.size.width);

        cx.simulate_event(gpui::ScrollWheelEvent {
            position: viewport.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(-90.), px(0.))),
            ..Default::default()
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("transcript-code-text").unwrap().left() < content.left());
        assert_eq!(view.read_with(cx, |root, _| root.detail_scroll.offset()), before);

        for (setting, factor) in [(TextSize::Small, 0.9), (TextSize::Large, 1.1)] {
            view.update(cx, |root, cx| {
                root.set_text_size(setting).unwrap();
                cx.notify();
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let scaled = cx.debug_bounds("transcript-code-text").unwrap();
            assert!((scaled.size.height - content.size.height * factor).abs() <= px(1.));
        }
    }

    #[gpui::test]
    fn progress_timeline_shows_the_latest_tool_above_the_composer(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let events: Vec<_> = include_str!("../../core/tests/fixtures/agy/progress.jsonl")
                .lines().take(1511).map(|line| serde_json::from_str(line).unwrap()).collect();
            let row = hisyocode_core::event_replay::session_from_events("timeline", None, &events);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let newest = cx.debug_bounds("work-log").unwrap();
        let progress = cx.debug_bounds("turn-progress").unwrap();
        let detail = cx.debug_bounds("detail").unwrap();
        assert!(newest.top() >= detail.top() && newest.bottom() <= progress.top(),
            "{newest:?}, {detail:?}, {progress:?}");
    }

    #[gpui::test]
    fn markdown_file_link_opens_its_target_line(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir();
        let path = dir.join("markdown-link-target.rs");
        std::fs::write(&path, (1..=180).map(|i| format!("// line {i}\n")).collect::<String>()).unwrap();
        let expected_path = hisyocode_core::checkpoint::strip_verbatim(path.canonicalize().unwrap());
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = session("file-link", "リンク", TurnStatus::Completed);
            session.cwd = Some(dir);
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: "[参照](./markdown-link-target.rs#L120)".into(),
            });
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let link = cx.debug_bounds("transcript-link").unwrap().center();
        cx.simulate_mouse_move(link, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(link, gpui::MouseButton::Right, gpui::Modifiers::default());
        cx.simulate_mouse_up(link, gpui::MouseButton::Right, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("text-menu-copy-message").is_some());
        assert!(cx.debug_bounds("link-menu-insert").is_some());
        let open = cx.debug_bounds("link-menu-open").unwrap().center();
        cx.simulate_click(open, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        assert_eq!(view.read_with(cx, |root, _| root.file_view().map(|file| file.path.clone())),
            Some(expected_path.clone()));
        view.update(cx, |root, cx| {
            root.close_active_file_tab();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let link = cx.debug_bounds("transcript-link").unwrap().center();
        cx.simulate_click(link, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(view.read_with(cx, |root, _| root.file_view().map(|file| file.path.clone())),
            Some(expected_path));
        assert!(cx.debug_bounds("file-preview-target").is_some());
        std::fs::remove_file(path).unwrap();
    }

    #[gpui::test]
    fn markdown_table_scrolls_without_moving_the_transcript(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = session("wide-table", "表", TurnStatus::Completed);
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: format!("|{}\n|{}\n|{}", " heading |".repeat(10), " --- |".repeat(10), " value |".repeat(10)),
            });
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let viewport = cx.debug_bounds("transcript-table").unwrap();
        let grid = cx.debug_bounds("transcript-table-grid").unwrap();
        let before = view.read_with(cx, |root, _| root.detail_scroll.offset());
        assert!(grid.size.width > viewport.size.width);
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: viewport.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(-100.), px(0.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("transcript-table-grid").unwrap().left() < grid.left());
        assert_eq!(view.read_with(cx, |root, _| root.detail_scroll.offset()), before);
    }

    #[gpui::test]
    fn detail_scroll_tracks_the_layout_after_new_messages(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("follow", "会話", TurnStatus::Running);
            row.turns[0].items.push(TurnItem::AssistantMessage { text: "確認する文章。\n".repeat(120) });
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let offsets = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            (root.detail_scroll.offset().y, root.detail_scroll.max_offset().height)
        });
        let append = |cx: &mut gpui::VisualTestContext| view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns[0].items.push(
                TurnItem::AssistantMessage { text: "新しい文章。\n".repeat(20) },
            );
            cx.notify();
        });
        draw(cx);
        let (offset, max) = offsets(cx);
        assert!(max > px(0.));
        assert_eq!(offset, -max);

        append(cx);
        draw(cx);
        let (new_offset, new_max) = offsets(cx);
        assert!(new_max > max);
        assert_eq!(new_offset, -new_max);

        view.update(cx, |root, cx| {
            let mut offset = root.detail_scroll.offset();
            offset.y += px(130.);
            root.detail_scroll.set_offset(offset);
            cx.notify();
        });
        draw(cx);
        let (scrolled, _) = offsets(cx);
        assert!(scrolled > new_offset);
        append(cx);
        draw(cx);
        assert_eq!(offsets(cx).0, scrolled);
    }

    #[cfg(unix)]
    #[test]
    fn provider_login_runs_in_the_owned_terminal() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("HISYOCODE_LOGIN_SPY_LOG").is_none() {
            // PATH と HOME を変えるので、このテストだけを別プロセスで動かす。
            let dir = std::env::temp_dir().join(format!("hisyocode-login-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let log = dir.join("external-launches");
            std::fs::write(&log, "").unwrap();
            let script = dir.join("claude");
            let write_script = |path: &std::path::Path, body| {
                std::fs::write(path, body).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            write_script(&script, "#!/bin/sh\n[ \"$*\" = 'auth login' ] || exit 2\nprintf 'login-output\\n'\n");
            for name in ["wt.exe", "powershell.exe", "cmd.exe"] {
                write_script(&dir.join(name), "#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$HISYOCODE_LOGIN_SPY_LOG\"\nexit 1\n");
            }
            let path = std::env::join_paths(std::iter::once(dir.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
            let output = hisyocode_core::sys::cmd(std::env::current_exe().unwrap())
                .args(["--exact", concat!(module_path!(), "::provider_login_runs_in_the_owned_terminal")
                    .trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
                .env("PATH", path)
                .env("HISYOCODE_CLAUDE", &script)
                .env("HISYOCODE_LOGIN_SPY_LOG", &log)
                .output().unwrap();
            let attempts = std::fs::read_to_string(&log).unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
            assert!(attempts.is_empty(), "外部端末を呼んだ: {attempts}");
            return;
        }
        let mut root = RootView::new();
        root.start_provider_login("claude", Location::Native, false).unwrap();
        let key = "login:claude:native";
        root.wait_for_terminal_test(|root| root.login_terminals.get(key).is_some_and(|terminal| {
            terminal.lines.iter().any(|line| line.contains("login-output"))
        }));
        assert_eq!(root.active_login_terminal.as_deref(), Some(key));
    }

    use hisyocode_core::session::{
        AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
    };
    use hisyocode_core::threads::ThreadKey;

    pub(crate) fn session(id: &str, title: &str, status: TurnStatus) -> Session {
        let mut session = Session {
            id: SessionId(id.to_string()),
            agent: AgentKind::Codex,
            title: Some(title.to_string()),
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns: Vec::new(),
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            goal: None,
            context_updated_at: None,
            started_at: None,
            updated_at: Some(10),
        };
        session.turns.push(Turn {
            index: 0,
            status,
            started_at: None,
            completed_at: None,
            items: Vec::new(),
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            checkpoint: None,
        });
        session
    }

    #[gpui::test]
    fn sidebar_drag_clamps_persists_and_resets_on_double_click(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::sidebar_layout::{load, DEFAULT_WIDTH, MAX_WIDTH, MIN_WIDTH};
        let home = temp_home("sidebar-resize");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.fill.sidebar.width = DEFAULT_WIDTH;
            root.term_base = Some(home.clone());
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(1200.), px(720.)));
        draw(cx);
        for (x, expected) in [(px(850.), MAX_WIDTH), (px(50.), MIN_WIDTH)] {
            let start = cx.debug_bounds("sidebar-resize").unwrap().center();
            let end = gpui::point(x, start.y);
            cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
            cx.simulate_event(gpui::MouseMoveEvent {
                position: end, pressed_button: Some(gpui::MouseButton::Left), ..Default::default()
            });
            cx.simulate_event(gpui::MouseUpEvent { position: end, click_count: 1, ..Default::default() });
            draw(cx);
            assert_eq!(load(&home).width, expected);
            assert_eq!(view.read_with(cx, |root, _| root.fill.sidebar.width), expected);
        }
        let edge = cx.debug_bounds("sidebar-resize").unwrap().center();
        cx.simulate_event(gpui::MouseDownEvent { position: edge, click_count: 2, ..Default::default() });
        assert_eq!(load(&home).width, DEFAULT_WIDTH);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn collapse_all_restores_each_workspace_and_leaves_outside_threads_visible(cx: &mut gpui::TestAppContext) {
        let home = temp_home("workspace-collapse");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions([("main", "/projects/main"), ("docs", "/projects/docs"), ("outside", "/other")]
                .into_iter().map(|(id, cwd)| {
                    let mut row = session(id, id, TurnStatus::Completed);
                    row.cwd = Some(cwd.into());
                    row
                }).collect());
            root.term_base = Some(home.clone());
            for (name, folder) in [("Main", "/projects/main"), ("Docs", "/projects/docs")] {
                root.workspaces.put(hisyocode_core::workspaces::Workspace {
                    name: name.into(), folder: folder.into(), ..Default::default()
                });
            }
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(960.), px(720.)));
        draw(cx);
        let docs = cx.debug_bounds("section-workspace:2").unwrap();
        let point = gpui::point(docs.left() + px(12.), docs.center().y);
        cx.simulate_event(gpui::MouseMoveEvent { position: point, ..Default::default() });
        cx.simulate_click(point, gpui::Modifiers::default());
        draw(cx);
        let visible = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            root.visible_sidebar_keys().into_iter().map(|key| key.0.rsplit('/').next().unwrap().to_owned()).collect::<Vec<_>>()
        });
        assert_eq!(visible(cx), ["main", "outside"]);

        for all_collapsed in [true, false] {
            let toggle = cx.debug_bounds("workspace-collapse-all").unwrap().center();
            cx.simulate_event(gpui::MouseMoveEvent { position: toggle, ..Default::default() });
            cx.simulate_click(toggle, gpui::Modifiers::default());
            draw(cx);
            let expected: &[&str] = if all_collapsed { &["outside"] } else { &["main", "outside"] };
            assert_eq!(visible(cx), expected);
            let saved = hisyocode_core::workspaces::Workspaces::load(&home).unwrap();
            assert_eq!(saved.collapsed, BTreeSet::from([2]));
            assert_eq!(saved.all_collapsed, all_collapsed);
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn sidebar_status_headers_toggle_rows_and_show_pending_attention(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut waiting = session("waiting", "Waiting", TurnStatus::WaitingApproval);
            waiting.cwd = Some("/projects/main".into());
            let mut running = session("running", "Running", TurnStatus::Running);
            running.cwd = waiting.cwd.clone();
            let outside = session("outside", "Outside", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![waiting, running, outside]);
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Main".into(),
                folder: "/projects/main".into(),
                ..Default::default()
            });
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let point = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_mouse_move(point, None, gpui::Modifiers::default());
            cx.simulate_click(point, gpui::Modifiers::default());
            draw(cx);
        };
        let visible = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            root.visible_sidebar_keys().into_iter()
                .map(|key| key.0).collect::<Vec<_>>()
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        draw(cx);
        assert_eq!(visible(cx), ["codex/running", "codex/waiting", "codex/outside"]);

        click(cx, "section-workspace:1/active");
        assert_eq!(visible(cx), ["codex/running", "codex/outside"]);
        assert!(cx.debug_bounds("section-attention-workspace:1/active").is_some());
        cx.simulate_keystrokes("shift-tab space");
        draw(cx);
        assert_eq!(visible(cx), ["codex/outside"]);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(visible(cx), ["codex/running", "codex/outside"]);

        click(cx, "section-workspace:1");
        assert!(cx.debug_bounds("section-attention-workspace:1").is_some());
        assert_eq!(visible(cx), ["codex/outside"]);
        click(cx, "workspace-heading");
        assert!(cx.debug_bounds("section-attention-workspaces").is_some());
        assert_eq!(visible(cx), ["codex/outside"]);

        click(cx, "section-folder:local:native:/settled");
        assert!(visible(cx).is_empty());
        click(cx, "section-folder:local:native:/settled");
        assert_eq!(visible(cx), ["codex/outside"]);
    }

    #[gpui::test]
    fn archive_is_last_collapsed_and_uses_thread_rows(cx: &mut gpui::TestAppContext) {
        let home = temp_home("archive-sidebar");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut active = session("active", "Active", TurnStatus::Running);
            active.cwd = Some("/projects/main".into());
            let outside = session("outside", "Outside", TurnStatus::Completed);
            let mut old = session("old", "Old archive", TurnStatus::Completed);
            old.cwd = active.cwd.clone();
            old.parent = Some(active.id.clone());
            let new = session("new", "New archive", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![active, outside, old, new]);
            root.term_base = Some(home.clone());
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Main".into(),
                folder: "/projects/main".into(),
                ..Default::default()
            });
            let old = ThreadKey("codex/old".into());
            root.sidebar.store.pin(old.clone(), 1);
            root.sidebar.store.archive(old, 2);
            root.sidebar.store.archive(ThreadKey("codex/new".into()), 3);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let point = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_mouse_move(point, None, gpui::Modifiers::default());
            draw(cx);
            cx.simulate_click(point, gpui::Modifiers::default());
            draw(cx);
        };
        let archive_rows = [ThreadKey("codex/new".into()), ThreadKey("codex/old".into())];
        view.update(cx, |root, _| {
            for mode in [ListMode::Project, root.list_mode] {
                root.list_mode = mode;
                let sections = root.sidebar_sections();
                let ((name, _, keys), before_archive) = sections.split_last().unwrap();
                assert_eq!(name, ARCHIVE_SECTION);
                assert_eq!(keys, &archive_rows);
                assert_eq!(before_archive.last().unwrap().0, DONE_SECTION);
                assert!(before_archive.iter().flat_map(|(_, _, keys)| keys).all(|key| !archive_rows.contains(key)));
            }
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        draw(cx);
        let header = cx.debug_bounds("section-archive").unwrap();
        let viewport = view.read_with(cx, |root, _| root.sidebar_scroll.bounds());
        assert!(header.top() > cx.debug_bounds("thread-codex/outside").unwrap().bottom());
        assert_eq!(viewport.bottom() - header.bottom(), crate::theme::SP_3);
        assert!(cx.debug_bounds("section-count-archive-2").is_some());
        assert!(cx.debug_bounds("thread-codex/old").is_none());
        assert!(cx.debug_bounds("thread-codex/new").is_none());

        click(cx, "section-archive");
        let new = cx.debug_bounds("thread-codex/new").unwrap();
        let old = cx.debug_bounds("thread-codex/old").unwrap();
        assert!(new.top() < old.top());
        assert!(cx.debug_bounds("thread-provider-logo-codex/new").is_some());
        assert!(cx.debug_bounds("thread-title-codex/new").is_some());
        click(cx, "section-folder:local:native:/settled");
        cx.simulate_keystrokes("tab");
        draw(cx);
        cx.simulate_keystrokes("space");
        draw(cx);
        assert!(view.read_with(cx, |root, _| !root.section_open(ARCHIVE_SECTION)
            && !root.visible_sidebar_keys().contains(&archive_rows[0])));
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.section_open(ARCHIVE_SECTION)));
        click(cx, "thread-codex/new");
        assert_eq!(view.read_with(cx, |root, _| root.selected_key()), Some(archive_rows[0].clone()));

        let old = cx.debug_bounds("thread-codex/old").unwrap().center();
        cx.simulate_mouse_move(old, None, gpui::Modifiers::default());
        draw(cx);
        click(cx, "thread.unarchive-codex/old");
        view.read_with(cx, |root, _| {
            assert_eq!(root.selected_key(), Some(archive_rows[0].clone()));
            let sections = root.sidebar_sections();
            assert!(sections.iter().any(|(name, _, keys)| name.starts_with("workspace:1/")
                && keys.contains(&archive_rows[1])));
            assert_eq!(sections.last().unwrap().2, archive_rows[..1]);
        });
        assert!(cx.debug_bounds("section-count-archive-1").is_some());
        let new = cx.debug_bounds("thread-codex/new").unwrap().center();
        cx.simulate_mouse_move(new, None, gpui::Modifiers::default());
        draw(cx);
        click(cx, "thread.delete-codex/new");
        assert!(cx.debug_bounds("section-count-archive-0").is_none());
        assert!(view.read_with(cx, |root, _| !root.visible_sidebar_keys().contains(&archive_rows[0])));

        let mut restarted = RootView::with_sessions(Vec::new());
        restarted.term_base = Some(home.clone());
        restarted.load_workspaces(&home);
        assert!(restarted.section_open(ARCHIVE_SECTION));
        restarted.toggle_sidebar_section(ARCHIVE_SECTION).unwrap();
        restarted.load_workspaces(&home);
        assert!(!restarted.section_open(ARCHIVE_SECTION));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn archive_palette_command_scrolls_and_search_reveals_the_selected_thread(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut sessions: Vec<_> = (0..40).map(|index| {
                session(&format!("row-{index:02}"), &format!("Row {index}"), TurnStatus::Completed)
            }).collect();
            sessions.push(session("archived", "Archived target", TurnStatus::Completed));
            let mut root = RootView::with_sessions(sessions);
            root.sidebar.store.archive(ThreadKey("codex/archived".into()), 1);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let inside_sidebar = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let item = cx.debug_bounds(selector).unwrap();
            let viewport = view.read_with(cx, |root, _| root.sidebar_scroll.bounds());
            item.top() >= viewport.top() && item.bottom() <= viewport.bottom()
        };
        draw(cx);
        assert!(!inside_sidebar(cx, "section-archive"));

        view.update(cx, |root, cx| {
            root.dispatch("palette.open").unwrap();
            root.type_text("アーカイブを開く");
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.handle_key("enter").unwrap();
            cx.notify();
        });
        draw(cx);
        assert!(inside_sidebar(cx, "section-archive"));
        assert!(inside_sidebar(cx, "thread-codex/archived"));

        view.update(cx, |root, cx| {
            assert!(root.section_open(ARCHIVE_SECTION));
            root.toggle_sidebar_section(ARCHIVE_SECTION).unwrap();
            root.sidebar_scroll.set_offset(gpui::point(px(0.), px(0.)));
            root.dispatch("palette.searchThreads").unwrap();
            root.type_text("Archived target");
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.handle_key("enter").unwrap();
            assert_eq!(root.selected_key(), Some(ThreadKey("codex/archived".into())));
            cx.notify();
        });
        draw(cx);
        assert!(inside_sidebar(cx, "thread-codex/archived"));
    }

    #[test]
    fn saved_sidebar_folds_reopen_only_the_selected_threads_path() {
        let home = temp_home("sidebar-folds");
        let mut parent = session("parent", "Parent", TurnStatus::Running);
        parent.cwd = Some("/projects/main".into());
        let mut child = session("child", "Find this child", TurnStatus::Completed);
        child.cwd = parent.cwd.clone();
        child.parent = Some(parent.id.clone());
        let mut outside = session("outside", "Find this outside", TurnStatus::Completed);
        outside.cwd = Some("/tmp/hs-flow".into());
        let parent_key = ThreadKey::of(&parent);
        let child_key = ThreadKey::of(&child);
        let outside_key = ThreadKey::of(&outside);
        let sessions = vec![parent, child, outside];
        let mut root = RootView::with_sessions(sessions.clone());
        root.term_base = Some(home.clone());
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            name: "Main".into(),
            folder: "/projects/main".into(),
            ..Default::default()
        });
        root.workspaces.all_collapsed = true;
        root.workspaces.collapsed.insert(1);
        let folder = sidebar_folder_group(&root, "hs-flow");
        let done = format!("{folder}/settled");
        for section in ["workspace:1/working", "workspace:1/settled", &folder, &done] {
            root.toggle_sidebar_section(section).unwrap();
        }

        let mut restarted = RootView::with_sessions(sessions);
        restarted.term_base = Some(home.clone());
        restarted.load_workspaces(&home);
        assert_eq!(restarted.workspaces, root.workspaces);
        assert!(restarted.visible_sidebar_keys().is_empty());
        restarted.dispatch("palette.searchThreads").unwrap();
        restarted.type_text("Find this child");
        complete_palette_fixture(&mut restarted);
        restarted.handle_key("enter").unwrap();
        assert_eq!(restarted.selected_key(), Some(child_key.clone()));
        assert_eq!(restarted.visible_sidebar_keys(), [parent_key, child_key]);
        assert!(!restarted.section_open("workspace:1/settled"));
        assert!(!restarted.section_open(&folder));
        assert!(!restarted.section_open(&done));

        restarted.select_key(&outside_key);
        assert!(restarted.visible_sidebar_keys().contains(&outside_key));
        assert_eq!(
            hisyocode_core::workspaces::Workspaces::load(&home).unwrap(),
            restarted.workspaces,
        );
        assert_eq!(restarted.workspaces.collapsed_sections, BTreeSet::from(["workspace:1/settled".into()]));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn subagent_tab_selects_child_threads_and_expands_provider_reports(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::subagents::{Report, Status};
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut parent = session("parent", "Parent", TurnStatus::Completed);
            let mut child = session("child", "Child", TurnStatus::Running);
            child.parent = Some(parent.id.clone());
            parent.turns[0].items.push(TurnItem::ProviderSubagent(Report {
                id: "provider-id".into(), title: Some("Provider task".into()),
                status: Status::Completed, summary: "Review done".into(),
                started_at: Some(1000), updated_at: 5000,
            }));
            let mut root = RootView::with_sessions(vec![parent, child]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Subagents);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(size(px(1200.), px(720.)));
        draw(cx);
        assert!(cx.debug_bounds("provider-child-summary-0").is_none());
        let report = cx.debug_bounds("provider-child-0").unwrap().center();
        cx.simulate_click(report, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("provider-child-summary-0").is_some());
        let child = cx.debug_bounds("child-thread-0").unwrap().center();
        cx.simulate_click(child, gpui::Modifiers::default());
        assert_eq!(view.read_with(cx, |root, _| root.list.selected_session().unwrap().id.0.clone()), "child");
    }

    fn sidebar_folder_group(root: &RootView, label: &str) -> String {
        root.sidebar_sections().into_iter().find(|(id, name, _)| {
            id.starts_with("folder:") && !id.contains('/') && name == label
        }).unwrap().0
    }

    #[test]
    fn sidebar_nests_statuses_in_workspaces_and_folders() {
        use hisyocode_core::workspaces::Workspace;
        let input = [
            ("running", "/projects/main", TurnStatus::Running),
            ("waiting", "/projects/main/sub", TurnStatus::WaitingApproval),
            ("done", "/projects/docs", TurnStatus::Completed),
            ("other", "/tmp/hs-flow", TurnStatus::Completed),
            ("other-running", "/tmp/hs-flow", TurnStatus::Running),
            ("outside-prefix", "/projects/mainland", TurnStatus::Completed),
            ("same-name", "/work/hs-flow", TurnStatus::Completed),
        ];
        let mut root = RootView::with_sessions(input.into_iter().map(|(id, cwd, status)| {
            let mut row = session(id, id, status);
            row.cwd = Some(cwd.into());
            row
        }).collect());
        root.workspaces.put(Workspace { name: "Main".into(), folder: "/projects/main".into(), ..Default::default() });
        root.workspaces.put(Workspace { name: "Docs".into(), folder: "/projects/docs".into(), ..Default::default() });
        let check = |root: &RootView, bucket: &str, ids: &[&str]| {
            let sections = root.sidebar_sections();
            let (_, _, keys) = sections.iter().find(|(id, _, _)| id == bucket).unwrap();
            assert_eq!(keys.iter().map(|key| key.0.rsplit('/').next().unwrap()).collect::<Vec<_>>(), ids);
        };
        check(&root, "workspace:1/working", &["running"]);
        check(&root, "workspace:1/active", &["waiting"]);
        check(&root, "workspace:2/settled", &["done"]);
        let sections = root.sidebar_sections();
        assert_eq!(sections.iter().find(|(id, _, _)| id == "workspace:2/settled").unwrap().1, "返答あり");
        let folders: Vec<_> = sections.iter().filter(|(id, name, keys)| {
            workspaces::sidebar_group(id) == Some(id.as_str()) && name == "hs-flow" && keys.is_empty()
        }).collect();
        assert_eq!(folders.len(), 2);
        check(&root, &format!("{}/working", folders[0].0), &["other-running"]);
        check(&root, &format!("{}/settled", folders[0].0), &["other"]);
        check(&root, &format!("{}/settled", folders[1].0), &["same-name"]);
        check(&root, &format!("{}/settled", sidebar_folder_group(&root, "mainland")), &["outside-prefix"]);
        let (archive, before_archive) = sections.split_last().unwrap();
        assert_eq!(archive.0, ARCHIVE_SECTION);
        assert_eq!(before_archive.last().unwrap().0, DONE_SECTION);
        assert!(before_archive[..before_archive.len() - 1].iter().all(|(id, _, _)| workspaces::sidebar_group(id).is_some()));
        root.workspaces.collapsed.insert(1);
        assert_eq!(root.visible_sidebar_keys().len(), 5);
        root.workspaces.grouped = Some(false);
        check(&root, &format!("{}/working", sidebar_folder_group(&root, "main")), &["running"]);
        check(&root, &format!("{}/active", sidebar_folder_group(&root, "sub")), &["waiting"]);
        assert_eq!(root.visible_sidebar_keys().len(), 7);
    }

    #[gpui::test]
    fn sidebar_child_uses_the_thread_row_at_one_more_indent(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut parent = session("parent", "Parent", TurnStatus::Completed);
            parent.cwd = Some("/tmp/hs-flow".into());
            let mut child = session("child", "Child", TurnStatus::WaitingApproval);
            child.cwd = parent.cwd.clone();
            child.parent = Some(parent.id.clone());
            let mut root = RootView::with_sessions(vec![parent, child]);
            root.focus = Focus::List;
            root.select_key(&ThreadKey("codex/parent".into()));
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        let group = cx.debug_bounds("section-folder:local:native:%2Ftmp%2Fhs-flow").unwrap();
        let status = "section-folder:local:native:%2Ftmp%2Fhs-flow/active";
        let subheading = cx.debug_bounds(status).unwrap();
        let parent = cx.debug_bounds("thread-codex/parent").unwrap();
        let child = cx.debug_bounds("thread-codex/child").unwrap();
        let guide = cx.debug_bounds("thread-guide-codex/child").unwrap();
        assert!(group.left() < subheading.left());
        assert_eq!(subheading.left(), parent.left());
        assert_eq!(child.left() - parent.left(), crate::theme::SP_3);
        assert_eq!(child.right(), parent.right());
        assert_eq!(child.size.height, parent.size.height);
        assert!(parent.left() < guide.left() && guide.right() < child.left());
        assert!(cx.debug_bounds("thread-guide-codex/parent").is_none());
        cx.simulate_keystrokes("down");
        draw(cx);
        assert_eq!(view.read_with(cx, |root, _| root.selected_key()), Some(ThreadKey("codex/child".into())));
        assert_eq!(cx.debug_bounds("thread-codex/child"), Some(child));
        assert_eq!(cx.debug_bounds("thread-codex/parent"), Some(parent));

        let group = cx.debug_bounds("section-folder:local:native:%2Ftmp%2Fhs-flow").unwrap();
        cx.simulate_mouse_move(group.center(), None, gpui::Modifiers::default());
        cx.simulate_click(group.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.visible_sidebar_keys().is_empty()));
        assert!(cx.debug_bounds("section-attention-folder:local:native:%2Ftmp%2Fhs-flow").is_some());
    }

    #[gpui::test]
    fn sidebar_folder_remove_confirms_cancels_persists_and_undoes(cx: &mut gpui::TestAppContext) {
        let home = temp_home("sidebar-folder-remove");
        let group = "folder:local:native:%2Ftmp%2Fhs-flow";
        let heading = "section-folder:local:native:%2Ftmp%2Fhs-flow";
        let parent_key = ThreadKey("codex/parent".into());
        let child_key = ThreadKey("codex/child".into());
        let other_key = ThreadKey("codex/other".into());
        let mut parent = session("parent", "Parent", TurnStatus::Completed);
        parent.cwd = Some("/tmp/hs-flow".into());
        let mut child = session("child", "Child", TurnStatus::WaitingApproval);
        child.cwd = parent.cwd.clone();
        child.parent = Some(parent.id.clone());
        let mut other = session("other", "Other", TurnStatus::Completed);
        other.cwd = Some("/work/hs-flow".into());
        let sessions = vec![parent, child, other];
        let load = || {
            let mut root = RootView::with_sessions(sessions.clone());
            root.sidebar = Sidebar::load_from(home.clone());
            root
        };
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = load();
            root.workspaces.collapsed_sections.insert(group.into());
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let position = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}")).center();
            cx.simulate_mouse_move(position, None, gpui::Modifiers::default());
            cx.simulate_click(position, gpui::Modifiers::default());
            draw(cx);
        };
        let open_confirm = |cx: &mut gpui::VisualTestContext| {
            let header = cx.debug_bounds(heading).unwrap().center();
            cx.simulate_mouse_move(header, None, gpui::Modifiers::default());
            draw(cx);
            click(cx, "folder-actions-folder:local:native:%2Ftmp%2Fhs-flow");
            click(cx, "folder-remove");
            view.read_with(cx, |root, _| {
                let pending = root.pending_confirm.as_ref().unwrap();
                assert!(pending.detail.contains("「hs-flow」のスレッド 2 件"));
            });
        };
        let has_group = |root: &RootView| root.sidebar_sections().iter().any(|(id, _, _)| id == group);
        let deleted = |root: &RootView, key: &ThreadKey| threads::is_deleted(root.sidebar.store.threads.get(key));

        draw(cx);
        open_confirm(cx);
        click(cx, "confirm-no");
        view.read_with(cx, |root, _| {
            assert!(root.pending_confirm.is_none());
            assert!(has_group(root));
            assert!(!deleted(root, &parent_key) && !deleted(root, &child_key));
        });

        open_confirm(cx);
        click(cx, "confirm-yes");
        view.read_with(cx, |root, _| {
            assert!(root.pending_confirm.is_none());
            assert!(!has_group(root));
            assert!(deleted(root, &parent_key) && deleted(root, &child_key));
            assert_eq!(root.visible_sidebar_keys().as_slice(), std::slice::from_ref(&other_key));
        });
        let reloaded = load();
        assert!(!has_group(&reloaded));
        assert!(deleted(&reloaded, &parent_key) && deleted(&reloaded, &child_key));
        assert_eq!(reloaded.visible_sidebar_keys(), [other_key]);

        view.update(cx, |root, cx| {
            root.dispatch("thread.undo").unwrap();
            assert!(has_group(root));
            assert!(!deleted(root, &parent_key) && !deleted(root, &child_key));
            root.select_key(&parent_key);
            root.dispatch("palette.open").unwrap();
            root.type_text("フォルダを一覧から消す");
            complete_palette_fixture(root);
            assert_eq!(root.palette.selected_item().unwrap().id, "folder.remove");
            root.handle_key("enter").unwrap();
            assert_eq!(root.pending_confirm.as_ref().unwrap().command, "folder.remove");
            root.handle_key("escape").unwrap();
            cx.notify();
        });
        assert!(has_group(&load()));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn workspace_sidebar_keeps_empty_workspaces_until_removed(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut running = session("running", "Running", TurnStatus::Running);
            running.cwd = Some("/projects/main".into());
            let mut child = session("child", "Child", TurnStatus::Completed);
            child.cwd = running.cwd.clone();
            child.parent = Some(running.id.clone());
            let mut waiting = session("waiting", "Waiting", TurnStatus::WaitingApproval);
            waiting.cwd = running.cwd.clone();
            let mut root = RootView::with_sessions(vec![running, child, waiting]);
            for (name, folder) in [("Main", "/projects/main"), ("Empty", "/projects/empty")] {
                root.workspaces.put(hisyocode_core::workspaces::Workspace {
                    name: name.into(), folder: folder.into(), ..Default::default()
                });
            }
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        for section in [
            "section-workspace:1", "section-workspace:1/working", "section-workspace:1/active",
            "section-workspace:2",
        ] {
            assert!(cx.debug_bounds(section).is_some(), "{section}");
        }
        // 空のワークスペースは見出しと件数 0 だけ出し、「スレッドなし」は置かない。
        for section in [
            "section-workspace:2/empty",
            "section-workspace:1/settled", "section-workspace:1/empty", "section-workspace:2/working",
            "section-workspace:2/active", "section-workspace:2/settled",
        ] {
            assert!(cx.debug_bounds(section).is_none(), "{section}");
        }
        view.read_with(cx, |root, _| {
            let sections = root.sidebar_sections();
            let (archive, before_archive) = sections.split_last().unwrap();
            assert_eq!(archive.0, ARCHIVE_SECTION);
            assert_eq!(before_archive.last().unwrap().0, DONE_SECTION);
            assert!(before_archive[..before_archive.len() - 1].iter().all(|(id, _, _)| id.starts_with("workspace:")));
        });

        let heading = cx.debug_bounds("section-workspace:2").unwrap().center();
        cx.simulate_mouse_move(heading, None, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let menu = cx.debug_bounds("workspace-edit-2").unwrap().center();
        cx.simulate_mouse_move(menu, None, gpui::Modifiers::default());
        cx.simulate_click(menu, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let remove = cx.debug_bounds("workspace-remove").unwrap().center();
        cx.simulate_click(remove, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            assert!(root.workspaces.get(2).is_none());
            assert!(root.workspaces.get(1).is_some());
            assert!(root.sidebar_sections().iter().all(|(id, _, _)| id != "workspace:2"));
        });
    }

    #[gpui::test]
    fn workspace_grouping_toggle_in_general_and_palette_updates_sidebar(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Main".into(), folder: "/projects/main".into(), ..Default::default()
            });
            root.settings.open = true;
            root
        });
        cx.simulate_resize(size(px(960.), px(1200.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        let toggle = cx.debug_bounds("workspace.toggleGrouping").unwrap();
        assert!(cx.debug_bounds("settings-row-workspace.toggleGrouping").is_some());
        let has_group = |root: &RootView| root.sidebar_sections().iter().any(|(id, _, _)| id == "workspace:1");
        assert!(view.read_with(cx, |root, _| has_group(root)));
        cx.simulate_click(toggle.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(!view.read_with(cx, |root, _| root.workspace_grouped()));
        assert!(!view.read_with(cx, |root, _| has_group(root)));

        view.update(cx, |root, cx| {
            root.dispatch("palette.open").unwrap();
            root.type_text("ワークスペースでまとめる");
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert_eq!(root.palette.selected_item().unwrap().id, "workspace.toggleGrouping");
            root.handle_key("enter").unwrap();
            cx.notify();
        });
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.workspace_grouped()));
        assert!(cx.debug_bounds("section-workspace:1").is_some());
    }

    #[test]
    fn sidebar_children_collapse_per_parent_and_open_for_attention() {
        let parent = session("parent", "親", TurnStatus::Completed);
        let other = session("other", "別の親", TurnStatus::Running);
        let mut first = session("agent-one", "自分の名前", TurnStatus::Completed);
        first.agent = AgentKind::Claude;
        first.parent = Some(parent.id.clone());
        let mut second = session("agent-two", "調査", TurnStatus::Running);
        second.agent = AgentKind::Claude;
        second.parent = Some(parent.id.clone());
        let mut approval = session("approval", "承認", TurnStatus::WaitingApproval);
        approval.parent = Some(other.id.clone());
        let parent_key = ThreadKey::of(&parent);
        let other_key = ThreadKey::of(&other);
        let mut root = RootView::with_sessions(vec![parent, other, first, second, approval]);
        for mode in [ListMode::Status, ListMode::Project] {
            root.list_mode = mode;
            let index = root.compute_sidebar_index();
            let (sections, parents, children) = index.layout;
            let statuses = index.statuses;
            assert_eq!(parents.len(), 3);
            let top: Vec<_> = sections.iter().flat_map(|(_, _, keys)| keys)
                .filter(|key| !parents.contains_key(*key)).collect();
            assert_eq!(top, vec![&other_key, &parent_key]);
            assert_eq!(root.tree_row_status(&other_key, &children).text(), "要対応 · 承認 1");
            if mode == ListMode::Status {
                let attention = &sections.iter().find(|(_, label, _)| label == "要対応").unwrap().2;
                assert_eq!(attention.iter().filter(|key| !parents.contains_key(*key)).collect::<Vec<_>>(), vec![&other_key]);
                assert!(sections.iter().find(|(_, label, _)| label == "実行中").unwrap().2.contains(&parent_key));
            }
            let mut rows = Vec::new();
            root.sidebar_rows(parent_key.clone(), 0, 0, &children, &statuses, &mut rows);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].3, 2);
            assert_eq!(root.tree_row_status(&parent_key, &children), RowStatus::Running);
            root.sidebar_rows(other_key.clone(), 0, 0, &children, &statuses, &mut rows);
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[2].2, 1);

            rows.clear();
            root.open_children.insert(parent_key.clone(), true);
            root.open_children.insert(other_key.clone(), false);
            root.sidebar_rows(parent_key.clone(), 0, 0, &children, &statuses, &mut rows);
            root.sidebar_rows(other_key.clone(), 0, 0, &children, &statuses, &mut rows);
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[1].2, 1);
            assert_eq!(session_list::display_title(root.sidebar_session(&rows[2].1).unwrap()), "自分の名前");
            assert!(!rows[3].4);
            root.open_children.clear();
        }
    }

    fn start_waiting_child() -> (LivePanel, ThreadId) {
        let mut live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("native-child"));
        live.cwd = "/tmp/example".into();
        let child = live.start().unwrap();
        live.pending.push((child.clone(), ApprovalRequest {
            id: "child-call".into(),
            turn_id: "turn".into(),
            item_id: None,
            kind: ApprovalKind::Command {
                command: format!("ls {}", "/長いパス\n".repeat(50)),
                cwd: "/tmp/example".into(),
            },
            detail: None, reason: None, diff: None,
        }));
        (live, child)
    }

    #[test]
    fn plan_mode_in_approval_dock_changes_only_after_acceptance() {
        use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript};

        for (action, desktop_services, planning) in [("deny", false, true), ("allow", false, false), ("always", true, false)] {
            let home = tempfile::tempdir().unwrap();
            let mut script = FakeScript::new("native-plan");
            script.rules.push(FakeRule {
                text: "plan".into(),
                events: vec![AgentEvent::Approval { request: ApprovalRequest {
                    id: "exit-plan".into(), turn_id: "plan".into(), item_id: None,
                    kind: ApprovalKind::Other { summary: "ExitPlanMode".into() },
                    detail: Some("# 計画".into()), reason: None, diff: None,
                } }],
            });
            let mut live = LivePanel::fake(script);
            live.cwd = home.path().display().to_string();
            let (ready, approval) = std::sync::mpsc::channel();
            live.supervisor_handle().unwrap().subscribe(Arc::new(move |event| {
                if matches!(event.event, AgentEvent::Approval { .. }) {
                    let _ = ready.send(());
                }
            }));
            let id = live.start().unwrap();
            live.send_to(&id, "plan").unwrap();
            approval.recv_timeout(Duration::from_secs(5)).unwrap();
            live.refresh();
            let row = session(&id.0, "計画", TurnStatus::WaitingApproval);
            let key = ThreadKey::of(&row);
            let other = session("another-plan", "別の計画", TurnStatus::Completed);
            let other_key = ThreadKey::of(&other);
            let mut root = RootView::with_sessions(vec![row, other]);
            root.live = live;
            root.term_base = Some(home.path().into());
            root.select_key(&key);
            root.set_thread_plan_mode(&key, true).unwrap();
            root.set_thread_plan_mode(&other_key, true).unwrap();
            root.desktop_services = desktop_services;
            root.decide_current_approval(action).unwrap();
            if desktop_services {
                assert!(root.plan_mode());
                // The RPC may finish after the user has selected another thread.
                root.select_key(&other_key);
                let (_, answer) = root.local_jobs.pop().unwrap();
                answer().unwrap()(&mut root).unwrap();
            }
            assert_eq!(root.thread_turn_options(&key).plan_mode, Some(planning));
            assert_eq!(root.thread_turn_options(&other_key).plan_mode, Some(true));
            assert_eq!(hisyocode_core::plan_doc::load(home.path(), &key).unwrap().unwrap().planning, planning);
        }
    }

    #[test]
    fn remote_plan_approval_dock_persists_work_mode() {
        use std::io::{BufRead, BufReader, Read, Write};
        let home = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (live, id) = start_waiting_child();
        let mut request = live.pending[0].1.clone();
        request.kind = ApprovalKind::Other { summary: "ExitPlanMode".into() };
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(home.path().into());
        root.set_remotes(vec![hisyocode_core::links::Remote {
            id: "peer".into(), name: "Peer".into(), origin, token: String::new(),
        }]);
        root.remotes[0].panel.threads = live.threads.clone();
        root.remotes[0].panel.pending.push((id.clone(), request));
        root.select_remote("peer".into(), id.clone());
        let key = root.displayed_key().unwrap();
        root.set_thread_plan_mode(&key, true).unwrap();
        root.decide_current_approval("always").unwrap();
        assert!(root.plan_mode());

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" { break; }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = Some(value.trim().parse().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            let response = r#"{"id":"1","body":null}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
            assert_eq!(request.method, "agent.approve");
            assert_eq!(request.body["threadId"], id.0);
            assert_eq!(request.body["decision"], "accept_for_session");
        });
        let (_, answer) = root.local_jobs.pop().unwrap();
        answer().unwrap()(&mut root).unwrap();
        server.join().unwrap();
        assert!(!root.plan_mode());
        assert_eq!(root.thread_turn_options(&key).plan_mode, Some(false));
        assert!(!hisyocode_core::plan_doc::load(home.path(), &key).unwrap().unwrap().planning);
    }

    #[test]
    fn approval_is_only_shown_for_the_requesting_child() {
        let (live, id) = start_waiting_child();
        let parent = session("h-parent", "親", TurnStatus::Completed);
        let mut child = session(&id.0, "子", TurnStatus::WaitingApproval);
        child.parent = Some(parent.id.clone());
        let mut root = RootView::with_sessions(vec![parent, child]);
        root.live = live;
        root.list.select(0);
        assert!(!root.has_open_approval());
        root.list.select(1);
        assert!(root.has_open_approval());
        assert_eq!(root.local_approvals().next().unwrap().0, id);
    }

    #[gpui::test]
    fn sidebar_status_fits_its_slot_at_minimum_width(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut row = session("narrow", "長いタイトル".repeat(80).as_str(), TurnStatus::WaitingApproval);
            row.cwd = Some("/work/long-project-name-for-the-sidebar".into());
            row.pending_approvals = (0..120).map(|index| hisyocode_core::session::ApprovalRequest {
                kind: hisyocode_core::session::ApprovalKind::Command,
                detail: "長い承認の理由".repeat(40),
                requested_at: None,
                call_id: index.to_string(),
            }).collect();
            let key = ThreadKey::of(&row);
            let mut finished = session("finished", "ファイルと差分を確認", TurnStatus::Completed);
            finished.cwd = row.cwd.clone();
            finished.model.model = Some("default-model".into());
            let mut root = RootView::with_sessions(vec![row, finished]);
            root.refresh.frame.defaults.providers.insert("codex".into(), hisyocode_core::defaults::ProviderDefaults {
                model: Some("default-model".into()), ..Default::default()
            });
            root.mark_thread_unread(&ThreadKey("codex/finished".into()), true);
            root.sidebar.store.pin(key, 1);
            root.fill.sidebar.width = 180;
            root
        });
        cx.simulate_resize(size(px(720.), px(480.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("thread-codex/narrow").unwrap();
        let slot = cx.debug_bounds("status-badge").unwrap();
        let label = cx.debug_bounds("status-label").unwrap();
        let title = cx.debug_bounds("thread-title-codex/narrow").unwrap();
        let logo = cx.debug_bounds("thread-provider-logo-codex/narrow").unwrap();
        let subtitle = cx.debug_bounds("thread-subtitle-codex/narrow").unwrap();
        let finished = cx.debug_bounds("thread-codex/finished").unwrap();
        let finished_title = cx.debug_bounds("thread-title-codex/finished").unwrap();
        let finished_logo = cx.debug_bounds("thread-provider-logo-codex/finished").unwrap();
        assert!(slot.right() < row.right());
        assert!(label.right() <= slot.right() && label.left() >= slot.left());
        assert!(title.right() <= slot.left());
        assert_eq!(logo.center().y, title.center().y);
        assert_eq!(logo.left(), finished_logo.left());
        assert_eq!(title.left(), finished_title.left());
        assert_eq!(subtitle.left(), title.left());
        assert!(subtitle.top() >= title.bottom());
        assert!(row.size.height > finished.size.height);
        assert!(cx.debug_bounds("thread-completed-codex/finished").is_some());
        assert!(cx.debug_bounds("thread-unread-codex/finished").is_some());
        assert!(cx.debug_bounds("thread-subtitle-codex/finished").is_none());
    }

    #[gpui::test]
    fn approval_buttons_are_between_transcript_and_composer(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let (live, id) = start_waiting_child();
            let mut row = session(&id.0, "承認", TurnStatus::WaitingApproval);
            row.turns[0].items.push(TurnItem::AssistantMessage { text: "確認する文章。\n".repeat(120) });
            let mut root = RootView::with_sessions(vec![row]);
            root.live = live;
            root.list.select(0);
            root
        });
        for (width, height) in [(960., 720.), (1600., 1000.)] {
            cx.simulate_resize(size(px(width), px(height)));
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let transcript = cx.debug_bounds("detail").unwrap();
            let dock = cx.debug_bounds("approval-dock").unwrap();
            let composer = cx.debug_bounds("composer").unwrap();
            assert!(transcript.bottom() <= dock.top(), "{transcript:?} {dock:?}");
            assert!(dock.bottom() <= composer.top());
            assert_eq!(dock.left(), composer.left());
            assert_eq!(dock.size.width, composer.size.width);
            for id in ["approval-allow", "approval-always", "approval-deny"] {
                let button = cx.debug_bounds(id).unwrap();
                assert!(button.top() >= dock.top() && button.bottom() <= dock.bottom(), "{id}");
                assert!(button.left() >= dock.left() && button.right() <= dock.right(), "{id}");
            }
        }
    }

    #[test]
    fn owned_delegated_children_keep_their_app_parent_after_reload() {
        use hisyocode_core::agent::{AgentEvent, ThreadEvent};
        use hisyocode_core::event_replay::{self, ThreadMeta};

        let home = temp_home("owned-children");
        for (id, parent, native) in [
            ("h-parent", None, "parent-native"),
            ("h-child", Some("h-parent"), "child-native"),
        ] {
            event_replay::persist(&home, &ThreadEvent {
                thread_id: ThreadId(id.into()),
                seq: 1,
                at_ms: 1,
                event: AgentEvent::Started { native_session_id: native.into(), model: "demo".into() },
            }, None).unwrap();
            event_replay::save_meta(&home, &ThreadMeta {
                side_session: false,
                account_profile: None,
                thread_id: id.into(), parent: parent.map(str::to_owned), agent: "codex".into(),
                native_session_id: Some(native.into()), cwd: None, location: None, title: None, model: None,
            }).unwrap();
        }
        let mut root = RootView::with_sessions(session_list::load_owned(&home, None).sessions);
        let parent = ThreadKey("codex/h-parent".into());
        let child = ThreadKey("codex/h-child".into());
        let (_, parents, children) = root.sidebar_layout();
        assert_eq!(parents[&child], parent);
        assert_eq!(children[&parent], [child.clone()]);
        assert_eq!(root.visible_sidebar_keys(), [parent.clone()]);
        root.select_key(&child);
        assert_eq!(root.visible_sidebar_keys(), [parent, child]);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn child_worktree_header_shows_missing_path_without_delete(cx: &mut gpui::TestAppContext) {
        let unique = temp_home("child-worktree");
        let path = hisyocode_core::sys::home_dir().join(".hisyocode").join("worktrees")
            .join(unique.file_name().unwrap()).join("child");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut child = session("h-child", "子の作業", TurnStatus::Completed);
            child.parent = Some(hisyocode_core::session::SessionId("h-parent".into()));
            child.cwd = Some(path.clone());
            let mut inherited = child.clone();
            inherited.id.0 = "h-inherited".into();
            inherited.parent = Some(child.id.clone());
            let mut root = RootView::with_sessions(vec![child, inherited]);
            root.fill.prefs.thread_info.visible = false;
            root.list.select(0);
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let button = cx.debug_bounds("child-worktree").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            let pending = root.pending_confirm.as_ref().unwrap();
            assert_eq!(pending.detail, format!("{}\nフォルダが見つかりません", path.display()));
            assert!(root.pending_child_worktree.is_none());
        });
        assert!(cx.debug_bounds("confirm-yes").is_none());
        let close = cx.debug_bounds("confirm-no").unwrap().center();
        cx.simulate_click(close, gpui::Modifiers::default());
        view.update(cx, |root, _| {
            assert!(root.pending_confirm.is_none());
            root.select_key(&ThreadKey("codex/h-inherited".into()));
            let selected = root.transcript_session().unwrap();
            assert_eq!(selected.id.0, "h-inherited");
            assert!(root.child_worktree_project(selected).is_none());
        });
    }

    pub(super) fn temp_home(name: &str) -> std::path::PathBuf {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("hisyocode-{name}-{}-{suffix}", std::process::id()))
    }

    fn complete_palette_fixture(root: &mut RootView) {
        let mut items = crate::palette::collect_with(
            &root.palette.query, &root.list.sessions, root.sidebar.now_ms, Some(&root.sidebar.store), |_| None,
        );
        if root.palette.threads_only {
            items.retain(|item| item.thread_key.is_some());
        }
        assert!(root.palette.apply(root.palette.generation, items));
    }

    #[test]
    fn palette_and_sidebar_and_keys() {
        let mut root = RootView::with_sessions(vec![
            session("s", "fix typo", TurnStatus::Completed),
            session("r", "running", TurnStatus::Running),
        ]);
        root.sidebar.now_ms = 1_000;
        root.handle_key("ctrl-k").unwrap();
        assert!(root.palette.open);
        root.type_text("ピン");
        complete_palette_fixture(&mut root);
        assert_eq!(root.palette.items[0].id, "thread.pin");
        // no selection yet
        assert_eq!(root.dispatch("confirm"), Err("未選択".into()));
        root.list.select(0);
        root.handle_key("ctrl-k").unwrap();
        root.type_text("ピン");
        complete_palette_fixture(&mut root);
        root.handle_key("enter").unwrap();
        let key = ThreadKey::of(&root.list.sessions[0]);
        assert_eq!(root.sidebar.sections(&root.list.sessions).pinned, vec![key.clone()]);
        assert!(!root.palette.open);

        root.handle_key("ctrl-shift-s").unwrap();
        assert_eq!(root.sidebar.sections(&root.list.sessions).settled, vec![key.clone()]);
        root.handle_key("ctrl-z").unwrap();
        assert_eq!(root.sidebar.sections(&root.list.sessions).pinned, vec![key.clone()]);

        root.handle_key("down").unwrap();
        assert_eq!(root.list.selected, Some(1));
        root.handle_key("tab").unwrap();
        assert_eq!(root.focus, Focus::Composer);
    }

    #[test]
    fn sidebar_filter_hides_rows_and_inline_rename_commits() {
        let mut root = RootView::with_sessions(vec![
            session("a", "first", TurnStatus::Completed),
            session("b", "second", TurnStatus::Completed),
        ]);
        root.list.select(0);
        assert_eq!(root.visible_sidebar_keys().len(), 2);
        root.sidebar_filter.text = "second".into();
        let shown = root.visible_sidebar_keys();
        assert_eq!(shown.len(), 1);
        root.clear_sidebar_filter();
        assert_eq!(root.visible_sidebar_keys().len(), 2);
        let unread_key = ThreadKey::of(&root.list.sessions[1]);
        root.mark_thread_unread(&unread_key, true);
        root.sidebar_filter.unread_only = true;
        assert_eq!(root.visible_sidebar_keys(), [unread_key.clone()]);
        root.sidebar_filter.unread_only = false;
        root.begin_thread_rename().unwrap();
        assert_eq!(root.focus, Focus::ThreadRename);
        root.thread_rename.as_mut().unwrap().text = "renamed".into();
        root.commit_thread_rename().unwrap();
        assert_eq!(root.focus, Focus::List);
        let key = root.selected_key().unwrap();
        assert_eq!(root.sidebar.store.threads[&key].title.as_deref(), Some("renamed"));
    }

    #[test]
    fn rename_focus_returns_to_list_when_another_thread_opens() {
        let mut root = RootView::with_sessions(vec![
            session("a", "first", TurnStatus::Completed),
            session("b", "second", TurnStatus::Completed),
        ]);
        root.list.select(0);
        root.begin_thread_rename().unwrap();
        assert_eq!(root.focus, Focus::ThreadRename);
        let other = root.visible_sidebar_keys().into_iter().find(|key| Some(key) != root.selected_key().as_ref()).unwrap();
        root.select_key(&other);
        assert!(root.thread_rename.is_none());
        assert_eq!(root.focus, Focus::List);
    }

    #[test]
    fn dragging_a_thread_reorders_it_and_switches_to_manual() {
        let mut root = RootView::with_sessions(vec![
            session("a", "first", TurnStatus::Completed),
            session("b", "second", TurnStatus::Completed),
            session("c", "third", TurnStatus::Completed),
        ]);
        root.fill.sidebar.sort = hisyocode_core::sidebar_layout::ThreadSort::Recent;
        root.sidebar.sort = hisyocode_core::sidebar_layout::ThreadSort::Recent;
        let sessions = root.list.sessions.clone();
        let before = root.sidebar.sections(&sessions).active;
        assert_eq!(before.len(), 3);
        let home = tempfile::tempdir().unwrap();
        root.term_base = Some(home.path().into());
        root.reorder_threads(&before[2], &before[0], false).unwrap();
        assert_eq!(root.fill.sidebar.sort, hisyocode_core::sidebar_layout::ThreadSort::Manual);
        let after = root.sidebar.sections(&sessions).active;
        assert_eq!(after, vec![before[2].clone(), before[0].clone(), before[1].clone()]);
    }

    #[test]
    fn thread_keys_jump_step_and_walk_history() {
        let mut root = RootView::with_sessions(vec![
            session("a", "first", TurnStatus::Completed),
            session("b", "second", TurnStatus::Completed),
            session("c", "third", TurnStatus::Completed),
        ]);
        root.list.select(0);
        let order = root.visible_sidebar_keys();
        root.handle_key("ctrl-3").unwrap();
        assert_eq!(root.displayed_key(), Some(order[2].clone()));
        root.handle_key("ctrl-]").unwrap();
        assert_eq!(root.displayed_key(), Some(order[0].clone()));
        root.handle_key("ctrl-[").unwrap();
        assert_eq!(root.displayed_key(), Some(order[2].clone()));
        root.handle_key("ctrl-2").unwrap();
        root.handle_key("ctrl-alt-[").unwrap();
        assert_eq!(root.displayed_key(), Some(order[2].clone()));
        root.handle_key("ctrl-alt-]").unwrap();
        assert_eq!(root.displayed_key(), Some(order[1].clone()));
    }

    #[test]
    fn approval_allow_reads_the_latest_supervisor_request() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = crate::live::LivePanel::fake(crate::live::tests::script());
        root.dispatch("thread.new").unwrap();
        root.new_thread.cwd = "/tmp/example".into();
        root.composer.set_draft("hello");
        root.dispatch("composer.send").unwrap();
        root.live.select_thread(0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while root.live.threads.first().and_then(|row| row.native_session_id.clone()).is_none() {
            root.live.refresh();
            assert!(std::time::Instant::now() < deadline, "thread never started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // 要求が来るまで待つ（ここだけ読み直す）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while root.live.pending.is_empty() {
            root.live.refresh();
            assert!(std::time::Instant::now() < deadline, "approval never arrived");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // 読み直し前の状態に戻す（承認の要求は来ているが、画面側の写しはまだ空）。
        root.live.pending.clear();
        assert!(!root.has_open_approval());
        root.dispatch("approval.allow").expect("allow from supervisor");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            root.live.refresh();
            if root.live.pending.is_empty() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "still pending: {:?}", root.live.pending);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn late_remote_send_preserves_the_new_selection_draft_and_attachments() {
        let mut root = RootView::with_sessions(vec![session("a", "A", TurnStatus::Completed), session("b", "B", TurnStatus::Completed)]);
        root.list.select(0);
        let sent_to = root.displayed_key();
        root.list.select(1);
        root.composer.set_draft("sent");
        root.finish_remote_composer(sent_to.clone(), "sent", &[], true).unwrap();
        assert_eq!(root.composer.draft, "sent");
        root.list.select(0);
        root.composer.attachments.push(Attachment { path: "later.png".into(), bytes: 1, is_dir: false });
        root.finish_remote_composer(sent_to, "sent", &[], true).unwrap();
        assert_eq!(root.composer.attachments.len(), 1);
        assert!(!root.new_thread.open);
    }

    #[test]
    fn answers_wait_for_every_question_and_can_retry_the_last_reply() {
        use hisyocode_core::agent::InputQuestion;
        let questions = ["a", "b"].map(|id| InputQuestion {
            id: id.into(), header: String::new(), question: id.into(), options: vec![], is_secret: false, is_other: false,
            multi_select: false,
        });
        let mut saved = BTreeMap::new();
        assert_eq!(collect_input_answer(&mut saved, &questions, vec!["one".into()]).unwrap(), None);
        for value in ["two", "retry"] {
            let replies = collect_input_answer(&mut saved, &questions, vec![value.into()]).unwrap().unwrap();
            assert_eq!(replies, [("a".into(), vec!["one".into()]), ("b".into(), vec![value.into()])].into());
        }
    }

    type RecordedAnswers = Arc<std::sync::Mutex<Vec<(String, BTreeMap<String, Vec<String>>)>>>;

    /// 起動するとすぐ質問を出し、回答を記録するだけのアダプタ。
    struct QuestionAdapter(RecordedAnswers, bool);
    struct QuestionLive(RecordedAnswers, std::sync::mpsc::Sender<hisyocode_core::agent::AgentEvent>);

    impl hisyocode_core::agent::Adapter for QuestionAdapter {
        fn id(&self) -> ProviderId { ProviderId("fake".into()) }
        fn capabilities(&self) -> hisyocode_core::agent::Capabilities { hisyocode_core::agent::Capabilities::all() }
        fn probe(&self) -> hisyocode_core::agent::Availability {
            hisyocode_core::agent::Availability::Ready { version: "test".into() }
        }
        fn start(
            &self, _: hisyocode_core::agent::StartParams, events: std::sync::mpsc::Sender<hisyocode_core::agent::AgentEvent>,
        ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError> {
            use hisyocode_core::agent::{AgentEvent, InputOption, InputQuestion};
            let option = |label: &str| InputOption { label: label.into(), description: format!("{label} の説明") };
            let questions = vec![
                InputQuestion { id: "0".into(), header: "形式".into(), question: "どの形式？".into(),
                    options: vec![option("要約"), option("詳細")], is_secret: self.1, is_other: true, multi_select: false },
                InputQuestion { id: "1".into(), header: "節".into(), question: "どの節を入れる？".into(),
                    options: vec![option("序論"), option("本論"), option("結論")], is_secret: false, is_other: true, multi_select: true },
            ];
            let _ = events.send(AgentEvent::Started { native_session_id: "native-question".into(), model: "m".into() });
            let _ = events.send(AgentEvent::Approval { request: ApprovalRequest {
                id: "ask".into(), turn_id: "turn".into(), item_id: None,
                kind: ApprovalKind::UserInput { prompt: "どの形式？\nどの節を入れる？".into(), questions },
                detail: None, reason: None, diff: None,
            } });
            Ok(Box::new(QuestionLive(self.0.clone(), events)))
        }
    }

    impl hisyocode_core::agent::Live for QuestionLive {
        fn native_session_id(&self) -> Option<String> { Some("native-question".into()) }
        fn send(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
        fn steer(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
        fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
        fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
        fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> {
            let _ = self.1.send(hisyocode_core::agent::AgentEvent::Exited { code: Some(0) });
            Ok(())
        }
        fn answer_input(
            &self, approval_id: &str, answers: &BTreeMap<String, Vec<String>>,
        ) -> Result<(), hisyocode_core::agent::AgentError> {
            self.0.lock().unwrap().push((approval_id.into(), answers.clone()));
            Ok(())
        }
    }

    #[gpui::test]
    fn question_options_answer_on_click_and_allow_several_choices(cx: &mut gpui::TestAppContext) {
        let recorded = RecordedAnswers::default();
        let adapter = QuestionAdapter(recorded.clone(), false);
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
            live.cwd = "/tmp/example".into();
            let id = live.start().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while live.pending.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                live.refresh();
            }
            assert_eq!(live.pending.len(), 1);
            let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
            root.live = live;
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            draw(cx);
        };
        cx.simulate_resize(size(px(1000.), px(900.)));
        draw(cx);
        assert!(cx.debug_bounds("question-option-2").is_none());
        click(cx, "question-option-1");
        assert!(recorded.lock().unwrap().is_empty());
        // 2 問目は複数選択。押しても送らず、選び直せる。
        for option in ["question-option-0", "question-option-1", "question-option-2", "question-option-1"] {
            click(cx, option);
        }
        assert!(recorded.lock().unwrap().is_empty());
        view.read_with(cx, |root, _| {
            assert_eq!(root.input_choices.values().next().map(|(_, chosen)| chosen.clone()), Some(BTreeSet::from([0, 2])));
        });
        click(cx, "approval-send");
        assert_eq!(*recorded.lock().unwrap(), vec![("ask".to_string(), BTreeMap::from([
            ("0".to_string(), vec!["詳細".to_string()]),
            ("1".to_string(), vec!["序論".to_string(), "結論".to_string()]),
        ]))]);
        view.read_with(cx, |root, _| assert!(root.input_choices.is_empty() && root.input_answers.is_empty()));
    }

    #[gpui::test]
    fn enter_answers_a_secret_question_without_sending_a_message(cx: &mut gpui::TestAppContext) {
        let adapter = QuestionAdapter(RecordedAnswers::default(), true);
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
            live.cwd = "/tmp/example".into();
            let id = live.start().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while live.pending.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                live.refresh();
            }
            let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
            root.live = live;
            root.list.select(0);
            root
        });
        view.update(cx, |root, _| {
            assert!(root.composer_secret());
            root.composer.set_draft("sk-secret-value");
            root.send_composer().unwrap();
            assert!(root.composer.history_is_empty());
        });
        view.read_with(cx, |root, _| {
            let saved = root.input_answers.values().next().expect("answer recorded");
            assert_eq!(saved.values().next(), Some(&vec!["sk-secret-value".to_string()]));
            assert!(root.composer.draft.is_empty());
        });
    }

    #[gpui::test]
    fn deep_link_during_secret_question_stashes_the_fresh_draft(cx: &mut gpui::TestAppContext) {
        let adapter = QuestionAdapter(RecordedAnswers::default(), true);
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
            live.cwd = "/tmp/example".into();
            let id = live.start().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while live.pending.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                live.refresh();
            }
            let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
            root.live = live;
            root.list.select(0);
            root
        });
        view.update(cx, |root, _| {
            assert!(root.composer_secret());
            root.composer.set_draft("新規スレッドの書きかけ");
            root.text_input.composer_secret.set(true);
            root.composer.set_prompt_stashes(vec![
                PromptStash { draft: "新規スレッドの書きかけ".into(), attachments: Vec::new() },
            ]);
            root.open_link_draft(&deep_link::Draft::default(), None).unwrap();
            assert_eq!(root.composer.prompt_stashes()[0].draft, "新規スレッドの書きかけ");
            assert!(!root.composer_secret());
        });
    }

    #[gpui::test]
    fn skipping_a_secret_question_clears_the_typed_value(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        let adapter = QuestionAdapter(RecordedAnswers::default(), true);
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
            live.cwd = "/tmp/example".into();
            let id = live.start().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while live.pending.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                live.refresh();
            }
            let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
            root.live = live;
            root.list.select(0);
            root.start_draft_store(&home_path);
            root.composer.set_prompt_stashes(vec![
                PromptStash { draft: "保存した下書き A".into(), attachments: Vec::new() },
                PromptStash { draft: "保存した下書き B".into(), attachments: Vec::new() },
            ]);
            root.persist_thread_drafts();
            root
        });
        cx.simulate_resize(size(px(960.), px(700.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let stash_button = cx.debug_bounds("stash-btn").expect("退避ボタン");
        cx.simulate_click(stash_button.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            assert!(root.composer_secret());
            assert!(root.composer_menu.is_none());
            assert_eq!(root.composer.prompt_stashes().len(), 2);
        });
        let actions = cx.debug_bounds("composer-actions").expect("入力欄の操作");
        cx.simulate_click(actions.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("composer-actions-menu").is_some());
        assert!(cx.debug_bounds("composer.stashes").is_none());
        view.update(cx, |root, _| {
            assert!(root.composer_secret());
            root.composer_menu = Some(ComposerMenu::Stashes);
            assert_eq!(root.restore_composer_stash(0), Err("秘密の入力中は退避を使えません".into()));
            assert!(root.composer_menu.is_none());
            root.composer_menu = Some(ComposerMenu::Stashes);
            root.remove_composer_stash(0);
            assert!(root.composer_menu.is_none());
            assert_eq!(root.composer.prompt_stashes().len(), 2);
            root.composer.set_draft("sk-secret-value");
            root.decide_current_approval("deny").unwrap();
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.composer.prompt_stashes().len(), 2);
            drop(root.take_draft_flush());
        });
        let saved: Vec<serde_json::Value> = serde_json::from_slice(
            &std::fs::read(home.path().join(".hisyocode/prompt-stashes.json")).unwrap(),
        ).unwrap();
        assert_eq!(saved.len(), 2);
    }

    #[gpui::test]
    fn enter_in_the_composer_answers_the_open_question(cx: &mut gpui::TestAppContext) {
        let recorded = RecordedAnswers::default();
        let adapter = QuestionAdapter(recorded.clone(), false);
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(adapter)])));
            live.cwd = "/tmp/example".into();
            let id = live.start().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while live.pending.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                live.refresh();
            }
            let mut root = RootView::with_sessions(vec![session(&id.0, "質問", TurnStatus::WaitingApproval)]);
            root.live = live;
            root.list.select(0);
            root
        });
        view.update(cx, |root, _| {
            assert!(root.composer_answers_question());
            for answer in ["箇条書きで", "全部"] {
                root.focus_composer();
                root.type_text(answer);
                root.handle_key("enter").unwrap();
                assert!(root.composer.draft.is_empty());
            }
            assert!(root.queue.threads.values().all(|queue| queue.items.is_empty()));
        });
        assert_eq!(*recorded.lock().unwrap(), vec![("ask".to_string(), BTreeMap::from([
            ("0".to_string(), vec!["箇条書きで".to_string()]),
            ("1".to_string(), vec!["全部".to_string()]),
        ]))]);
    }

    #[test]
    fn automatic_actions_wait_for_folder_permission_across_reopens() {
        let home = temp_home("folder-permission");
        let project = home.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let action = project_actions::add(&project, "確認", "echo", vec!["ok".into()]).unwrap();
        project_actions::set_when(&project, &action.id, Some("settle")).unwrap();
        let job = hisyocode_core::schedule::add(&project, &action.id, 1, 0).unwrap();
        let open = || {
            let mut row = session("folder-action", "確認", TurnStatus::Completed);
            row.cwd = Some(project.clone());
            let mut root = RootView::with_sessions(vec![row]);
            root.term_base = Some(home.clone());
            root.list.select(0);
            root.sidebar.now_ms = job.next_ms;
            root
        };
        let mut root = open();
        root.poll_schedule();
        assert_eq!(root.pending_confirm.as_ref().unwrap().command, "action.trust");
        assert!(root.last_action.is_none());
        root.handle_key("escape").unwrap();
        let mut root = open();
        root.poll_schedule();
        assert!(root.pending_confirm.is_none());
        root.settle_selected().unwrap();
        root.palette.query = action.id.clone();
        assert!(root.start_project_action().is_err());
        assert!(root.running_actions.is_empty() && root.last_action.is_none());
        assert_eq!(hisyocode_core::schedule::load(&project).jobs[0].next_ms, job.next_ms);
        root.allow_project_actions().unwrap();
        root.confirm_pending().unwrap();
        let mut root = open();
        root.poll_schedule();
        assert!(root.pending_confirm.is_none());
        assert_eq!(root.last_action.take().unwrap().stdout.trim(), "ok");
        root.desktop_services = true;
        root.settle_selected().unwrap();
        assert!(root.last_action.is_none());
        let (_, run) = root.manual_jobs.pop_front().unwrap();
        run().unwrap()(&mut root).unwrap();
        assert_eq!(root.last_action.unwrap().stdout.trim(), "ok");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn probing_providers_returns_to_the_ui_before_the_commands_run() {
        let mut root = RootView::new();
        root.desktop_services = true;
        root.probe_providers().unwrap();
        assert!(root.last_probes.is_none());
        assert_eq!(root.manual_jobs.front().unwrap().0, "providers.probe");
    }

    #[cfg(unix)]
    #[test]
    fn starting_a_running_action_by_label_keeps_the_original_child() {
        let home = temp_home("resident");
        let project = home.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut row = session("resident", "確認", TurnStatus::Completed);
        row.cwd = Some(project.clone());
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.clone());
        let action = project_actions::add(&project, "常駐", "sleep", vec!["10".into()]).unwrap();
        root.palette.query = action.id.clone();
        root.start_project_action().unwrap();
        assert!(root.running_actions.is_empty());
        root.confirm_pending().unwrap();
        let first = root.running_actions.values().next().unwrap().id();
        root.palette.query = action.label;
        assert_eq!(root.start_project_action().unwrap_err(), "すでに動いています");
        assert_eq!(root.running_actions.values().next().unwrap().id(), first);
        root.palette.query = action.id;
        root.stop_project_action().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn approval_command_requires_selection() {
        let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::WaitingApproval)]);
        assert_eq!(root.dispatch("approval.allow"), Err("未選択".into()));
        root.list.select(0);
        assert_eq!(root.dispatch("approval.allow"), Err("承認の要求ではありません".into()));
    }

    #[test]
    fn approval_displays_inner_shell_command_and_preserves_other_commands() {
        for (full, display) in [
            ("/usr/bin/zsh -lc 'touch flow-test.txt'", "touch flow-test.txt"),
            ("/usr/bin/zsh -lc pwd", "pwd"),
            ("bash -c \"printf '%s' hello\"", "printf '%s' hello"),
            ("sh -c 'printf '\\''%s'\\'' value'", "printf '%s' value"),
            ("sh -c 'one' trailing", "sh -c 'one' trailing"),
            ("node -c 'file.js'", "node -c 'file.js'"),
            (r#""C:\Program Files\Git\bin\bash.exe" -c 'printf ok'"#, "printf ok"),
        ] {
            assert_eq!(approval_command_label(full), display);
        }
    }

    #[gpui::test]
    fn project_settings_only_show_content_for_the_selected_folder(cx: &mut gpui::TestAppContext) {
        use crate::settings::Page;
        let home = hisyocode_core::sys::home_dir();
        let project = home.join("project-settings-qa");
        std::fs::create_dir_all(&project).unwrap();
        hisyocode_core::project_actions::add(&project, "確認", "echo", vec![]).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.dispatch("settings.open").unwrap();
            root.settings.select_page(Page::Project);
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("settings-scroll").is_some());
        assert!(cx.debug_bounds("settings-project-empty").is_some());
        assert!(cx.debug_bounds("settings-row-project-actions").is_none());
        assert!(cx.debug_bounds("settings-row-repository").is_none());
        assert!(cx.debug_bounds("settings-row-issues").is_none());
        view.update(cx, |root, cx| {
            root.open_new_thread().unwrap();
            root.set_fresh_folder(project.display().to_string());
            root.settings.open = true;
            root.last_issues = Some((project.clone(), "完了".into()));
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert_eq!(view.read_with(cx, |root, _| root.settings_cwd().map(std::path::Path::to_path_buf)),
            Some(project.clone()));
        assert!(cx.debug_bounds("settings-row-project-actions").is_some());
        assert!(cx.debug_bounds("settings-row-repository").is_some());
        assert!(cx.debug_bounds("settings-row-issues").is_some());
        assert!(cx.debug_bounds("settings-row-version").is_none());
        view.update(cx, |root, cx| {
            root.set_fresh_folder(home.display().to_string());
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        view.update(cx, |root, cx| {
            root.settings.select_page(Page::About);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        for row in ["settings-row-version", "settings-row-log-path", "settings-row-diagnostics.export"] {
            assert!(cx.debug_bounds(row).is_some());
        }
        std::fs::remove_dir_all(project).unwrap();
    }

    #[gpui::test]
    fn new_header_and_settings_buttons_open_their_own_inputs(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("g2", "検索対象", TurnStatus::Completed)]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let search = cx.debug_bounds("find.open").unwrap();
        cx.simulate_click(search.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert!(root.find.open);
            assert_eq!(root.focus, Focus::Find);
            assert!(!root.palette.open);
        });

        view.update(cx, |root, cx| {
            root.dispatch("settings.open").unwrap();
            root.settings.select_page(crate::settings::Page::Connection);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        let trigger = cx.debug_bounds("settings-peer-menu").unwrap();
        cx.simulate_click(trigger.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let link = cx.debug_bounds("remote.link").unwrap();
        cx.simulate_click(link.center(), gpui::Modifiers::default());
        view.update(cx, |root, _| {
            assert_eq!(root.palette.argument.map(|(id, _)| id), Some("remote.link"));
            root.type_text("invalid-address");
            assert!(root.dispatch("confirm").is_err());
            assert!(root.palette.open);
            assert_eq!(root.palette.query, "invalid-address");
        });
    }

    #[gpui::test]
    fn fresh_heading_is_above_the_bottom_anchored_composer(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.open_new_thread().unwrap();
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let chat = cx.debug_bounds("fresh-chat").unwrap();
        let heading = cx.debug_bounds("fresh-heading").unwrap();
        let composer = cx.debug_bounds("composer").unwrap();
        assert!(heading.bottom() < composer.top());
        assert_eq!(chat.bottom() - composer.bottom(), crate::theme::SP_6);
    }

    #[gpui::test]
    fn composer_stays_fixed_as_transcript_queue_and_errors_change(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("layout", "Layout", TurnStatus::Running)]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        draw(cx);
        let composer = cx.debug_bounds("composer").unwrap();
        for count in [0, 1, 3] {
            view.update(cx, |root, cx| {
                root.queue = QueueStore::default();
                let key = root.queue_key().unwrap();
                for _ in 0..count {
                    root.queue.enqueue(key.clone(), "queued follow-up", 1).unwrap();
                }
                root.list.selected_session_mut().unwrap().turns[0].items = vec![TurnItem::AssistantMessage {
                    text: "Transcript\n".repeat(if count == 3 { 120 } else { 1 }),
                }];
                root.last_error = (count == 3).then(|| "通知の表示".into());
                cx.notify();
            });
            cx.simulate_keystrokes("enter enter enter");
            draw(cx);
            assert_eq!(cx.debug_bounds("composer").unwrap(), composer);
            if count > 0 {
                let queue = cx.debug_bounds("queue-panel").unwrap();
                assert!(cx.debug_bounds("detail").unwrap().bottom() <= queue.top());
                assert!(queue.top() < composer.top());
            }
        }
    }

    #[gpui::test]
    fn running_thread_composer_stays_at_the_bottom_while_editing(cx: &mut gpui::TestAppContext) {
        let (mut live, id) = start_waiting_child();
        let pending = std::mem::take(&mut live.pending);
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut row = session(&id.0, "Layout", TurnStatus::Running);
            row.agent = AgentKind::Other("agy".into());
            row.turns[0].items.push(TurnItem::AssistantMessage { text: "Transcript".into() });
            for index in 1..40 {
                let mut turn = row.turns[0].clone();
                turn.index = index;
                row.turns.push(turn);
            }
            let mut root = RootView::with_sessions(vec![row]);
            root.live = live;
            root.list.select(0);
            root.queue = QueueStore::default();
            root.queue.enqueue(root.queue_key().unwrap(), "queued follow-up", 1).unwrap();
            root.focus_composer();
            root.live.threads[0].available_commands = Some(vec![slash_command("zyx-skill", "独自手順")]);
            root
        });
        cx.simulate_resize(size(px(3456.), px(1408.)));
        let measure = |cx: &mut gpui::VisualTestContext, state| {
            let window_bottom = cx.update(|window, app| {
                crate::ui_diagnostics::draw_for_bounds(window, app);
                window.viewport_size().height
            });
            let composer = cx.debug_bounds("composer").unwrap();
            let detail = cx.debug_bounds("detail").unwrap();
            let queue = cx.debug_bounds("queue-panel").unwrap();
            let progress = cx.debug_bounds("turn-progress").unwrap();
            assert_eq!(
                composer.bottom(),
                window_bottom - crate::theme::SP_6,
                "{state}: window bottom={window_bottom:?}, detail={detail:?}, composer={composer:?}",
            );
            assert!(queue.bottom() <= progress.top() && progress.bottom() <= composer.top(), "{state}");
            (composer, detail)
        };

        let (empty, detail) = measure(cx, "empty");
        view.update(cx, |root, cx| {
            root.composer.set_draft("Antigra");
            cx.notify();
        });
        assert_eq!(measure(cx, "set draft"), (empty, detail));

        view.update(cx, |root, cx| {
            root.composer.set_draft("");
            cx.notify();
        });
        measure(cx, "reset");
        cx.simulate_keystrokes("shift-a");
        cx.simulate_input("ntigra");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "Antigra"));
        assert_eq!(measure(cx, "platform input"), (empty, detail));

        view.update(cx, |root, cx| {
            root.toggle_composer_menu(ComposerMenu::Actions);
            cx.notify();
        });
        assert_eq!(measure(cx, "actions menu"), (empty, detail));
        assert!(cx.debug_bounds("composer.sendAndNew").is_some());
        cx.simulate_keystrokes("escape");

        view.update(cx, |root, cx| {
            root.live.pending = pending;
            cx.notify();
        });
        let (with_dock, dock_detail) = measure(cx, "approval dock");
        assert_eq!(with_dock, empty);
        assert!(dock_detail.bottom() < detail.bottom());
        let dock = cx.debug_bounds("approval-dock").unwrap();
        assert!(dock_detail.bottom() <= dock.top() && dock.bottom() <= with_dock.top());

        view.update(cx, |root, cx| {
            root.suggestions = vec!["状況を確認".into()];
            cx.notify();
        });
        let suggestions_layout = measure(cx, "suggestions");
        assert!(cx.debug_bounds("prompt-suggestions").unwrap().bottom() <= dock_detail.bottom());
        view.update(cx, |root, cx| {
            root.composer.set_draft("/zyx");
            cx.notify();
        });
        let slash_layout = measure(cx, "slash completion");
        assert!(cx.debug_bounds("slash-item-0").unwrap().bottom() <= dock_detail.bottom());

        view.update(cx, |root, cx| {
            root.suggestions.clear();
            root.composer.set_draft("first line\nsecond line\nthird line\nfourth line\nfifth line");
            cx.notify();
        });
        let (multiline, multiline_detail) = measure(cx, "multiline");
        assert!(multiline.size.height > empty.size.height);
        assert!(multiline_detail.bottom() < dock_detail.bottom());
        cx.simulate_resize(size(px(720.), px(480.)));
        measure(cx, "multiline with approval at minimum window size");
        assert_eq!(suggestions_layout, (with_dock, dock_detail));
        assert_eq!(slash_layout, (with_dock, dock_detail));
    }

    #[gpui::test]
    fn queue_row_edit_targets_its_item_and_escape_restores_draft(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let first = session("first", "First", TurnStatus::Running);
            let second = session("second", "Second", TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![first, second]);
            root.list.select(0);
            let key = root.queue_key().unwrap();
            root.queue.enqueue(key.clone(), "first prompt", 0).unwrap();
            root.queue.enqueue(key, "second prompt", 0).unwrap();
            root.queue.enqueue(ThreadKey::of(&root.list.sessions[1]), "other thread", 0).unwrap();
            root.queue_selected = Some("q0".into());
            root.composer.set_draft("unsent draft");
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("queue-row-q1").unwrap().center();
        cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let edit = cx.debug_bounds("queue.edit-q1").unwrap().center();
        cx.simulate_click(edit, gpui::Modifiers::default());
        cx.simulate_keystrokes("a enter");
        view.read_with(cx, |root, _| {
            let items = root.queue_items();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].text, "first prompt");
            assert_eq!(items[1].id, "q1");
            assert_eq!(items[1].text, "second prompta");
            assert_eq!(root.composer.draft, "unsent draft");
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("queue-row-q1").unwrap().center();
        cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let edit = cx.debug_bounds("queue.edit-q1").unwrap().center();
        cx.simulate_click(edit, gpui::Modifiers::default());
        cx.simulate_keystrokes("b escape");
        view.read_with(cx, |root, _| {
            assert_eq!(root.queue_items()[1].text, "second prompta");
            assert_eq!(root.composer.draft, "unsent draft");
            assert_eq!(root.queue.list(&ThreadKey::of(&root.list.sessions[1]))[0].text, "other thread");
        });
    }

    #[test]
    fn held_queue_send_now_uses_the_selected_item_and_preserves_other_queues() {
        let mut live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("provider-native-id"));
        live.cwd = "/tmp/example".into();
        let thread = live.start().unwrap();
        let mut root = RootView::with_sessions(vec![session(&thread.0, "Selected", TurnStatus::Completed)]);
        root.live = live;
        root.list.select(0);
        let key = root.queue_key().unwrap();
        let other = ThreadKey("codex/other".into());
        let first = root.queue.enqueue(key.clone(), "leave queued", 1).unwrap();
        let chosen = root.queue.enqueue(key.clone(), "send this", 2).unwrap();
        let foreign = root.queue.enqueue(other.clone(), "other thread", 3).unwrap();
        root.queue.hold(&key);
        root.queue_selected = Some(chosen.id);
        root.dispatch("queue.sendNow").unwrap();
        assert!(root.queue_is_held());
        assert_eq!(root.queue_items(), [first]);
        assert_eq!(root.queue.list(&other), [foreign]);
    }

    #[test]
    fn queue_writer_restores_items_and_hold_by_thread() {
        let home = temp_home("queue-writer");
        let sessions = vec![session("one", "One", TurnStatus::Running), session("two", "Two", TurnStatus::Running)];
        let mut root = RootView::with_sessions(sessions.clone());
        root.start_state_writer(home.clone());
        root.list.select(0);
        root.composer.set_draft("first");
        root.dispatch("composer.send").unwrap();
        root.dispatch("queue.hold").unwrap();
        root.list.select(1);
        root.composer.set_draft("second");
        root.dispatch("composer.send").unwrap();
        drop(root);

        let mut restored = RootView::with_sessions(sessions);
        restored.queue = QueueStore::load(&home).unwrap();
        for (index, (text, held)) in [("first", true), ("second", false)].into_iter().enumerate() {
            restored.list.select(index);
            assert_eq!(restored.queue_items()[0].text, text);
            assert_eq!(restored.queue_is_held(), held);
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn thread_control_returns_before_slow_provider_and_refreshes_on_exit() {
        use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, FakeAdapter, FakeScript, Live, SessionStatus, StartParams};
        use std::sync::{Arc, mpsc::Sender};
        use std::time::{Duration, Instant};

        struct SlowAdapter(FakeAdapter);
        struct SlowLive(Box<dyn Live>);
        const DELAY: Duration = Duration::from_millis(400);

        impl Adapter for SlowAdapter {
            fn id(&self) -> ProviderId { self.0.id() }
            fn capabilities(&self) -> Capabilities { self.0.capabilities() }
            fn probe(&self) -> Availability { self.0.probe() }
            fn start(&self, params: StartParams, events: Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
                self.0.start(params, events).map(|live| Box::new(SlowLive(live)) as Box<dyn Live>)
            }
        }

        impl Live for SlowLive {
            fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
            fn send(&self, text: &str) -> Result<(), AgentError> { self.0.send(text) }
            fn steer(&self, text: &str) -> Result<(), AgentError> { self.0.steer(text) }
            fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.0.respond(id, decision) }
            fn interrupt(&self) -> Result<(), AgentError> {
                std::thread::sleep(DELAY);
                self.0.interrupt()
            }
            fn stop(&self) -> Result<(), AgentError> {
                std::thread::sleep(DELAY);
                self.0.stop()
            }
        }

        let adapter = SlowAdapter(FakeAdapter::new(FakeScript::new("slow-provider")));
        let client = crate::live::LocalAgent::new(vec![Arc::new(adapter)]);
        let mut root = RootView::with_sessions(Vec::new());
        root.live = LivePanel::new(Box::new(client));
        root.live.cwd = "/tmp/example".into();
        let thread = root.live.start().unwrap();
        root.list = SessionList::new(vec![session(&thread.0, "Slow provider", TurnStatus::Running)]);
        root.list.select(0);
        for command in ["thread.interrupt", "thread.stop"] {
            let start = Instant::now();
            root.dispatch(command).unwrap();
            let elapsed = start.elapsed();
            eprintln!("{command} returned in {:.3} ms", elapsed.as_secs_f64() * 1000.);
            assert!(elapsed < DELAY / 2, "{command} took {elapsed:?}");
            assert!(!root.live.thread_info(&thread.0).unwrap().status.is_exited());
            let deadline = start + Duration::from_secs(3);
            while !root.thread_controls.is_empty() {
                assert!(Instant::now() < deadline, "{command} completion missing");
                root.finish_thread_controls();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(start.elapsed() >= DELAY);
            assert!(root.last_error.is_none());
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            root.live.refresh();
            if matches!(root.live.thread_info(&thread.0).unwrap().status, SessionStatus::Exited { .. }) {
                break;
            }
            assert!(Instant::now() < deadline, "provider exit missing");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ctrl_n_opens_new_thread_instead_of_denying() {
        let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::Completed)]);
        root.handle_key("ctrl-n").unwrap();
        assert!(root.new_thread.open);
        root.handle_key("escape").unwrap();
        assert!(!root.new_thread.open);
    }

    #[test]
    fn palette_and_settings_preserve_the_fresh_draft() {
        let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::Completed)]);
        root.dispatch("thread.new").unwrap();
        assert!(root.new_thread.open);
        assert!(!root.palette.open);
        root.dispatch("palette.open").unwrap();
        assert!(root.palette.open);
        assert!(root.new_thread.open);
        assert!(!root.settings.open);
        root.dispatch("thread.new").unwrap();
        assert!(root.new_thread.open);
        assert!(!root.palette.open);
        root.dispatch("settings.open").unwrap();
        assert!(root.settings.open);
        assert!(root.new_thread.open);
        assert!(!root.palette.open);
        root.handle_key("escape").unwrap();
        assert!(!root.settings.open);
        root.handle_key("ctrl-,").unwrap();
        assert!(root.settings.open);
        root.dispatch("palette.open").unwrap();
        root.palette.edit_query("設定".into());
        complete_palette_fixture(&mut root);
        root.dispatch("confirm").unwrap();
        assert!(!root.settings.open);
        assert!(!root.palette.open);
    }

    #[test]
    fn usage_palette_settings_and_escape_preserve_the_fresh_draft() {
        let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::Completed)]);
        root.dispatch("thread.new").unwrap();
        root.type_text("draft");
        root.dispatch("palette.open").unwrap();
        root.type_text("usage.open");
        complete_palette_fixture(&mut root);
        root.handle_key("enter").unwrap();
        assert!(root.usage_page.open && root.new_thread.open);
        assert!(root.input_target().is_none());

        root.handle_key("ctrl-,").unwrap();
        assert!(root.settings.open);
        root.handle_key("escape").unwrap();
        assert!(!root.settings.open && root.usage_page.open);
        root.handle_key("escape").unwrap();
        assert!(!root.usage_page.open && root.new_thread.open);
        assert_eq!(root.focus, Focus::Composer);

        root.dispatch("usage.open").unwrap();
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.select_key(&key);
        assert!(!root.usage_page.open && !root.new_thread.open);
        assert_eq!(root.selected_key(), Some(key));
    }

    #[test]
    fn palette_asks_for_the_link_url_before_connecting() {
        let mut root = RootView::with_sessions(vec![]);
        root.dispatch("palette.open").unwrap();
        root.type_text("remote.link");
        complete_palette_fixture(&mut root);
        root.handle_key("enter").unwrap();
        assert_eq!(root.palette.argument.map(|(id, _)| id), Some("remote.link"));
        assert!(root.palette.query.is_empty());
        root.handle_key("enter").unwrap();
        assert!(root.palette.open);
        assert!(!root.remote_busy);
        root.handle_key("escape").unwrap();
        assert!(!root.palette.open);
        assert!(root.palette.argument.is_none());
    }

    #[gpui::test]
    fn language_switch_updates_visible_surfaces_and_survives_reopening(cx: &mut gpui::TestAppContext) {
        use crate::theme::hover_test::Labels;
        use hisyocode_core::ui_prefs;

        let home = tempfile::tempdir().unwrap();
        let clock = cx.executor();
        cx.update(crate::app_menu::install);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_startup(
                vec![session("language", "会話タイトル", TurnStatus::Completed)],
                crate::fill::FillState::load_from(home.path()),
                Settings::new(),
            );
            root.settings.provider_status_loaded = true;
            root.start_state_writer(home.path().to_owned());
            root.list.select(0);
            root.dispatch("settings.open").unwrap();
            root
        });
        cx.simulate_resize(size(px(1200.), px(960.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let track = |cx: &mut gpui::VisualTestContext, labels: &[&'static str]| {
            cx.update(|_, app| app.set_global(Labels(labels.iter()
                .map(|label| (SharedString::from(*label), None)).collect())));
        };
        let painted = |cx: &mut gpui::VisualTestContext, label: &str| {
            cx.update(|_, app| app.global::<Labels>().0.get(label).is_some_and(Option::is_some))
        };

        track(cx, &["一般", "言語"]);
        draw(cx);
        assert!(painted(cx, "一般"));
        assert!(painted(cx, "言語"));
        track(cx, &["General", "Language", "Text size"]);
        let english = cx.debug_bounds("settings-language-en").unwrap().center();
        cx.simulate_click(english, gpui::Modifiers::default());
        draw(cx);
        for label in ["General", "Language", "Text size"] {
            assert!(painted(cx, label), "{label}");
        }
        cx.update(|_, app| assert_eq!(crate::app_menu::applied_language(app), UiLanguage::En));
        view.read_with(cx, |root, _| {
            assert_eq!(root.fill.prefs.language, UiLanguage::En);
            assert_eq!(root.fill.status.as_deref(), Some("Display language set to English."));
        });

        let search = cx.debug_bounds("settings-search").unwrap().center();
        cx.simulate_click(search, gpui::Modifiers::default());
        cx.simulate_input("Conversation width");
        draw(cx);
        assert!(cx.debug_bounds("settings-result-chat-width").is_some());

        let close = cx.debug_bounds("settings-close").unwrap().center();
        cx.simulate_click(close, gpui::Modifiers::default());
        draw(cx);
        track(cx, &["Rename thread"]);
        let menu = cx.debug_bounds("thread-actions").unwrap().center();
        cx.simulate_click(menu, gpui::Modifiers::default());
        draw(cx);
        assert!(painted(cx, "Rename thread"));

        track(cx, &["Rename thread"]);
        cx.simulate_keystrokes("ctrl-k");
        cx.simulate_input("Rename thread");
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(80));
        cx.run_until_parked();
        draw(cx);
        assert!(painted(cx, "Rename thread"));
        view.read_with(cx, |root, _| {
            let item = root.palette.selected_item().unwrap();
            assert_eq!(item.id, "thread.rename");
            assert_eq!(item.label, "Rename thread");
        });

        track(cx, &["Select a conversation"]);
        view.update(cx, |root, cx| {
            root.palette.close();
            root.list.selected = None;
            assert_eq!(root.dispatch("thread.copyRef"), Err("未選択".into()));
            assert_eq!(root.fill.announcement.as_deref(), Some("Error: Select a conversation"));
            root.list.select(0);
            drop(root.state_writer.take());
            cx.notify();
        });
        draw(cx);
        assert!(painted(cx, "Select a conversation"));

        let fill = crate::fill::FillState::load_from(home.path());
        assert_eq!(fill.prefs.language, UiLanguage::En);
        track(cx, &["General", "Language"]);
        cx.update(|_, app| crate::app_menu::apply_language(UiLanguage::Ja, app));
        let (view, cx) = cx.cx.add_window_view(|_, _| {
            let mut root = RootView::with_startup(Vec::new(), fill, Settings::new());
            root.settings.provider_status_loaded = true;
            root.start_state_writer(home.path().to_owned());
            root.dispatch("settings.open").unwrap();
            root
        });
        cx.simulate_resize(size(px(1200.), px(960.)));
        draw(cx);
        assert!(painted(cx, "General"));
        assert!(painted(cx, "Language"));
        cx.update(|_, app| assert_eq!(crate::app_menu::applied_language(app), UiLanguage::En));

        cx.simulate_keystrokes("ctrl-k");
        cx.simulate_input("Set display language to Japanese");
        draw(cx);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(80));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        draw(cx);
        view.update(cx, |root, _| {
            assert_eq!(root.fill.prefs.language, UiLanguage::Ja);
            assert_eq!(root.fill.status.as_deref(), Some("表示言語を日本語にしました"));
            drop(root.state_writer.take());
        });
        assert_eq!(ui_prefs::load(home.path()).language, UiLanguage::Ja);
    }

    #[gpui::test]
    fn settings_navigation_and_search_preserve_the_previous_view(cx: &mut gpui::TestAppContext) {
        use crate::settings::Page;

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.settings.provider_status_loaded = true;
            root.focus = Focus::List;
            root.dispatch("settings.open").unwrap();
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("settings-panel").is_some());
        assert!(cx.debug_bounds("settings-row-theme").is_some());
        assert!(cx.debug_bounds("settings-row-history").is_none());
        view.update(cx, |root, cx| {
            root.handle_key("down").unwrap();
            assert_eq!(root.settings.page(), Page::Project);
            root.handle_key("down").unwrap();
            assert_eq!(root.settings.page(), Page::Keys);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("settings-row-keys.list").is_some());
        let nav_focus = view.read_with(cx, |root, _| root.focus_handle.clone().unwrap());
        cx.simulate_keystrokes("tab");
        cx.update(|window, _| assert!(!nav_focus.is_focused(window)));
        cx.simulate_keystrokes("shift-tab");
        cx.update(|window, _| assert!(nav_focus.is_focused(window)));
        let search = cx.debug_bounds("settings-search").unwrap();
        cx.simulate_click(search.center(), gpui::Modifiers::default());
        view.update(cx, |root, cx| {
            root.type_text("ログの場所");
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("settings-result-log-path").is_some());
        view.update(cx, |root, cx| {
            root.handle_key("enter").unwrap();
            assert_eq!(root.settings.page(), Page::About);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("settings-row-log-path").is_some());
        let close = cx.debug_bounds("settings-close").unwrap();
        cx.simulate_click(close.center(), gpui::Modifiers::default());
        view.update(cx, |root, cx| {
            assert!(!root.settings.open);
            assert_eq!(root.focus, Focus::List);
            root.dispatch("settings.open").unwrap();
            assert_eq!(root.settings.page(), Page::About);
            root.handle_key("escape").unwrap();
            assert_eq!(root.focus, Focus::List);
            cx.notify();
        });
    }

    #[test]
    fn settle_range_and_toast_and_drop() {
        let mut root = RootView::with_sessions(vec![
            session("a", "one", TurnStatus::Completed),
            session("b", "two", TurnStatus::Completed),
        ]);
        root.sidebar.now_ms = 1_000;
        root.list.select(0);
        root.handle_key("shift-down").unwrap();
        assert_eq!(root.marked.len(), 2);
        root.dispatch("thread.settleRange").unwrap();
        assert_eq!(root.sidebar.sections(&root.list.sessions).settled.len(), 2);
        let toast = root.sidebar.visible_toast().expect("toast");
        assert!(toast.message.contains("完了"));
        root.sidebar.now_ms = 1_000 + crate::sidebar::TOAST_MS;
        assert!(root.sidebar.visible_toast().is_none());
        root.dispatch("thread.undo").unwrap();
        assert!(root.sidebar.sections(&root.list.sessions).settled.is_empty());
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.sidebar.drop_keys(&root.list.sessions, &[key.clone()], crate::sidebar::DropTarget::Section("pinned".into())).unwrap();
        assert_eq!(root.sidebar.sections(&root.list.sessions).pinned, vec![key]);
    }

    fn worktree_archive_repo(home: &std::path::Path) -> std::path::PathBuf {
        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "init"],
        ] {
            let result = hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        }
        repo
    }

    #[gpui::test]
    fn thread_actions_archive_shared_worktree_is_visible_only_to_recorded_threads(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let repo = worktree_archive_repo(home.path());
        let path = worktrees::create_worktree(&repo, "topic", &home.path().join(".hisyocode")).unwrap();
        std::fs::write(path.join("work.txt"), "unfinished change\n").unwrap();
        let mut archived = session("archive-worktree", "作業", TurnStatus::Completed);
        archived.cwd = Some(path.clone());
        let key = ThreadKey::of(&archived);
        let mut shared = session("shared-archive-worktree", "同じ worktree の会話", TurnStatus::Completed);
        shared.cwd = Some(path.join("subfolder"));
        let shared_key = ThreadKey::of(&shared);
        let other = session("another-worktree-thread", "別の会話", TurnStatus::Completed);
        let other_key = ThreadKey::of(&other);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![archived, shared, other]);
            root.term_base = Some(home.path().into());
            root.sidebar = Sidebar::load_from(home.path().into());
            root.fill.prefs.worktree_cleanup = Default::default();
            root
        });
        view.update(cx, |root, cx| {
            root.sidebar.store.archive(shared_key.clone(), 0);
            root.select_key(&key);
            root.archive_keys(std::slice::from_ref(&key)).unwrap();
            assert!(path.exists());
            root.select_key(&other_key);
            root.drive_worktree_checks();
            assert!(!path.exists());
            let record = &root.archived_worktrees[&key.0];
            assert!(record.had_changes);
            assert_eq!(record.shared_thread_ids, [shared_key.0.clone()]);
            let recreated = worktrees::create_worktree(&repo, "topic", &home.path().join(".hisyocode")).unwrap();
            let mut newcomer = session("reused-path", "新しい会話", TurnStatus::Completed);
            newcomer.cwd = Some(recreated.clone());
            let newcomer_key = ThreadKey::of(&newcomer);
            root.list.sessions.push(newcomer);
            root.select_key(&newcomer_key);
            assert_eq!(root.displayed_key(), Some(newcomer_key));
            assert!(root.render_archived_worktree_banner(cx).is_none());
            root.select_key(&shared_key);
            assert_eq!(root.dispatch("worktree.restore").unwrap_err(), "worktree を使用中の会話があります");
            assert!(!recreated.join("work.txt").exists());
            worktrees::remove_managed(&home.path().join(".hisyocode"), &recreated).unwrap();
            root.list.sessions.pop();
            root.select_key(&shared_key);
            assert_eq!(root.displayed_key(), Some(shared_key.clone()));
            assert!(root.render_archived_worktree_banner(cx).is_some());
            root.dispatch("worktree.showArchivedDiff").unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert_eq!(root.panel_tab(), Some(right_panel::PanelTab::Diff));
            assert!(root.archived_worktree_in_panel());
            assert!(root.file_view().unwrap().text.contains("+unfinished change"));
            let diff = root.file_view().unwrap().path.clone();
            assert!(diff.exists());
            root.dispatch("worktree.restore").unwrap();
            assert!(root.archived_worktrees.is_empty());
            assert!(root.archived_worktree_previews.is_empty());
            assert!(!root.archived_worktree_in_panel());
            assert!(root.file_view().is_none());
            assert!(!diff.exists());
            assert!(root.render_archived_worktree_banner(cx).is_none());
            assert_eq!(root.fill.status.as_deref(), Some("worktree を復元しました"));
        });
        assert_eq!(std::fs::read_to_string(path.join("work.txt")).unwrap(), "unfinished change\n");
    }

    #[test]
    fn thread_actions_archive_restore_refuses_worktree_in_use_by_snoozed_thread() {
        let home = tempfile::tempdir().unwrap();
        let repo = worktree_archive_repo(home.path());
        let base = home.path().join(".hisyocode");
        let path = worktrees::create_worktree(&repo, "topic", &base).unwrap();
        std::fs::write(path.join("work.txt"), "archived change").unwrap();
        let mut archived = session("archive-worktree", "作業", TurnStatus::Completed);
        archived.cwd = Some(path.clone());
        let key = ThreadKey::of(&archived);
        let record = worktrees::archive_worktree(home.path(), &key.0, &path, &Location::Native, 0).unwrap().unwrap();
        let path = worktrees::create_worktree(&repo, "topic", &base).unwrap();
        let mut other = session("active-thread", "使用中", TurnStatus::Completed);
        other.cwd = Some(path.join("subfolder"));
        let other_key = ThreadKey::of(&other);
        let mut root = RootView::with_sessions(vec![archived, other]);
        root.term_base = Some(home.path().into());
        root.sidebar = Sidebar::load_from(home.path().into());
        root.sidebar.store.snooze(other_key, root.sidebar.now_ms + 60_000, root.sidebar.now_ms);
        root.sidebar.store.archive(key.clone(), 0);
        root.reload_archived_worktrees(vec![record.clone()]);
        root.select_key(&key);
        assert_eq!(root.dispatch("worktree.restore").unwrap_err(), "worktree を使用中の会話があります");
        assert!(!path.join("work.txt").exists());
        assert_eq!(worktrees::load_archived_worktree(home.path(), &key.0), Some(record));
    }

    #[test]
    fn thread_actions_worktree_cleanup_keeps_settled_thread_with_new_activity() {
        let home = tempfile::tempdir().unwrap();
        let repo = worktree_archive_repo(home.path());
        let path = worktrees::create_worktree(&repo, "topic", &home.path().join(".hisyocode")).unwrap();
        let mut resumed = session("resumed", "作業", TurnStatus::Completed);
        resumed.cwd = Some(path.clone());
        resumed.updated_at = Some(21);
        let key = ThreadKey::of(&resumed);
        let mut root = RootView::with_sessions(vec![resumed]);
        root.term_base = Some(home.path().into());
        root.sidebar = Sidebar::load_from(home.path().into());
        root.sidebar.now_ms = 10 * 86_400_000;
        root.sidebar.store.settle(key.clone(), 20);
        assert!(root.sidebar.sections(&root.list.sessions).active.contains(&key));
        root.dispatch("worktree.cleanup").unwrap();
        assert!(path.is_dir());
        assert!(worktrees::list_archived_worktrees(home.path()).is_empty());
    }

    #[test]
    fn thread_actions_worktree_cleanup_protects_idle_threads_additional_folder() {
        use hisyocode_core::agent::{FakeScript, StartParams};

        let home = tempfile::tempdir().unwrap();
        let repo = worktree_archive_repo(home.path());
        let base = home.path().join(".hisyocode");
        let shared = worktrees::create_worktree(&repo, "shared", &base).unwrap();
        let saved = worktrees::create_worktree(&repo, "saved", &base).unwrap();
        let unused = worktrees::create_worktree(&repo, "unused", &base).unwrap();
        let mut root = RootView::new();
        root.live = LivePanel::fake(FakeScript::new("shared-folder"));
        let supervisor = root.live.supervisor_handle().unwrap();
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            cwd: repo.clone(), additional_folders: vec![shared.to_str().unwrap().into()],
            side_session: false, account_profile: None, model: None, effort: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, location: Location::Native,
        }).unwrap();
        assert!(!queue_thread_busy(supervisor.status(&thread).unwrap()));
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            folder: repo.to_str().unwrap().into(), additional_folders: vec![saved.to_str().unwrap().into()],
            ..Default::default()
        });
        let sessions: Vec<_> = [
            ("shared", shared.clone()), ("saved", saved.clone()), ("unused", unused.clone()),
            (&thread.0, repo.clone()), ("saved-workspace-thread", repo),
        ].into_iter().map(|(id, path)| {
                let mut thread = session(id, id, TurnStatus::Completed);
                thread.cwd = Some(path);
                thread
            }).collect();
        let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
        root.list = SessionList::new(sessions);
        root.term_base = Some(home.path().into());
        root.sidebar = Sidebar::load_from(home.path().into());
        root.sidebar.now_ms = 10 * 86_400_000;
        for key in &keys[..3] {
            root.sidebar.store.archive(key.clone(), 20);
        }
        root.sidebar.store.pin(keys[3].clone(), 20);
        root.workspaces.threads.insert(keys[4].clone(), 1);
        root.dispatch("worktree.cleanup").unwrap();
        assert!(shared.is_dir() && saved.is_dir());
        assert!(!unused.exists());
        assert!(worktrees::load_archived_worktree(home.path(), &keys[0].0).is_none());
    }

    #[test]
    fn thread_actions_worktree_cleanup_keeps_pinned_and_shared_active_worktrees() {
        let home = tempfile::tempdir().unwrap();
        let repo = worktree_archive_repo(home.path());
        let base = home.path().join(".hisyocode");
        let pinned = worktrees::create_worktree(&repo, "pin", &base).unwrap();
        let old = worktrees::create_worktree(&repo, "old", &base).unwrap();
        let shared = worktrees::create_worktree(&repo, "shared", &base).unwrap();
        std::fs::create_dir(shared.join("subfolder")).unwrap();
        let sessions: Vec<_> = [
            ("pinned", pinned.clone()), ("archived", old.clone()),
            ("active", shared.join("subfolder")), ("archived-shared", shared.clone()),
        ].into_iter().map(|(id, path)| {
            let mut thread = session(id, id, TurnStatus::Completed);
            thread.cwd = Some(path);
            thread
        }).collect();
        let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
        let mut root = RootView::with_sessions(sessions);
        root.term_base = Some(home.path().into());
        root.sidebar = Sidebar::load_from(home.path().into());
        root.fill.prefs.worktree_cleanup = Default::default();
        root.sidebar.now_ms = 10 * 86_400_000;
        for index in [0, 1, 3] {
            root.sidebar.store.archive(keys[index].clone(), 20);
        }
        root.sidebar.store.pin(keys[0].clone(), 20);
        root.dispatch("worktree.cleanup").unwrap();
        assert!(pinned.is_dir() && shared.is_dir());
        assert!(!old.exists());
        assert_eq!(root.archived_worktrees.keys().collect::<Vec<_>>(), [&keys[1].0]);
        assert_eq!(root.fill.status.as_deref(), Some("worktree を 1 件保管して片づけました"));
    }

    #[test]
    fn archive_toast_disappears_when_switching_threads() {
        let mut root = RootView::with_sessions(vec![
            session("a", "one", TurnStatus::Completed),
            session("b", "two", TurnStatus::Completed),
        ]);
        root.sidebar.now_ms = 1_000;
        root.list.select(0);
        root.dispatch("thread.archive").unwrap();
        assert!(root.sidebar.visible_toast().is_some());
        let other = ThreadKey::of(&root.list.sessions[1]);
        root.select_key(&other);
        assert!(root.sidebar.visible_toast().is_none());
    }

    #[test]
    fn delete_hides_and_undo_restores() {
        let mut root = RootView::with_sessions(vec![session("s", "keep-title", TurnStatus::Completed)]);
        root.list.select(0);
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.dispatch("thread.delete").unwrap();
        let sections = root.sidebar.sections(&root.list.sessions);
        assert!(sections.active.is_empty());
        assert!(sections.pinned.is_empty());
        assert!(sections.working.is_empty());
        root.composer.draft = "hello".into();
        assert_eq!(root.dispatch("composer.send"), Err("このスレッドは削除されています".into()));
        root.dispatch("thread.undo").unwrap();
        assert_eq!(root.sidebar.sections(&root.list.sessions).active, vec![key]);
    }

    fn session_with_user(id: &str, text: &str) -> Session {
        let mut session = session(id, "title", TurnStatus::Completed);
        session.turns[0].items.push(TurnItem::UserMessage {
            text: text.to_string(),
        });
        session
    }

    #[test]
    fn edit_from_here_fills_draft_and_reports_refused_rollback() {
        let mut s = session_with_user("s", "fix typo");
        s.agent = AgentKind::Claude;
        let mut root = RootView::with_sessions(vec![s]);
        assert_eq!(root.dispatch("composer.editFrom"), Err("未選択".into()));
        root.list.select(0);
        let err = root.dispatch("composer.editFrom").unwrap_err();
        assert!(err.contains("巻き戻し"));
        assert_eq!(root.composer.draft, "fix typo");
        assert_eq!(root.focus, Focus::Composer);
        assert_eq!(root.list.sessions[0].turns.len(), 1);
        root.composer.draft.clear();
        root.dispatch("composer.commitMessage").unwrap();
        assert_eq!(root.composer.draft, "fix typo");
    }

    #[test]
    fn restart_fanout_and_export() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = crate::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("native-1"));
        root.live.cwd = "/tmp/example".into();
        assert_eq!(root.dispatch("thread.restart"), Err("未選択".into()));
        root.dispatch("thread.new").unwrap();
        root.new_thread.cwd = "/tmp/example".into();
        root.composer.set_draft("最初の質問");
        root.dispatch("composer.send").unwrap();
        let first = root.live.threads[0].thread_id.clone();
        root.live.select_thread(0);
        root.dispatch("thread.restart").unwrap();
        assert_eq!(root.live.threads.len(), 1);
        assert_eq!(root.live.threads[0].thread_id, first);

        root.composer.draft = "fix typo".into();
        root.fanout_models = "opus,sonnet".into();
        root.dispatch("thread.fanout").unwrap();
        assert_eq!(root.live.threads.len(), 3);

        let dest = std::env::temp_dir().join(format!(
            "hisyocode-export-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dest).unwrap();
        root.export_dest = Some(dest.clone());
        root.dispatch("diagnostics.export").unwrap();
        assert_eq!(root.last_export.as_deref(), Some(dest.as_path()));
        assert!(dest.exists());
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[gpui::test]
    fn find_stash_cite_queue_group_and_ref(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor();
        let mut docs = session_with_user("docs-1", "README のセットアップ手順を更新");
        docs.cwd = Some(std::path::PathBuf::from("/tmp/example/docs"));
        docs.updated_at = Some(20);
        docs.turns[0].items.push(TurnItem::AssistantMessage {
            text: "ミドルウェアを追加".into(),
        });
        let mut api = session("api-1", "レート制限", TurnStatus::Running);
        api.cwd = Some(std::path::PathBuf::from("/tmp/example/api-server"));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![docs, api]);
            root.list.select(0);
            root
        });
        view.update(cx, |root, cx| {
            root.dispatch("list.toggleGroup").unwrap();
            assert_eq!(root.list_mode, ListMode::Project);
            let groups = threads::project_groups(&root.list.sessions, &root.sidebar.store);
            assert_eq!(groups[0].0, "docs");

            root.handle_key("ctrl-f").unwrap();
            assert!(root.find.open);
            assert_eq!(root.focus, Focus::Find);
            root.type_text("ミドルウェア");
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert_eq!(root.find.hits.len(), 1);
            assert_eq!(root.find.status(), "1 / 1");
            root.handle_key("escape").unwrap();
            assert!(root.find.open);
            assert!(root.find.query.is_empty());
            root.handle_key("escape").unwrap();
            assert!(!root.find.open);

            root.composer.set_draft("下書き");
            root.handle_key("ctrl-s").unwrap();
            assert_eq!(root.composer.draft, "");
            assert!(root.composer.has_prompt_stash());
            root.handle_key("ctrl-s").unwrap();
            assert_eq!(root.composer.draft, "下書き");

            root.composer.draft.clear();
            root.dispatch("composer.cite").unwrap();
            assert!(root.composer.draft.contains("> ミドルウェアを追加"), "{}", root.composer.draft);

            root.dispatch("thread.copyRef").unwrap();
            assert_eq!(root.last_copied.as_deref(), Some("codex/docs-1"));

            root.list.select(1);
            root.composer.set_draft("続けて確認して");
            root.dispatch("composer.sendAndNew").unwrap();
            let key = ThreadKey::of(&root.list.sessions[1]);
            assert_eq!(root.queue.list(&key).len(), 1);
            assert!(root.new_thread.open);
            assert!(root.composer.draft.is_empty());

            root.close_new_thread();
            root.composer.set_draft("あとで見る");
            root.dispatch("composer.send").unwrap();
            let items = root.queue.list(&key);
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].text, "続けて確認して");
            assert_eq!(items[1].text, "あとで見る");

            root.queue_selected = Some(items[1].id.clone());
            assert_eq!(
                root.dispatch("queue.sendNow").unwrap_err(),
                "このスレッドはアプリから操作できません",
            );
            let items = root.queue.list(&key);
            assert_eq!(items[0].text, "あとで見る");
            assert_eq!(items[1].text, "続けて確認して");

            root.queue_selected = Some(items[0].id.clone());
            root.dispatch("queue.moveDown").unwrap();
            let items = root.queue.list(&key);
            assert_eq!(items[0].text, "続けて確認して");
            assert_eq!(items[1].text, "あとで見る");

            root.queue_selected = Some(items[1].id.clone());
            root.dispatch("queue.hold").unwrap();
            assert!(root.queue_is_held());
            root.dispatch("queue.edit").unwrap();
            assert_eq!(root.composer.draft, "あとで見る");
            assert_eq!(root.queue_editing.as_ref().map(|edit| &edit.id), Some(&items[1].id));
            assert_eq!(root.queue.list(&key).len(), 2);
            root.composer.set_draft("あとで見る（改）");
            root.handle_key("enter").unwrap();
            assert!(root.queue_editing.is_none());
            assert!(root.composer.draft.is_empty());
            let items = root.queue.list(&key);
            assert_eq!(items.len(), 2);
            assert_eq!(items[1].text, "あとで見る（改）");
        });
    }

    #[gpui::test]
    fn composer_stash_menu_restores_swaps_and_deletes_items(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let attachment_path = home.path().join("note.txt");
        std::fs::write(&attachment_path, "添付内容").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("stash-menu", "退避", TurnStatus::Completed)]);
            root.list.select(0);
            root.focus = Focus::Composer;
            root.composer.set_draft("一つ目の本文");
            root.composer.attach(&attachment_path).unwrap();
            root.dispatch("composer.stash").unwrap();
            root.composer.set_draft("二つ目の本文");
            root.composer.attach(&attachment_path).unwrap();
            root.dispatch("composer.stash").unwrap();
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_resize(size(px(960.), px(640.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let stash_button = cx.debug_bounds("stash-btn").unwrap();
        cx.simulate_click(stash_button.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("composer-stashes-menu").is_some());
        let second_item = cx.debug_bounds("composer-stash-item-1").unwrap();
        cx.simulate_click(second_item.center(), gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "一つ目の本文");
            assert_eq!(root.composer.attachments[0].path, attachment_path);
            assert_eq!(root.composer.prompt_stashes().len(), 1);
        });

        view.update(cx, |root, cx| {
            root.composer.set_draft("いま編集中");
            root.dispatch("composer.stash").unwrap();
            root.composer.set_draft("別の編集中");
            root.dispatch("composer.stashes").unwrap();
            cx.notify();
        });
        draw(cx);
        let second_item = cx.debug_bounds("composer-stash-item-1").unwrap();
        cx.simulate_click(second_item.center(), gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "二つ目の本文");
            assert_eq!(root.composer.prompt_stashes()[0].draft, "別の編集中");
            assert_eq!(root.composer.prompt_stashes()[1].draft, "いま編集中");
        });

        view.update(cx, |root, cx| {
            root.composer.set_draft("");
            root.composer.attachments.clear();
            root.dispatch("composer.stashes").unwrap();
            cx.notify();
        });
        draw(cx);
        let delete = cx.debug_bounds("composer-stash-delete-0").unwrap();
        cx.simulate_click(delete.center(), gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.prompt_stashes().len(), 1);
            assert_eq!(root.composer.prompt_stashes()[0].draft, "いま編集中");
        });
    }

    #[test]
    fn window_title_keeps_app_name_prefix() {
        assert_eq!(window_title(None), "hisyocode");
        assert_eq!(window_title(Some("README")), "hisyocode — README");
        assert_eq!(window_title(Some("  ")), "hisyocode");
        assert!(window_title(Some("x")).starts_with("hisyocode"));
    }

    #[test]
    fn window_title_shows_turn_status() {
        use session_list::AttentionReason::{Failure, Pending};
        for (status, label) in [
            (RowStatus::Running, "作業中"),
            (RowStatus::Attention(Pending { approvals: 0, questions: 1 }), "確認が必要"),
            (RowStatus::Completed, "完了"),
            (RowStatus::Attention(Failure), "失敗"),
        ] {
            assert_eq!(window_title_with_status(Some(" README "), Some(status)),
                format!("hisyocode — {label} · README"));
        }
        assert_eq!(window_title_with_status(None, Some(RowStatus::Running)), "hisyocode");
        assert_eq!(window_title_with_status(Some("README"), None), window_title(Some("README")));
    }

    #[gpui::test]
    fn window_title_updates_from_refresh_without_drawing(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor().clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
            root.list.select(0);
            root.sync_window_title(window);
            start_refresh_tick(window, cx);
            root
        });
        cx.deactivate_window();
        assert_eq!(cx.window_title().as_deref(), Some("hisyocode — 完了 · 作業"));

        view.update(cx, |root, _| {
            root.desktop_services = true;
            root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Running;
        });
        clock.advance_clock(Duration::from_millis(REFRESH_TICK_MS));
        cx.run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("hisyocode — 作業中 · 作業"));
    }

    #[test]
    fn announce_local_outcomes_only_from_events_and_read_consecutive_turns() {
        use hisyocode_core::announce::{TurnNotice, TurnNoticeKind::{Completed, Failed, Started}};
        let notice = |kind, id: &str| TurnNotice::new(kind, Some(id.into()));
        let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.fill.prefs.screen_reader_announce = true;
        root.sync_announce();

        root.list.sessions[0].turns[0].status = TurnStatus::Running;
        root.sync_turn_announcements(vec![(key.clone(), (10, 1), notice(Started, "first"))]);
        // The supervisor can become idle while the watcher's failure record is still in flight.
        root.list.sessions[0].turns[0].status = TurnStatus::Completed;
        root.sync_announce();
        root.sync_turn_announcements(vec![(key.clone(), (20, 2), notice(Failed, "first"))]);
        // A stale failed row can also remain visible when the next turn has succeeded.
        root.list.sessions[0].turns[0].status = TurnStatus::Failed(ErrorClass::Unknown);
        root.sync_announce();
        root.list.sessions[0].turns[0].status = TurnStatus::Running;
        root.sync_turn_announcements(vec![(key.clone(), (30, 3), notice(Started, "second"))]);
        root.sync_turn_announcements(vec![
            (key.clone(), (40, 4), notice(Completed, "second")),
            (key.clone(), (41, 5), notice(Started, "third")),
            (key, (45, 6), notice(Completed, "third")),
        ]);
        assert_eq!(root.fill.screen_reader.sent, [
            "作業、作業を始めました", "作業、失敗しました",
            "作業、作業を始めました", "作業、終わりました",
            "作業、作業を始めました", "作業、終わりました",
        ]);
    }

    #[test]
    fn announce_turn_batches_keep_distinct_turns_and_fold_duplicate_failures() {
        use hisyocode_core::agent::{AgentEvent, TurnOutcome};
        use hisyocode_core::announce::TurnNotice;

        let start = |id: &str| AgentEvent::TurnStarted { turn_id: id.into() };
        let complete = |id: &str| AgentEvent::TurnCompleted {
            turn_id: id.into(), outcome: TurnOutcome::Completed,
        };
        let fail = |id: &str| AgentEvent::TurnCompleted {
            turn_id: id.into(), outcome: TurnOutcome::Failed { message: "test".into() },
        };
        let fatal = || AgentEvent::Error { message: "test".into(), fatal: true };
        let started = "作業、作業を始めました";
        let completed = "作業、終わりました";
        let failed = "作業、失敗しました";

        for (name, batches, expected) in [
            ("queued start", vec![vec![fail("t1"), start("t2")]], vec![failed, started]),
            ("queued turns", vec![vec![fail("t1"), start("t2"), complete("t2"), start("t3"), fail("t3")]],
                vec![failed, started, completed, started, failed]),
            ("Claude exit", vec![vec![fail("t1"), fatal()]], vec![failed]),
            ("queued turn after Claude exit", vec![vec![fail("t1"), fatal(), start("t2"), fail("t2")]],
                vec![failed, started, failed]),
            ("Claude pre-start error", vec![vec![fatal(), start("t1"), fail("t1")]], vec![failed]),
            ("Codex error", vec![vec![fatal(), fail("t1")]], vec![failed]),
            ("duplicate completion", vec![vec![fail("t1"), start("t2"), fail("t2"), fail("t2")]],
                vec![failed, started, failed]),
            ("late terminal event", vec![vec![start("t1"), fatal()], vec![], vec![fail("t1")]],
                vec![started, failed]),
            ("fatal error in previous turn", vec![vec![start("t1"), fatal(), start("t2"), fail("t2")]],
                vec![started, failed, started, failed]),
        ] {
            let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
            let key = ThreadKey::of(&root.list.sessions[0]);
            root.fill.prefs.screen_reader_announce = true;
            root.sync_announce();

            let mut seq = 0;
            for batch in batches {
                root.sync_turn_announcements(batch.into_iter().map(|event| {
                    seq += 1;
                    (key.clone(), (seq, seq), TurnNotice::from_event(&event).unwrap())
                }).collect());
            }
            assert_eq!(root.fill.screen_reader.sent, expected, "{name}");
            assert_eq!(root.fill.screen_reader.replace_keys, vec![None; expected.len()], "{name}");
        }
    }

    #[test]
    fn announce_intentional_stop_does_not_report_failure() {
        use hisyocode_core::agent::{AgentEvent, SessionStatus, ThreadInfo, TurnOutcome};
        use hisyocode_core::announce::TurnNotice;
        let mut root = RootView::with_sessions(vec![session("active", "作業", TurnStatus::Completed)]);
        root.fill.prefs.screen_reader_announce = true;
        root.live.threads.push(ThreadInfo {
            thread_id: ThreadId("active".into()), parent: None, delegated: false,
            provider: ProviderId("codex".into()), account_profile: None, native_session_id: None,
            status: SessionStatus::Running, pending_approvals_count: 0,
            started_at_ms: 1, location: Location::Native, supports_images: false,
            prompt_title: None, available_commands: None,
        });
        root.sync_announce();

        root.live.threads[0].status = SessionStatus::Exited { code: Some(143) };
        assert_eq!(root.local_row_status(&root.list.sessions[0]), RowStatus::Completed);
        root.resources.stopped.insert("active".into(), true);
        assert_eq!(root.local_row_status(&root.list.sessions[0]),
            RowStatus::Attention(session_list::AttentionReason::Stopped));
        assert_eq!(TurnNotice::from_event(&AgentEvent::Exited { code: Some(143) }), None);
        assert_eq!(TurnNotice::from_event(&AgentEvent::TurnCompleted {
            turn_id: "turn".into(), outcome: TurnOutcome::Interrupted,
        }), None);
        root.sync_announce();
        assert!(root.fill.screen_reader.sent.is_empty());
    }

    #[test]
    fn announce_new_running_thread_and_apply_thread_mute() {
        use hisyocode_core::announce::{TurnNotice, TurnNoticeKind};
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.screen_reader_announce = true;
        root.sync_announce();
        let muted = session("muted", "ミュート", TurnStatus::Running);
        let key = ThreadKey::of(&muted);
        root.workspaces.muted_threads.insert(key.clone());
        root.list.push(muted);
        root.list.push(session("new", "新しい会話", TurnStatus::Running));
        root.sync_announce();
        root.sync_turn_announcements(vec![(key, (10, 1), TurnNotice::new(TurnNoticeKind::Completed, Some("turn".into())))]);
        assert_eq!(root.fill.screen_reader.sent, ["新しい会話、作業を始めました"]);
    }

    #[test]
    fn queue_send_now_on_reconnected_idle_thread_starts_send_without_a_refresh() {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, StartParams};
        use std::sync::{mpsc, Arc};

        let mut script = FakeScript::new("native-agy");
        script.provider_id = Some("agy".into());
        script.capabilities.steer = false;
        let mut root = RootView::new();
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        let thread = ThreadId("h-queue-reconnected".into());
        supervisor.resume_owned(&ProviderId("agy".into()), StartParams {
            side_session: false,
            account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: Some("native-agy".into()),
            fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
        }, thread.clone(), 0).unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| {
            if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                let _ = tx.send(text.clone());
            }
        }));
        let mut row = session(&thread.0, "queue", TurnStatus::Completed);
        row.agent = AgentKind::Other("agy".into());
        root.list = SessionList::new(vec![row]);
        root.list.select(0);
        root.desktop_services = true;
        let item = root.queue.enqueue(root.selected_key().unwrap(), "send now", 1).unwrap();
        root.queue.send_now(&item.id).unwrap();
        root.queue_selected = Some(item.id);
        root.dispatch("queue.sendNow").unwrap();
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), "send now");
    }

    #[test]
    fn queue_send_now_without_desktop_services_sends_mid_turn_without_interrupting() {
        use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, StartParams, TurnOutcome};
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        let mut script = FakeScript::new("native-queue");
        script.capabilities = Capabilities { steer: false, mid_turn_prompt: true, ..Capabilities::all() };
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        let mut root = RootView::new();
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            service_tier: None,
            side_session: false,
            account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            effort: None, location: Location::Native,
        }).unwrap();
        supervisor.send(&thread, "working").unwrap();
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        root.live.refresh();
        root.list = SessionList::new(vec![session(&thread.0, "queue", TurnStatus::Running)]);
        root.list.select(0);
        let key = root.selected_key().unwrap();
        let first = root.queue.enqueue(key.clone(), "wait in queue", 1).unwrap();
        let selected = root.queue.enqueue(key.clone(), "change direction", 2).unwrap();
        root.queue_selected = Some(selected.id);
        root.dispatch("queue.sendNow").unwrap();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
            if matches!(&event, AgentEvent::Item { text, .. } if text == "change direction") { break; }
        }
        assert_eq!(root.queue.list(&key), [first]);
        assert!(root.queue_send_now_item.is_empty());
    }

    #[test]
    fn queue_send_now_matches_the_displayed_action() {
        use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, SessionStatus, StartParams, TurnOutcome};
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        for (can_steer, attach_image) in [(true, false), (false, false), (true, true)] {
            let mut script = FakeScript::new("native-queue");
            script.capabilities.steer = can_steer;
            script.rules.push(FakeRule {
                text: "working".into(),
                events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
            });
            let mut root = RootView::new();
            root.live = LivePanel::fake(script);
            let supervisor = root.live.supervisor_handle().unwrap();
            let (tx, rx) = mpsc::channel();
            supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
            let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
                side_session: false,
                account_profile: None,
                cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
                permission_mode: hisyocode_core::session::PermissionMode::Supervised,
                initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
                effort: None, location: Location::Native,
            }).unwrap();
            supervisor.send(&thread, "working").unwrap();
            while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
            root.live.refresh();
            root.list = SessionList::new(vec![session(&thread.0, "queue", TurnStatus::Running)]);
            root.list.select(0);
            let key = root.selected_key().unwrap();
            root.composer.send_mode = "steer".into();
            root.composer.set_draft("adjust the plan");
            root.dispatch("composer.send").unwrap();
            if can_steer {
                loop {
                    let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
                    if matches!(event, AgentEvent::Title { .. }) { continue; }
                    assert_eq!(event, AgentEvent::Warning { message: "adjust the plan".into() });
                    break;
                }
            } else {
                let queued = root.queue.list(&key);
                assert_eq!(queued[0].text, "adjust the plan");
                root.queue.remove(&queued[0].id).unwrap();
            }
            assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
            let first = root.queue.enqueue(key.clone(), "wait in queue", 1).unwrap();
            let images = if attach_image { vec!["queued.png".into()] } else { Vec::new() };
            let selected = root.queue.enqueue_prompt(key.clone(), "change direction", images, 2).unwrap();
            root.queue_selected = Some(selected.id.clone());
            let (action, _) = root.queue_send_plan(root.selected_queue_item().unwrap()).unwrap();
            assert_eq!(action.label(), if can_steer { "作業中に送る" } else { "中断して送る" });
            let result = root.dispatch_with_queue_action("queue.sendNow", Some(action));
            if attach_image {
                // FakeLive advertises steering but rejects a multipart steering prompt.
                assert_eq!(result.unwrap_err(), "この操作に未対応");
                assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
                assert!(root.queue_is_held());
                assert_eq!(root.queue.list(&key), [selected, first]);
                continue;
            }
            result.unwrap();

            let event = loop {
                let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
                if !matches!(event, AgentEvent::Title { .. }) {
                    break event;
                }
            };
            if can_steer {
                assert_eq!(event, AgentEvent::Warning {
                    message: "change direction".into(),
                });
                assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
            } else {
                assert_eq!(event, AgentEvent::TurnCompleted {
                    turn_id: "original".into(), outcome: TurnOutcome::Interrupted,
                });
                assert_eq!(root.queue.list(&key)[0].text, "change direction");
                root.live.refresh();
                root.flush_queue();
                assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
                    AgentEvent::Item { text, .. } if text == "change direction"));
            }
            assert_eq!(root.queue.list(&key), [first]);
        }
    }

    #[test]
    fn existing_send_waits_for_cache_compaction_and_sends_after_failure() {
        use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, ItemKind, SessionStatus, StartParams, TurnOutcome};
        use hisyocode_core::session::ContextWindow;
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        for outcome in [TurnOutcome::Completed, TurnOutcome::Failed { message: "圧縮のテストエラー".into() }] {
            let mut script = FakeScript::new("native-cache");
            script.provider_id = Some("claude".into());
            script.rules.push(FakeRule {
                text: "/compact".into(),
                events: vec![
                    AgentEvent::TurnStarted { turn_id: "compact".into() },
                    AgentEvent::Item {
                        turn_id: "compact".into(), item_id: "compact-command".into(),
                        phase: hisyocode_core::agent::ItemPhase::Completed, kind: ItemKind::UserMessage,
                        text: "/compact".into(), exit_code: None, outcome: None,
                    },
                    AgentEvent::Approval { request: ApprovalRequest {
                        id: "compact-gate".into(), turn_id: "compact".into(),
                        item_id: None, kind: ApprovalKind::Other { summary: "hold compaction".into() }, detail: None, reason: None, diff: None,
                    } },
                    AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: outcome.clone() },
                ],
            });
            script.rules.push(FakeRule {
                text: "続きの質問".into(),
                events: vec![AgentEvent::TurnCompleted { turn_id: "send".into(), outcome: TurnOutcome::Completed }],
            });
            let mut root = RootView::with_sessions(Vec::new());
            root.live = LivePanel::fake(script);
            let supervisor = root.live.supervisor_handle().unwrap();
            let thread = supervisor.start(&ProviderId("claude".into()), StartParams {
                side_session: false,
                account_profile: None,
                cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
                permission_mode: hisyocode_core::session::PermissionMode::Supervised,
                initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
                effort: None, location: Location::Native,
            }).unwrap();
            let mut history = session(&thread.0, "cache", TurnStatus::Completed);
            history.agent = AgentKind::Claude;
            history.context = Some(ContextWindow { used: 250_000, max: None, auto_compact_threshold: None });
            history.turns[0].items.push(TurnItem::AssistantMessage { text: "前の応答".into() });
            history.turns[0].completed_at = Some(crate::sidebar::now_ms() - 61 * 60_000);
            root.list = SessionList::new(vec![history]);
            root.list.select(0);
            root.live.refresh();
            root.desktop_services = true;
            root.composer.set_draft("続きの質問");
            let key = root.selected_key().unwrap();
            let (tx, rx) = mpsc::channel();
            let subscription = supervisor.subscribe(Arc::new(move |event| {
                if !matches!(&event.event, AgentEvent::Title { .. })
                    && !matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "/compact")
                {
                    let _ = tx.send(event.event.clone());
                }
            }));
            root.send_composer_inner(false).unwrap();
            assert!(root.thread_send_pending(&key));
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::CacheCompactionStarted);
            assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
                AgentEvent::TurnStarted { turn_id } if turn_id == "compact"));
            assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Approval { .. }));
            assert!(root.is_selected_busy());
            assert!(matches!(supervisor.status(&thread), Some(SessionStatus::Running | SessionStatus::WaitingApproval)));
            assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "prompt sent during compaction");
            supervisor.approve(&thread, "compact-gate", ApprovalDecision::Accept).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
                AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: outcome.clone() });
            assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
                AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "続きの質問"));
            refresh::wait_agent_jobs(&mut root);
            assert!(!root.thread_send_pending(&key));
            assert!(root.composer.draft.is_empty());
            assert!(root.fill.status.is_none());

            let events = supervisor.events_since(&thread, 0).unwrap().events;
            let transcript = hisyocode_core::event_replay::session_from_events(&thread.0, None, &events);
            let items = transcript.turns.iter().flat_map(|turn| &turn.items).collect::<Vec<_>>();
            assert!(!items.iter().any(|item| matches!(item, TurnItem::UserMessage { text } if text == "/compact")));
            assert_eq!(items.iter().filter(|item| matches!(item, TurnItem::Notice { text }
                if text == "送信前に圧縮")).count(), 1);
            assert_eq!(items.iter().filter(|item| matches!(item, TurnItem::Error { message, .. }
                if message == "圧縮のテストエラー")).count(), usize::from(matches!(outcome, TurnOutcome::Failed { .. })));
            supervisor.unsubscribe(subscription);
        }
    }

    #[test]
    fn created_owned_thread_keeps_its_key_when_history_loads() {
        use hisyocode_core::agent::{FakeScript, location::Location};
        let mut root = RootView::with_sessions(vec![session("old", "old", TurnStatus::Completed)]);
        let mut script = FakeScript::new("native-9");
        script.provider_id = Some("codex".into());
        root.live = crate::live::LivePanel::fake(script);
        root.dispatch("thread.new").unwrap();
        root.new_thread.cwd = "/home/work".into();
        root.composer.set_draft("最初の質問");
        root.dispatch("composer.send").unwrap();
        let id = root.live.threads[0].thread_id.clone();
        let first_key = root.selected_key().unwrap();
        assert_eq!(root.list.selected_session().unwrap().id.0, id.0);
        assert!(root.visible_sidebar_keys().contains(&first_key));
        assert_eq!(root.local_approval_thread(), Some(id.clone()));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while root.live.threads[0].native_session_id.is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
            root.live.refresh();
        }
        root.live.threads[0].location = Location::Wsl { distro: "Ubuntu".into() };
        root.refresh_provisional_owned();
        assert_eq!(root.list.selected_session().unwrap().title.as_deref(), Some("最初の質問"));

        let mut recorded = session(&id.0, "最初の質問", TurnStatus::Running);
        root.list = SessionList::new(vec![session("old", "old", TurnStatus::Completed), recorded.clone()]);
        root.reconcile_owned_list();
        root.select_key(&first_key);
        assert!(matches!(&root.pending_prompts[&first_key][0].item,
            TurnItem::UserMessage { text } if text == "最初の質問"));

        recorded.turns[0].items.push(TurnItem::UserMessage { text: "最初の質問".into() });
        root.list = SessionList::new(vec![session("old", "old", TurnStatus::Completed), recorded]);
        root.reconcile_owned_list();
        root.select_key(&first_key);
        assert_eq!(root.list.selected_session().unwrap().id.0, id.0);
        assert_eq!(root.list.sessions.len(), 2);
        assert!(root.provisional_owned.is_empty());
    }

    #[test]
    fn keyboard_follows_sorted_visible_rows_and_open_children() {
        let parent = session("parent", "親", TurnStatus::Running);
        let mut child = session("nested", "子", TurnStatus::Completed);
        child.parent = Some(parent.id.clone());
        let done = session("done", "完了", TurnStatus::Completed);
        let pending = session("pending", "承認", TurnStatus::WaitingApproval);
        let (parent_key, child_key, done_key, pending_key) = (
            ThreadKey::of(&parent), ThreadKey::of(&child), ThreadKey::of(&done), ThreadKey::of(&pending),
        );
        let mut root = RootView::with_sessions(vec![done, child, parent, pending]);
        root.select_key(&pending_key);
        root.handle_key("down").unwrap();
        assert_eq!(root.selected_key(), Some(parent_key.clone()));
        root.handle_key("down").unwrap();
        assert_eq!(root.selected_key(), Some(done_key));
        root.open_children.insert(parent_key.clone(), true);
        root.handle_key("up").unwrap();
        assert_eq!(root.selected_key(), Some(child_key));
        root.handle_key("up").unwrap();
        assert_eq!(root.selected_key(), Some(parent_key));
        assert!(root.reveal_sidebar_selection.get());
    }

    #[gpui::test]
    fn arrow_navigation_scrolls_selected_sidebar_row_into_view(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let sessions = (0..40).map(|index| {
                session(&format!("row-{index:02}"), &format!("Row {index}"), TurnStatus::Completed)
            }).collect();
            RootView::with_sessions(sessions)
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, cx| {
            for _ in 0..30 {
                root.handle_key("down").unwrap();
            }
            assert_eq!(root.selected_key(), Some(ThreadKey("codex/row-29".into())));
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, _| assert!(root.sidebar_scroll.offset().y < px(0.)));
        let row = cx.debug_bounds("thread-codex/row-29").unwrap();
        let viewport = view.update(cx, |root, _| root.sidebar_scroll.bounds());
        assert!(row.top() >= viewport.top() && row.bottom() <= viewport.bottom());
    }

    #[test]
    fn linked_pc_section_is_present_when_empty_and_has_its_own_location_labels() {
        use hisyocode_core::agent::location::Location;
        let mut root = RootView::with_sessions(vec![
            session("working", "作業中", TurnStatus::Running),
            session("done", "作業完了", TurnStatus::Completed),
        ]);
        root.set_remotes(vec![Remote {
            id: "demo".into(), name: "DESKTOP-DEMO".into(), origin: "http://127.0.0.1:1".into(),
            token: String::new(),
        }]);
        let sections = root.sidebar_sections();
        let index = sections.iter().position(|(name, _, _)| name == "@demo").unwrap();
        let folder = sidebar_folder_group(&root, "その他");
        assert_eq!(sections[index - 2].0, format!("{folder}/working"));
        assert_eq!(sections[index - 1].0, format!("{folder}/settled"));
        assert_eq!(sections[index].1, "DESKTOP-DEMO · 再接続中");
        assert!(sections[index].2.is_empty());
        assert!(root.section_open("@demo"));
        assert_eq!(root.remotes[0].location_label(&Location::Native), "DESKTOP-DEMO");
        assert_eq!(root.remotes[0].location_label(&Location::Wsl { distro: "Ubuntu".into() }), "DESKTOP-DEMO · WSL Ubuntu");
    }

    #[test]
    fn wsl_paths_keep_linux_separators_even_when_components_are_rejoined() {
        use std::path::Path;
        assert_eq!(display_path(Path::new(r"\\wsl.localhost\Ubuntu\home\me")), "/home/me");
        assert_eq!(display_path(Path::new("/home/me")), "/home/me");
        assert_eq!(display_path_with_style(Path::new(r"github.com\coil398"), true), "github.com/coil398");
        assert_eq!(display_path(Path::new(r"C:\Users\me")), r"C:\Users\me");
    }

    #[test]
    fn usage_limit_and_folder_open() {
        let mut limited = session_with_user("lim-1", "help");
        limited.turns[0].status = TurnStatus::Failed(ErrorClass::UsageLimit);
        limited.turns[0].items.push(TurnItem::Error {
            class: ErrorClass::UsageLimit,
            message: "limit".into(),
        });
        limited.usage.input = 10;
        limited.usage.output = 2;
        assert!(usage_limited(&limited));

        let dir = std::env::temp_dir().join(format!(
            "hisyocode-open-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut root = RootView::with_sessions(vec![limited]);
        root.open_folder_path(&dir).unwrap();
        assert!(root.new_thread.open);
        assert_eq!(root.new_thread.cwd, dir.display().to_string());
        assert_eq!(root.open_folder_path(std::path::Path::new("/no-such-hisyocode-dir")).unwrap_err(), "フォルダがありません");
        root.toggle_provider("claude");
        let project = root.current_project();
        assert!(!root.providers.is_enabled(&project, "claude"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn slash_command(name: &str, description: &str) -> SlashCommand {
        SlashCommand { name: name.into(), description: description.into() }
    }

    fn completion_thread(id: &str, provider: &str, commands: Vec<SlashCommand>) -> ThreadInfo {
        ThreadInfo {
            parent: None,
            delegated: false,
            account_profile: None,
            thread_id: ThreadId(id.into()),
            provider: ProviderId(provider.into()),
            native_session_id: None,
            status: SessionStatus::Idle,
            pending_approvals_count: 0,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: None,
            available_commands: Some(commands),
        }
    }

    fn root_with_slash_commands(row: Session, commands: Vec<SlashCommand>) -> RootView {
        let thread = completion_thread(&row.id.0, session_list::runtime_name(&row.agent), commands);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.live.threads.push(thread);
        root
    }

    fn scrollable_slash_commands() -> Vec<SlashCommand> {
        (0..20).map(|index| slash_command(&format!("skill-{index:02}"), &format!("説明 {index}"))).collect()
    }

    #[test]
    fn app_slash_executes_before_the_queue_and_fresh_launch() {
        let mut row = session("slash-commands", "Slash", TurnStatus::Running);
        row.agent = AgentKind::Codex;
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.focus = Focus::Composer;
        root.composer.send_mode = "queue".into();
        root.composer.set_draft("/mcp");
        root.handle_key("enter").unwrap();
        assert_eq!(root.panel_tab(), Some(PanelTab::Mcp));
        assert!(root.composer.draft.is_empty());
        assert!(root.queue.threads.is_empty());

        root.open_new_thread().unwrap();
        root.composer.set_draft("/permissions");
        root.dispatch("composer.sendAndNew").unwrap();
        assert_eq!(root.composer_menu, Some(ComposerMenu::Approval));
        assert!(root.composer.draft.is_empty());

        root.composer.set_draft("/status");
        assert_eq!(root.dispatch("composer.send"), Err("スレッドを選んでください".into()));
        assert_eq!(root.composer.draft, "/status");
        root.composer.set_draft("/help");
        root.dispatch("composer.send").unwrap();
        assert_eq!(root.composer.draft, "/");
        assert!(root.slash_commands().iter().any(|command| command.name == "mcp"));
    }

    #[gpui::test]
    fn claude_slash_popup_uses_the_selected_threads_report(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut claude = session("claude-1", "Claude", TurnStatus::Completed);
            claude.agent = AgentKind::Claude;
            let mut other = session("claude-2", "Other Claude", TurnStatus::Completed);
            other.agent = AgentKind::Claude;
            let mut acp = session("acp-1", "Cursor", TurnStatus::Completed);
            acp.agent = AgentKind::Cursor;
            let mut root = RootView::with_sessions(vec![claude, other, acp]);
            root.live.threads = vec![
                completion_thread("claude-1", "claude", vec![
                    slash_command("compact", "Compact context"),
                    slash_command("tools:review", "Review changes"),
                ]),
                completion_thread("claude-2", "claude", vec![slash_command("other-project", "")]),
                completion_thread("acp-1", "cursor", vec![slash_command("acp-command", "ACP description")]),
            ];
            root.select_key(&ThreadKey("claude/claude-1".into()));
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_input("/");
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("slash-completions-popup").is_some());
        assert!(cx.debug_bounds("slash-command-/compact").is_some());
        assert!(cx.debug_bounds("slash-command-/tools:review").is_some());
        assert!(cx.debug_bounds("slash-command-/mcp").is_some());
        assert!(cx.debug_bounds("slash-command-/hisyocode-guide").is_none());

        for (id, selector) in [
            ("claude/claude-2", "slash-command-/other-project"),
            ("cursor/acp-1", "slash-command-/acp-command"),
        ] {
            view.update(cx, |root, cx| {
                root.select_key(&ThreadKey(id.into()));
                root.composer.set_draft("/");
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear());
            assert!(cx.debug_bounds(selector).is_some());
            view.read_with(cx, |root, _| assert_eq!(root.slash_commands().iter().filter(|command| command.name == "mcp").count(), 1));
        }

        view.update(cx, |root, cx| {
            root.select_key(&ThreadKey("claude/claude-1".into()));
            root.live.threads[0].available_commands = Some(vec![slash_command("new-skill", "New skill")]);
            root.composer.set_draft("/");
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("slash-command-/new-skill").unwrap().center();
        cx.simulate_click(row, gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/new-skill "));
    }

    #[gpui::test]
    fn fresh_claude_slash_popup_loads_the_project_before_launch(cx: &mut gpui::TestAppContext) {
        let project = tempfile::tempdir().unwrap();
        let dir = project.path().join(".claude/commands");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fixture-project.md"), "---\ndescription: Project command\n---\n").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.live.providers.push(hisyocode_core::agent::ProviderInfo {
                id: ProviderId("claude".into()),
                capabilities: Capabilities::none(),
                availability: hisyocode_core::agent::Availability::Ready { version: "fixture".into() },
            });
            root.open_folder_path(project.path()).unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_input("/context");
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("slash-command-/context").is_some());
        view.update(cx, |root, cx| {
            root.composer.set_draft("");
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_input("/fixture-project");
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("slash-command-/fixture-project").is_some());
        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "/fixture-project ");
            assert!(root.live.threads.is_empty());
        });
    }

    #[gpui::test]
    fn at_sign_lists_project_files_and_tab_inserts_the_path(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("hisyocode-mention-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("README.md"), "x").unwrap();
        let cwd = dir.display().to_string();
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.new_thread.open = true;
            root.new_thread.cwd = cwd;
            root.focus = Focus::Composer;
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.simulate_input("見て @main");
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("slash-completions-popup").is_some());
        assert!(cx.debug_bounds("slash-command-@src/main.rs").is_some());
        assert!(cx.debug_bounds("slash-command-@README.md").is_none());
        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "見て @src/main.rs "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn attached_image_opens_the_editor_and_done_swaps_in_the_drawn_copy(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("hisyocode-annotate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("shot.png");
        image::RgbaImage::from_pixel(200, 100, image::Rgba([255, 255, 255, 255])).save(&source).unwrap();
        let (base, attached) = (dir.clone(), source.clone());
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(base);
            root.new_thread.open = true;
            root.composer.attachments.push(Attachment::read(&attached, true).unwrap());
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let open = cx.debug_bounds("composer-attachment-open").unwrap().center();
        cx.simulate_click(open, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let area = cx.debug_bounds("annotate-image").expect("editor is open");
        let (from, to) = (area.origin + gpui::point(px(20.), px(20.)), area.origin + gpui::point(px(120.), px(60.)));
        cx.simulate_event(gpui::MouseMoveEvent { position: from, ..Default::default() });
        cx.simulate_event(gpui::MouseDownEvent { position: from, button: gpui::MouseButton::Left, click_count: 1, ..Default::default() });
        cx.simulate_event(gpui::MouseMoveEvent { position: to, pressed_button: Some(gpui::MouseButton::Left), ..Default::default() });
        cx.simulate_event(gpui::MouseUpEvent { position: to, button: gpui::MouseButton::Left, click_count: 1, ..Default::default() });
        cx.update(|window, cx| window.draw(cx).clear());
        let done = cx.debug_bounds("annotate-done").unwrap().center();
        cx.simulate_click(done, gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |root, _| {
            assert!(root.annotation.is_none());
            let [item] = root.composer.attachments.as_slice() else { panic!("{:?}", root.composer.attachments) };
            assert_ne!(item.path, source);
            let drawn = image::open(&item.path).unwrap().to_rgba8();
            assert_eq!(drawn.dimensions(), (200, 100));
            assert!(drawn.pixels().any(|pixel| pixel.0 != [255, 255, 255, 255]));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn goal_banner_shows_progress_and_controls_only_for_supported_running_threads(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeScript};
        use hisyocode_core::session::{GoalStatus, ThreadGoal};
        let goal = ThreadGoal {
            objective: "配信準備を進める".into(), status: GoalStatus::Active,
            tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
        };
        let mut script = FakeScript::new("goal-native");
        script.capabilities.goal_pause = true;
        script.after_start.push(AgentEvent::GoalUpdated { goal });
        let mut live = LivePanel::fake(script);
        live.cwd = "/tmp/example".into();
        let thread = live.start().unwrap();
        let refresh_goal = |root: &mut RootView, thread: &ThreadId, status: Option<GoalStatus>| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                root.live.refresh();
                let window = root.live.events_since(thread, 0).unwrap();
                let goal = window.events.iter().rev().find_map(|event| match &event.event {
                    AgentEvent::GoalUpdated { goal } => Some(Some(goal.clone())),
                    AgentEvent::GoalCleared => Some(None),
                    _ => None,
                });
                if let Some(goal) = goal.filter(|goal| goal.as_ref().map(|goal| goal.status) == status) {
                    root.list.selected_session_mut().unwrap().goal = goal;
                    break;
                }
                assert!(Instant::now() < deadline, "goal event missing for {status:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        live.providers[0].capabilities.goal_pause = false;
        let session_id = thread.0.clone();
        let (view, cx) = cx.add_window_view(move |_, _| {
            let row = session(&session_id, "目標", TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.live = live;
            root
        });
        cx.simulate_resize(size(px(960.), px(640.)));
        view.update(cx, |root, cx| { refresh_goal(root, &thread, Some(GoalStatus::Active)); cx.notify(); });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        for selector in ["thread-goal-banner", "thread-goal-objective", "thread-goal-status-目標を追跡中",
            "thread-goal-tokens-250 / 1k (25%)", "thread-goal-progress", "thread-goal-time-1 分未満"] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }

        assert!(cx.debug_bounds("thread.goalPause").is_none());
        assert!(cx.debug_bounds("thread.goalResume").is_none());
        assert!(cx.debug_bounds("thread.goalClear").is_none());

        view.update(cx, |root, cx| { root.live.providers[0].capabilities.goal_pause = true; cx.notify(); });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        for (command, status) in [
            ("thread.goalPause", Some(GoalStatus::Paused)),
            ("thread.goalResume", Some(GoalStatus::Active)),
            ("thread.goalClear", None),
        ] {
            let button = cx.debug_bounds(command).unwrap_or_else(|| panic!("missing {command}"));
            cx.simulate_click(button.center(), gpui::Modifiers::default());
            view.update(cx, |root, cx| { refresh_goal(root, &thread, status); cx.notify(); });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            if status == Some(GoalStatus::Paused) {
                assert!(cx.debug_bounds("thread-goal-status-一時停止中").is_some());
            }
        }
        view.update(cx, |root, cx| assert!(root.render_thread_goal(cx).is_none()));
    }

    #[gpui::test]
    fn goal_banner_follows_replayed_updates_and_clear(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, ThreadEvent};
        use hisyocode_core::event_replay::{merge_sessions, session_from_events};
        use hisyocode_core::session::{GoalStatus, ThreadGoal};

        let id = "goal-replay";
        let event = |seq, event| ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq, event };
        let goal = ThreadGoal {
            objective: "配信準備を進める".into(), status: GoalStatus::Active,
            tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
        };
        let updated = event(1, AgentEvent::GoalUpdated { goal });
        let cleared = event(2, AgentEvent::GoalCleared);
        let scanned = session(id, "目標", TurnStatus::Completed);
        let owned = session_from_events(id, None, std::slice::from_ref(&updated));
        let rows = merge_sessions(vec![scanned], vec![owned]);
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(rows);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(640.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("thread-goal-banner").is_some());

        view.update(cx, |root, cx| {
            let previously_listed = root.list.selected_session().unwrap().clone();
            let owned = session_from_events(id, None, &[updated, cleared]);
            let row = merge_sessions(vec![previously_listed], vec![owned]).pop().unwrap();
            root.list.set_detail(row);
            assert!(root.render_thread_goal(cx).is_none());
        });
    }

    #[gpui::test]
    fn slash_completion_click_applies_command_and_focuses_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = root_with_slash_commands(
                session("slash-click", "Slash", TurnStatus::Completed),
                vec![slash_command("zyx-skill", "独自手順")],
            );
            root.composer.set_draft("/zyx");
            root.focus = Focus::List;
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let item = cx.debug_bounds("slash-item-0").unwrap().center();
        cx.simulate_click(item, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |root, _| {
            assert_eq!(root.focus, Focus::Composer);
            assert!(
                root.composer.draft.starts_with("/zyx-skill"),
                "{}",
                root.composer.draft
            );
        });
    }

    #[gpui::test]
    fn slash_completion_wheel_scrolls_past_ten_rows(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = root_with_slash_commands(
                session("slash-list", "Slash", TurnStatus::Completed), scrollable_slash_commands(),
            );
            root.composer.set_draft("/");
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let list = cx.debug_bounds("slash-completion-list").unwrap();
        let row_height = cx.debug_bounds("slash-item-0").unwrap().size.height;
        assert_eq!(list.size.height, row_height * 10.);
        let position = list.center();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), -(row_height * 8.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("slash-item-15").expect("row 15 should be visible after scrolling");
        let list = cx.debug_bounds("slash-completion-list").unwrap();
        assert!(row.top() >= list.top() && row.bottom() <= list.bottom());
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/"));
    }

    #[gpui::test]
    fn slash_completion_down_keeps_highlighted_row_visible(cx: &mut gpui::TestAppContext) {
        let (_view, cx) = cx.add_window_view(|_, _| {
            let mut root = root_with_slash_commands(
                session("slash-list", "Slash", TurnStatus::Completed), scrollable_slash_commands(),
            );
            root.composer.set_draft("/");
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        for _ in 0..15 {
            cx.simulate_keystrokes("down");
            cx.update(|window, cx| window.draw(cx).clear());
        }
        let row = cx.debug_bounds("slash-item-15").expect("highlighted row should be rendered");
        let list = cx.debug_bounds("slash-completion-list").unwrap();
        assert!(row.top() >= list.top() && row.bottom() <= list.bottom());
    }

    #[gpui::test]
    fn slash_completion_wheel_does_not_scroll_transcript(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = root_with_slash_commands(
                session_with_user("slash-scroll", "本文\n".repeat(80).as_str()), scrollable_slash_commands(),
            );
            root.composer.set_draft("/");
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let before = view.read_with(cx, |root, _| root.detail_scroll.offset());
        let list = cx.debug_bounds("slash-completion-list").unwrap();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: list.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-300.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let after = view.read_with(cx, |root, _| root.detail_scroll.offset());
        assert_eq!(after, before);
    }

    #[gpui::test]
    fn close_buttons_dismiss_find_bar_right_panel_and_error_banner(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session(
                "s1",
                "閉じる確認",
                TurnStatus::Completed,
            )]);
            root.list.select(0);
            root.find.open = true;
            root.focus = Focus::Find;
            root.show_panel_tab(PanelTab::Files);
            root.last_error = Some("エラー本文\n詳細".into());
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let find_close = cx.debug_bounds("find-close").unwrap().center();
        cx.simulate_click(find_close, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let panel_close = cx.debug_bounds("right-panel-close").unwrap().center();
        cx.simulate_click(panel_close, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let error_close = cx.debug_bounds("conversation-error-close").unwrap().center();
        cx.simulate_click(error_close, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        view.read_with(cx, |root, _| {
            assert!(!root.find.open);
            assert_eq!(root.panel_tab(), None);
            assert!(root.last_error.is_none());
        });
    }

    #[test]
    fn toolbar_button_suppresses_empty_and_duplicate_tooltips() {
        assert_eq!(toolbar_button_tooltip("更新", ""), None);
        assert_eq!(toolbar_button_tooltip("更新", "更新"), None);
        assert_eq!(toolbar_button_tooltip("更新", "再確認"), Some("再確認"));
        let theme = Theme::current();
        let _ = toolbar_button("tb-empty", "更新", "", theme);
        let _ = toolbar_button("tb-same", "更新", "更新", theme);
        let _ = toolbar_button("tb-diff", "更新", "再確認", theme);
    }

    #[gpui::test]
    fn floating_composer_popups_open_above_triggers_without_focus_shift(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut thread = session(
                "s-popup",
                "ポップアップ位置",
                TurnStatus::Completed,
            );
            thread.agent = AgentKind::Claude;
            let mut root = RootView::with_sessions(vec![thread]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());

        let approval_trigger = cx.debug_bounds("composer-approval").unwrap();
        cx.simulate_click(approval_trigger.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());

        let popup_bounds = cx.debug_bounds("composer-permissions-popup").unwrap();
        let composer = cx.debug_bounds("composer").unwrap();
        assert!((composer.top() - popup_bounds.bottom() - crate::theme::SP_1_5).abs() <= px(1.),
            "popup={popup_bounds:?} composer={composer:?}");
        let last = cx.debug_bounds("permission-option-3").unwrap();
        let bottom_padding = crate::theme::SP_1 + px(1.);
        assert!((popup_bounds.bottom() - last.bottom() - bottom_padding).abs() <= px(1.),
            "popup={popup_bounds:?} last={last:?}");
        let opt0_before = cx.debug_bounds("permission-option-0").unwrap();
        let opt1_before = cx.debug_bounds("permission-option-1").unwrap();
        assert!(opt0_before.bottom() <= opt1_before.top());

        cx.simulate_keystrokes("down");
        cx.update(|window, cx| window.draw(cx).clear());
        let opt0_after = cx.debug_bounds("permission-option-0").unwrap();
        let opt1_after = cx.debug_bounds("permission-option-1").unwrap();
        assert_eq!(opt0_before, opt0_after);
        assert_eq!(opt1_before, opt1_after);

        cx.simulate_resize(gpui::size(px(1380.), px(1480.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let tall_composer = cx.debug_bounds("composer").unwrap();
        let tall_popup = cx.debug_bounds("composer-permissions-popup").unwrap();
        assert!((tall_composer.top() - tall_popup.bottom() - crate::theme::SP_1_5).abs() <= px(1.));
        assert_eq!(tall_popup.size.height, popup_bounds.size.height);

        view.update(cx, |root, cx| {
            root.toggle_composer_menu(ComposerMenu::Actions);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let composer = cx.debug_bounds("composer").unwrap();
        let actions_menu = cx.debug_bounds("composer-actions-menu").unwrap();
        assert!(
            actions_menu.bottom() <= composer.top(),
            "actions menu bottom {:?} overlaps composer top {:?}",
            actions_menu.bottom(),
            composer.top()
        );

        let (_, shorter) = cx.add_window_view(|_, _| {
            let mut thread = session("s-popup-short", "ポップアップ位置", TurnStatus::Completed);
            thread.agent = AgentKind::Cursor;
            let mut root = RootView::with_sessions(vec![thread]);
            root.list.select(0);
            root
        });
        shorter.simulate_resize(gpui::size(px(960.), px(720.)));
        shorter.update(crate::ui_diagnostics::draw_for_bounds);
        let trigger = shorter.debug_bounds("composer-approval").unwrap();
        shorter.simulate_click(trigger.center(), gpui::Modifiers::default());
        shorter.update(crate::ui_diagnostics::draw_for_bounds);
        let panel = shorter.debug_bounds("composer-permissions-popup").unwrap();
        let last = shorter.debug_bounds("permission-option-2").unwrap();
        let composer = shorter.debug_bounds("composer").unwrap();
        assert!((composer.top() - panel.bottom() - crate::theme::SP_1_5).abs() <= px(1.));
        assert!((panel.bottom() - last.bottom() - bottom_padding).abs() <= px(1.));
        assert!(panel.size.height < popup_bounds.size.height);
    }

    #[gpui::test]
    fn settings_color_theme_switches_and_persists_isolated(
        cx: &mut gpui::TestAppContext,
    ) {
        struct ResetTheme;
        impl Drop for ResetTheme {
            fn drop(&mut self) {
                Theme::set_preset(ThemePreset::Default);
                Theme::set_light(false);
            }
        }
        let _reset = ResetTheme;

        let dir = std::env::temp_dir().join(format!(
            "hisyocode-theme-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pairing = dir.join("pairing");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.settings = crate::settings::Settings::with_pairing_file(pairing);
            root.settings.provider_status_loaded = true;
            root.dispatch("settings.open").unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());

        let claude_btn = cx.debug_bounds("settings-color-theme-claude").unwrap();
        cx.simulate_click(claude_btn.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |root, _| {
            assert_eq!(root.settings.theme_preset, ThemePreset::Claude);
            assert_eq!(Theme::current(), ThemePreset::Claude.theme(false));
        });
        assert_eq!(
            std::fs::read_to_string(dir.join("ui-theme")).unwrap(),
            "dark:claude"
        );

        let agy_btn = cx.debug_bounds("settings-color-theme-antigravity").unwrap();
        cx.simulate_click(agy_btn.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |root, _| {
            assert_eq!(root.settings.theme_preset, ThemePreset::Antigravity);
            assert_eq!(Theme::current(), ThemePreset::Antigravity.theme(false));
        });

        view.update(cx, |root, cx| {
            root.dispatch("settings.colorTheme.codex").unwrap();
            root.dispatch("settings.toggleTheme").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        view.read_with(cx, |root, _| {
            assert_eq!(root.settings.theme_preset, ThemePreset::Codex);
            assert!(root.settings.light);
            assert_eq!(Theme::current(), ThemePreset::Codex.theme(true));
        });
        assert_eq!(
            std::fs::read_to_string(dir.join("ui-theme")).unwrap(),
            "light:codex"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
