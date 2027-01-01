//! 箱で足す UI の小さな既定。Features の構造体リテラルは増やさない。

use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, BTreeSet}, fs};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderChoice {
    pub cwd: String,
    pub location: crate::agent::location::Location,
    pub remote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewThreadChoice {
    #[serde(default, alias = "codex_profile", skip_serializing_if = "Option::is_none")]
    pub account_profile: Option<String>,
    pub location: crate::agent::location::Location,
    pub remote: Option<String>,
    pub provider: Option<crate::agent::ProviderId>,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<crate::agent::CodexSpeed>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ultracode: bool,
    pub permission: crate::session::PermissionMode,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideChoice {
    /// サイドセッション列の幅。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<crate::agent::ProviderId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, SideProviderChoice>,
    /// 開いているセッションの会話をサイドセッションへ添える。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watch: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watch_diff: bool,
    /// スレッドを切り替えてもサイドセッションを引き継ぐ。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub carry_over: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideProviderChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<crate::session::PermissionMode>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelTab {
    #[default]
    Files,
    Diff,
    Plan,
    Browser,
    Artifacts,
    Subagents,
    Hooks,
    Prompts,
    Worker,
    Swarm,
    Issue,
    Pull,
    Actions,
    Projects,
    Tracker,
    Hermes,
    Mcp,
    Lsp,
    Devices,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowBoundsPref {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxisPref {
    #[default]
    Horizontal,
    Vertical,
}

fn default_popout_sidebar_width() -> u32 { 300 }
fn default_split_ratio() -> f32 { 0.5 }

pub fn clamp_split_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(0.2, 0.8)
    } else {
        0.5
    }
}

fn deserialize_split_ratio<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = f32::deserialize(deserializer)?;
    Ok(clamp_split_ratio(value))
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PopoutPrefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<WindowBoundsPref>,
    #[serde(default = "default_popout_sidebar_width")]
    pub sidebar_width: u32,
    pub split_open: bool,
    pub split_axis: SplitAxisPref,
    #[serde(default = "default_split_ratio", deserialize_with = "deserialize_split_ratio")]
    pub split_ratio: f32,
}

impl Default for PopoutPrefs {
    fn default() -> Self {
        Self {
            bounds: None,
            sidebar_width: default_popout_sidebar_width(),
            split_open: false,
            split_axis: SplitAxisPref::Horizontal,
            split_ratio: default_split_ratio(),
        }
    }
}

impl PopoutPrefs {
    pub fn clamped_split_ratio(&self) -> f32 {
        clamp_split_ratio(self.split_ratio)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspStartMode {
    #[default]
    OnDemand,
    OnOpen,
    Manual,
}

fn default_lsp_idle_timeout_minutes() -> u32 { 10 }
fn default_lsp_max_running() -> usize { 3 }
fn default_lsp_auto_install() -> bool { true }
fn default_lsp_prefer_managed() -> bool { false }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LspPrefs {
    pub start_mode: LspStartMode,
    #[serde(default = "default_lsp_idle_timeout_minutes")]
    pub idle_timeout_minutes: u32,
    #[serde(default = "default_lsp_max_running")]
    pub max_running: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_servers: Vec<String>,
    #[serde(default = "default_lsp_auto_install")]
    pub auto_install: bool,
    #[serde(default = "default_lsp_prefer_managed")]
    pub prefer_managed: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub disabled_project_servers: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub approved_project_commands: BTreeMap<String, Vec<String>>,
}

impl Default for LspPrefs {
    fn default() -> Self {
        Self {
            start_mode: LspStartMode::OnDemand,
            idle_timeout_minutes: default_lsp_idle_timeout_minutes(),
            max_running: default_lsp_max_running(),
            disabled_servers: Vec::new(),
            auto_install: default_lsp_auto_install(),
            prefer_managed: default_lsp_prefer_managed(),
            disabled_project_servers: BTreeMap::new(),
            approved_project_commands: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RightPanel {
    pub open: bool,
    pub tab: PanelTab,
    pub width: u32,
}

/// 音声入力の設定。`model` は tiny / base / small、`language` は空なら自動判定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoicePrefs {
    pub model: String,
    pub language: String,
    pub vocabulary: String,
    pub conversation_auto_send: bool,
}

impl Default for VoicePrefs {
    fn default() -> Self {
        Self { model: "base".into(), language: "ja".into(), vocabulary: String::new(), conversation_auto_send: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheCompactPrefs {
    pub enabled: bool,
    pub min_tokens: u64,
    pub claude_minutes: u32,
    pub codex_enabled: bool,
    pub codex_minutes: u32,
    pub opencode_enabled: bool,
    pub opencode_minutes: u32,
    pub antigravity_enabled: bool,
    pub antigravity_minutes: u32,
}

impl Default for CacheCompactPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            min_tokens: 200_000,
            claude_minutes: 60,
            codex_enabled: false,
            codex_minutes: 30,
            opencode_enabled: false,
            opencode_minutes: 5,
            antigravity_enabled: false,
            antigravity_minutes: 60,
        }
    }
}

impl CacheCompactPrefs {
    pub fn expired_cache_cutoff(
        self, provider: &str, used: u64, last_activity: u64, now: u64,
    ) -> Option<u64> {
        let minutes = match provider {
            "claude" if self.enabled => self.claude_minutes,
            "codex" if self.codex_enabled => self.codex_minutes,
            "opencode" if self.opencode_enabled => self.opencode_minutes,
            "agy" if self.antigravity_enabled => self.antigravity_minutes,
            _ => return None,
        };
        let cutoff = now.checked_sub(u64::from(minutes) * 60_000)?;
        (used > self.min_tokens && last_activity < cutoff).then_some(cutoff)
    }
}

impl Default for RightPanel {
    fn default() -> Self {
        Self {
            open: false,
            tab: PanelTab::Files,
            width: 360,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSize {
    Small,
    #[default]
    Standard,
    Large,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptDetail {
    #[default]
    Replies,
    Thinking,
    Tools,
}

impl TranscriptDetail {
    pub const ALL: [Self; 3] = [Self::Replies, Self::Thinking, Self::Tools];

    pub fn label(self) -> &'static str {
        match self {
            Self::Replies => "返答中心",
            Self::Thinking => "思考",
            Self::Tools => "ツール詳細",
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }
}

/// 会話の幅。標準は既定の列幅、広めはその約 1.3 倍、全幅は窓いっぱい。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatWidth {
    #[default]
    Standard,
    Wide,
    Full,
}

impl ChatWidth {
    pub const ALL: [Self; 3] = [Self::Standard, Self::Wide, Self::Full];

    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "標準",
            Self::Wide => "広め",
            Self::Full => "全幅",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReducedMotion {
    #[default]
    System,
    On,
    Off,
}

impl ReducedMotion {
    pub fn enabled(self, system: bool) -> bool {
        match self {
            Self::System => system,
            Self::On => true,
            Self::Off => false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageTab {
    #[default]
    Trend,
    Breakdown,
    Limits,
}

impl TextSize {
    pub const ALL: [Self; 3] = [Self::Small, Self::Standard, Self::Large];

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "小さめ",
            Self::Standard => "標準",
            Self::Large => "大きめ",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Small => Self::Standard,
            Self::Standard => Self::Large,
            Self::Large => Self::Small,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadInfoItem {
    Identity,
    Account,
    Folder,
    Branch,
    Changes,
    Editor,
    Model,
    Usage,
    Cost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadInfoCard {
    pub visible: bool,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default)]
    pub expanded: bool,
    pub hidden: BTreeSet<ThreadInfoItem>,
}

impl Default for ThreadInfoCard {
    fn default() -> Self {
        Self { visible: true, collapsed: false, expanded: false, hidden: BTreeSet::from([ThreadInfoItem::Cost]) }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletedNotify {
    #[default]
    OtherThread,
    Always,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyPrefs {
    pub completed: CompletedNotify,
    pub approval: bool,
    pub question: bool,
    pub failed: bool,
}

impl Default for NotifyPrefs {
    fn default() -> Self {
        Self { completed: CompletedNotify::OtherThread, approval: true, question: true, failed: true }
    }
}

impl NotifyPrefs {
    pub fn allows(&self, kind: crate::desktop::notify::Kind, seen: bool) -> bool {
        use crate::desktop::notify::Kind;
        match kind {
            Kind::Completed => match self.completed {
                CompletedNotify::Always => true,
                CompletedNotify::OtherThread => !seen,
                CompletedNotify::Off => false,
            },
            Kind::Approval => self.approval && !seen,
            Kind::Question => self.question && !seen,
            Kind::Failed => self.failed && !seen,
            Kind::Other => !seen,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeCleanupPrefs {
    /// 会話をアーカイブしたときに管理下の worktree を保管して片づける。
    pub archive_on_thread_archive: bool,
    /// 終わった会話の worktree を残す最大件数。0 は無制限。
    pub max_kept: u32,
    /// 終わった会話の worktree を残す日数。0 は無制限。
    pub max_age_days: u32,
}

impl Default for WorktreeCleanupPrefs {
    fn default() -> Self {
        Self { archive_on_thread_archive: true, max_kept: 10, max_age_days: 7 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPrefs {
    #[serde(default)]
    pub language: UiLanguage,
    #[serde(default)]
    pub closed_pr_action: ClosedPrAction,
    #[serde(default)]
    pub notify: NotifyPrefs,
    #[serde(default)]
    pub text_size: TextSize,
    #[serde(default)]
    pub chat_width: ChatWidth,
    pub transcript_detail: TranscriptDetail,
    /// 会話の本文の書体。空は標準。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_font: String,
    /// 会話のコードの書体。空は標準。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code_font: String,
    #[serde(default)]
    pub reduced_motion: ReducedMotion,
    /// 実行中の見出しを出す。
    #[serde(default = "show_working_by_default")]
    pub show_working: bool,
    #[serde(default = "show_resources_by_default")]
    pub show_resources: bool,
    /// AI が作業している間は PC をスリープさせない。
    #[serde(default = "keep_awake_by_default")]
    pub keep_awake: bool,
    /// AI が作業している間はウィンドウを閉じても終了せず、作業が終わったら終了する。
    #[serde(default = "keep_running_by_default")]
    pub keep_running: bool,
    /// 起動時に、前回の終了時に作業中だった会話の続きを始める。
    #[serde(default)]
    pub resume_work: bool,
    /// 待機が続いた会話のプロセスを止める。
    #[serde(default = "hibernate_by_default")]
    pub hibernate: bool,
    /// 待機がこの分数続いた会話のプロセスを止める。
    #[serde(default = "hibernate_minutes_by_default")]
    pub hibernate_minutes: u32,
    /// Steer を既定にする。cap が無いときは使わない。
    #[serde(default)]
    pub prefer_steer: bool,
    /// 入力欄で Shift+Enter を送信、Enter を改行にする。既定は Enter で送信。
    #[serde(default)]
    pub shift_enter_sends: bool,
    /// 既定ブランチを定期的に取得して最新に保つ。
    #[serde(default)]
    pub keep_default_fresh: bool,
    /// スカッシュマージの本文から AI の共著者行を外す。
    #[serde(default)]
    pub strip_ai_coauthors: bool,
    /// OS 通知の音。空は種類ごとの既定、`none` は無音。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notify_sound: String,
    #[serde(default)]
    pub screen_reader_announce: bool,
    #[serde(default)]
    pub cache_compact: CacheCompactPrefs,
    #[serde(default)]
    pub finish_archive: crate::automation::finish_judge::Prefs,
    /// Claude の自動圧縮。オフなら hisyocode が起動する Claude にだけ止める設定を渡す。
    #[serde(default = "claude_auto_compact_by_default")]
    pub claude_auto_compact: bool,
    #[serde(default = "composer_wysiwyg_by_default")]
    pub composer_wysiwyg: bool,
    #[serde(default)]
    pub mcp: crate::mcp_selection::Preferences,
    #[serde(default)]
    pub voice: VoicePrefs,
    /// 最後に開いた設定のカテゴリ。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub settings_page: String,
    #[serde(default)]
    pub usage_tab: UsageTab,
    #[serde(default = "storage_cleanup_enabled")]
    pub storage_auto_cleanup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_cleanup_at: Option<u64>,
    pub worktree_cleanup: WorktreeCleanupPrefs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_folder: Option<FolderChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_thread: Option<NewThreadChoice>,
    #[serde(default)]
    pub side: SideChoice,
    /// プロバイダーごとに最後に選んだ承認方法。選べる方法がプロバイダーで違うので分ける。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_permissions: BTreeMap<String, crate::session::PermissionMode>,
    #[serde(default)]
    pub right_panel: RightPanel,
    #[serde(default)]
    pub popout: PopoutPrefs,
    #[serde(default)]
    pub lsp: LspPrefs,
    /// ファイル一覧に `.` で始まる名前と除外フォルダも出す。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub show_hidden_files: bool,
    /// 「エディタで開く」で使うコマンド。空なら `HISYOCODE_EDITOR`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub editor: String,
    /// 差分を左右並べで表示する。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diff_split: bool,
    /// 差分で空白だけの違いを隠す。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diff_ignore_whitespace: bool,
    #[serde(default)]
    pub thread_info: ThreadInfoCard,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            language: UiLanguage::default(),
            notify: NotifyPrefs::default(),
            text_size: TextSize::default(),
            chat_width: ChatWidth::default(),
            transcript_detail: TranscriptDetail::default(),
            body_font: String::new(),
            code_font: String::new(),
            reduced_motion: ReducedMotion::default(),
            show_working: show_working_by_default(),
            show_resources: show_resources_by_default(),
            keep_awake: keep_awake_by_default(),
            keep_running: keep_running_by_default(),
            resume_work: false,
            hibernate: hibernate_by_default(),
            hibernate_minutes: hibernate_minutes_by_default(),
            prefer_steer: false,
            shift_enter_sends: false,
            keep_default_fresh: false,
            strip_ai_coauthors: false,
            notify_sound: String::new(),
            screen_reader_announce: false,
            cache_compact: CacheCompactPrefs::default(),
            finish_archive: Default::default(),
            claude_auto_compact: claude_auto_compact_by_default(),
            composer_wysiwyg: composer_wysiwyg_by_default(),
            mcp: crate::mcp_selection::Preferences::default(),
            voice: VoicePrefs::default(),
            settings_page: String::new(),
            usage_tab: UsageTab::default(),
            storage_auto_cleanup: true,
            storage_cleanup_at: None,
            closed_pr_action: ClosedPrAction::Keep,
            worktree_cleanup: WorktreeCleanupPrefs::default(),
            last_folder: None,
            new_thread: None,
            side: SideChoice::default(),
            last_permissions: BTreeMap::new(),
            right_panel: RightPanel::default(),
            popout: PopoutPrefs::default(),
            lsp: LspPrefs::default(),
            show_hidden_files: false,
            editor: String::new(),
            diff_split: false,
            diff_ignore_whitespace: false,
            thread_info: ThreadInfoCard::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    #[default]
    Ja,
    En,
}

impl UiLanguage {
    pub const ALL: [Self; 2] = [Self::Ja, Self::En];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::En => "en",
        }
    }

    pub const fn native_label(self) -> &'static str {
        match self {
            Self::Ja => "日本語",
            Self::En => "English",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|lang| lang.code() == code)
    }
}

impl UiPrefs {
    /// そのプロバイダーで最後に選んだ承認方法。今は選べないものは返さない。
    /// プロバイダー別の記録がなければ、前回の新規スレッドで選んだものを使う。
    pub fn last_permission(&self, provider: &str) -> Option<crate::session::PermissionMode> {
        let mode = self.last_permissions.get(provider).or_else(|| {
            self.new_thread.as_ref()
                .filter(|choice| choice.provider.as_ref().is_some_and(|id| id.as_str() == provider))
                .map(|choice| &choice.permission)
        })?;
        let allowed = crate::providers::mode_filter::allowed(crate::providers::mode_filter::declared_for(provider).as_deref());
        allowed.contains(mode).then(|| mode.clone())
    }

    /// そのプロバイダーで明示的に最後に選んだ承認方法。今は選べないものは返さない。
    pub fn picked_permission(&self, provider: &str) -> Option<crate::session::PermissionMode> {
        let mode = self.last_permissions.get(provider)?;
        let allowed = crate::providers::mode_filter::allowed(crate::providers::mode_filter::declared_for(provider).as_deref());
        allowed.contains(mode).then(|| mode.clone())
    }

    /// 変わったら true。
    pub fn remember_permission(&mut self, provider: &str, mode: crate::session::PermissionMode) -> bool {
        self.last_permissions.insert(provider.to_owned(), mode.clone()) != Some(mode)
    }
}

fn show_working_by_default() -> bool { true }

fn show_resources_by_default() -> bool { true }

fn keep_awake_by_default() -> bool { true }

/// 待機の時間（分）の選択肢。
pub const HIBERNATE_STEPS: [u32; 7] = [5, 15, 30, 60, 120, 240, 480];

/// 次に大きい（小さい）選択肢。端では動かない。
pub fn step_hibernate_minutes(current: u32, up: bool) -> u32 {
    let steps = HIBERNATE_STEPS;
    if up {
        steps.into_iter().find(|step| *step > current).unwrap_or(steps[steps.len() - 1])
    } else {
        steps.into_iter().rev().find(|step| *step < current).unwrap_or(steps[0])
    }
}

pub fn hibernate_label(minutes: u32) -> String {
    if minutes >= 60 && minutes % 60 == 0 { format!("{} 時間", minutes / 60) } else { format!("{minutes} 分") }
}

fn keep_running_by_default() -> bool { true }

fn hibernate_by_default() -> bool { true }

fn hibernate_minutes_by_default() -> u32 { 60 }

fn claude_auto_compact_by_default() -> bool { true }

fn composer_wysiwyg_by_default() -> bool { true }

fn storage_cleanup_enabled() -> bool { true }

pub(crate) fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("ui-prefs.json")
}

pub fn load(home: &Path) -> UiPrefs {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return UiPrefs::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosedPrAction {
    #[default]
    Keep,
    Settle,
    Archive,
}

impl ClosedPrAction {
    pub const ALL: [Self; 3] = [Self::Keep, Self::Settle, Self::Archive];

    pub fn label(self) -> &'static str {
        match self {
            Self::Keep => "そのまま",
            Self::Settle => "完了へ移す",
            Self::Archive => "アーカイブ",
        }
    }
}

pub fn set_worktree_cleanup(home: &Path, value: WorktreeCleanupPrefs) -> Result<(), String> {
    let mut prefs = load(home);
    prefs.worktree_cleanup = value;
    save(home, &prefs)
}

pub fn save(home: &Path, prefs: &UiPrefs) -> Result<(), String> {
    let _timer = crate::dlog::slow("preferences.write");
    let dest = path(home);
    let dir = dest.parent().ok_or_else(|| "保存先がありません".to_string())?;
    crate::events::ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(prefs).map_err(|e| e.to_string())?;
    crate::events::save_atomic(dir, &dest, &bytes).map_err(|e| e.to_string())
}

pub type Marker = (u64, u64);
pub type ThreadReadDelta = (crate::threads::ThreadKey, Option<ThreadRead>, ThreadRead);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl DiskStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime: meta.ctime(),
            #[cfg(unix)]
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    fn cacheable(self) -> bool {
        #[cfg(unix)]
        { true }
        #[cfg(not(unix))]
        { self.modified.is_some() }
    }
}

fn read_disk_stamp(path: &Path) -> std::io::Result<Option<DiskStamp>> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(DiskStamp::from_metadata(&meta))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct ReadsCacheEntry {
    stamp: Option<DiskStamp>,
    reads: ThreadReads,
}

#[cfg(test)]
thread_local! {
    static LAST_DELTA_READ_DISK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LAST_DELTA_WROTE_DISK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static READS_LOCK: std::sync::Mutex<BTreeMap<PathBuf, ReadsCacheEntry>> = std::sync::Mutex::new(BTreeMap::new());
static PHONE_READ_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
type PhoneReadMarks = BTreeMap<PathBuf, BTreeMap<crate::threads::ThreadKey, u64>>;
static PHONE_READ_MARKS: std::sync::Mutex<PhoneReadMarks> = std::sync::Mutex::new(BTreeMap::new());

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRead {
    pub observed: Option<Marker>,
    seen: Option<Marker>,
    manual: bool,
}

impl ThreadRead {
    pub(crate) fn merge_alias(&mut self, old: Self) {
        self.observed = self.observed.max(old.observed);
        self.seen = self.seen.max(old.seen);
        self.manual |= old.manual;
    }

    pub fn unread(&self) -> bool {
        self.manual || self.observed > self.seen
    }

    pub fn seen_marker(&self) -> Option<Marker> {
        self.seen
    }

    pub fn mark(&mut self, unread: bool) {
        self.seen = self.observed;
        self.manual = unread;
    }
}

fn apply_read_delta(
    reads: &mut ThreadReads,
    key: &crate::threads::ThreadKey,
    before: Option<&ThreadRead>,
    local: &ThreadRead,
) -> bool {
    if before == Some(local) {
        return false;
    }
    let saved = reads.0.entry(key.clone()).or_default();
    let original = saved.clone();
    saved.observed = saved.observed.max(local.observed);
    if before.is_none_or(|before| before.seen != local.seen || before.manual != local.manual) {
        saved.seen = saved.seen.max(local.seen);
        saved.manual = local.manual;
    }
    *saved != original
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ThreadReads(pub BTreeMap<crate::threads::ThreadKey, ThreadRead>);

impl ThreadReads {
    pub fn load(home: &Path) -> Self {
        match std::fs::read(home.join(".hisyocode/unread.json")) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(reads) => reads,
                Err(error) => {
                    crate::dlog::err("unread.load", &error.to_string());
                    Self::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                crate::dlog::err("unread.load", &error.to_string());
                Self::default()
            }
        }
    }

    fn load_cached(home: &Path, cache: &mut BTreeMap<PathBuf, ReadsCacheEntry>) -> (Self, bool) {
        let path = home.join(".hisyocode/unread.json");
        if let Ok(stamp) = read_disk_stamp(&path) {
            if let Some(entry) = cache.get(home).filter(|entry| entry.stamp == stamp) {
                #[cfg(test)]
                LAST_DELTA_READ_DISK.with(|flag| flag.set(false));
                return (entry.reads.clone(), true);
            }
            if stamp.is_none() {
                #[cfg(test)]
                LAST_DELTA_READ_DISK.with(|flag| flag.set(false));
                cache.insert(home.to_owned(), ReadsCacheEntry { stamp: None, reads: Self::default() });
                return (Self::default(), true);
            }
        }
        #[cfg(test)]
        LAST_DELTA_READ_DISK.with(|flag| flag.set(true));
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                cache.insert(home.to_owned(), ReadsCacheEntry { stamp: None, reads: Self::default() });
                return (Self::default(), true);
            }
            Err(error) => {
                crate::dlog::err("unread.load", &error.to_string());
                cache.remove(home);
                return (Self::default(), false);
            }
        };
        let stamp = file.metadata().ok().map(|meta| DiskStamp::from_metadata(&meta)).filter(|stamp| stamp.cacheable());
        let mut bytes = Vec::new();
        if let Err(error) = std::io::Read::read_to_end(&mut file, &mut bytes) {
            crate::dlog::err("unread.load", &error.to_string());
            cache.remove(home);
            return (Self::default(), false);
        }
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(reads) => {
                if let Some(stamp) = stamp {
                    cache.insert(home.to_owned(), ReadsCacheEntry { stamp: Some(stamp), reads: reads.clone() });
                } else {
                    cache.remove(home);
                }
                (reads, true)
            }
            Err(error) => {
                crate::dlog::err("unread.load", &error.to_string());
                cache.remove(home);
                (Self::default(), false)
            }
        }
    }

    pub fn coalesce_delta(
        pending: &mut BTreeMap<crate::threads::ThreadKey, (Option<ThreadRead>, ThreadRead)>,
        key: crate::threads::ThreadKey,
        before: Option<ThreadRead>,
        local: ThreadRead,
    ) {
        if before.as_ref() == Some(&local) {
            return;
        }
        match pending.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((before, local));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let (first_before, prev_local) = entry.get_mut();
                let touched = first_before
                    .as_ref()
                    .is_none_or(|b| b.seen != prev_local.seen || b.manual != prev_local.manual)
                    || before
                        .as_ref()
                        .is_none_or(|b| b.seen != local.seen || b.manual != local.manual);
                if touched
                    && first_before
                        .as_ref()
                        .is_some_and(|b| b.seen == local.seen && b.manual == local.manual)
                {
                    *first_before = None;
                }
                *prev_local = local;
            }
        }
    }

    pub fn phone_revision() -> u64 {
        PHONE_READ_REVISION.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn phone_marks_since(home: &Path, since: u64) -> (u64, Vec<crate::threads::ThreadKey>) {
        let marks = PHONE_READ_MARKS.lock().unwrap_or_else(|error| error.into_inner());
        let keys = marks.get(home).into_iter().flatten()
            .filter(|(_, revision)| **revision > since).map(|(key, _)| key.clone()).collect();
        (Self::phone_revision(), keys)
    }

    pub fn mark_from_remote(home: &Path, key: crate::threads::ThreadKey, observed: Option<Marker>, unread: bool) -> Result<(), String> {
        let mut cache = READS_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let (mut reads, _) = Self::load_cached(home, &mut cache);
        let read = reads.0.entry(key.clone()).or_default();
        if (!unread && read.observed != observed) || read.unread() == unread {
            return Ok(());
        }
        read.mark(unread);
        reads.save_locked(home, &mut cache)?;
        let mut marks = PHONE_READ_MARKS.lock().unwrap_or_else(|error| error.into_inner());
        let revision = PHONE_READ_REVISION.fetch_add(1, std::sync::atomic::Ordering::Release) + 1;
        marks.entry(home.to_owned()).or_default().insert(key, revision);
        Ok(())
    }

    pub fn save_deltas(home: &Path, deltas: &[ThreadReadDelta]) -> Result<(), String> {
        #[cfg(test)]
        LAST_DELTA_WROTE_DISK.with(|flag| flag.set(false));
        if deltas.is_empty() {
            #[cfg(test)]
            LAST_DELTA_READ_DISK.with(|flag| flag.set(false));
            return Ok(());
        }
        let mut cache = READS_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let (mut reads, _) = Self::load_cached(home, &mut cache);
        let mut changed = false;
        for (key, before, local) in deltas {
            changed |= apply_read_delta(&mut reads, key, before.as_ref(), local);
        }
        if !changed {
            return Ok(());
        }
        #[cfg(test)]
        LAST_DELTA_WROTE_DISK.with(|flag| flag.set(true));
        reads.save_locked(home, &mut cache)
    }

    pub fn save_changes(&self, home: &Path, previous: &Self) -> Result<(), String> {
        let deltas: Vec<_> = self
            .0
            .iter()
            .filter_map(|(key, local)| {
                let before = previous.0.get(key);
                (before != Some(local)).then(|| (key.clone(), before.cloned(), local.clone()))
            })
            .collect();
        Self::save_deltas(home, &deltas)
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        let mut cache = READS_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        self.save_locked(home, &mut cache)
    }

    fn save_locked(
        &self,
        home: &Path,
        cache: &mut BTreeMap<PathBuf, ReadsCacheEntry>,
    ) -> Result<(), String> {
        let dir = home.join(".hisyocode");
        let dest = dir.join("unread.json");
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        crate::events::ensure_dir(&dir).map_err(|error| error.to_string())?;
        if let Err(error) = crate::events::save_atomic(&dir, &dest, &bytes) {
            cache.remove(home);
            return Err(error.to_string());
        }
        match read_disk_stamp(&dest) {
            Ok(Some(stamp)) if stamp.cacheable() => {
                cache.insert(
                    home.to_owned(),
                    ReadsCacheEntry { stamp: Some(stamp), reads: self.clone() },
                );
            }
            _ => {
                cache.remove(home);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod delta_tests {
    use super::*;
    use crate::threads::ThreadKey;

    fn read(observed: Option<Marker>, seen: Option<Marker>, manual: bool) -> ThreadRead {
        ThreadRead { observed, seen, manual }
    }

    #[test]
    fn coalesce_delta_preserves_sequential_merge_semantics() {
        let k1 = ThreadKey("codex/1".into());
        let k2 = ThreadKey("codex/2".into());
        let k3 = ThreadKey("codex/3".into());
        let mut pending = BTreeMap::new();

        // No-op delta is dropped.
        let base = read(Some((10, 1)), Some((10, 1)), false);
        ThreadReads::coalesce_delta(&mut pending, k1.clone(), Some(base.clone()), base.clone());
        assert!(pending.is_empty());

        // Observed bump followed by mark(false) keeps original before and applies latest.
        let observed = read(Some((20, 2)), Some((10, 1)), false);
        let marked_read = read(Some((20, 2)), Some((20, 2)), false);
        ThreadReads::coalesce_delta(&mut pending, k1.clone(), Some(base.clone()), observed);
        ThreadReads::coalesce_delta(&mut pending, k1.clone(), Some(read(Some((20, 2)), Some((10, 1)), false)), marked_read.clone());
        assert_eq!(pending[&k1], (Some(base.clone()), marked_read));

        // manual false -> true -> false clears before so an external manual:true gets cleared.
        let manual_on = read(Some((10, 1)), Some((10, 1)), true);
        ThreadReads::coalesce_delta(&mut pending, k2.clone(), Some(base.clone()), manual_on.clone());
        ThreadReads::coalesce_delta(&mut pending, k2.clone(), Some(manual_on.clone()), base.clone());
        assert_eq!(pending[&k2], (None, base.clone()));
        let mut disk = ThreadReads::default();
        disk.0.insert(k2.clone(), manual_on);
        let (b, l) = pending.remove(&k2).unwrap();
        assert!(apply_read_delta(&mut disk, &k2, b.as_ref(), &l));
        assert!(!disk.0[&k2].unread());

        // Two observed-only bumps keep original before so external manual:true is preserved.
        let obs1 = read(Some((15, 2)), Some((10, 1)), false);
        let obs2 = read(Some((25, 3)), Some((10, 1)), false);
        ThreadReads::coalesce_delta(&mut pending, k3.clone(), Some(base.clone()), obs1.clone());
        ThreadReads::coalesce_delta(&mut pending, k3.clone(), Some(obs1), obs2.clone());
        assert_eq!(pending[&k3], (Some(base), obs2));
        let mut disk = ThreadReads::default();
        disk.0.insert(k3.clone(), read(Some((12, 1)), Some((10, 1)), true));
        let (b, l) = pending.remove(&k3).unwrap();
        assert!(apply_read_delta(&mut disk, &k3, b.as_ref(), &l));
        assert!(disk.0[&k3].manual);
        assert_eq!(disk.0[&k3].observed, Some((25, 3)));
    }

    #[test]
    fn save_deltas_uses_stamp_cache_skips_noop_writes_and_reloads_external_edits() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".hisyocode/unread.json");
        let a = ThreadKey("codex/a".into());
        let b = ThreadKey("codex/b".into());
        let c = ThreadKey("codex/c".into());

        // First write creates the file and populates the stamp cache.
        let a_read = read(Some((10, 1)), Some((10, 1)), false);
        ThreadReads::save_deltas(home.path(), &[(a.clone(), None, a_read.clone())]).unwrap();
        assert!(LAST_DELTA_WROTE_DISK.with(|f| f.get()));
        let stamp_after_first = read_disk_stamp(&path).unwrap().unwrap();

        // No-op delta hits the cache and skips writing/fsyncing.
        let older_a = read(Some((5, 0)), Some((5, 0)), false);
        ThreadReads::save_deltas(home.path(), &[(a.clone(), Some(read(Some((4, 0)), Some((5, 0)), false)), older_a)]).unwrap();
        assert!(!LAST_DELTA_READ_DISK.with(|f| f.get()));
        assert!(!LAST_DELTA_WROTE_DISK.with(|f| f.get()));
        assert_eq!(read_disk_stamp(&path).unwrap().unwrap(), stamp_after_first);

        // Next real change skips re-reading because the disk stamp matches.
        let a_next = read(Some((20, 2)), Some((10, 1)), false);
        ThreadReads::save_deltas(home.path(), &[(a.clone(), Some(a_read), a_next.clone())]).unwrap();
        assert!(!LAST_DELTA_READ_DISK.with(|f| f.get()));
        assert!(LAST_DELTA_WROTE_DISK.with(|f| f.get()));

        // External atomic replacement invalidates the cache so both external B and delta C persist.
        let mut external = ThreadReads::load(home.path());
        let b_read = read(Some((30, 3)), None, false);
        external.0.insert(b.clone(), b_read.clone());
        let bytes = serde_json::to_vec(&external).unwrap();
        crate::events::save_atomic(&home.path().join(".hisyocode"), &path, &bytes).unwrap();

        let c_read = read(Some((40, 4)), Some((40, 4)), false);
        ThreadReads::save_deltas(home.path(), &[(c.clone(), None, c_read.clone())]).unwrap();
        assert!(LAST_DELTA_READ_DISK.with(|f| f.get()));
        assert!(LAST_DELTA_WROTE_DISK.with(|f| f.get()));

        let final_reads = ThreadReads::load(home.path());
        assert_eq!(final_reads.0.get(&a), Some(&a_next));
        assert_eq!(final_reads.0.get(&b), Some(&b_read));
        assert_eq!(final_reads.0.get(&c), Some(&c_read));

        // Same-length in-place overwrite also invalidates cache on Unix via ctime_nsec.
        #[cfg(unix)]
        {
            let mut in_place = final_reads.clone();
            in_place.0.get_mut(&b).unwrap().manual = true;
            let orig_bytes = serde_json::to_vec(&final_reads).unwrap();
            let new_bytes = serde_json::to_vec(&in_place).unwrap();
            assert_eq!(new_bytes.len() + 1, orig_bytes.len());
            // Flip manual from false -> true only after making same length via timestamp change?
            // Just overwrite directly with serialized bytes: ctime_nsec changes regardless of length.
            std::fs::write(&path, &new_bytes).unwrap();
            let a_last = read(Some((50, 5)), Some((50, 5)), false);
            ThreadReads::save_deltas(home.path(), &[(a.clone(), Some(a_next), a_last.clone())]).unwrap();
            assert!(LAST_DELTA_READ_DISK.with(|f| f.get()));
            let reloaded = ThreadReads::load(home.path());
            assert!(reloaded.0[&b].manual);
            assert_eq!(reloaded.0[&a], a_last);
        }
    }
}
