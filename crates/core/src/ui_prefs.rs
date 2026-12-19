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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<crate::work_split::UuidString>,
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
    Issue,
    Pull,
    Actions,
    Projects,
    Tracker,
    Hermes,
    Mcp,
    Devices,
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
    pub fn allows(&self, kind: crate::notify::Kind, seen: bool) -> bool {
        use crate::notify::Kind;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub finish_archive: crate::finish_judge::Prefs,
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
        let allowed = crate::mode_filter::allowed(crate::mode_filter::declared_for(provider).as_deref());
        allowed.contains(mode).then(|| mode.clone())
    }

    /// そのプロバイダーで明示的に最後に選んだ承認方法。今は選べないものは返さない。
    pub fn picked_permission(&self, provider: &str) -> Option<crate::session::PermissionMode> {
        let mode = self.last_permissions.get(provider)?;
        let allowed = crate::mode_filter::allowed(crate::mode_filter::declared_for(provider).as_deref());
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
static READS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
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

    pub fn phone_revision() -> u64 {
        PHONE_READ_REVISION.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn phone_marks_since(home: &Path, since: u64) -> (u64, Vec<crate::threads::ThreadKey>) {
        let marks = PHONE_READ_MARKS.lock().unwrap_or_else(|error| error.into_inner());
        let keys = marks.get(home).into_iter().flatten()
            .filter(|(_, revision)| **revision > since).map(|(key, _)| key.clone()).collect();
        (Self::phone_revision(), keys)
    }

    pub fn mark_from_phone(home: &Path, key: crate::threads::ThreadKey, observed: Option<Marker>) -> Result<(), String> {
        Self::mark_from_remote(home, key, observed, false)
    }

    pub fn mark_from_remote(home: &Path, key: crate::threads::ThreadKey, observed: Option<Marker>, unread: bool) -> Result<(), String> {
        let _lock = READS_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut reads = Self::load(home);
        let read = reads.0.entry(key.clone()).or_default();
        if (!unread && read.observed != observed) || read.unread() == unread {
            return Ok(());
        }
        read.mark(unread);
        reads.save_locked(home)?;
        let mut marks = PHONE_READ_MARKS.lock().unwrap_or_else(|error| error.into_inner());
        let revision = PHONE_READ_REVISION.fetch_add(1, std::sync::atomic::Ordering::Release) + 1;
        marks.entry(home.to_owned()).or_default().insert(key, revision);
        Ok(())
    }

    pub fn save_changes(&self, home: &Path, previous: &Self) -> Result<(), String> {
        let _lock = READS_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut reads = Self::load(home);
        for (key, local) in &self.0 {
            let before = previous.0.get(key);
            if before == Some(local) {
                continue;
            }
            let saved = reads.0.entry(key.clone()).or_default();
            saved.observed = saved.observed.max(local.observed);
            if before.is_none_or(|before| before.seen != local.seen || before.manual != local.manual) {
                saved.seen = saved.seen.max(local.seen);
                saved.manual = local.manual;
            }
        }
        reads.save_locked(home)
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        let _lock = READS_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        self.save_locked(home)
    }

    fn save_locked(&self, home: &Path) -> Result<(), String> {
        let dir = home.join(".hisyocode");
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        crate::events::ensure_dir(&dir).map_err(|error| error.to_string())?;
        crate::events::save_atomic(&dir, &dir.join("unread.json"), &bytes)
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn language_round_trips_and_defaults_for_existing_preferences() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(load(home.path()).language, UiLanguage::Ja);
        for lang in UiLanguage::ALL {
            let prefs = UiPrefs { language: lang, ..Default::default() };
            assert_eq!(UiLanguage::from_code(lang.code()), Some(lang));
            save(home.path(), &prefs).unwrap();
            assert_eq!(load(home.path()), prefs);
        }
        assert_eq!(UiLanguage::from_code("fr"), None);

        let mut old = serde_json::to_value(UiPrefs::default()).unwrap();
        let object = old.as_object_mut().unwrap();
        object.remove("language");
        object.insert("keep_awake".into(), serde_json::json!(false));
        std::fs::write(path(home.path()), old.to_string()).unwrap();
        let prefs = load(home.path());
        assert_eq!(prefs.language, UiLanguage::Ja);
        assert!(!prefs.keep_awake);
    }

    use super::*;

    #[test]
    fn notification_preferences_default_round_trip_and_allow_by_kind() {
        use crate::notify::Kind;
        let mut prefs = NotifyPrefs::default();
        assert_eq!(prefs.completed, CompletedNotify::OtherThread);
        assert!(prefs.approval && prefs.question && prefs.failed);
        assert!(prefs.allows(Kind::Completed, false));
        assert!(!prefs.allows(Kind::Completed, true));
        assert!(prefs.allows(Kind::Approval, false));
        assert!(!prefs.allows(Kind::Approval, true));
        assert!(prefs.allows(Kind::Question, false));
        assert!(!prefs.allows(Kind::Question, true));
        assert!(prefs.allows(Kind::Failed, false));
        assert!(!prefs.allows(Kind::Failed, true));
        assert!(prefs.allows(Kind::Other, false));
        assert!(!prefs.allows(Kind::Other, true));
        prefs.completed = CompletedNotify::Always;
        assert!(prefs.allows(Kind::Completed, true));
        prefs.completed = CompletedNotify::Off;
        assert!(!prefs.allows(Kind::Completed, false));
        prefs.completed = CompletedNotify::OtherThread;
        prefs.approval = false;
        prefs.question = false;
        prefs.failed = false;
        assert!(!prefs.allows(Kind::Approval, false));
        assert!(!prefs.allows(Kind::Question, false));
        assert!(!prefs.allows(Kind::Failed, false));
        let encoded = serde_json::to_vec(&prefs).unwrap();
        assert_eq!(serde_json::from_slice::<NotifyPrefs>(&encoded).unwrap(), prefs);
        let mut ui = UiPrefs::default();
        ui.notify = prefs;
        assert_eq!(serde_json::from_str::<UiPrefs>(&serde_json::to_string(&ui).unwrap()).unwrap(), ui);
    }

    fn tmp() -> PathBuf {
        tempfile::Builder::new()
            .prefix("hisyocode-uiprefs-")
            .tempdir()
            .unwrap()
            .keep()
    }

    #[test]
    fn screen_reader_announce_defaults_off_and_round_trips() {
        let home = tmp();
        let mut prefs: UiPrefs = serde_json::from_str("{}").unwrap();
        assert!(!prefs.screen_reader_announce);
        for enabled in [true, false] {
            prefs.screen_reader_announce = enabled;
            save(&home, &prefs).unwrap();
            assert_eq!(load(&home).screen_reader_announce, enabled);
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn text_size_defaults_to_standard_and_round_trips() {
        let home = tmp();
        save(&home, &UiPrefs::default()).unwrap();
        fs::write(path(&home), r#"{"show_working":false}"#).unwrap();
        let mut prefs = load(&home);
        assert_eq!(prefs.text_size, TextSize::Standard);
        assert!(!prefs.show_working);
        for text_size in TextSize::ALL {
            prefs.text_size = text_size;
            save(&home, &prefs).unwrap();
            assert_eq!(load(&home), prefs);
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn transcript_detail_defaults_and_round_trips() {
        let home = tmp();
        fs::create_dir_all(path(&home).parent().unwrap()).unwrap();
        fs::write(path(&home), "{}").unwrap();
        let mut prefs = load(&home);
        assert_eq!(prefs.transcript_detail, TranscriptDetail::Replies);
        for (mode, value) in TranscriptDetail::ALL.into_iter().zip(["replies", "thinking", "tools"]) {
            prefs.transcript_detail = mode;
            save(&home, &prefs).unwrap();
            assert_eq!(load(&home), prefs);
            let saved: serde_json::Value = serde_json::from_slice(&fs::read(path(&home)).unwrap()).unwrap();
            assert_eq!(saved["transcript_detail"], value);
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn resources_defaults_on_and_round_trips() {
        let home = tmp();
        fs::create_dir_all(path(&home).parent().unwrap()).unwrap();
        fs::write(path(&home), "{}").unwrap();
        let mut prefs = load(&home);
        assert!(prefs.show_resources);
        prefs.show_resources = false;
        save(&home, &prefs).unwrap();
        assert!(!load(&home).show_resources);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn composer_wysiwyg_defaults_on_and_round_trips() {
        let home = tmp();
        assert!(load(&home).composer_wysiwyg);
        fs::create_dir_all(path(&home).parent().unwrap()).unwrap();
        fs::write(path(&home), "{}").unwrap();
        let mut prefs = load(&home);
        assert!(prefs.composer_wysiwyg);
        prefs.composer_wysiwyg = false;
        save(&home, &prefs).unwrap();
        assert!(!load(&home).composer_wysiwyg);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn running_heading_defaults_on_and_round_trips() {
        let home = tmp();
        assert!(load(&home).show_working);
        let mut prefs = UiPrefs::default();
        prefs.show_working = false;
        save(&home, &prefs).unwrap();
        assert!(!load(&home).show_working);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn usage_tab_and_storage_cleanup_preferences_round_trip() {
        let home = tmp();
        let mut prefs = load(&home);
        assert_eq!(prefs.usage_tab, UsageTab::Trend);
        assert!(prefs.storage_auto_cleanup);
        prefs.usage_tab = UsageTab::Limits;
        prefs.storage_auto_cleanup = false;
        prefs.storage_cleanup_at = Some(1234);
        save(&home, &prefs).unwrap();
        let loaded = load(&home);
        assert_eq!(loaded.usage_tab, UsageTab::Limits);
        assert!(!loaded.storage_auto_cleanup);
        assert_eq!(loaded.storage_cleanup_at, Some(1234));
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn worktree_cleanup_defaults_and_round_trips() {
        let home = tmp();
        let defaults = WorktreeCleanupPrefs { archive_on_thread_archive: true, max_kept: 10, max_age_days: 7 };
        assert_eq!(load(&home).worktree_cleanup, defaults);
        let old: UiPrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(old.worktree_cleanup, defaults);
        let updated = WorktreeCleanupPrefs { archive_on_thread_archive: false, max_kept: 0, max_age_days: 30 };
        set_worktree_cleanup(&home, updated).unwrap();
        assert_eq!(load(&home).worktree_cleanup, updated);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cache_expiry_requires_an_enabled_provider_elapsed_ttl_and_large_context() {
        let mut prefs = CacheCompactPrefs::default();
        let last = 10_000;
        let ttl = u64::from(prefs.claude_minutes) * 60_000;
        let limit = prefs.min_tokens;
        assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last + ttl), None);
        assert_eq!(prefs.expired_cache_cutoff("claude", limit, last, last + ttl + 1), None);
        assert_eq!(prefs.expired_cache_cutoff("claude", limit - 1, last, last + ttl + 1), None);
        assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last + ttl + 1), Some(last + 1));
        assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last - 1), None);
        for provider in ["codex", "opencode", "agy", "cursor"] {
            assert_eq!(prefs.expired_cache_cutoff(provider, limit + 1, last, last + ttl + 1), None);
        }
        prefs.codex_enabled = true;
        prefs.opencode_enabled = true;
        prefs.antigravity_enabled = true;
        assert_eq!(prefs.expired_cache_cutoff("codex", limit + 1, last, last + 30 * 60_000 + 1), Some(last + 1));
        assert_eq!(prefs.expired_cache_cutoff("opencode", limit + 1, last, last + 5 * 60_000 + 1), Some(last + 1));
        assert_eq!(prefs.expired_cache_cutoff("agy", limit + 1, last, last + 60 * 60_000), None);
        assert_eq!(prefs.expired_cache_cutoff("agy", limit + 1, last, last + 60 * 60_000 + 1), Some(last + 1));
        prefs.antigravity_minutes = 45;
        assert_eq!(prefs.expired_cache_cutoff("agy", limit + 1, last, last + 45 * 60_000 + 1), Some(last + 1));
        assert_eq!(prefs.expired_cache_cutoff("grok", limit + 1, last, last + ttl + 1), None);
        prefs.enabled = false;
        assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last + ttl + 1), None);
        assert_eq!(prefs.expired_cache_cutoff("codex", limit + 1, last, last + 30 * 60_000 + 1), Some(last + 1));
    }

    #[test]
    fn cache_compact_defaults_for_existing_prefs_and_round_trips() {
        let home = tmp();
        let mut prefs: UiPrefs = serde_json::from_str(r#"{"shift_enter_sends":true}"#).unwrap();
        assert!(prefs.shift_enter_sends);
        assert_eq!(prefs.cache_compact, CacheCompactPrefs::default());

        let file = path(&home);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, r#"{
            "cache_compact": {
                "enabled": false, "min_tokens": 100000, "claude_minutes": 5,
                "codex_enabled": true, "codex_minutes": 35,
                "opencode_enabled": true, "opencode_minutes": 15
            }
        }"#).unwrap();
        prefs = load(&home);
        assert_eq!(prefs.cache_compact, CacheCompactPrefs {
            enabled: false,
            min_tokens: 100_000,
            claude_minutes: 5,
            codex_enabled: true,
            codex_minutes: 35,
            opencode_enabled: true,
            opencode_minutes: 15,
            antigravity_enabled: false,
            antigravity_minutes: 60,
        });
        prefs.cache_compact.antigravity_enabled = true;
        prefs.cache_compact.antigravity_minutes = 45;
        save(&home, &prefs).unwrap();
        assert_eq!(load(&home), prefs);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn last_permission_is_kept_per_provider_and_survives_reload() {
        use crate::session::PermissionMode;
        let home = tmp();
        let mut prefs = load(&home);
        assert_eq!(prefs.last_permission("claude"), None);
        assert!(prefs.remember_permission("claude", PermissionMode::Auto));
        assert!(!prefs.remember_permission("claude", PermissionMode::Auto));
        assert!(prefs.remember_permission("codex", PermissionMode::AutoReview));
        save(&home, &prefs).unwrap();
        let loaded = load(&home);
        assert_eq!(loaded.last_permission("claude"), Some(PermissionMode::Auto));
        assert_eq!(loaded.last_permission("codex"), Some(PermissionMode::AutoReview));
        // そのプロバイダーで選べないものは使わない。
        let mut prefs = loaded;
        prefs.remember_permission("opencode", PermissionMode::Auto);
        assert_eq!(prefs.last_permission("opencode"), None);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn side_choice_is_saved_and_loaded() {
        let home = tmp();
        let mut prefs = UiPrefs::default();
        prefs.side.width = Some(440);
        prefs.side.provider = Some(crate::agent::ProviderId("claude".into()));
        prefs.side.providers.insert("claude".into(), SideProviderChoice {
            model: Some("opus".into()),
            effort: Some("high".into()),
            permission: Some(crate::session::PermissionMode::Auto),
        });
        prefs.side.watch = true;
        prefs.side.carry_over = true;
        save(&home, &prefs).unwrap();
        assert_eq!(load(&home).side, prefs.side);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn last_permission_falls_back_to_previous_new_thread_choice() {
        use crate::session::PermissionMode;
        let mut prefs = UiPrefs::default();
        prefs.new_thread = Some(NewThreadChoice {
            project: None,
            account_profile: None,
            location: crate::agent::location::Location::Native,
            remote: None,
            provider: Some(crate::agent::ProviderId("claude".into())),
            model: None,
            effort: None,
            permission: PermissionMode::Auto,
            service_tier: None,
            ultracode: Default::default(),
        });
        assert_eq!(prefs.last_permission("claude"), Some(PermissionMode::Auto));
        assert_eq!(prefs.last_permission("codex"), None);
        prefs.remember_permission("claude", PermissionMode::AutoEdits);
        assert_eq!(prefs.last_permission("claude"), Some(PermissionMode::AutoEdits));
    }

    #[test]
    fn picked_permission_ignores_unselected_new_thread_default() {
        use crate::session::PermissionMode;
        let mut prefs = UiPrefs::default();
        prefs.new_thread = Some(NewThreadChoice {
            project: None,
            account_profile: None,
            location: crate::agent::location::Location::Native,
            remote: None,
            provider: Some(crate::agent::ProviderId("claude".into())),
            model: None,
            effort: None,
            permission: PermissionMode::Auto,
            service_tier: None,
            ultracode: Default::default(),
        });
        assert_eq!(prefs.picked_permission("claude"), None);
        prefs.remember_permission("claude", PermissionMode::AutoEdits);
        assert_eq!(prefs.picked_permission("claude"), Some(PermissionMode::AutoEdits));
    }

    #[test]
    fn thread_info_collapse_defaults_open_and_persists() {
        let home = tmp();
        let mut prefs: UiPrefs = serde_json::from_str(r#"{"thread_info":{"visible":true}}"#).unwrap();
        assert!(!prefs.thread_info.collapsed);
        prefs.thread_info.collapsed = true;
        prefs.thread_info.expanded = false;
        save(&home, &prefs).unwrap();
        assert!(load(&home).thread_info.collapsed);
        assert!(!load(&home).thread_info.expanded);
        prefs.thread_info.collapsed = false;
        prefs.thread_info.expanded = true;
        save(&home, &prefs).unwrap();
        assert!(load(&home).thread_info.expanded);
        let _ = fs::remove_dir_all(&home);
    }
}
